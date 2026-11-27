//! Per-account send mode and allowlist.

use crate::identity::normalize_jid;
use crate::queries::chat_jid;
use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, params};
use wa_domain::{AccountLabel, ChatRef, SendMode};

fn mode_str(m: SendMode) -> &'static str {
    match m {
        SendMode::Off => "off",
        SendMode::Approve => "approve",
        SendMode::Allowlist => "allowlist",
    }
}

fn parse_mode(s: &str) -> Result<SendMode, StoreError> {
    match s {
        "off" => Ok(SendMode::Off),
        "approve" => Ok(SendMode::Approve),
        "allowlist" => Ok(SendMode::Allowlist),
        _ => Err(StoreError::InvalidState),
    }
}

/// The stored allowlist entry for a reference. An unresolved alias is never
/// stored: the allowlist names chats, not owner-chosen names.
fn entry_key(chat: &ChatRef) -> Result<String, StoreError> {
    match chat {
        ChatRef::Phone(s) | ChatRef::Jid(s) => Ok(s.clone()),
        ChatRef::Alias { .. } => Err(StoreError::InvalidState),
    }
}

impl Store {
    pub fn send_mode(&self, a: &AccountLabel) -> Result<SendMode, StoreError> {
        let mode: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM policies WHERE account = ?1 AND kind = 'send_mode'",
                [a.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        match mode {
            Some(m) => parse_mode(&m),
            None if self.account_exists(a)? => Ok(SendMode::default()),
            None => Err(StoreError::NotFound),
        }
    }

    pub fn set_send_mode(&mut self, a: &AccountLabel, m: SendMode) -> Result<(), StoreError> {
        if !self.account_exists(a)? {
            return Err(StoreError::NotFound);
        }
        self.conn.execute(
            "INSERT INTO policies (account, kind, entry, value) VALUES (?1, 'send_mode', '', ?2)
             ON CONFLICT (account, kind, entry) DO UPDATE SET value = excluded.value",
            params![a.as_str(), mode_str(m)],
        )?;
        Ok(())
    }

    pub fn allowlist_add(&mut self, a: &AccountLabel, chat: &ChatRef) -> Result<(), StoreError> {
        let entry = entry_key(chat)?;
        if !self.account_exists(a)? {
            return Err(StoreError::NotFound);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO policies (account, kind, entry, value) VALUES (?1, 'allow', ?2, '')",
            params![a.as_str(), entry],
        )?;
        Ok(())
    }

    /// Removes every entry naming this person or chat, under any known alias.
    /// Returns whether anything was removed.
    pub fn allowlist_remove(
        &mut self,
        a: &AccountLabel,
        chat: &ChatRef,
    ) -> Result<bool, StoreError> {
        let key = entry_key(chat)?;
        let jid = chat_jid(chat)?;
        let aliases = self.aliases_for(a, &jid)?;
        let entries: Vec<String> = self
            .conn
            .prepare("SELECT entry FROM policies WHERE account = ?1 AND kind = 'allow'")?
            .query_map([a.as_str()], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut removed = false;
        for entry in entries {
            let matches = entry == key
                || ChatRef::parse(&normalize_jid(&entry))
                    .is_ok_and(|parsed| aliases.iter().any(|alias| parsed.matches_alias(alias)));
            if matches {
                removed |= self.conn.execute(
                    "DELETE FROM policies WHERE account = ?1 AND kind = 'allow' AND entry = ?2",
                    params![a.as_str(), entry],
                )? > 0;
            }
        }
        Ok(removed)
    }

    /// Matches any known alias of `chat_jid`, so an allowlisted phone number
    /// covers its linked LID. Fails closed: an unknown account, a LID with no
    /// mapping, a malformed device suffix, or an unparseable stored entry all
    /// return `false`.
    pub fn is_allowlisted(&self, a: &AccountLabel, chat_jid: &str) -> Result<bool, StoreError> {
        let aliases = self.aliases_for(a, chat_jid)?;
        let mut stmt = self
            .conn
            .prepare("SELECT entry FROM policies WHERE account = ?1 AND kind = 'allow'")?;
        let entries = stmt.query_map([a.as_str()], |r| r.get::<_, String>(0))?;
        for entry in entries {
            if let Ok(entry) = ChatRef::parse(&normalize_jid(&entry?))
                && aliases.iter().any(|alias| entry.matches_alias(alias))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
