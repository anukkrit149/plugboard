use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};
use wa_domain::{
    AccountLabel, IncomingMessage, MediaMeta, MessageKind, Mutation, Origin, SessionInput,
};
use wa_store::{Paths, Store};

const PN: &str = "15551234567@s.whatsapp.net";
const LID: &str = "987654321@lid";
const DAY_MS: i64 = 86_400_000;

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn setup() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work(), None).unwrap();
    (dir, store)
}

fn db(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("home/app.db")).unwrap()
}

fn msg(id: &str) -> IncomingMessage {
    IncomingMessage {
        account: work(),
        chat: PN.to_owned(),
        chat_alt: None,
        sender: PN.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 1_000,
        from_me: false,
        is_group: false,
        display_name: None,
        kind: MessageKind::Text,
        text: Some(format!("needle{id}")),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    }
}

fn live(id: &str) -> SessionInput {
    SessionInput::Message(msg(id))
}

fn ephemeral(id: &str, ts_ms: i64, secs: u32) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        ts_ms,
        ephemeral_secs: Some(secs),
        ..msg(id)
    })
}

fn revoke(id: &str) -> Mutation {
    Mutation::Revoke {
        account: work(),
        chat: PN.to_owned(),
        sender: PN.to_owned(),
        target_id: id.to_owned(),
    }
}

fn edit(id: &str, text: &str) -> Mutation {
    Mutation::Edit {
        account: work(),
        chat: PN.to_owned(),
        sender: PN.to_owned(),
        target_id: id.to_owned(),
        text: text.to_owned(),
    }
}

fn state(dir: &tempfile::TempDir, id: &str) -> String {
    db(dir)
        .query_row("SELECT state FROM messages WHERE msg_id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

fn text(dir: &tempfile::TempDir, id: &str) -> Option<String> {
    db(dir)
        .query_row("SELECT text FROM messages WHERE msg_id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

fn expires(dir: &tempfile::TempDir, id: &str) -> Option<i64> {
    db(dir)
        .query_row(
            "SELECT expires_at FROM messages WHERE msg_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

fn rowid(dir: &tempfile::TempDir, id: &str) -> i64 {
    db(dir)
        .query_row("SELECT id FROM messages WHERE msg_id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

fn fts(dir: &tempfile::TempDir, word: &str) -> i64 {
    db(dir)
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?1",
            [word],
            |r| r.get(0),
        )
        .unwrap()
}

fn event_types(dir: &tempfile::TempDir) -> Vec<String> {
    let conn = db(dir);
    let mut stmt = conn
        .prepare("SELECT type FROM events ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn with_media(s: &mut Store, dir: &tempfile::TempDir, id: &str, file: &str) -> PathBuf {
    let path = dir.path().join(file);
    let grant = match s.grant_for_project(file).unwrap() {
        Some(grant) => grant,
        None => s.create_grant(file, &[work()], false).unwrap().0,
    };
    s.record_media_file(rowid(dir, id), grant.id, &path, 1)
        .unwrap();
    path
}

#[test]
fn revoke_purges_text_fts_media_quotes_and_emits_update() {
    let (dir, mut s) = setup();
    let input = SessionInput::Message(IncomingMessage {
        media: Some(MediaMeta {
            mime: "image/jpeg".into(),
            size: 3,
            media_ref: vec![1, 2, 3],
        }),
        ..msg("m1")
    });
    s.ingest_batch(&[input, live("m2")], 1).unwrap();
    let conn = db(&dir);
    conn.execute(
        "UPDATE messages SET quoted_id = 'm1', quoted_text = 'needlem1' WHERE msg_id = 'm2'",
        [],
    )
    .unwrap();
    drop(conn);

    let outcome = s.apply_mutation(&revoke("m1"), 2).unwrap();

    assert_eq!(state(&dir, "m1"), "revoked");
    assert_eq!(text(&dir, "m1"), None);
    assert_eq!(fts(&dir, "needlem1"), 0);
    let (media, quoted): (Option<Vec<u8>>, Option<String>) = db(&dir)
        .query_row(
            "SELECT (SELECT media_ref FROM messages WHERE msg_id = 'm1'),
                    (SELECT quoted_text FROM messages WHERE msg_id = 'm2')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((media, quoted), (None, None));
    assert!(outcome.seq.is_some());
    assert_eq!(
        event_types(&dir),
        ["message.received", "message.received", "message.updated"]
    );
}

#[test]
fn revoke_is_idempotent() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.apply_mutation(&revoke("m1"), 2).unwrap();
    let again = s.apply_mutation(&revoke("m1"), 3).unwrap();
    assert_eq!(again.seq, None);
    assert_eq!(event_types(&dir).len(), 2);
}

#[test]
fn revoke_before_original_blocks_later_insert() {
    let (dir, mut s) = setup();
    s.apply_mutation(&revoke("m1"), 1).unwrap();
    let outcome = s.ingest_batch(&[live("m1")], 2).unwrap();
    assert!(outcome.inserted.is_empty());
    assert_eq!(state(&dir, "m1"), "revoked");
    assert_eq!(text(&dir, "m1"), None);
    assert_eq!(fts(&dir, "needlem1"), 0);
}

#[test]
fn revoke_through_linked_identity_reaches_the_message() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    let by_lid = Mutation::Revoke {
        account: work(),
        chat: LID.to_owned(),
        sender: LID.to_owned(),
        target_id: "m1".to_owned(),
    };
    s.apply_mutation(&by_lid, 2).unwrap();
    assert_eq!(state(&dir, "m1"), "revoked");
}

#[test]
fn revoke_of_placeholder_clears_undecryptable_count() {
    let (dir, mut s) = setup();
    let placeholder = SessionInput::Message(IncomingMessage {
        kind: MessageKind::Undecryptable,
        text: None,
        ..msg("m1")
    });
    s.ingest_batch(&[placeholder], 1).unwrap();
    s.apply_mutation(&revoke("m1"), 2).unwrap();
    assert_eq!(state(&dir, "m1"), "revoked");
    assert_eq!(s.list_accounts().unwrap()[0].undecryptable, 0);
}

#[test]
fn revoke_returns_every_downloaded_media_path() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let a = with_media(&mut s, &dir, "m1", "a.bin");
    let b = with_media(&mut s, &dir, "m1", "b.bin");
    let mut got = s.apply_mutation(&revoke("m1"), 2).unwrap().purged_media;
    got.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(got, want);
    let left: i64 = db(&dir)
        .query_row("SELECT count(*) FROM media_files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn media_cannot_be_recorded_for_a_tombstone() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let id = rowid(&dir, "m1");
    let grant = s.create_grant("/p", &[work()], false).unwrap().0;
    s.apply_mutation(&revoke("m1"), 2).unwrap();
    assert!(
        s.record_media_file(id, grant.id, Path::new("/tmp/x"), 3)
            .is_err()
    );
}

#[test]
fn edit_replaces_text_and_index() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let outcome = s.apply_mutation(&edit("m1", "replacement"), 2).unwrap();
    assert!(outcome.seq.is_some());
    assert_eq!(text(&dir, "m1").as_deref(), Some("replacement"));
    assert_eq!(fts(&dir, "needlem1"), 0);
    assert_eq!(fts(&dir, "replacement"), 1);
    assert_eq!(event_types(&dir), ["message.received", "message.updated"]);
}

#[test]
fn replayed_edit_emits_nothing() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.apply_mutation(&edit("m1", "replacement"), 2).unwrap();
    assert_eq!(
        s.apply_mutation(&edit("m1", "replacement"), 3).unwrap().seq,
        None
    );
    assert_eq!(event_types(&dir).len(), 2);
}

#[test]
fn edit_never_restores_a_tombstone() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.apply_mutation(&revoke("m1"), 2).unwrap();
    s.apply_mutation(&edit("m1", "back"), 3).unwrap();
    assert_eq!(text(&dir, "m1"), None);
    assert_eq!(fts(&dir, "back"), 0);
}

#[test]
fn expiry_uses_message_timestamp_plus_timer() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[ephemeral("m1", 5_000, 10)], 6_000)
        .unwrap();
    assert_eq!(expires(&dir, "m1"), Some(15_000));
}

#[test]
fn redelivery_never_clears_existing_expiry() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[ephemeral("m1", 5_000, 10)], 6_000)
        .unwrap();
    let replay = SessionInput::Message(IncomingMessage {
        ts_ms: 5_000,
        ..msg("m1")
    });
    s.ingest_batch(&[replay], 7_000).unwrap();
    assert_eq!(expires(&dir, "m1"), Some(15_000));
}

#[test]
fn missing_timer_uses_last_known_chat_timer() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.apply_mutation(
        &Mutation::ChatTimer {
            account: work(),
            chat: PN.to_owned(),
            secs: Some(86_400),
        },
        2,
    )
    .unwrap();
    let replayed = SessionInput::Message(IncomingMessage {
        ts_ms: 3_000,
        origin: Origin::Offline,
        ..msg("m2")
    });
    s.ingest_batch(&[replayed], 4_000).unwrap();
    assert_eq!(expires(&dir, "m2"), Some(3_000 + DAY_MS));
}

#[test]
fn chat_timer_mutation_sets_and_clears_the_timer() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let set = Mutation::ChatTimer {
        account: work(),
        chat: PN.to_owned(),
        secs: Some(604_800),
    };
    s.apply_mutation(&set, 2).unwrap();
    let timed = SessionInput::Message(IncomingMessage {
        ts_ms: 3_000,
        origin: Origin::Offline,
        ..msg("m2")
    });
    s.ingest_batch(&[timed], 4_000).unwrap();
    assert_eq!(expires(&dir, "m2"), Some(3_000 + 7 * DAY_MS));

    let clear = Mutation::ChatTimer {
        account: work(),
        chat: PN.to_owned(),
        secs: None,
    };
    s.apply_mutation(&clear, 5_000).unwrap();
    let plain = SessionInput::Message(IncomingMessage {
        ts_ms: 6_000,
        origin: Origin::Offline,
        ..msg("m3")
    });
    s.ingest_batch(&[plain], 7_000).unwrap();
    assert_eq!(expires(&dir, "m3"), None);
}

#[test]
fn expired_during_downtime_does_not_reappear() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[ephemeral("m1", 1_000, 10)], 1_000)
        .unwrap();
    s.sweep(20_000).unwrap();
    assert_eq!(
        s.ingest_batch(&[ephemeral("m1", 1_000, 10)], 21_000)
            .unwrap()
            .inserted
            .len(),
        0
    );
    assert_eq!(state(&dir, "m1"), "expired");
    assert_eq!(text(&dir, "m1"), None);
    assert_eq!(fts(&dir, "needlem1"), 0);
}

#[test]
fn first_seen_already_expired_is_tombstoned() {
    let (dir, mut s) = setup();
    let outcome = s
        .ingest_batch(&[ephemeral("m1", 1_000, 10)], 50_000)
        .unwrap();
    assert!(outcome.inserted.is_empty());
    assert_eq!(state(&dir, "m1"), "expired");
    assert_eq!(text(&dir, "m1"), None);
    assert_eq!(fts(&dir, "needlem1"), 0);
    assert!(event_types(&dir).is_empty());
}

#[test]
fn expired_placeholder_is_not_filled_by_late_retry() {
    let (dir, mut s) = setup();
    let placeholder = SessionInput::Message(IncomingMessage {
        kind: MessageKind::Undecryptable,
        text: None,
        ts_ms: 1_000,
        ephemeral_secs: Some(10),
        ..msg("m1")
    });
    s.ingest_batch(&[placeholder], 2_000).unwrap();
    s.ingest_batch(&[ephemeral("m1", 1_000, 10)], 50_000)
        .unwrap();
    assert_eq!(text(&dir, "m1"), None);
}

#[test]
fn sweep_returns_media_of_expired_messages() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[ephemeral("m1", 1_000, 10)], 2_000)
        .unwrap();
    let path = with_media(&mut s, &dir, "m1", "a.bin");
    let report = s.sweep(20_000).unwrap();
    assert_eq!(report.expired, 1);
    assert_eq!(report.media_paths, [path]);
}

#[test]
fn pending_event_shows_tombstone_after_purge() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.apply_mutation(&revoke("m1"), 2).unwrap();
    let (event_state, event_text): (String, Option<String>) = db(&dir)
        .query_row(
            "SELECT m.state, m.text FROM events e JOIN messages m ON m.id = e.message_id
             ORDER BY e.seq LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((event_state.as_str(), event_text), ("revoked", None));
}

#[test]
fn retention_removes_old_events_audit_and_media() {
    let (dir, mut s) = setup();
    let now = 400 * DAY_MS;
    s.ingest_batch(&[live("m1"), live("m2")], now - 31 * DAY_MS)
        .unwrap();
    s.ingest_batch(&[live("m3")], now - 29 * DAY_MS).unwrap();
    let grant = s.create_grant("/p", &[work()], false).unwrap().0;
    let old_file = dir.path().join("old.bin");
    let new_file = dir.path().join("new.bin");
    s.record_media_file(rowid(&dir, "m1"), grant.id, &old_file, now - 8 * DAY_MS)
        .unwrap();
    s.record_media_file(rowid(&dir, "m1"), grant.id, &new_file, now - 6 * DAY_MS)
        .unwrap();
    let conn = db(&dir);
    for (age, id) in [(366, 1), (364, 2)] {
        conn.execute(
            "INSERT INTO audit_log (id, ts_ms, action, outcome) VALUES (?1, ?2, 'x', 'ok')",
            params![id, now - age * DAY_MS],
        )
        .unwrap();
    }
    for (id, state, age) in [(1, "sent", 31), (2, "sent", 29), (3, "pending", 31)] {
        conn.execute(
            "INSERT INTO outbox (id, account, chat, state, grant_id, updated_ms)
             VALUES (?1, 'work', ?2, ?3, ?4, ?5)",
            params![id, PN, state, grant.id, now - age * DAY_MS],
        )
        .unwrap();
    }
    drop(conn);

    let report = s.sweep(now).unwrap();

    assert_eq!(report.events_removed, 2);
    assert_eq!(report.audit_removed, 1);
    assert_eq!(report.media_paths, [old_file]);
    let conn = db(&dir);
    let left = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(left("SELECT count(*) FROM events"), 1);
    assert_eq!(left("SELECT count(*) FROM audit_log"), 1);
    assert_eq!(left("SELECT count(*) FROM media_files"), 1);
    assert_eq!(left("SELECT count(*) FROM outbox WHERE id = 1"), 0);
    assert_eq!(left("SELECT count(*) FROM outbox WHERE id IN (2, 3)"), 2);
}

#[test]
fn merge_into_tombstone_returns_media_for_deletion() {
    let (dir, mut s) = setup();
    let lid_copy = SessionInput::Message(IncomingMessage {
        chat: LID.to_owned(),
        sender: LID.to_owned(),
        ..msg("m1")
    });
    s.ingest_batch(&[lid_copy, live("m1")], 1).unwrap();
    let conn = db(&dir);
    let phone_row: i64 = conn
        .query_row(
            "SELECT id FROM messages WHERE msg_id = 'm1' AND canonical_chat = ?1",
            [PN],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE messages SET state = 'revoked', text = NULL WHERE id = ?1",
        [phone_row],
    )
    .unwrap();
    let lid_row: i64 = conn
        .query_row(
            "SELECT id FROM messages WHERE msg_id = 'm1' AND canonical_chat = ?1",
            [LID],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    let grant = s.create_grant("/p", &[work()], false).unwrap().0;
    let file = dir.path().join("a.bin");
    s.record_media_file(lid_row, grant.id, &file, 1).unwrap();

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(report.purged_media, [file]);
}

#[test]
fn relocate_media_rewrites_only_paths_under_the_old_folder() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1"), live("m2"), live("m3")], 1_000)
        .unwrap();
    let grant = s.create_grant("/p", &[work()], false).unwrap().0;
    let old = Path::new("/Users/é/Library/Caches/wa-mcp");
    let new = Path::new("/Users/é/Library/Caches/plugboard");
    let files = [
        (rowid(&dir, "m1"), old.join("grants/1/a.jpg")),
        // Shares the prefix as text but is a different folder.
        (
            rowid(&dir, "m2"),
            PathBuf::from("/Users/é/Library/Caches/wa-mcp2/b.jpg"),
        ),
        (rowid(&dir, "m3"), PathBuf::from("/elsewhere/c.jpg")),
    ];
    for (row, path) in &files {
        s.record_media_file(*row, grant.id, path, 1).unwrap();
    }
    assert_eq!(s.relocate_media(old, new).unwrap(), 1);
    let mut paths = s.all_media_paths().unwrap();
    paths.sort();
    assert_eq!(
        paths,
        [
            PathBuf::from("/Users/é/Library/Caches/plugboard/grants/1/a.jpg"),
            PathBuf::from("/Users/é/Library/Caches/wa-mcp2/b.jpg"),
            PathBuf::from("/elsewhere/c.jpg"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
    );
    // Running it again changes nothing.
    assert_eq!(s.relocate_media(old, new).unwrap(), 0);
}
