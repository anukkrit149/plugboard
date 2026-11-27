//! Honors what senders expect to disappear: revokes, edits, disappearing
//! messages, and retention. Purged rows stay as content-free tombstones holding
//! their dedupe key, so a replay can't bring the content back.

use crate::identity::canonical_person;
use crate::identity::normalize_jid;
use crate::ingest::{
    MAX_NAME_BYTES, MAX_TEXT_BYTES, MutationOutcome, STATE_PRESENT, STATE_UNDECRYPTABLE,
    append_event, capped,
};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use wa_domain::{IncomingMessage, Mutation, Origin, Seq};

pub(crate) const STATE_REVOKED: &str = "revoked";
pub(crate) const STATE_EXPIRED: &str = "expired";

const DAY_MS: i64 = 86_400_000;
const EVENT_RETENTION_MS: i64 = 30 * DAY_MS;
const AUDIT_RETENTION_MS: i64 = 365 * DAY_MS;
const MEDIA_RETENTION_MS: i64 = 7 * DAY_MS;
const OUTBOX_RETENTION_MS: i64 = 30 * DAY_MS;
/// WhatsApp's shortest disappearing-message setting. A shorter value in a
/// settings message is not genuine.
const MIN_CHAT_TIMER_SECS: u32 = 86_400;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub expired: usize,
    /// Files the caller must delete now that the transaction has committed.
    pub media_paths: Vec<PathBuf>,
    pub events_removed: usize,
    pub audit_removed: usize,
}

/// Moves purged bytes out of the WAL. Best-effort: the purge has already
/// committed, and a busy database checkpoints on a later purge.
pub(crate) fn checkpoint(conn: &Connection) {
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

/// When `m` should disappear. A message's own timer applies to that message
/// only, so one sender can't shorten anyone else's messages. A replay can lose
/// its timer, so offline and recovered deliveries inherit the chat's setting.
pub(crate) fn effective_expiry(
    conn: &Connection,
    m: &IncomingMessage,
    canonical_chat: &str,
) -> Result<Option<i64>, StoreError> {
    let explicit = m.ephemeral_secs.filter(|secs| *secs > 0);
    let secs = match (explicit, m.origin) {
        (Some(secs), _) => Some(secs),
        (None, Origin::Offline | Origin::Recovered) => conn
            .prepare_cached(
                "SELECT disappearing_timer_s FROM chats
                 WHERE account = ?1 AND canonical_jid = ?2
                   AND disappearing_timer_s IS NOT NULL
                 LIMIT 1",
            )?
            .query_row(params![m.account.as_str(), canonical_chat], |r| {
                r.get::<_, u32>(0)
            })
            .optional()?,
        (None, _) => None,
    };
    Ok(secs.map(|secs| m.ts_ms.saturating_add(i64::from(secs) * 1000)))
}

fn update_chat_timer(
    conn: &Connection,
    account: &str,
    canonical_chat: &str,
    secs: Option<u32>,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE chats SET disappearing_timer_s = ?3 WHERE account = ?1 AND canonical_jid = ?2",
    )?
    .execute(params![account, canonical_chat, secs])?;
    Ok(())
}

/// Removes the media rows of `id` and returns their paths for deletion.
pub(crate) fn take_media(conn: &Connection, id: i64) -> Result<Vec<PathBuf>, StoreError> {
    let paths: Vec<String> = conn
        .prepare_cached("DELETE FROM media_files WHERE message_id = ?1 RETURNING path")?
        .query_map([id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(paths.into_iter().map(PathBuf::from).collect())
}

fn clear_quoted_copies(
    conn: &Connection,
    account: &str,
    chat: &str,
    msg_id: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE messages SET quoted_text = NULL
         WHERE account = ?1 AND canonical_chat = ?2 AND quoted_id = ?3
           AND quoted_text IS NOT NULL",
    )?
    .execute(params![account, chat, msg_id])?;
    Ok(())
}

/// Turns row `id` into a content-free tombstone.
fn purge(
    conn: &Connection,
    id: i64,
    new_state: &str,
    revoked_ms: Option<i64>,
) -> Result<Vec<PathBuf>, StoreError> {
    let (account, chat, msg_id, old_state): (String, String, String, String) = conn
        .prepare_cached(
            "SELECT account, canonical_chat, msg_id, state FROM messages WHERE id = ?1",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    if old_state == STATE_UNDECRYPTABLE {
        conn.prepare_cached(
            "UPDATE accounts SET undecryptable = max(undecryptable - 1, 0) WHERE label = ?1",
        )?
        .execute([&account])?;
    }
    conn.prepare_cached(
        "UPDATE messages SET state = ?2, revoked_ms = coalesce(?3, revoked_ms), text = NULL,
             quoted_id = NULL, quoted_text = NULL, media_mime = NULL, media_size = NULL,
             media_ref = NULL
         WHERE id = ?1",
    )?
    .execute(params![id, new_state, revoked_ms])?;
    clear_quoted_copies(conn, &account, &chat, &msg_id)?;
    take_media(conn, id)
}

fn is_announced(conn: &Connection, id: i64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM events WHERE message_id = ?1)")?
        .query_row([id], |r| r.get(0))?)
}

/// Tells consumers about a change only if they were told about the message.
fn announce_update(
    conn: &Connection,
    account: &str,
    id: i64,
    now_ms: i64,
) -> Result<Option<Seq>, StoreError> {
    if !is_announced(conn, id)? {
        return Ok(None);
    }
    append_event(conn, account, "message.updated", id, now_ms).map(Some)
}

struct Key {
    chat: String,
    sender: String,
}

fn key(conn: &Connection, account: &str, chat: &str, sender: &str) -> Result<Key, StoreError> {
    Ok(Key {
        chat: canonical_person(conn, account, chat)?,
        sender: canonical_person(conn, account, sender)?,
    })
}

fn find(
    conn: &Connection,
    account: &str,
    key: &Key,
    target: &str,
) -> Result<Option<(i64, String)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT id, state FROM messages
             WHERE account = ?1 AND canonical_chat = ?2 AND canonical_sender = ?3 AND msg_id = ?4",
        )?
        .query_row(params![account, key.chat, key.sender, target], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?)
}

fn revoke(
    conn: &Connection,
    account: &str,
    chat: &str,
    sender: &str,
    target: &str,
    now_ms: i64,
) -> Result<(MutationOutcome, bool), StoreError> {
    let key = key(conn, account, chat, sender)?;
    match find(conn, account, &key, target)? {
        None => {
            // The revoke beat the message here. The tombstone blocks a later insert.
            conn.prepare_cached(
                "INSERT INTO messages (account, canonical_chat, canonical_sender, msg_id,
                     wire_chat, wire_sender, ts_ms, kind, state, origin, revoked_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'other', 'revoked', 'live', ?7)",
            )?
            .execute(params![
                account, key.chat, key.sender, target, chat, sender, now_ms
            ])?;
            Ok((MutationOutcome::default(), false))
        }
        Some((_, state)) if state == STATE_REVOKED || state == STATE_EXPIRED => {
            Ok((MutationOutcome::default(), false))
        }
        Some((id, _)) => {
            let purged_media = purge(conn, id, STATE_REVOKED, Some(now_ms))?;
            let seq = announce_update(conn, account, id, now_ms)?;
            Ok((MutationOutcome { seq, purged_media }, true))
        }
    }
}

fn edit(
    conn: &Connection,
    account: &str,
    chat: &str,
    sender: &str,
    target: &str,
    text: &str,
    now_ms: i64,
) -> Result<(MutationOutcome, bool), StoreError> {
    let key = key(conn, account, chat, sender)?;
    let Some((id, state)) = find(conn, account, &key, target)? else {
        return Ok((MutationOutcome::default(), false));
    };
    if state != STATE_PRESENT {
        return Ok((MutationOutcome::default(), false));
    }
    // Matching on a different text makes a replayed edit a no-op.
    let changed = conn
        .prepare_cached(
            "UPDATE messages SET text = ?2, edited_ms = ?3
             WHERE id = ?1 AND text IS NOT ?2",
        )?
        .execute(params![id, capped(text, MAX_TEXT_BYTES), now_ms])?;
    if changed == 0 {
        return Ok((MutationOutcome::default(), false));
    }
    clear_quoted_copies(conn, account, &key.chat, target)?;
    let seq = announce_update(conn, account, id, now_ms)?;
    Ok((
        MutationOutcome {
            seq,
            purged_media: Vec::new(),
        },
        true,
    ))
}

fn chat_name(
    conn: &Connection,
    account: &str,
    chat: &str,
    name: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let jid = normalize_jid(chat);
    let name = capped(name, MAX_NAME_BYTES);
    conn.prepare_cached(
        "INSERT INTO chats (account, jid, canonical_jid, name, name_ms, is_group)
         VALUES (?1, ?2, ?2, ?3, ?4, ?5)
         ON CONFLICT (account, jid) DO UPDATE SET
             name = excluded.name, name_ms = excluded.name_ms",
    )?
    .execute(params![account, jid, name, now_ms, jid.ends_with("@g.us")])?;
    Ok(())
}

fn chat_timer(
    conn: &Connection,
    account: &str,
    chat: &str,
    secs: Option<u32>,
) -> Result<(), StoreError> {
    if secs.is_some_and(|secs| secs > 0 && secs < MIN_CHAT_TIMER_SECS) {
        return Ok(());
    }
    let secs = secs.filter(|secs| *secs > 0);
    let canonical = canonical_person(conn, account, chat)?;
    conn.prepare_cached(
        "INSERT INTO chats (account, jid, canonical_jid, is_group, disappearing_timer_s)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (account, jid) DO UPDATE SET
             disappearing_timer_s = excluded.disappearing_timer_s",
    )?
    .execute(params![
        account,
        normalize_jid(chat),
        canonical,
        chat.ends_with("@g.us"),
        secs,
    ])?;
    update_chat_timer(conn, account, &canonical, secs)
}

/// Applies a mutation inside the caller's transaction. The flag says whether
/// content was removed, so the caller checkpoints after commit.
pub(crate) fn apply_mutation_in(
    conn: &Connection,
    m: &Mutation,
    now_ms: i64,
) -> Result<(MutationOutcome, bool), StoreError> {
    match m {
        Mutation::Revoke {
            account,
            chat,
            sender,
            target_id,
        } => revoke(conn, account.as_str(), chat, sender, target_id, now_ms),
        Mutation::Edit {
            account,
            chat,
            sender,
            target_id,
            text,
        } => edit(
            conn,
            account.as_str(),
            chat,
            sender,
            target_id,
            text,
            now_ms,
        ),
        Mutation::ChatTimer {
            account,
            chat,
            secs,
        } => {
            chat_timer(conn, account.as_str(), chat, *secs)?;
            Ok((MutationOutcome::default(), false))
        }
        Mutation::ChatName {
            account,
            chat,
            name,
        } => {
            chat_name(conn, account.as_str(), chat, name, now_ms)?;
            Ok((MutationOutcome::default(), false))
        }
    }
}

const PRUNED_KEY: &str = "events_pruned_seq";

/// The highest event seq retention has removed.
pub(crate) fn pruned_floor(conn: &Connection) -> Result<i64, StoreError> {
    let value: Option<Vec<u8>> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([PRUNED_KEY], |r| r.get(0))
        .optional()?;
    match value {
        None => Ok(0),
        Some(bytes) => {
            let bytes: [u8; 8] = bytes.try_into().map_err(|_| StoreError::InvalidState)?;
            Ok(i64::from_be_bytes(bytes))
        }
    }
}

fn raise_pruned_floor(conn: &Connection, seq: i64) -> Result<(), StoreError> {
    let floor = pruned_floor(conn)?.max(seq);
    conn.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![PRUNED_KEY, floor.to_be_bytes().to_vec()])?;
    Ok(())
}

impl Store {
    /// Records a file downloaded for a grant, so a purge or retention can delete
    /// it. Only a message that still has content can have media.
    pub fn record_media_file(
        &mut self,
        message_rowid: i64,
        grant_id: i64,
        path: &Path,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let path = path.to_str().ok_or(StoreError::InvalidState)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM messages WHERE id = ?1",
                [message_rowid],
                |r| r.get(0),
            )
            .optional()?;
        match state.as_deref() {
            None => return Err(StoreError::NotFound),
            Some(STATE_PRESENT) => {}
            Some(_) => return Err(StoreError::InvalidState),
        }
        tx.execute(
            "INSERT INTO media_files (message_id, grant_id, path, created_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![message_rowid, grant_id, path, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A file already downloaded for this message and grant.
    pub fn media_file_for(
        &self,
        message_rowid: i64,
        grant_id: i64,
    ) -> Result<Option<PathBuf>, StoreError> {
        let path: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT path FROM media_files WHERE message_id = ?1 AND grant_id = ?2
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![message_rowid, grant_id], |r| r.get(0))
            .optional()?;
        Ok(path.map(PathBuf::from))
    }

    /// Stops tracking a file that no longer exists on disk.
    pub fn forget_media_file(&mut self, path: &Path) -> Result<(), StoreError> {
        let path = path.to_str().ok_or(StoreError::InvalidState)?;
        self.conn
            .prepare_cached("DELETE FROM media_files WHERE path = ?1")?
            .execute([path])?;
        Ok(())
    }

    /// Points tracked files under `from` at the same place under `to`, after
    /// the cache folder moved. Returns how many records changed.
    pub fn relocate_media(&mut self, from: &Path, to: &Path) -> Result<usize, StoreError> {
        let prefix = |dir: &Path| {
            dir.to_str()
                .map(|s| format!("{}/", s.trim_end_matches('/')))
                .ok_or(StoreError::InvalidState)
        };
        let (from, to) = (prefix(from)?, prefix(to)?);
        // SQLite's substr and length count characters, so count them here too.
        let chars = i64::try_from(from.chars().count()).map_err(|_| StoreError::InvalidState)?;
        let changed = self.conn.execute(
            "UPDATE media_files SET path = ?2 || substr(path, ?3 + 1)
             WHERE substr(path, 1, ?3) = ?1",
            params![from, to, chars],
        )?;
        Ok(changed)
    }

    /// Every tracked media file, to find orphans after a crash.
    pub fn all_media_paths(&self) -> Result<Vec<PathBuf>, StoreError> {
        let paths: Vec<String> = self
            .conn
            .prepare_cached("SELECT path FROM media_files")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    /// Expires due messages and applies retention. The caller deletes
    /// `media_paths` after this returns.
    pub fn sweep(&mut self, now_ms: i64) -> Result<SweepReport, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due: Vec<i64> = tx
            .prepare_cached(
                "SELECT id FROM messages
                 WHERE expires_at <= ?1 AND state IN ('present', 'undecryptable')",
            )?
            .query_map([now_ms], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut report = SweepReport {
            expired: due.len(),
            ..SweepReport::default()
        };
        for id in due {
            report
                .media_paths
                .extend(purge(&tx, id, STATE_EXPIRED, None)?);
        }
        let event_cutoff = now_ms.saturating_sub(EVENT_RETENTION_MS);
        // Remembered so a subscription behind this point learns it missed events.
        let pruned: Option<i64> = tx.query_row(
            "SELECT max(seq) FROM events WHERE ts_ms < ?1",
            [event_cutoff],
            |r| r.get(0),
        )?;
        if let Some(pruned) = pruned {
            raise_pruned_floor(&tx, pruned)?;
        }
        report.events_removed =
            tx.execute("DELETE FROM events WHERE ts_ms < ?1", [event_cutoff])?;
        report.audit_removed = tx.execute(
            "DELETE FROM audit_log WHERE ts_ms < ?1",
            [now_ms.saturating_sub(AUDIT_RETENTION_MS)],
        )?;
        let aged: Vec<String> = tx
            .prepare_cached("DELETE FROM media_files WHERE created_ms < ?1 RETURNING path")?
            .query_map([now_ms.saturating_sub(MEDIA_RETENTION_MS)], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        report
            .media_paths
            .extend(aged.into_iter().map(PathBuf::from));
        tx.execute(
            "DELETE FROM outbox
             WHERE state IN ('sent', 'failed', 'denied', 'unknown') AND updated_ms < ?1",
            [now_ms.saturating_sub(OUTBOX_RETENTION_MS)],
        )?;
        tx.commit()?;
        if report.expired > 0 {
            checkpoint(&self.conn);
        }
        Ok(report)
    }
}
