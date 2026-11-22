//! Per-account send mode and allowlist.

use crate::{Store, StoreError};
use rusqlite::{OptionalExtension, params};
use wa_domain::{AccountLabel, ChatRef, SendMode};

const PN_SERVER: &str = "s.whatsapp.net";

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

/// True when `entry` names `chat_jid`: the exact JID, or for a phone entry the
/// same digits on a phone-number JID (any `:device` suffix ignored). A LID
/// never matches a phone entry here; identity links come later.
fn entry_matches(entry: &ChatRef, chat_jid: &str) -> bool {
    match entry {
        ChatRef::Jid(jid) => jid == chat_jid,
        ChatRef::Phone(digits) => chat_jid
            .split_once('@')
            .filter(|(_, server)| *server == PN_SERVER)
            .and_then(|(user, _)| user.split(':').next())
            .is_some_and(|user| user == digits),
    }
}

fn entry_key(chat: &ChatRef) -> String {
    match chat {
        ChatRef::Phone(s) | ChatRef::Jid(s) => s.clone(),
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
        if !self.account_exists(a)? {
            return Err(StoreError::NotFound);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO policies (account, kind, entry, value) VALUES (?1, 'allow', ?2, '')",
            params![a.as_str(), entry_key(chat)],
        )?;
        Ok(())
    }

    pub fn allowlist_remove(
        &mut self,
        a: &AccountLabel,
        chat: &ChatRef,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM policies WHERE account = ?1 AND kind = 'allow' AND entry = ?2",
            params![a.as_str(), entry_key(chat)],
        )?;
        Ok(changed > 0)
    }

    /// Fails closed: an unknown account, an unknown LID, or an unparseable
    /// stored entry all return `false`.
    pub fn is_allowlisted(&self, a: &AccountLabel, chat_jid: &str) -> Result<bool, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT entry FROM policies WHERE account = ?1 AND kind = 'allow'")?;
        let entries = stmt.query_map([a.as_str()], |r| r.get::<_, String>(0))?;
        for entry in entries {
            if let Ok(entry) = ChatRef::parse(&entry?)
                && entry_matches(&entry, chat_jid)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
