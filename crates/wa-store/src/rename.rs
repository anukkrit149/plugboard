//! Renaming an account. The label is the key in every per-account table, so a
//! rename rewrites each of them in one transaction rather than adding a
//! surrogate key.

use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use wa_domain::{AccountLabel, EventFilter};

/// Label columns that keep the name they were written with. The audit log is
/// a record of what happened under which name, so its rows are never
/// rewritten; a rename adds `account.rename.from` and `account.rename.to` rows
/// that link the two names instead.
const KEEPS_OLD_LABEL: &[(&str, &str)] = &[("audit_log", "account")];

fn label_exists(conn: &Connection, label: &AccountLabel) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM accounts WHERE label = ?1",
            [label.as_str()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Every column outside `accounts` that holds an account label: each foreign
/// key to `accounts(label)`, plus each column named `account`, which is how
/// tables without a foreign key (such as `events`) store it. Read from the
/// schema, so a table added by a later migration is renamed too.
fn label_columns(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.name, f.\"from\"
         FROM sqlite_master m, pragma_foreign_key_list(m.name) f
         WHERE m.type = 'table' AND f.\"table\" = 'accounts'
           AND (f.\"to\" IS NULL OR f.\"to\" = 'label')
         UNION
         SELECT m.name, c.name
         FROM sqlite_master m, pragma_table_info(m.name) c
         WHERE m.type = 'table' AND m.name <> 'accounts' AND c.name = 'account'
           AND m.sql NOT LIKE 'CREATE VIRTUAL TABLE%'
         ORDER BY 1, 2",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut columns = Vec::new();
    for row in rows {
        let (table, column) = row?;
        if !KEEPS_OLD_LABEL.contains(&(table.as_str(), column.as_str())) {
            columns.push((table, column));
        }
    }
    Ok(columns)
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Subscription filters store the accounts they cover inside their JSON.
fn rename_in_filters(
    conn: &Connection,
    from: &AccountLabel,
    to: &AccountLabel,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String)> = conn
        .prepare("SELECT id, filter FROM subscriptions")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, json) in rows {
        let mut filter: EventFilter =
            serde_json::from_str(&json).map_err(|_| StoreError::InvalidState)?;
        let Some(accounts) = filter.accounts.as_mut() else {
            continue;
        };
        if !accounts.contains(from) {
            continue;
        }
        for account in accounts.iter_mut().filter(|a| *a == from) {
            *account = to.clone();
        }
        let json = serde_json::to_string(&filter).map_err(|_| StoreError::InvalidState)?;
        conn.execute(
            "UPDATE subscriptions SET filter = ?2 WHERE id = ?1",
            params![id, json],
        )?;
    }
    Ok(())
}

impl Store {
    /// The `(table, column)` pairs a rename rewrites, besides `accounts.label`
    /// and the account lists inside subscription filters.
    pub fn account_label_columns(&self) -> Result<Vec<(String, String)>, StoreError> {
        label_columns(&self.conn)
    }

    /// Renames an account everywhere its label is stored, in one transaction:
    /// chats, contacts, identities, messages, events, grants' account lists,
    /// send policy and allowlist, subscriptions and their filters, aliases,
    /// and the outbox. Old audit rows keep the old name, and two new rows
    /// record the rename. An unknown `from` is `NotFound`; a `to` that
    /// already exists, or the same label, is `InvalidState`.
    pub fn rename_account(
        &mut self,
        from: &AccountLabel,
        to: &AccountLabel,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The foreign keys have no ON UPDATE action, so parent and children
        // are checked together at commit instead of after each statement.
        tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
        if !label_exists(&tx, from)? {
            return Err(StoreError::NotFound);
        }
        if from == to || label_exists(&tx, to)? {
            return Err(StoreError::InvalidState);
        }
        tx.execute(
            "UPDATE accounts SET label = ?2 WHERE label = ?1",
            params![from.as_str(), to.as_str()],
        )?;
        for (table, column) in label_columns(&tx)? {
            let (table, column) = (quoted(&table), quoted(&column));
            tx.execute(
                &format!("UPDATE {table} SET {column} = ?2 WHERE {column} = ?1"),
                params![from.as_str(), to.as_str()],
            )?;
        }
        rename_in_filters(&tx, from, to)?;
        for (action, label) in [("account.rename.from", from), ("account.rename.to", to)] {
            tx.execute(
                "INSERT INTO audit_log (ts_ms, action, account, outcome) VALUES (?1, ?2, ?3, 'ok')",
                params![now_ms, action, label.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
