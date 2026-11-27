//! Links a person's phone-number JID and LID, per account.
//!
//! The canonical ID is the phone JID once a mapping is known, and the
//! device-free wire JID before that. Only LID-keyed rows ever move, so learning
//! a mapping twice changes nothing.

use crate::deletion::{checkpoint, take_media};
use crate::ingest::{STATE_PRESENT, STATE_UNDECRYPTABLE, STATE_VIEW_ONCE, append_event};
use crate::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::PathBuf;
use wa_domain::{AccountLabel, Seq};

const PN_SERVER: &str = "s.whatsapp.net";
const LID_SERVER: &str = "lid";
/// States that must stay content-free, so a merge can never restore content.
const TOMBSTONE_STATES: [&str; 3] = ["revoked", "expired", "view_once"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// Surviving rows whose canonical chat or sender changed.
    pub rewritten: usize,
    /// Duplicate rows removed.
    pub merged_duplicates: usize,
    /// Highest event seq this merge created or retyped, for waking subscribers.
    pub latest_seq: Option<Seq>,
    /// Files of rows a merge turned into tombstones, for deletion after commit.
    pub purged_media: Vec<PathBuf>,
}

/// Events merges changed, so the caller can report them and wake subscribers.
#[derive(Default)]
pub(crate) struct MergeEvents {
    pub(crate) appended: Vec<Seq>,
    pub(crate) retyped: Vec<Seq>,
    pub(crate) purged: Vec<PathBuf>,
}

impl MergeEvents {
    pub(crate) fn latest(&self) -> Option<Seq> {
        self.appended.iter().chain(&self.retyped).copied().max()
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The numeric user of a device-free JID on `server`.
fn numeric_user<'a>(jid: &'a str, server: &str) -> Option<&'a str> {
    jid.split_once('@')
        .filter(|(user, s)| *s == server && is_digits(user))
        .map(|(user, _)| user)
}

/// Removes a numeric device suffix from a phone or LID JID. Anything else,
/// including a malformed suffix, is returned unchanged and matches only itself.
pub(crate) fn normalize_jid(jid: &str) -> String {
    if let Some((user, server)) = jid.split_once('@')
        && (server == PN_SERVER || server == LID_SERVER)
        && let Some((base, device)) = user.split_once(':')
        && is_digits(base)
        && is_digits(device)
    {
        return format!("{base}@{server}");
    }
    jid.to_owned()
}

/// The canonical ID for a person's JID: the mapped ID, or the device-free JID.
pub(crate) fn canonical_person(
    conn: &Connection,
    account: &str,
    jid: &str,
) -> Result<String, StoreError> {
    let bare = normalize_jid(jid);
    let mapped: Option<String> = conn
        .prepare_cached(
            "SELECT canonical_id FROM identities
             WHERE account = ?1 AND (phone_jid = ?2 OR lid = ?2)",
        )?
        .query_row(params![account, bare], |r| r.get(0))
        .optional()?;
    Ok(mapped.unwrap_or(bare))
}

/// Learns from a wire JID and its alternate when they are one phone JID and one
/// LID, in either order. Any other pair is ignored.
pub(crate) fn learn_from_alt(
    conn: &Connection,
    account: &str,
    jid: &str,
    alt: Option<&str>,
    now_ms: i64,
    events: &mut MergeEvents,
) -> Result<(), StoreError> {
    let Some(alt) = alt else {
        return Ok(());
    };
    let (first, second) = (normalize_jid(jid), normalize_jid(alt));
    if numeric_user(&first, PN_SERVER).is_some() && numeric_user(&second, LID_SERVER).is_some() {
        link(conn, account, &first, &second, now_ms, events)?;
    } else if numeric_user(&first, LID_SERVER).is_some()
        && numeric_user(&second, PN_SERVER).is_some()
    {
        link(conn, account, &second, &first, now_ms, events)?;
    }
    Ok(())
}

/// Records the mapping and merges affected rows. Runs inside the caller's
/// transaction. If either JID is already mapped the first mapping stands: this
/// is a no-op rather than an error, so a conflicting pair can't block a batch
/// from committing and being acknowledged.
fn link(
    conn: &Connection,
    account: &str,
    phone: &str,
    lid: &str,
    now_ms: i64,
    events: &mut MergeEvents,
) -> Result<MergeReport, StoreError> {
    let known: bool = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM identities
             WHERE account = ?1 AND (phone_jid = ?2 OR lid = ?3))",
        )?
        .query_row(params![account, phone, lid], |r| r.get(0))?;
    if known {
        return Ok(MergeReport::default());
    }
    conn.execute(
        "INSERT INTO identities (account, canonical_id, phone_jid, lid) VALUES (?1, ?2, ?2, ?3)",
        params![account, phone, lid],
    )?;

    let affected: Vec<(i64, String, String, String)> = conn
        .prepare(
            "SELECT id, canonical_chat, canonical_sender, msg_id FROM messages
             WHERE account = ?1 AND (canonical_chat = ?2 OR canonical_sender = ?2)
             ORDER BY id",
        )?
        .query_map(params![account, lid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?;

    let mut report = MergeReport::default();
    for (id, chat, sender, msg_id) in affected {
        let new_chat = if chat == lid { phone } else { chat.as_str() };
        let new_sender = if sender == lid {
            phone
        } else {
            sender.as_str()
        };
        // Rows are visited in id order and each one moves off the LID, so the
        // row holding the target key is never one still waiting to be visited.
        let holder: Option<i64> = conn
            .query_row(
                "SELECT id FROM messages WHERE account = ?1 AND canonical_chat = ?2
                 AND canonical_sender = ?3 AND msg_id = ?4",
                params![account, new_chat, new_sender, msg_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(holder) = holder {
            report.merged_duplicates += 1;
            if holder < id {
                merge_rows(conn, account, holder, id, now_ms, events)?;
                continue;
            }
            merge_rows(conn, account, id, holder, now_ms, events)?;
        }
        conn.execute(
            "UPDATE messages SET canonical_chat = ?2, canonical_sender = ?3 WHERE id = ?1",
            params![id, new_chat, new_sender],
        )?;
        report.rewritten += 1;
    }
    conn.execute(
        "UPDATE chats SET canonical_jid = ?3 WHERE account = ?1 AND canonical_jid = ?2",
        params![account, lid, phone],
    )?;
    // An alias follows its chat to the phone-number ID. If the phone-number
    // chat already had its own alias, that one stays and the LID chat's alias
    // is dropped, so a chat keeps one name and the merge never fails.
    conn.execute(
        "UPDATE OR IGNORE chat_aliases SET chat = ?3 WHERE account = ?1 AND chat = ?2",
        params![account, lid, phone],
    )?;
    conn.execute(
        "DELETE FROM chat_aliases WHERE account = ?1 AND chat = ?2",
        params![account, lid],
    )?;
    Ok(report)
}

struct MergeFields {
    state: String,
    edited_ms: Option<i64>,
    expires_at: Option<i64>,
}

fn merge_fields(conn: &Connection, id: i64) -> Result<MergeFields, StoreError> {
    Ok(conn.query_row(
        "SELECT state, edited_ms, expires_at FROM messages WHERE id = ?1",
        [id],
        |r| {
            Ok(MergeFields {
                state: r.get(0)?,
                edited_ms: r.get(1)?,
                expires_at: r.get(2)?,
            })
        },
    )?)
}

/// Makes sure a consumer that saw `placeholder`'s event hears that the message
/// is now readable. Retypes the readable copy's event when it is newer, and
/// returns true when a new `message.updated` must be appended instead.
fn announce_recovery(
    conn: &Connection,
    placeholder: i64,
    readable: i64,
    events: &mut MergeEvents,
) -> Result<bool, StoreError> {
    let first: Option<i64> = conn.query_row(
        "SELECT min(seq) FROM events WHERE message_id = ?1",
        [placeholder],
        |r| r.get(0),
    )?;
    let Some(first) = first else {
        return Ok(false); // Nobody was told about the placeholder.
    };
    let copies: Vec<(i64, String)> = conn
        .prepare("SELECT seq, type FROM events WHERE message_id = ?1 ORDER BY seq")?
        .query_map([readable], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let Some((copy_seq, _)) = copies.first() else {
        return Ok(true);
    };
    // A readable event before the placeholder's, or an update after it, already
    // tells the consumer.
    if copies
        .iter()
        .any(|(seq, kind)| *seq < first || kind == "message.updated")
    {
        return Ok(false);
    }
    conn.execute(
        "UPDATE events SET type = 'message.updated' WHERE seq = ?1",
        [copy_seq],
    )?;
    events.retyped.push(Seq(*copy_seq));
    Ok(false)
}

/// Folds `loser` into `keep` and deletes it. `keep` retains its row and wire
/// JIDs. A tombstone on either side wins, then the newest edit, then a readable
/// copy over an undecryptable placeholder.
fn merge_rows(
    conn: &Connection,
    account: &str,
    keep: i64,
    loser: i64,
    now_ms: i64,
    events: &mut MergeEvents,
) -> Result<(), StoreError> {
    let kept = merge_fields(conn, keep)?;
    let lost = merge_fields(conn, loser)?;
    // A decrypted copy resolves a placeholder. A view-once copy stays content-free
    // but still tells the consumer what the placeholder was. Revoked and expired
    // rows announce themselves through Task 6's mutations.
    let resolves = |state: &str| state == STATE_PRESENT || state == STATE_VIEW_ONCE;
    let recovery = match (kept.state.as_str(), lost.state.as_str()) {
        (STATE_UNDECRYPTABLE, other) if resolves(other) => Some((keep, loser)),
        (other, STATE_UNDECRYPTABLE) if resolves(other) => Some((loser, keep)),
        _ => None,
    };
    let append_update = match recovery {
        Some((placeholder, readable)) => announce_recovery(conn, placeholder, readable, events)?,
        None => false,
    };

    // One message.received event survives: the earliest of the pair. It moves
    // to `keep` if only the loser had one (for example, a History survivor).
    conn.execute(
        "DELETE FROM events
         WHERE type = 'message.received' AND message_id IN (?1, ?2)
           AND seq <> (SELECT min(seq) FROM events
                       WHERE type = 'message.received' AND message_id IN (?1, ?2))",
        params![keep, loser],
    )?;
    conn.execute(
        "UPDATE events SET message_id = ?1 WHERE message_id = ?2",
        params![keep, loser],
    )?;
    // Re-pointed rather than cascaded, so purge and retention still find the files.
    conn.execute(
        "UPDATE media_files SET message_id = ?1 WHERE message_id = ?2",
        params![keep, loser],
    )?;
    if append_update {
        events.appended.push(append_event(
            conn,
            account,
            "message.updated",
            keep,
            now_ms,
        )?);
    }

    let is_tombstone = |state: &str| TOMBSTONE_STATES.contains(&state);

    let final_state = if is_tombstone(&kept.state) {
        kept.state.as_str()
    } else if is_tombstone(&lost.state) {
        conn.execute(
            "UPDATE messages SET
                 kind = CASE WHEN kind = 'undecryptable' OR ?3 = 'view_once'
                             THEN (SELECT kind FROM messages WHERE id = ?2) ELSE kind END,
                 state = (SELECT state FROM messages WHERE id = ?2),
                 revoked_ms = coalesce(revoked_ms, (SELECT revoked_ms FROM messages WHERE id = ?2)),
                 text = NULL, quoted_id = NULL, quoted_text = NULL,
                 media_mime = NULL, media_size = NULL, media_ref = NULL
             WHERE id = ?1",
            params![keep, loser, lost.state],
        )?;
        lost.state.as_str()
    } else if lost.state == STATE_PRESENT
        && (lost.edited_ms > kept.edited_ms || kept.state == STATE_UNDECRYPTABLE)
    {
        conn.execute(
            "UPDATE messages SET
                 (state, kind, text, quoted_id, quoted_text, media_mime, media_size, media_ref,
                  edited_ms) =
                 (SELECT state, kind, text, quoted_id, quoted_text, media_mime, media_size,
                         media_ref, edited_ms FROM messages WHERE id = ?2)
             WHERE id = ?1",
            params![keep, loser],
        )?;
        lost.state.as_str()
    } else {
        kept.state.as_str()
    };

    if let Some(expiry) = lost.expires_at
        && kept.expires_at.is_none_or(|current| expiry < current)
    {
        conn.execute(
            "UPDATE messages SET expires_at = ?2 WHERE id = ?1",
            params![keep, expiry],
        )?;
    }

    if is_tombstone(final_state) {
        events.purged.extend(take_media(conn, keep)?);
    }

    let undecryptable = |state: &str| i64::from(state == STATE_UNDECRYPTABLE);
    let removed =
        undecryptable(&kept.state) + undecryptable(&lost.state) - undecryptable(final_state);
    if removed > 0 {
        conn.execute(
            "UPDATE accounts SET undecryptable = max(undecryptable - ?2, 0) WHERE label = ?1",
            params![account, removed],
        )?;
    }

    conn.execute("DELETE FROM messages WHERE id = ?1", [loser])?;
    Ok(())
}

impl Store {
    /// Links a phone JID and LID, merging affected rows in one transaction. A
    /// repeated pair is a no-op, and so is a pair that conflicts with a mapping
    /// already recorded: the first mapping stands.
    pub fn learn_identity(
        &mut self,
        a: &AccountLabel,
        phone_jid: &str,
        lid: &str,
    ) -> Result<MergeReport, StoreError> {
        let phone = normalize_jid(phone_jid);
        let lid = normalize_jid(lid);
        if numeric_user(&phone, PN_SERVER).is_none() || numeric_user(&lid, LID_SERVER).is_none() {
            return Err(StoreError::InvalidState);
        }
        if !self.account_exists(a)? {
            return Err(StoreError::NotFound);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // This API takes no clock, so an appended event uses the database's.
        let now_ms: i64 = tx.query_row(
            "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
            [],
            |r| r.get(0),
        )?;
        let mut events = MergeEvents::default();
        let mut report = link(&tx, a.as_str(), &phone, &lid, now_ms, &mut events)?;
        report.latest_seq = events.latest();
        report.purged_media = std::mem::take(&mut events.purged);
        tx.commit()?;
        if !report.purged_media.is_empty() {
            checkpoint(&self.conn);
        }
        Ok(report)
    }

    /// Every known name for `jid`: plain JIDs plus phone digits, with device
    /// suffixes removed. Without a mapping that is only `jid` itself (and its
    /// digits for a phone JID). A value that isn't a JID has no aliases.
    pub fn aliases_for(&self, a: &AccountLabel, jid: &str) -> Result<Vec<String>, StoreError> {
        aliases_in(&self.conn, a.as_str(), jid)
    }
}

pub(crate) fn aliases_in(
    conn: &Connection,
    account: &str,
    jid: &str,
) -> Result<Vec<String>, StoreError> {
    if !jid.contains('@') {
        return Ok(Vec::new());
    }
    let bare = normalize_jid(jid);
    let mapped: Option<(Option<String>, Option<String>)> = conn
        .prepare_cached(
            "SELECT phone_jid, lid FROM identities
             WHERE account = ?1 AND (phone_jid = ?2 OR lid = ?2)",
        )?
        .query_row(params![account, bare], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;

    let mut aliases = vec![bare];
    if let Some((phone, lid)) = mapped {
        for linked in [phone, lid].into_iter().flatten() {
            if !aliases.contains(&linked) {
                aliases.push(linked);
            }
        }
    }
    let digits = aliases
        .iter()
        .find_map(|alias| numeric_user(alias, PN_SERVER))
        .map(str::to_owned);
    aliases.extend(digits);
    Ok(aliases)
}
