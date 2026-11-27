//! Account rows and status changes.

use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::fmt;
use wa_domain::{AccountDescription, AccountLabel, AccountStatus, Seq};

const MAX_ACCOUNTS: i64 = 4;

/// Chat and message totals for one account. Holds no content, names, or IDs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountCounts {
    pub chats: u64,
    pub groups: u64,
    /// Every stored message, including history, own sends, and tombstones.
    pub messages: u64,
    /// Messages from other people that arrived live or offline since
    /// `day_start_ms` and weren't deleted. History sync is left out so a new
    /// link doesn't look like a burst of traffic.
    pub received_today: u64,
    pub last_message_ms: Option<i64>,
}

/// What changed for one account in the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChange {
    pub account: AccountLabel,
    pub status: bool,
    pub messages: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub label: AccountLabel,
    pub phone: Option<String>,
    /// Written by the owner, never by WhatsApp contacts.
    pub description: Option<String>,
    pub status: AccountStatus,
    pub last_connected_ms: Option<i64>,
    pub undecryptable: u64,
}

impl fmt::Debug for AccountRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRow")
            .field("label", &self.label)
            .field("phone", &self.phone.as_ref().map(|_| "<redacted>"))
            .field("description", &self.description.as_ref().map(|_| "<set>"))
            .field("status", &self.status)
            .field("last_connected_ms", &self.last_connected_ms)
            .field("undecryptable", &self.undecryptable)
            .finish()
    }
}

impl Store {
    /// Adds an account in `unlinked` state with send mode `approve` and an
    /// empty allowlist. The count check and insert share one write
    /// transaction. An existing label is an error and is never overwritten.
    pub fn add_account(
        &mut self,
        label: &AccountLabel,
        phone: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE label = ?1)",
            [label.as_str()],
            |r| r.get(0),
        )?;
        if exists {
            return Err(StoreError::InvalidState);
        }
        let count: i64 = tx.query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))?;
        if count >= MAX_ACCOUNTS {
            return Err(StoreError::TooManyAccounts);
        }
        tx.execute(
            "INSERT INTO accounts (label, phone, status) VALUES (?1, ?2, ?3)",
            params![
                label.as_str(),
                phone,
                status_json(&AccountStatus::Unlinked)?
            ],
        )?;
        tx.execute(
            "INSERT INTO policies (account, kind, entry, value) VALUES (?1, 'send_mode', '', 'approve')",
            [label.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT label, phone, status, last_connected_ms, undecryptable, description
             FROM accounts ORDER BY label",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (label, phone, status, last_connected_ms, undecryptable, description) = row?;
            out.push(AccountRow {
                label: AccountLabel::parse(&label).map_err(|_| StoreError::InvalidState)?,
                phone,
                description,
                status: serde_json::from_str(&status).map_err(|_| StoreError::InvalidState)?,
                last_connected_ms,
                undecryptable: u64::try_from(undecryptable).unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Sets or, with `None`, clears the description. An unknown label is
    /// `NotFound`.
    pub fn set_account_description(
        &mut self,
        label: &AccountLabel,
        description: Option<&AccountDescription>,
    ) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            "UPDATE accounts SET description = ?2 WHERE label = ?1",
            params![label.as_str(), description.map(AccountDescription::as_str)],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Updates the status and appends an `account.status_changed` event in one
    /// transaction. Returns the event's `Seq`. An unknown label writes nothing.
    pub fn set_account_status(
        &mut self,
        label: &AccountLabel,
        status: &AccountStatus,
        now_ms: i64,
    ) -> Result<Seq, StoreError> {
        let json = status_json(status)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let connected_ms = matches!(status, AccountStatus::Connected).then_some(now_ms);
        let changed = tx.execute(
            "UPDATE accounts SET status = ?2, last_connected_ms = coalesce(?3, last_connected_ms)
             WHERE label = ?1",
            params![label.as_str(), json, connected_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        tx.execute(
            "INSERT INTO events (type, account, payload, ts_ms)
             VALUES ('account.status_changed', ?1, ?2, ?3)",
            params![label.as_str(), json, now_ms],
        )?;
        let seq = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Seq(seq))
    }

    /// Records the number the account is linked to, as digits only. Returns
    /// whether the stored value changed.
    pub fn set_account_phone(
        &mut self,
        label: &AccountLabel,
        phone: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE accounts SET phone = ?2 WHERE label = ?1 AND phone IS NOT ?2",
            params![label.as_str(), phone],
        )?;
        Ok(changed > 0)
    }

    pub fn account_counts(
        &self,
        label: &AccountLabel,
        day_start_ms: i64,
    ) -> Result<AccountCounts, StoreError> {
        let account = label.as_str();
        let (chats, groups): (i64, i64) = self.conn.query_row(
            "SELECT count(DISTINCT canonical_jid),
                    count(DISTINCT CASE WHEN is_group THEN canonical_jid END)
             FROM chats WHERE account = ?1",
            [account],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (messages, last_message_ms): (i64, Option<i64>) = self.conn.query_row(
            "SELECT count(*), max(ts_ms) FROM messages WHERE account = ?1",
            [account],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let received_today: i64 = self.conn.query_row(
            "SELECT count(*) FROM messages
             WHERE account = ?1 AND ts_ms >= ?2 AND from_me = 0
               AND origin IN ('live', 'offline')
               AND state NOT IN ('revoked', 'expired')",
            params![account, day_start_ms],
            |r| r.get(0),
        )?;
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        Ok(AccountCounts {
            chats: count(chats),
            groups: count(groups),
            messages: count(messages),
            received_today: count(received_today),
            last_message_ms,
        })
    }

    /// The newest event `seq`, or 0 when the log is empty.
    pub fn latest_seq(&self) -> Result<Seq, StoreError> {
        let seq: i64 =
            self.conn
                .query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
        Ok(Seq(seq))
    }

    /// Which accounts had status or message events after `after`, and the
    /// newest `seq` seen. Reads only event types and accounts, never payloads.
    pub fn account_changes(&self, after: Seq) -> Result<(Seq, Vec<AccountChange>), StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT account,
                    max(type = 'account.status_changed'),
                    max(type LIKE 'message.%'),
                    max(seq)
             FROM events WHERE seq > ?1
             GROUP BY account ORDER BY account",
        )?;
        let rows = stmt.query_map([after.0], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        let mut latest = after;
        let mut changes = Vec::new();
        for row in rows {
            let (account, status, messages, seq) = row?;
            latest = Seq(latest.0.max(seq));
            // An event for an account that has since been removed is skipped.
            let Ok(account) = AccountLabel::parse(&account) else {
                continue;
            };
            changes.push(AccountChange {
                account,
                status,
                messages,
            });
        }
        Ok((latest, changes))
    }

    pub(crate) fn account_exists(&self, label: &AccountLabel) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM accounts WHERE label = ?1",
                [label.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}

fn status_json(status: &AccountStatus) -> Result<String, StoreError> {
    serde_json::to_string(status).map_err(|_| StoreError::InvalidState)
}
