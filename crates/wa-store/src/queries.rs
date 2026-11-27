//! Read paths. Every query is scoped to the accounts in the caller's grant.

use crate::identity::{aliases_in, canonical_person};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use wa_domain::{
    AccountLabel, ChatRef, ChatView, ContentState, ExternalContent, Grant, MediaMeta, MessageKind,
    MessageView,
};

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
/// Keeps a response well inside the 1 MiB IPC frame.
pub(crate) const RESPONSE_BUDGET: usize = 512 * 1024;
const MESSAGE_COLUMNS: &str = "m.id, m.account, m.canonical_chat, m.canonical_sender, m.msg_id,
    m.ts_ms, m.from_me, m.kind, m.state, m.text, m.wire_sender";

type MediaRow = (i64, String, Option<String>, Option<i64>, Option<Vec<u8>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

pub(crate) fn clamp_limit(limit: u32) -> u32 {
    match limit {
        0 => DEFAULT_LIMIT,
        n => n.min(MAX_LIMIT),
    }
}

/// Accounts a query may touch, as JSON for `json_each`. Naming an account outside
/// the grant is an error rather than an empty result.
pub(crate) fn scope(g: &Grant, account: Option<&AccountLabel>) -> Result<String, StoreError> {
    let accounts: Vec<&str> = match account {
        Some(a) if g.accounts.contains(a) => vec![a.as_str()],
        Some(_) => return Err(StoreError::AccountNotGranted),
        None => g.accounts.iter().map(AccountLabel::as_str).collect(),
    };
    serde_json::to_string(&accounts).map_err(|_| StoreError::InvalidState)
}

/// The JID a reference names. An owner-made alias must be resolved by the
/// daemon first, so reaching here with one is refused rather than guessed.
pub(crate) fn chat_jid(chat: &ChatRef) -> Result<String, StoreError> {
    match chat {
        ChatRef::Phone(digits) => Ok(format!("{digits}@s.whatsapp.net")),
        ChatRef::Jid(jid) => Ok(jid.clone()),
        ChatRef::Alias { .. } => Err(StoreError::InvalidState),
    }
}

fn parse_kind(kind: &str) -> MessageKind {
    match kind {
        "text" => MessageKind::Text,
        "image" => MessageKind::Image,
        "video" => MessageKind::Video,
        "audio" => MessageKind::Audio,
        "document" => MessageKind::Document,
        "sticker" => MessageKind::Sticker,
        "location" => MessageKind::Location,
        "contact" => MessageKind::Contact,
        "view_once" => MessageKind::ViewOnce,
        "undecryptable" => MessageKind::Undecryptable,
        _ => MessageKind::Other,
    }
}

fn parse_state(state: &str) -> Result<ContentState, StoreError> {
    match state {
        "present" => Ok(ContentState::Present),
        "revoked" => Ok(ContentState::Revoked),
        "expired" => Ok(ContentState::Expired),
        "view_once" => Ok(ContentState::ViewOnce),
        "undecryptable" => Ok(ContentState::Undecryptable),
        _ => Err(StoreError::InvalidState),
    }
}

struct RawMessage {
    id: i64,
    account: String,
    chat: String,
    sender: String,
    msg_id: String,
    ts_ms: i64,
    from_me: bool,
    kind: String,
    state: String,
    text: Option<String>,
    wire_sender: String,
}

fn raw_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawMessage> {
    Ok(RawMessage {
        id: r.get(0)?,
        account: r.get(1)?,
        chat: r.get(2)?,
        sender: r.get(3)?,
        msg_id: r.get(4)?,
        ts_ms: r.get(5)?,
        from_me: r.get(6)?,
        kind: r.get(7)?,
        state: r.get(8)?,
        text: r.get(9)?,
        wire_sender: r.get(10)?,
    })
}

fn contact_name(conn: &Connection, account: &str, jid: &str) -> Result<Option<String>, StoreError> {
    let aliases = serde_json::to_string(&aliases_in(conn, account, jid)?)
        .map_err(|_| StoreError::InvalidState)?;
    Ok(conn
        .prepare_cached(
            "SELECT display_name FROM contacts
             WHERE account = ?1 AND display_name IS NOT NULL
               AND jid IN (SELECT value FROM json_each(?2))
             ORDER BY name_ms DESC LIMIT 1",
        )?
        .query_row(params![account, aliases], |r| r.get(0))
        .optional()?)
}

pub(crate) fn chat_name(
    conn: &Connection,
    account: &str,
    canonical: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT name FROM chats
             WHERE account = ?1 AND canonical_jid = ?2 AND name IS NOT NULL
             ORDER BY name_ms DESC LIMIT 1",
        )?
        .query_row(params![account, canonical], |r| r.get(0))
        .optional()?)
}

fn to_view(conn: &Connection, raw: RawMessage) -> Result<MessageView, StoreError> {
    let display_name = contact_name(conn, &raw.account, &raw.wire_sender)?;
    let chat_name = chat_name(conn, &raw.account, &raw.chat)?;
    Ok(MessageView {
        account: AccountLabel::parse(&raw.account).map_err(|_| StoreError::InvalidState)?,
        chat: raw.chat,
        sender: raw.sender,
        id: raw.msg_id,
        ts_ms: raw.ts_ms,
        from_me: raw.from_me,
        kind: parse_kind(&raw.kind),
        state: parse_state(&raw.state)?,
        external_untrusted: ExternalContent {
            display_name,
            text: raw.text,
            chat_name,
        },
    })
}

/// The current view of one message row. Events read through this, so a purge
/// reaches events that are still pending.
pub(crate) fn message_view(conn: &Connection, id: i64) -> Result<Option<MessageView>, StoreError> {
    let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages m WHERE m.id = ?1");
    let raw = conn
        .prepare_cached(&sql)?
        .query_row([id], raw_message)
        .optional()?;
    raw.map(|raw| to_view(conn, raw)).transpose()
}

/// Each whitespace token becomes a quoted FTS5 phrase, so operators and syntax in
/// the query are searched literally. NUL can't appear in an FTS5 string.
fn literal_fts_query(query: &str) -> Option<String> {
    let cleaned = query.replace('\0', " ");
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect();
    (!tokens.is_empty()).then(|| tokens.join(" "))
}

pub(crate) fn encoded_len<T: serde::Serialize>(value: &T) -> Result<usize, StoreError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| StoreError::InvalidState)
}

fn parse_message_cursor(cursor: &str) -> Result<(i64, i64), StoreError> {
    let (ts, id) = cursor.split_once(':').ok_or(StoreError::InvalidState)?;
    Ok((
        ts.parse().map_err(|_| StoreError::InvalidState)?,
        id.parse().map_err(|_| StoreError::InvalidState)?,
    ))
}

impl Store {
    /// The canonical ID for `chat` and whether that chat already exists.
    pub fn resolve_chat(
        &self,
        account: &AccountLabel,
        chat: &ChatRef,
    ) -> Result<(String, bool), StoreError> {
        let canonical = canonical_person(&self.conn, account.as_str(), &chat_jid(chat)?)?;
        let exists: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM chats WHERE account = ?1 AND canonical_jid = ?2)",
            )?
            .query_row(params![account.as_str(), canonical], |r| r.get(0))?;
        Ok((canonical, exists))
    }

    /// The row and media reference for a received attachment. A tombstone or
    /// view-once message has none to give.
    pub fn media_for_message(
        &self,
        g: &Grant,
        account: &AccountLabel,
        chat: &ChatRef,
        message_id: &str,
    ) -> Result<(i64, MediaMeta), StoreError> {
        scope(g, Some(account))?;
        let canonical = canonical_person(&self.conn, account.as_str(), &chat_jid(chat)?)?;
        let row: Option<MediaRow> = self
            .conn
            .prepare_cached(
                "SELECT id, state, media_mime, media_size, media_ref FROM messages
                 WHERE account = ?1 AND canonical_chat = ?2 AND msg_id = ?3
                 ORDER BY id LIMIT 1",
            )?
            .query_row(params![account.as_str(), canonical, message_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let (id, state, mime, size, media_ref) = row.ok_or(StoreError::NotFound)?;
        match (state.as_str(), media_ref) {
            ("present", Some(media_ref)) => Ok((
                id,
                MediaMeta {
                    mime: mime.unwrap_or_else(|| "application/octet-stream".to_owned()),
                    size: size.unwrap_or(0).max(0) as u64,
                    media_ref,
                },
            )),
            _ => Err(StoreError::InvalidState),
        }
    }

    pub fn list_chats(
        &self,
        g: &Grant,
        account: Option<&AccountLabel>,
        query: Option<&str>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Page<ChatView>, StoreError> {
        let accounts = scope(g, account)?;
        self.chats_in(&accounts, query, limit, cursor)
    }

    /// Chats on any account, so the owner can choose allowlist entries. Only the
    /// owner's CLI reaches this; agents always go through a grant.
    pub fn admin_list_chats(
        &self,
        account: Option<&AccountLabel>,
        query: Option<&str>,
        limit: u32,
    ) -> Result<Page<ChatView>, StoreError> {
        let labels: Vec<String> = match account {
            Some(label) => vec![label.as_str().to_owned()],
            None => self
                .list_accounts()?
                .iter()
                .map(|row| row.label.as_str().to_owned())
                .collect(),
        };
        let accounts = serde_json::to_string(&labels).map_err(|_| StoreError::InvalidState)?;
        self.chats_in(&accounts, query, limit, None)
    }

    fn chats_in(
        &self,
        accounts: &str,
        query: Option<&str>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Page<ChatView>, StoreError> {
        let limit = clamp_limit(limit);
        let offset: i64 = match cursor {
            None => 0,
            Some(c) => c
                .parse()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or(StoreError::InvalidState)?,
        };
        let rows: Vec<(String, String, bool, Option<i64>)> = self
            .conn
            .prepare_cached(
                "SELECT c.account, c.canonical_jid, max(c.is_group), max(c.last_message_ms)
                 FROM chats c
                 WHERE c.account IN (SELECT value FROM json_each(?1))
                 GROUP BY c.account, c.canonical_jid
                 HAVING ?2 IS NULL
                     OR instr(lower(c.canonical_jid), lower(?2)) > 0
                     OR EXISTS (SELECT 1 FROM chats n
                                WHERE n.account = c.account AND n.canonical_jid = c.canonical_jid
                                  AND instr(lower(coalesce(n.name, '')), lower(?2)) > 0)
                 ORDER BY max(c.last_message_ms) DESC, c.canonical_jid
                 LIMIT ?3 OFFSET ?4",
            )?
            .query_map(params![accounts, query, limit + 1, offset], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let has_more = rows.len() > limit as usize;
        let mut items = Vec::with_capacity(rows.len().min(limit as usize));
        for (account, jid, is_group, last_message_ms) in rows.into_iter().take(limit as usize) {
            let name = chat_name(&self.conn, &account, &jid)?;
            items.push(ChatView {
                account: AccountLabel::parse(&account).map_err(|_| StoreError::InvalidState)?,
                jid,
                is_group,
                last_message_ms,
                external_untrusted: ExternalContent {
                    display_name: None,
                    text: None,
                    chat_name: name,
                },
            });
        }
        Ok(Page {
            items,
            next_cursor: has_more.then(|| (offset + i64::from(limit)).to_string()),
        })
    }

    pub fn get_messages(
        &self,
        g: &Grant,
        account: &AccountLabel,
        chat: &ChatRef,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Page<MessageView>, StoreError> {
        scope(g, Some(account))?;
        let limit = clamp_limit(limit);
        let canonical = canonical_person(&self.conn, account.as_str(), &chat_jid(chat)?)?;
        let (before_ts, before_id) = match cursor {
            None => (i64::MAX, i64::MAX),
            Some(c) => parse_message_cursor(c)?,
        };
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m
             WHERE m.account = ?1 AND m.canonical_chat = ?2 AND (m.ts_ms, m.id) < (?3, ?4)
             ORDER BY m.ts_ms DESC, m.id DESC LIMIT ?5"
        );
        let rows: Vec<RawMessage> = self
            .conn
            .prepare_cached(&sql)?
            .query_map(
                params![account.as_str(), canonical, before_ts, before_id, limit + 1],
                raw_message,
            )?
            .collect::<Result<_, _>>()?;
        let mut more = rows.len() > limit as usize;
        let mut position = None;
        let mut used = 0;
        let mut items = Vec::with_capacity(rows.len().min(limit as usize));
        for raw in rows.into_iter().take(limit as usize) {
            let at = (raw.ts_ms, raw.id);
            let view = to_view(&self.conn, raw)?;
            let size = encoded_len(&view)?;
            if !items.is_empty() && used + size > RESPONSE_BUDGET {
                more = true;
                break;
            }
            used += size;
            position = Some(at);
            items.push(view);
        }
        let next_cursor = position
            .filter(|_| more)
            .map(|(ts, id)| format!("{ts}:{id}"));
        Ok(Page { items, next_cursor })
    }

    pub fn search_messages(
        &self,
        g: &Grant,
        query: &str,
        account: Option<&AccountLabel>,
        chat: Option<&ChatRef>,
        limit: u32,
    ) -> Result<Vec<MessageView>, StoreError> {
        let accounts = scope(g, account)?;
        let Some(fts) = literal_fts_query(query) else {
            return Ok(Vec::new());
        };
        let chat_filter: Option<Vec<String>> = chat
            .map(|c| {
                g.accounts
                    .iter()
                    .filter(|a| account.is_none_or(|only| only == *a))
                    .map(|a| canonical_person(&self.conn, a.as_str(), &chat_jid(c)?))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let chats = chat_filter
            .map(|v| serde_json::to_string(&v).map_err(|_| StoreError::InvalidState))
            .transpose()?;
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages_fts f JOIN messages m ON m.id = f.rowid
             WHERE messages_fts MATCH ?1
               AND m.account IN (SELECT value FROM json_each(?2))
               AND m.state = 'present'
               AND (?3 IS NULL OR m.canonical_chat IN (SELECT value FROM json_each(?3)))
             ORDER BY m.ts_ms DESC, m.id DESC LIMIT ?4"
        );
        let rows: Vec<RawMessage> = self
            .conn
            .prepare_cached(&sql)?
            .query_map(
                params![fts, accounts, chats, clamp_limit(limit)],
                raw_message,
            )?
            .collect::<Result<_, _>>()?;
        let mut used = 0;
        let mut found = Vec::with_capacity(rows.len());
        for raw in rows {
            let view = to_view(&self.conn, raw)?;
            let size = encoded_len(&view)?;
            if !found.is_empty() && used + size > RESPONSE_BUDGET {
                break;
            }
            used += size;
            found.push(view);
        }
        Ok(found)
    }

    pub fn get_contact(
        &self,
        g: &Grant,
        account: &AccountLabel,
        contact: &ChatRef,
    ) -> Result<Option<ChatView>, StoreError> {
        scope(g, Some(account))?;
        let jid = chat_jid(contact)?;
        let canonical = canonical_person(&self.conn, account.as_str(), &jid)?;
        let display_name = contact_name(&self.conn, account.as_str(), &canonical)?;
        let chat: Option<(bool, Option<i64>)> = self
            .conn
            .prepare_cached(
                "SELECT max(is_group), max(last_message_ms) FROM chats
                 WHERE account = ?1 AND canonical_jid = ?2 HAVING count(*) > 0",
            )?
            .query_row(params![account.as_str(), canonical], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if chat.is_none() && display_name.is_none() {
            return Ok(None);
        }
        let (is_group, last_message_ms) = chat.unwrap_or((false, None));
        let name = chat_name(&self.conn, account.as_str(), &canonical)?;
        Ok(Some(ChatView {
            account: account.clone(),
            jid: canonical,
            is_group,
            last_message_ms,
            external_untrusted: ExternalContent {
                display_name,
                text: None,
                chat_name: name,
            },
        }))
    }
}
