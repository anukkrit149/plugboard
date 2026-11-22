//! Audit log. Entries carry hashes and metadata only.

use crate::{Store, StoreError};
use rusqlite::params;
use sha2::{Digest, Sha256};
use wa_domain::AccountLabel;

/// Lowercase hex SHA-256 of `value`. Crate-internal: used for grant tokens,
/// which are high-entropy. Audit hashes must go through `Store::audit_hash`.
pub(crate) fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `chat_hash` and `text_hash` must be `sha256_hex` output. `action` and
/// `outcome` are short machine tokens (for example `send.denied`), not prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub ts_ms: i64,
    pub action: String,
    pub account: Option<AccountLabel>,
    pub grant_id: Option<i64>,
    pub chat_hash: Option<String>,
    pub text_hash: Option<String>,
    pub outcome: String,
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

impl Store {
    /// Keyed hash for audit fields: lowercase hex SHA-256 over
    /// `install salt || value`. Stable for one database, different across
    /// databases, so a phone number cannot be recovered by plain enumeration.
    pub fn audit_hash(&self, value: &str) -> Result<String, StoreError> {
        let mut hasher = Sha256::new();
        hasher.update(self.audit_salt);
        hasher.update(value.as_bytes());
        Ok(hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    }

    /// Rejects anything that is not a hash or a short machine token, so
    /// plaintext cannot slip into the log through the string fields.
    pub fn audit(&mut self, entry: AuditEntry) -> Result<(), StoreError> {
        let hashes_ok = [&entry.chat_hash, &entry.text_hash]
            .into_iter()
            .flatten()
            .all(|h| is_hash(h));
        if !hashes_ok || !is_token(&entry.action) || !is_token(&entry.outcome) {
            return Err(StoreError::InvalidState);
        }
        self.conn.execute(
            "INSERT INTO audit_log (ts_ms, action, account, grant_id, chat_hash, text_hash, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.ts_ms,
                entry.action,
                entry.account.as_ref().map(AccountLabel::as_str),
                entry.grant_id,
                entry.chat_hash,
                entry.text_hash,
                entry.outcome,
            ],
        )?;
        Ok(())
    }
}
