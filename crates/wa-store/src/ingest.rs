//! The durable write path. WhatsApp is acknowledged only after `ingest_batch`
//! commits, so a batch either lands whole or not at all. A redelivery never adds
//! a second copy; it can only fill an undecryptable placeholder.

use crate::deletion::{STATE_EXPIRED, apply_mutation_in, checkpoint, effective_expiry};
use crate::identity::{MergeEvents, canonical_person, learn_from_alt, normalize_jid};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::PathBuf;
use wa_domain::{IncomingMessage, MessageKind, Mutation, Origin, Seq, SessionInput};

pub(crate) const STATE_PRESENT: &str = "present";
pub(crate) const STATE_UNDECRYPTABLE: &str = "undecryptable";
pub(crate) const STATE_VIEW_ONCE: &str = "view_once";
/// WhatsApp's own text limit. Anything longer is cut, so one hostile message
/// can't exceed a response frame.
pub(crate) const MAX_TEXT_BYTES: usize = 65_536;
pub(crate) const MAX_NAME_BYTES: usize = 256;

/// The longest prefix of `text` within `max` bytes, on a character boundary.
pub(crate) fn capped(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestOutcome {
    /// Seqs of the events this batch added and kept: `message.received` for a
    /// message first announced here, `message.updated` for a placeholder that
    /// became readable after being announced.
    pub inserted: Vec<Seq>,
    /// Deliveries that changed no message.
    pub duplicates: usize,
    /// Highest seq this batch wrote, for waking subscribers after commit.
    pub latest_seq: Option<Seq>,
    /// Files the caller must delete after commit.
    pub purged_media: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationOutcome {
    pub seq: Option<Seq>,
    pub purged_media: Vec<PathBuf>,
}

enum Stored {
    /// A new row, or a placeholder filled by a retry, with its event if live.
    Written(Option<Seq>),
    Duplicate,
}

fn kind_str(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Text => "text",
        MessageKind::Image => "image",
        MessageKind::Video => "video",
        MessageKind::Audio => "audio",
        MessageKind::Document => "document",
        MessageKind::Sticker => "sticker",
        MessageKind::Location => "location",
        MessageKind::Contact => "contact",
        MessageKind::ViewOnce => "view_once",
        MessageKind::Undecryptable => "undecryptable",
        MessageKind::Other => "other",
    }
}

fn origin_str(origin: Origin) -> &'static str {
    match origin {
        Origin::Live => "live",
        Origin::Offline => "offline",
        Origin::History => "history",
        Origin::Recovered => "recovered",
    }
}

fn upsert_chat(
    conn: &Connection,
    m: &IncomingMessage,
    canonical_chat: &str,
) -> Result<(), StoreError> {
    // `display_name` is the sender's push name, so it can only name a one-to-one
    // chat, and only when the other person sent the message.
    let name = (!m.is_group && !m.from_me)
        .then_some(m.display_name.as_deref())
        .flatten()
        .map(|name| capped(name, MAX_NAME_BYTES));
    conn.prepare_cached(
        "INSERT INTO chats (account, jid, canonical_jid, name, name_ms, is_group, last_message_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (account, jid) DO UPDATE SET
             canonical_jid = excluded.canonical_jid,
             is_group = excluded.is_group,
             name = CASE WHEN excluded.name_ms >= coalesce(chats.name_ms, excluded.name_ms)
                         THEN excluded.name ELSE chats.name END,
             name_ms = CASE WHEN excluded.name_ms >= coalesce(chats.name_ms, excluded.name_ms)
                            THEN excluded.name_ms ELSE chats.name_ms END,
             last_message_ms = max(coalesce(chats.last_message_ms, excluded.last_message_ms),
                                   excluded.last_message_ms)",
    )?
    .execute(params![
        m.account.as_str(),
        normalize_jid(&m.chat),
        canonical_chat,
        name,
        name.map(|_| m.ts_ms),
        m.is_group,
        m.ts_ms,
    ])?;
    Ok(())
}

fn upsert_contact(conn: &Connection, m: &IncomingMessage) -> Result<(), StoreError> {
    if m.from_me {
        return Ok(());
    }
    let name = m
        .display_name
        .as_deref()
        .map(|name| capped(name, MAX_NAME_BYTES));
    conn.prepare_cached(
        "INSERT INTO contacts (account, jid, display_name, name_ms) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (account, jid) DO UPDATE SET
             display_name = CASE WHEN excluded.name_ms >= coalesce(contacts.name_ms, excluded.name_ms)
                                 THEN excluded.display_name ELSE contacts.display_name END,
             name_ms = CASE WHEN excluded.name_ms >= coalesce(contacts.name_ms, excluded.name_ms)
                            THEN excluded.name_ms ELSE contacts.name_ms END",
    )?
    .execute(params![
        m.account.as_str(),
        normalize_jid(&m.sender),
        name,
        name.map(|_| m.ts_ms),
    ])?;
    Ok(())
}

fn store_message(
    conn: &Connection,
    m: &IncomingMessage,
    now_ms: i64,
    merges: &mut MergeEvents,
) -> Result<Stored, StoreError> {
    let account = m.account.as_str();
    // Learn first, so this message is keyed under the merged identity.
    learn_from_alt(
        conn,
        account,
        &m.sender,
        m.sender_alt.as_deref(),
        now_ms,
        merges,
    )?;
    let canonical_chat = if m.is_group {
        m.chat.clone()
    } else {
        learn_from_alt(
            conn,
            account,
            &m.chat,
            m.chat_alt.as_deref(),
            now_ms,
            merges,
        )?;
        canonical_person(conn, account, &m.chat)?
    };
    let canonical_sender = canonical_person(conn, account, &m.sender)?;

    upsert_chat(conn, m, &canonical_chat)?;
    upsert_contact(conn, m)?;

    let expires_at = effective_expiry(conn, m, &canonical_chat)?;
    let state = if expires_at.is_some_and(|at| at <= now_ms) {
        STATE_EXPIRED
    } else {
        match m.kind {
            MessageKind::ViewOnce => STATE_VIEW_ONCE,
            MessageKind::Undecryptable => STATE_UNDECRYPTABLE,
            _ => STATE_PRESENT,
        }
    };
    let has_content = state == STATE_PRESENT;
    let media = m.media.as_ref().filter(|_| has_content);
    // The length comes from the sender; an absurd value must not fail the batch.
    let media_size = media.map(|x| i64::try_from(x.size).unwrap_or(i64::MAX));
    let text = m
        .text
        .as_deref()
        .map(|text| capped(text, MAX_TEXT_BYTES))
        .filter(|_| has_content);
    let quoted_id = m.quoted_id.as_deref().filter(|_| has_content);

    // ON CONFLICT on the dedupe key, not OR IGNORE, so other constraint
    // failures still abort the batch.
    let row: Option<i64> = conn
        .prepare_cached(
            "INSERT INTO messages (account, canonical_chat, canonical_sender, msg_id, wire_chat,
                 wire_chat_alt, wire_sender, wire_sender_alt, ts_ms, from_me, kind, state, text,
                 quoted_id, media_mime, media_size, media_ref, origin, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19)
             ON CONFLICT (account, canonical_chat, canonical_sender, msg_id) DO NOTHING
             RETURNING id",
        )?
        .query_row(
            params![
                account,
                canonical_chat,
                canonical_sender,
                m.id,
                m.chat,
                m.chat_alt,
                m.sender,
                m.sender_alt,
                m.ts_ms,
                m.from_me,
                kind_str(m.kind),
                state,
                text,
                quoted_id,
                media.map(|x| x.mime.as_str()),
                media_size,
                media.map(|x| x.media_ref.as_slice()),
                origin_str(m.origin),
                expires_at,
            ],
            |r| r.get(0),
        )
        .optional()?;
    let Some(row) = row else {
        // A replay can supply a timer the first delivery lacked, but never
        // clears or moves one already stored.
        if let Some(at) = expires_at {
            conn.prepare_cached(
                "UPDATE messages SET expires_at = ?5
                 WHERE account = ?1 AND canonical_chat = ?2 AND canonical_sender = ?3
                   AND msg_id = ?4 AND expires_at IS NULL",
            )?
            .execute(params![account, canonical_chat, canonical_sender, m.id, at])?;
        }
        if state == STATE_EXPIRED {
            return Ok(Stored::Duplicate);
        }
        // A message first seen through history sync was never announced, so its
        // first real delivery is. Moving the origin keeps this idempotent even
        // after retention removes the event.
        let promoted: Option<i64> = if m.origin == Origin::History {
            None
        } else {
            conn.prepare_cached(
                "UPDATE messages SET origin = ?5
                 WHERE account = ?1 AND canonical_chat = ?2 AND canonical_sender = ?3
                   AND msg_id = ?4 AND origin = 'history'
                   AND state NOT IN ('revoked', 'expired')
                   AND NOT EXISTS (SELECT 1 FROM events WHERE events.message_id = messages.id)
                 RETURNING id",
            )?
            .query_row(
                params![
                    account,
                    canonical_chat,
                    canonical_sender,
                    m.id,
                    origin_str(m.origin)
                ],
                |r| r.get(0),
            )
            .optional()?
        };
        let announce = |row: i64| -> Result<Stored, StoreError> {
            let seq = append_event(conn, account, "message.received", row, now_ms)?;
            Ok(Stored::Written(Some(seq)))
        };
        if state == STATE_UNDECRYPTABLE {
            return match promoted {
                Some(row) => announce(row),
                None => Ok(Stored::Duplicate),
            };
        }
        // A retry can decrypt what the first delivery couldn't. Only a
        // placeholder is filled: stored content and tombstones never change on
        // replay. Matching on the state makes a further redelivery a no-op.
        let filled: Option<i64> = conn
            .prepare_cached(
                "UPDATE messages SET state = ?5, kind = ?6, text = ?7, quoted_id = ?8,
                     media_mime = ?9, media_size = ?10, media_ref = ?11
                 WHERE account = ?1 AND canonical_chat = ?2 AND canonical_sender = ?3
                   AND msg_id = ?4 AND state = 'undecryptable'
                   AND (expires_at IS NULL OR expires_at > ?12)
                 RETURNING id",
            )?
            .query_row(
                params![
                    account,
                    canonical_chat,
                    canonical_sender,
                    m.id,
                    state,
                    kind_str(m.kind),
                    text,
                    quoted_id,
                    media.map(|x| x.mime.as_str()),
                    media_size,
                    media.map(|x| x.media_ref.as_slice()),
                    now_ms,
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(filled) = filled else {
            return match promoted {
                Some(row) => announce(row),
                None => Ok(Stored::Duplicate),
            };
        };
        conn.prepare_cached(
            "UPDATE accounts SET undecryptable = max(undecryptable - 1, 0) WHERE label = ?1",
        )?
        .execute([account])?;
        // A row with an event may have a consumer holding the placeholder, so it
        // hears about the content whatever the origin. A row nobody was told
        // about is announced as new, unless this is History.
        let announced: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM events WHERE message_id = ?1)")?
            .query_row([filled], |r| r.get(0))?;
        let seq = if announced {
            Some(append_event(
                conn,
                account,
                "message.updated",
                filled,
                now_ms,
            )?)
        } else if m.origin == Origin::History {
            None
        } else {
            Some(append_event(
                conn,
                account,
                "message.received",
                filled,
                now_ms,
            )?)
        };
        return Ok(Stored::Written(seq));
    };

    if state == STATE_UNDECRYPTABLE {
        conn.prepare_cached(
            "UPDATE accounts SET undecryptable = undecryptable + 1 WHERE label = ?1",
        )?
        .execute([account])?;
    }
    if m.origin == Origin::History || state == STATE_EXPIRED {
        return Ok(Stored::Written(None));
    }
    let seq = append_event(conn, account, "message.received", row, now_ms)?;
    Ok(Stored::Written(Some(seq)))
}

/// Appends an event for `row`. It references the row and copies no content, so
/// a purge reaches it.
pub(crate) fn append_event(
    conn: &Connection,
    account: &str,
    event_type: &str,
    row: i64,
    now_ms: i64,
) -> Result<Seq, StoreError> {
    let seq: i64 = conn
        .prepare_cached(
            "INSERT INTO events (type, account, message_id, ts_ms)
             VALUES (?1, ?2, ?3, ?4) RETURNING seq",
        )?
        .query_row(params![event_type, account, row, now_ms], |r| r.get(0))?;
    Ok(Seq(seq))
}

impl Store {
    /// Applies one mutation in its own transaction. The caller deletes
    /// `purged_media` after this returns.
    pub fn apply_mutation(
        &mut self,
        m: &Mutation,
        now_ms: i64,
    ) -> Result<MutationOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (outcome, purged) = apply_mutation_in(&tx, m, now_ms)?;
        tx.commit()?;
        if purged {
            checkpoint(&self.conn);
        }
        Ok(outcome)
    }

    /// Stores a batch in one transaction. On any error nothing is written, and
    /// the caller must not acknowledge the batch.
    /// Records a message this account just sent, so it appears in history. It
    /// follows the chat's disappearing timer and wakes no subscribers.
    #[allow(clippy::too_many_arguments)]
    pub fn record_own_send(
        &mut self,
        account: &wa_domain::AccountLabel,
        chat: &str,
        own_jid: &str,
        id: &str,
        text: &str,
        ts_ms: i64,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let timer: Option<u32> = self
            .conn
            .prepare_cached(
                "SELECT disappearing_timer_s FROM chats
                 WHERE account = ?1 AND canonical_jid = ?2
                   AND disappearing_timer_s IS NOT NULL
                 LIMIT 1",
            )?
            .query_row(params![account.as_str(), chat], |r| r.get(0))
            .optional()?;
        let message = IncomingMessage {
            account: account.clone(),
            chat: chat.to_owned(),
            chat_alt: None,
            sender: own_jid.to_owned(),
            sender_alt: None,
            id: id.to_owned(),
            ts_ms,
            from_me: true,
            is_group: chat.ends_with("@g.us"),
            display_name: None,
            kind: MessageKind::Text,
            text: Some(text.to_owned()),
            quoted_id: None,
            media: None,
            origin: Origin::History,
            ephemeral_secs: timer,
        };
        self.ingest_batch(&[SessionInput::Message(message)], now_ms)?;
        Ok(())
    }

    pub fn ingest_batch(
        &mut self,
        batch: &[SessionInput],
        now_ms: i64,
    ) -> Result<IngestOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut outcome = IngestOutcome::default();
        let mut added = Vec::new();
        let mut mutation_seq = None;
        let mut merges = MergeEvents::default();
        let mut purged = false;
        for input in batch {
            match input {
                SessionInput::Message(m) => match store_message(&tx, m, now_ms, &mut merges)? {
                    Stored::Written(Some(seq)) => added.push(seq),
                    Stored::Written(None) => {}
                    Stored::Duplicate => outcome.duplicates += 1,
                },
                SessionInput::Mutation(m) => {
                    let (applied, removed) = apply_mutation_in(&tx, m, now_ms)?;
                    purged |= removed;
                    mutation_seq = mutation_seq.max(applied.seq);
                    outcome.purged_media.extend(applied.purged_media);
                }
                SessionInput::Ignored => {}
            }
        }
        // A mapping learned later in the batch can merge away a row added
        // earlier in it. That row turned out to be a duplicate.
        for seq in added {
            let kept: bool = tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM events WHERE seq = ?1)")?
                .query_row([seq.0], |r| r.get(0))?;
            if kept {
                outcome.inserted.push(seq);
            } else {
                outcome.duplicates += 1;
            }
        }
        // A retyped event is not new, so it only affects `latest_seq`.
        outcome.inserted.extend(&merges.appended);
        outcome.inserted.sort_unstable();
        outcome.latest_seq = outcome
            .inserted
            .iter()
            .copied()
            .max()
            .max(mutation_seq)
            .max(merges.latest());
        purged |= !merges.purged.is_empty();
        outcome.purged_media.append(&mut merges.purged);
        tx.commit()?;
        if purged {
            checkpoint(&self.conn);
        }
        Ok(outcome)
    }
}
