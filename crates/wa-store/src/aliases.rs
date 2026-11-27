//! Owner-chosen chat aliases, such as `sales/lead-ravi`.
//!
//! An alias points at a chat's canonical ID, never its display name, and only
//! at a chat this account has already seen. Aliases change nothing about who
//! may be messaged: the send mode and allowlist never read this table.

use crate::identity::canonical_person;
use crate::queries::{chat_jid, chat_name};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fmt;
use wa_domain::{AccountLabel, ChatAlias, ChatRef};

#[derive(Clone, PartialEq, Eq)]
pub struct ChatAliasRow {
    pub account: AccountLabel,
    pub alias: ChatAlias,
    /// The chat's canonical ID.
    pub chat: String,
    /// Written by WhatsApp contacts: untrusted.
    pub chat_name: Option<String>,
    pub is_group: bool,
    pub created_ms: i64,
}

impl fmt::Debug for ChatAliasRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatAliasRow")
            .field("account", &self.account)
            .field("alias", &"<redacted>")
            .field("chat", &"<redacted>")
            .field("chat_name", &self.chat_name.as_ref().map(|_| "<redacted>"))
            .field("is_group", &self.is_group)
            .field("created_ms", &self.created_ms)
            .finish()
    }
}

fn alias_row(
    conn: &Connection,
    account: &AccountLabel,
    alias: &str,
) -> Result<Option<ChatAliasRow>, StoreError> {
    let found: Option<(String, i64)> = conn
        .prepare_cached(
            "SELECT chat, created_ms FROM chat_aliases WHERE account = ?1 AND alias = ?2",
        )?
        .query_row(params![account.as_str(), alias], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let Some((chat, created_ms)) = found else {
        return Ok(None);
    };
    let is_group: bool = conn
        .prepare_cached(
            "SELECT coalesce(max(is_group), 0) FROM chats
             WHERE account = ?1 AND canonical_jid = ?2",
        )?
        .query_row(params![account.as_str(), chat], |r| r.get(0))?;
    Ok(Some(ChatAliasRow {
        account: account.clone(),
        alias: ChatAlias::parse(alias).map_err(|_| StoreError::InvalidState)?,
        chat_name: chat_name(conn, account.as_str(), &chat)?,
        chat,
        is_group,
        created_ms,
    }))
}

fn alias_taken(conn: &Connection, account: &AccountLabel, alias: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chat_aliases WHERE account = ?1 AND alias = ?2)",
        )?
        .query_row(params![account.as_str(), alias], |r| r.get(0))?)
}

fn require_account(conn: &Connection, account: &AccountLabel) -> Result<(), StoreError> {
    let exists: bool = conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM accounts WHERE label = ?1)")?
        .query_row([account.as_str()], |r| r.get(0))?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::NotFound)
    }
}

impl Store {
    /// Names a chat this account has already seen. Refuses a name already in
    /// use on the account, a chat that already has an alias, and a chat the
    /// account has never seen.
    pub fn add_chat_alias(
        &mut self,
        account: &AccountLabel,
        alias: &ChatAlias,
        chat: &ChatRef,
        now_ms: i64,
    ) -> Result<ChatAliasRow, StoreError> {
        let jid = chat_jid(chat)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_account(&tx, account)?;
        let canonical = canonical_person(&tx, account.as_str(), &jid)?;
        let seen: bool = tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM chats WHERE account = ?1 AND canonical_jid = ?2)",
            )?
            .query_row(params![account.as_str(), canonical], |r| r.get(0))?;
        if !seen {
            return Err(StoreError::ChatNotSeen);
        }
        if alias_taken(&tx, account, alias.as_str())? {
            return Err(StoreError::AliasTaken);
        }
        let aliased: bool = tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM chat_aliases WHERE account = ?1 AND chat = ?2)",
            )?
            .query_row(params![account.as_str(), canonical], |r| r.get(0))?;
        if aliased {
            return Err(StoreError::ChatAlreadyAliased);
        }
        tx.execute(
            "INSERT INTO chat_aliases (account, alias, chat, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![account.as_str(), alias.as_str(), canonical, now_ms],
        )?;
        let row = alias_row(&tx, account, alias.as_str())?.ok_or(StoreError::InvalidState)?;
        tx.commit()?;
        Ok(row)
    }

    /// Gives an alias a new name. It keeps pointing at the same chat:
    /// re-pointing means removing it and adding a new one.
    pub fn rename_chat_alias(
        &mut self,
        account: &AccountLabel,
        from: &ChatAlias,
        to: &ChatAlias,
    ) -> Result<ChatAliasRow, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_account(&tx, account)?;
        if !alias_taken(&tx, account, from.as_str())? {
            return Err(StoreError::UnknownAlias);
        }
        if from != to {
            if alias_taken(&tx, account, to.as_str())? {
                return Err(StoreError::AliasTaken);
            }
            tx.execute(
                "UPDATE chat_aliases SET alias = ?3 WHERE account = ?1 AND alias = ?2",
                params![account.as_str(), from.as_str(), to.as_str()],
            )?;
        }
        let row = alias_row(&tx, account, to.as_str())?.ok_or(StoreError::InvalidState)?;
        tx.commit()?;
        Ok(row)
    }

    /// Removes an alias and returns the chat it pointed at.
    pub fn remove_chat_alias(
        &mut self,
        account: &AccountLabel,
        alias: &ChatAlias,
    ) -> Result<String, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_account(&tx, account)?;
        let chat: Option<String> = tx
            .query_row(
                "DELETE FROM chat_aliases WHERE account = ?1 AND alias = ?2 RETURNING chat",
                params![account.as_str(), alias.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        let chat = chat.ok_or(StoreError::UnknownAlias)?;
        tx.commit()?;
        Ok(chat)
    }

    /// Every alias, or only one account's, ordered by account then name.
    pub fn list_chat_aliases(
        &self,
        account: Option<&AccountLabel>,
    ) -> Result<Vec<ChatAliasRow>, StoreError> {
        if let Some(account) = account {
            require_account(&self.conn, account)?;
        }
        let keys: Vec<(String, String)> = self
            .conn
            .prepare(
                "SELECT account, alias FROM chat_aliases
                 WHERE ?1 IS NULL OR account = ?1
                 ORDER BY account, alias",
            )?
            .query_map([account.map(AccountLabel::as_str)], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        keys.into_iter()
            .map(|(account, alias)| {
                let account =
                    AccountLabel::parse(&account).map_err(|_| StoreError::InvalidState)?;
                alias_row(&self.conn, &account, &alias)?.ok_or(StoreError::InvalidState)
            })
            .collect()
    }

    /// The canonical chat an alias points at, if the alias exists.
    pub fn resolve_chat_alias(
        &self,
        account: &AccountLabel,
        alias: &ChatAlias,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .prepare_cached("SELECT chat FROM chat_aliases WHERE account = ?1 AND alias = ?2")?
            .query_row(params![account.as_str(), alias.as_str()], |r| r.get(0))
            .optional()?)
    }
}
