//! Project grants. Tokens are 32 random bytes, hex-encoded, and only their
//! SHA-256 is stored.

use crate::audit::sha256_hex;
use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use wa_domain::{AccountLabel, Grant};

fn new_token() -> Result<String, StoreError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Io("no system randomness".to_owned()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn looks_like_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Store {
    /// Creates the project's grant and returns it with its one-time token.
    /// A project with an active grant must be revoked first (`InvalidState`);
    /// every account must already exist (`NotFound`).
    pub fn create_grant(
        &mut self,
        project: &str,
        accounts: &[AccountLabel],
        can_send: bool,
    ) -> Result<(Grant, String), StoreError> {
        let mut unique: Vec<AccountLabel> = Vec::with_capacity(accounts.len());
        for a in accounts {
            if !unique.contains(a) {
                unique.push(a.clone());
            }
        }
        if project.is_empty() || unique.is_empty() {
            return Err(StoreError::InvalidState);
        }
        let token = new_token()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for a in &unique {
            let known = tx
                .query_row(
                    "SELECT 1 FROM accounts WHERE label = ?1",
                    [a.as_str()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !known {
                return Err(StoreError::NotFound);
            }
        }
        let active = tx
            .query_row(
                "SELECT 1 FROM grants WHERE project = ?1 AND revoked_ms IS NULL",
                [project],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if active {
            return Err(StoreError::InvalidState);
        }
        tx.execute(
            "INSERT INTO grants (token_hash, project, can_send) VALUES (?1, ?2, ?3)",
            params![sha256_hex(&token), project, can_send],
        )?;
        let id = tx.last_insert_rowid();
        for (position, a) in unique.iter().enumerate() {
            tx.execute(
                "INSERT INTO grant_accounts (grant_id, account, position) VALUES (?1, ?2, ?3)",
                params![id, a.as_str(), position as i64],
            )?;
        }
        tx.commit()?;
        let grant = Grant {
            id,
            project: project.to_owned(),
            accounts: unique,
            can_send,
        };
        Ok((grant, token))
    }

    /// The active grant for a token, or `None` for unknown or revoked tokens.
    pub fn resolve_grant(&self, token: &str) -> Result<Option<Grant>, StoreError> {
        if !looks_like_token(token) {
            return Ok(None);
        }
        self.load_grant("token_hash = ?1", &sha256_hex(token))
    }

    pub fn grant_for_project(&self, project: &str) -> Result<Option<Grant>, StoreError> {
        self.load_grant("project = ?1", project)
    }

    /// Replaces the active grant's token, returning the new one. Any bridge using
    /// the old token stops working.
    pub fn rotate_grant(&mut self, project: &str) -> Result<(Grant, String), StoreError> {
        let grant = self
            .grant_for_project(project)?
            .ok_or(StoreError::NotFound)?;
        let token = new_token()?;
        let changed = self.conn.execute(
            "UPDATE grants SET token_hash = ?2 WHERE id = ?1 AND revoked_ms IS NULL",
            params![grant.id, sha256_hex(&token)],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok((grant, token))
    }

    /// Projects that currently have an active grant.
    pub fn active_projects(&self) -> Result<Vec<String>, StoreError> {
        Ok(self
            .conn
            .prepare_cached("SELECT project FROM grants WHERE revoked_ms IS NULL ORDER BY project")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Revokes the project's active grant and denies its held sends. Returns
    /// whether one was active.
    pub fn revoke_grant(&mut self, project: &str, now_ms: i64) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE outbox SET state = 'denied', text = NULL, updated_ms = ?2
             WHERE state = 'pending' AND grant_id IN
                 (SELECT id FROM grants WHERE project = ?1 AND revoked_ms IS NULL)",
            params![project, now_ms],
        )?;
        let changed = tx.execute(
            "UPDATE grants SET revoked_ms = ?2 WHERE project = ?1 AND revoked_ms IS NULL",
            params![project, now_ms],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// The grant with this ID, if it has not been revoked.
    pub fn active_grant(&self, id: i64) -> Result<Option<Grant>, StoreError> {
        self.load_grant("id = ?1", &id.to_string())
    }

    fn load_grant(&self, condition: &str, value: &str) -> Result<Option<Grant>, StoreError> {
        // `condition` is always a fixed literal from this module; values are bound.
        let sql = format!(
            "SELECT id, project, can_send FROM grants WHERE {condition} AND revoked_ms IS NULL"
        );
        let row = self
            .conn
            .query_row(&sql, [value], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })
            .optional()?;
        let Some((id, project, can_send)) = row else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare("SELECT account FROM grant_accounts WHERE grant_id = ?1 ORDER BY position")?;
        let labels = stmt.query_map([id], |r| r.get::<_, String>(0))?;
        let mut accounts = Vec::new();
        for label in labels {
            accounts.push(AccountLabel::parse(&label?).map_err(|_| StoreError::InvalidState)?);
        }
        Ok(Some(Grant {
            id,
            project,
            accounts,
            can_send,
        }))
    }
}
