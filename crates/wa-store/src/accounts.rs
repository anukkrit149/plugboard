//! Account rows and status changes.

use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::fmt;
use wa_domain::{AccountLabel, AccountStatus, Seq};

const MAX_ACCOUNTS: i64 = 4;

#[derive(Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub label: AccountLabel,
    pub phone: Option<String>,
    pub status: AccountStatus,
    pub last_connected_ms: Option<i64>,
    pub undecryptable: u64,
}

impl fmt::Debug for AccountRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRow")
            .field("label", &self.label)
            .field("phone", &self.phone.as_ref().map(|_| "<redacted>"))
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
            "SELECT label, phone, status, last_connected_ms, undecryptable
             FROM accounts ORDER BY label",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (label, phone, status, last_connected_ms, undecryptable) = row?;
            out.push(AccountRow {
                label: AccountLabel::parse(&label).map_err(|_| StoreError::InvalidState)?,
                phone,
                status: serde_json::from_str(&status).map_err(|_| StoreError::InvalidState)?,
                last_connected_ms,
                undecryptable: u64::try_from(undecryptable).unwrap_or(0),
            });
        }
        Ok(out)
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
