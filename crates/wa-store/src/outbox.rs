//! Durable record of every accepted send. Message text is kept only while a send
//! can still go out.

use crate::queries::scope;
use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::fmt;
use wa_domain::{AccountLabel, Grant, OutboxState};

#[derive(Clone, PartialEq, Eq)]
pub struct OutboxItem {
    pub id: i64,
    pub account: AccountLabel,
    pub chat: String,
    pub text: Option<String>,
    pub state: OutboxState,
    pub grant_id: i64,
    pub created_ms: i64,
    pub error: Option<String>,
}

impl fmt::Debug for OutboxItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboxItem")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("chat", &"<redacted>")
            .field("has_text", &self.text.is_some())
            .field("state", &self.state)
            .field("grant_id", &self.grant_id)
            .field("created_ms", &self.created_ms)
            .field("has_error", &self.error.is_some())
            .finish()
    }
}

fn state_str(state: OutboxState) -> &'static str {
    match state {
        OutboxState::Pending => "pending",
        OutboxState::Sending => "sending",
        OutboxState::Sent => "sent",
        OutboxState::Failed => "failed",
        OutboxState::Denied => "denied",
        OutboxState::Unknown => "unknown",
    }
}

fn parse_state(state: &str) -> Result<OutboxState, StoreError> {
    match state {
        "pending" => Ok(OutboxState::Pending),
        "sending" => Ok(OutboxState::Sending),
        "sent" => Ok(OutboxState::Sent),
        "failed" => Ok(OutboxState::Failed),
        "denied" => Ok(OutboxState::Denied),
        "unknown" => Ok(OutboxState::Unknown),
        _ => Err(StoreError::InvalidState),
    }
}

fn legal(from: OutboxState, to: OutboxState) -> bool {
    use OutboxState::{Denied, Failed, Pending, Sending, Sent, Unknown};
    matches!(
        (from, to),
        (Pending, Sending)
            | (Pending, Denied)
            | (Sending, Sent)
            | (Sending, Failed)
            | (Sending, Unknown)
    )
}

const COLUMNS: &str = "id, account, chat, text, state, grant_id, created_ms, result";

fn item(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawItem> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

type RawItem = (
    i64,
    String,
    String,
    Option<String>,
    String,
    i64,
    i64,
    Option<String>,
);

fn to_item(raw: RawItem) -> Result<OutboxItem, StoreError> {
    Ok(OutboxItem {
        id: raw.0,
        account: AccountLabel::parse(&raw.1).map_err(|_| StoreError::InvalidState)?,
        chat: raw.2,
        text: raw.3,
        state: parse_state(&raw.4)?,
        grant_id: raw.5,
        created_ms: raw.6,
        error: raw.7,
    })
}

impl Store {
    /// Creates a row in `Pending` or `Sending`, the only states a send starts in.
    pub fn outbox_create(
        &mut self,
        g: &Grant,
        a: &AccountLabel,
        chat: &str,
        text: &str,
        state: OutboxState,
        now_ms: i64,
    ) -> Result<i64, StoreError> {
        scope(g, Some(a))?;
        if !matches!(state, OutboxState::Pending | OutboxState::Sending) {
            return Err(StoreError::InvalidState);
        }
        Ok(self
            .conn
            .prepare_cached(
                "INSERT INTO outbox (account, chat, text, state, grant_id, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) RETURNING id",
            )?
            .query_row(
                params![a.as_str(), chat, text, state_str(state), g.id, now_ms],
                |r| r.get(0),
            )?)
    }

    pub fn outbox_get(&self, id: i64) -> Result<Option<OutboxItem>, StoreError> {
        let sql = format!("SELECT {COLUMNS} FROM outbox WHERE id = ?1");
        self.conn
            .prepare_cached(&sql)?
            .query_row([id], item)
            .optional()?
            .map(to_item)
            .transpose()
    }

    pub fn outbox_pending(&self) -> Result<Vec<OutboxItem>, StoreError> {
        let sql = format!("SELECT {COLUMNS} FROM outbox WHERE state = 'pending' ORDER BY id");
        let rows: Vec<RawItem> = self
            .conn
            .prepare_cached(&sql)?
            .query_map([], item)?
            .collect::<Result<_, _>>()?;
        rows.into_iter().map(to_item).collect()
    }

    /// Moves a row between states atomically. Only a `Pending` or `Sending` row
    /// keeps its text.
    pub fn outbox_transition(
        &mut self,
        id: i64,
        from: OutboxState,
        to: OutboxState,
        error: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        if !legal(from, to) {
            return Err(StoreError::InvalidState);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE outbox SET state = ?3, result = ?4, updated_ms = ?5,
                 text = CASE WHEN ?3 = 'sending' THEN text ELSE NULL END
             WHERE id = ?1 AND state = ?2",
            params![id, state_str(from), state_str(to), error, now_ms],
        )?;
        if changed == 0 {
            let exists = tx
                .query_row("SELECT 1 FROM outbox WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .is_some();
            return Err(if exists {
                StoreError::InvalidState
            } else {
                StoreError::NotFound
            });
        }
        tx.commit()?;
        Ok(())
    }

    /// After a restart a `Sending` row may or may not have reached WhatsApp.
    pub fn outbox_mark_interrupted(&mut self, now_ms: i64) -> Result<usize, StoreError> {
        Ok(self.conn.execute(
            "UPDATE outbox SET state = 'unknown', text = NULL, updated_ms = ?1
             WHERE state = 'sending'",
            [now_ms],
        )?)
    }

    /// Sends that may have reached WhatsApp since `since_ms`, to rebuild rate limits.
    pub fn outbox_recent_sends(
        &self,
        since_ms: i64,
    ) -> Result<Vec<(AccountLabel, String, i64)>, StoreError> {
        let rows: Vec<(String, String, i64)> = self
            .conn
            .prepare_cached(
                "SELECT account, chat, updated_ms FROM outbox
                 WHERE state IN ('sent', 'unknown') AND updated_ms >= ?1
                 ORDER BY updated_ms",
            )?
            .query_map([since_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        rows.into_iter()
            .map(|(account, chat, ms)| {
                Ok((
                    AccountLabel::parse(&account).map_err(|_| StoreError::InvalidState)?,
                    chat,
                    ms,
                ))
            })
            .collect()
    }
}
