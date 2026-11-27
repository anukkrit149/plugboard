//! Durable event subscriptions. The daemon owns each cursor, so an agent can
//! disconnect and resume. One session holds a subscription's lease at a time.

use crate::deletion::pruned_floor;
use crate::identity::aliases_in;
use crate::queries::{RESPONSE_BUDGET, clamp_limit, encoded_len, message_view, scope};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, EventFacts, EventFilter, EventRecord, EventType, Grant,
    Seq,
};

const LEASE_MS: i64 = 90_000;
const MAX_NAME_CHARS: usize = 64;
/// Rows one read may examine, so a narrow filter can't hold the single writer
/// through the whole log. Reads resume from where the last one stopped.
const EXAMINE_LIMIT: usize = 2_000;
const COUNT_LIMIT: u32 = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionInfo {
    pub name: String,
    pub filter: EventFilter,
    pub acked: Seq,
    pub lag: i64,
    pub leased: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventBatch {
    pub events: Vec<EventRecord>,
    /// Events older than this subscription's cursor were removed by retention.
    pub truncated: bool,
    /// The value to pass as `ack_through` once this batch is handled.
    pub latest_seq: Seq,
    /// More of the log remains to read now, even if this batch is empty.
    pub more_pending: bool,
}

/// Matching events after a position, without taking a lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peek {
    pub count: u32,
    pub latest: Seq,
    pub account: Option<AccountLabel>,
    /// Resume the next peek from here.
    pub scanned_through: Seq,
    pub reached_end: bool,
}

struct Row {
    id: i64,
    filter: EventFilter,
    acked: i64,
    delivered: i64,
    holder: Option<String>,
    lease_expires: Option<i64>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn load(conn: &Connection, g: &Grant, name: &str) -> Result<Row, StoreError> {
    let row = conn
        .prepare_cached(
            "SELECT id, filter, acked_seq, delivered_seq, lease_holder, lease_expires_ms
             FROM subscriptions WHERE grant_id = ?1 AND name = ?2",
        )?
        .query_row(params![g.id, name], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })
        .optional()?
        .ok_or(StoreError::NotFound)?;
    Ok(Row {
        id: row.0,
        filter: serde_json::from_str(&row.1).map_err(|_| StoreError::InvalidState)?,
        acked: row.2,
        delivered: row.3,
        holder: row.4,
        lease_expires: row.5,
    })
}

fn parse_event_type(value: &str) -> Result<EventType, StoreError> {
    match value {
        "message.received" => Ok(EventType::MessageReceived),
        "message.updated" => Ok(EventType::MessageUpdated),
        "account.status_changed" => Ok(EventType::AccountStatusChanged),
        _ => Err(StoreError::InvalidState),
    }
}

struct RawEvent {
    seq: i64,
    event_type: EventType,
    account: AccountLabel,
    message_id: Option<i64>,
    payload: Option<String>,
    ts_ms: i64,
}

fn facts(conn: &Connection, event: &RawEvent) -> Result<EventFacts, StoreError> {
    let account = event.account.as_str();
    let ids: Option<(String, String)> = match event.message_id {
        None => None,
        Some(id) => conn
            .prepare_cached("SELECT canonical_chat, canonical_sender FROM messages WHERE id = ?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?,
    };
    let (chat_aliases, sender_aliases) = match ids {
        Some((chat, sender)) => (
            aliases_in(conn, account, &chat)?,
            aliases_in(conn, account, &sender)?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    Ok(EventFacts {
        account: event.account.clone(),
        event_type: event.event_type,
        chat_aliases,
        sender_aliases,
    })
}

struct Scan {
    matched: Vec<RawEvent>,
    /// Highest seq examined.
    last_seen: Option<i64>,
    /// False when the scan stopped early at `max` matches or the row limit.
    reached_end: bool,
}

fn scan(
    conn: &Connection,
    g: &Grant,
    filter: &EventFilter,
    after: i64,
    max: u32,
) -> Result<Scan, StoreError> {
    let accounts = scope(g, None)?;
    let mut stmt = conn.prepare_cached(
        "SELECT seq, type, account, message_id, payload, ts_ms FROM events
         WHERE seq > ?1 AND account IN (SELECT value FROM json_each(?2))
         ORDER BY seq",
    )?;
    let mut rows = stmt.query(params![after, accounts])?;
    let mut out = Scan {
        matched: Vec::new(),
        last_seen: None,
        reached_end: true,
    };
    let mut examined = 0;
    while let Some(r) = rows.next()? {
        examined += 1;
        let event = RawEvent {
            seq: r.get(0)?,
            event_type: parse_event_type(&r.get::<_, String>(1)?)?,
            account: AccountLabel::parse(&r.get::<_, String>(2)?)
                .map_err(|_| StoreError::InvalidState)?,
            message_id: r.get(3)?,
            payload: r.get(4)?,
            ts_ms: r.get(5)?,
        };
        out.last_seen = Some(event.seq);
        if filter.matches(&facts(conn, &event)?) {
            out.matched.push(event);
            if out.matched.len() >= max as usize {
                out.reached_end = false;
                break;
            }
        }
        if examined >= EXAMINE_LIMIT {
            out.reached_end = false;
            break;
        }
    }
    Ok(out)
}

fn to_record(conn: &Connection, event: RawEvent) -> Result<EventRecord, StoreError> {
    let message = event
        .message_id
        .map(|id| message_view(conn, id))
        .transpose()?
        .flatten();
    let status: Option<AccountStatus> = event
        .payload
        .as_deref()
        .filter(|_| event.event_type == EventType::AccountStatusChanged)
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| StoreError::InvalidState)?;
    Ok(EventRecord {
        seq: Seq(event.seq),
        event_type: event.event_type,
        account: event.account,
        ts_ms: event.ts_ms,
        message,
        status,
    })
}

impl Store {
    /// Registers a subscription that starts at the current end of the log.
    pub fn create_subscription(
        &mut self,
        g: &Grant,
        name: &str,
        filter: EventFilter,
    ) -> Result<SubscriptionInfo, StoreError> {
        // Aliases are resolved by the daemon; a stored filter names chats only.
        let unresolved = [&filter.chats, &filter.senders]
            .into_iter()
            .flatten()
            .flatten()
            .any(ChatRef::is_alias);
        if !valid_name(name) || filter.validate().is_err() || unresolved {
            return Err(StoreError::InvalidState);
        }
        if let Some(accounts) = &filter.accounts
            && accounts.iter().any(|a| !g.accounts.contains(a))
        {
            return Err(StoreError::AccountNotGranted);
        }
        let json = serde_json::to_string(&filter).map_err(|_| StoreError::InvalidState)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let head: i64 = tx
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'events'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let inserted = tx.execute(
            "INSERT INTO subscriptions (grant_id, name, filter, acked_seq, delivered_seq)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT (grant_id, name) DO NOTHING",
            params![g.id, name, json, head],
        )?;
        if inserted == 0 {
            return Err(StoreError::InvalidState);
        }
        tx.commit()?;
        Ok(SubscriptionInfo {
            name: name.to_owned(),
            filter,
            acked: Seq(head),
            lag: 0,
            leased: false,
        })
    }

    pub fn list_subscriptions(&self, g: &Grant) -> Result<Vec<SubscriptionInfo>, StoreError> {
        let names: Vec<String> = self
            .conn
            .prepare_cached("SELECT name FROM subscriptions WHERE grant_id = ?1 ORDER BY name")?
            .query_map([g.id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let now: i64 = self.conn.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |r| r.get(0),
        )?;
        names
            .into_iter()
            .map(|name| {
                let row = load(&self.conn, g, &name)?;
                let pending = scan(&self.conn, g, &row.filter, row.acked, COUNT_LIMIT)?;
                Ok(SubscriptionInfo {
                    name,
                    acked: Seq(row.acked),
                    lag: pending.matched.len() as i64,
                    leased: row.holder.is_some() && row.lease_expires.is_some_and(|t| t > now),
                    filter: row.filter,
                })
            })
            .collect()
    }

    pub fn delete_subscription(&mut self, g: &Grant, name: &str) -> Result<bool, StoreError> {
        Ok(self.conn.execute(
            "DELETE FROM subscriptions WHERE grant_id = ?1 AND name = ?2",
            params![g.id, name],
        )? > 0)
    }

    /// Takes or renews the lease, applies `ack_through`, and returns events after
    /// the cursor. Unacknowledged events repeat. An invalid ack changes nothing.
    pub fn lease_and_read(
        &mut self,
        g: &Grant,
        name: &str,
        holder: &str,
        ack_through: Option<Seq>,
        max: u32,
        now_ms: i64,
    ) -> Result<EventBatch, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = load(&tx, g, name)?;
        if row.holder.as_deref().is_some_and(|h| h != holder)
            && row.lease_expires.is_some_and(|t| t > now_ms)
        {
            return Err(StoreError::SubscriptionBusy);
        }
        let mut acked = row.acked;
        if let Some(Seq(ack)) = ack_through {
            if ack < row.acked || ack > row.delivered {
                return Err(StoreError::InvalidAck);
            }
            acked = ack;
        }
        // Reported once: the cursor moves past what retention already removed.
        let floor = pruned_floor(&tx)?;
        let truncated = acked < floor;
        acked = acked.max(floor);
        let found = scan(&tx, g, &row.filter, acked, clamp_limit(max))?;
        let last_seen = found.last_seen;
        let mut more_pending = !found.reached_end;
        let mut delivered = row.delivered.max(acked);
        let mut events: Vec<EventRecord> = Vec::with_capacity(found.matched.len());
        let mut used = 0;
        let mut cut = false;
        for event in found.matched {
            let seq = event.seq;
            let record = to_record(&tx, event)?;
            let size = encoded_len(&record)?;
            if !events.is_empty() && used + size > RESPONSE_BUDGET {
                cut = true;
                more_pending = true;
                break;
            }
            used += size;
            delivered = delivered.max(seq);
            events.push(record);
        }
        if !cut && let Some(last) = last_seen {
            delivered = delivered.max(last);
        }
        // Nothing to hand over, so the consumer has nothing to ack: move past
        // events this filter doesn't want instead of rescanning them forever.
        if events.is_empty() {
            acked = delivered;
        }
        tx.prepare_cached(
            "UPDATE subscriptions SET acked_seq = ?2, delivered_seq = ?3, lease_holder = ?4,
                 lease_expires_ms = ?5
             WHERE id = ?1",
        )?
        .execute(params![
            row.id,
            acked,
            delivered,
            holder,
            now_ms.saturating_add(LEASE_MS)
        ])?;
        tx.commit()?;
        Ok(EventBatch {
            events,
            truncated,
            latest_seq: Seq(delivered),
            more_pending,
        })
    }

    /// Pending matching events and the newest one's seq, without leasing.
    pub fn peek_new(&self, g: &Grant, name: &str) -> Result<(u32, Seq), StoreError> {
        let peek = self.peek_from(g, name, Seq(0), false)?;
        Ok((peek.count, peek.latest))
    }

    /// Looks for matching events after `from` or the cursor, whichever is later.
    /// With `for_channel`, refuses a subscription that doesn't name a chat or
    /// sender, even if it was recreated after the channel started.
    pub fn peek_from(
        &self,
        g: &Grant,
        name: &str,
        from: Seq,
        for_channel: bool,
    ) -> Result<Peek, StoreError> {
        let row = load(&self.conn, g, name)?;
        if for_channel && row.filter.validate_for_channel().is_err() {
            return Err(StoreError::InvalidState);
        }
        let start = row.acked.max(from.0);
        let found = scan(&self.conn, g, &row.filter, start, COUNT_LIMIT)?;
        let newest = found.matched.last();
        Ok(Peek {
            count: found.matched.len() as u32,
            latest: Seq(newest.map_or(start, |event| event.seq)),
            account: newest.map(|event| event.account.clone()),
            scanned_through: Seq(found.last_seen.unwrap_or(start)),
            reached_end: found.reached_end,
        })
    }
}
