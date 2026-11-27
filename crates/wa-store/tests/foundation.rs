use rusqlite::Connection;
use rusqlite::types::ValueRef;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use wa_domain::{
    AccountDescription, AccountLabel, AccountStatus, ChatAlias, ChatRef, IncomingMessage,
    MessageKind, Origin, SendMode, Seq, SessionInput,
};
use wa_store::{AuditEntry, Paths, Store, StoreError, StoreHandle};

fn plain_sha256(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

fn work() -> AccountLabel {
    label("work")
}

fn personal() -> AccountLabel {
    label("personal")
}

fn chat(s: &str) -> ChatRef {
    ChatRef::parse(s).unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn open_store(dir: &tempfile::TempDir) -> Store {
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    Store::open(&paths.app_db).unwrap()
}

fn store_with(labels: &[&str]) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open_store(&dir);
    for l in labels {
        store.add_account(&label(l), None).unwrap();
    }
    (dir, store)
}

/// Every cell of every row in `table`, as one string, read through a second connection.
fn dump_table(dir: &tempfile::TempDir, table: &str) -> String {
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let cols = stmt.column_count();
    let mut rows = stmt.query([]).unwrap();
    let mut out = String::new();
    while let Some(row) = rows.next().unwrap() {
        for i in 0..cols {
            match row.get_ref(i).unwrap() {
                ValueRef::Null => {}
                ValueRef::Integer(n) => out.push_str(&n.to_string()),
                ValueRef::Real(f) => out.push_str(&f.to_string()),
                ValueRef::Text(t) => out.push_str(&String::from_utf8_lossy(t)),
                ValueRef::Blob(b) => out.push_str(&String::from_utf8_lossy(b)),
            }
            out.push('|');
        }
        out.push('\n');
    }
    out
}

fn count(dir: &tempfile::TempDir, sql: &str) -> i64 {
    Connection::open(dir.path().join("home/app.db"))
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

// ---- accounts ----

#[test]
fn fifth_account_is_refused() {
    let (dir, mut store) = store_with(&["a1", "a2", "a3", "a4"]);
    assert_eq!(
        store.add_account(&label("a5"), None),
        Err(StoreError::TooManyAccounts)
    );
    assert_eq!(store.list_accounts().unwrap().len(), 4);
    assert_eq!(count(&dir, "SELECT count(*) FROM accounts"), 4);
}

#[test]
fn database_also_refuses_a_fifth_account() {
    let (dir, _store) = store_with(&["a1", "a2", "a3", "a4"]);
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    assert!(
        conn.execute("INSERT INTO accounts (label) VALUES ('a5')", [])
            .is_err()
    );
}

#[test]
fn existing_label_is_an_error_and_is_not_overwritten() {
    let (_dir, mut store) = store_with(&[]);
    store.add_account(&work(), Some("15551230000")).unwrap();
    assert_eq!(
        store.add_account(&work(), Some("15559999999")),
        Err(StoreError::InvalidState)
    );
    let rows = store.list_accounts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phone.as_deref(), Some("15551230000"));
}

#[test]
fn new_account_defaults_to_approve_and_empty_allowlist() {
    let (_dir, store) = store_with(&["work"]);
    assert_eq!(store.send_mode(&work()).unwrap(), SendMode::Approve);
    assert!(
        !store
            .is_allowlisted(&work(), "15551234567@s.whatsapp.net")
            .unwrap()
    );
    let row = &store.list_accounts().unwrap()[0];
    assert_eq!(row.status, AccountStatus::Unlinked);
    assert_eq!(row.undecryptable, 0);
    assert_eq!(row.last_connected_ms, None);
}

#[test]
fn set_account_status_updates_row_and_appends_event() {
    let (dir, mut store) = store_with(&["work"]);
    let s1 = store
        .set_account_status(&work(), &AccountStatus::Connected, 1_000)
        .unwrap();
    let s2 = store
        .set_account_status(&work(), &AccountStatus::TempBanned { until_ms: 99 }, 2_000)
        .unwrap();
    assert!(s2 > s1);
    assert!(s1 > Seq(0));
    let row = &store.list_accounts().unwrap()[0];
    assert_eq!(row.status, AccountStatus::TempBanned { until_ms: 99 });
    assert_eq!(row.last_connected_ms, Some(1_000));
    assert_eq!(
        count(
            &dir,
            "SELECT count(*) FROM events WHERE type = 'account.status_changed' AND account = 'work'"
        ),
        2
    );
    assert_eq!(
        count(
            &dir,
            &format!("SELECT ts_ms FROM events WHERE seq = {}", s2.0)
        ),
        2_000
    );
}

#[test]
fn set_status_on_unknown_account_writes_no_event() {
    let (dir, mut store) = store_with(&["work"]);
    assert_eq!(
        store.set_account_status(&personal(), &AccountStatus::Connected, 1),
        Err(StoreError::NotFound)
    );
    assert_eq!(count(&dir, "SELECT count(*) FROM events"), 0);
}

#[test]
fn account_row_debug_redacts_phone() {
    let (_dir, mut store) = store_with(&[]);
    store.add_account(&work(), Some("15551230000")).unwrap();
    let dbg = format!("{:?}", store.list_accounts().unwrap());
    assert!(!dbg.contains("15551230000"));
    assert!(dbg.contains("redacted"));
}

// ---- files, schema, pragmas ----

#[test]
fn files_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work(), None).unwrap(); // forces -wal/-shm into existence
    assert_eq!(mode(&paths.root), 0o700);
    assert_eq!(mode(&paths.accounts), 0o700);
    assert_eq!(mode(&paths.media_root), 0o700);
    assert_eq!(mode(&paths.logs), 0o700);
    assert_eq!(mode(paths.socket.parent().unwrap()), 0o700);
    assert_eq!(mode(&paths.app_db), 0o600);
    for suffix in ["-wal", "-shm"] {
        let mut p = paths.app_db.as_os_str().to_owned();
        p.push(suffix);
        let p = std::path::PathBuf::from(p);
        assert!(p.exists(), "{suffix} should exist while the store is open");
        assert_eq!(mode(&p), 0o600, "{suffix}");
    }
    // Test roots never get Spotlight or Time Machine side effects.
}

#[test]
fn ensure_tightens_existing_loose_modes() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    std::fs::create_dir_all(&paths.root).unwrap();
    std::fs::set_permissions(&paths.root, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&paths.app_db, b"").unwrap();
    std::fs::set_permissions(&paths.app_db, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&paths.config, b"").unwrap();
    std::fs::set_permissions(&paths.config, std::fs::Permissions::from_mode(0o666)).unwrap();
    paths.ensure().unwrap();
    assert_eq!(mode(&paths.root), 0o700);
    assert_eq!(mode(&paths.app_db), 0o600);
    assert_eq!(mode(&paths.config), 0o600);
}

#[test]
fn open_tightens_an_existing_loose_database() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    std::fs::set_permissions(&paths.app_db, std::fs::Permissions::from_mode(0o666)).unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    assert_eq!(mode(&paths.app_db), 0o600);
}

#[test]
fn created_times_are_recorded_by_default() {
    let (dir, mut store) = store_with(&["work"]);
    store.create_grant("/p", &[work()], false).unwrap();
    assert!(count(&dir, "SELECT created_ms FROM grants") > 1_700_000_000_000);
    assert!(count(&dir, "SELECT created_ms FROM accounts") > 1_700_000_000_000);
}

#[test]
fn store_handle_is_cloneable() {
    fn assert_clone<T: Clone>() {}
    assert_clone::<StoreHandle>();
}

#[test]
fn ensure_refuses_a_symlinked_root() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    let link = dir.path().join("home");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(Paths::under(&link).ensure(), Err(StoreError::InvalidState));
}

#[test]
fn path_helpers_stay_inside_their_roots() {
    let p = Paths::under("/tmp/wa-test-root-not-created");
    assert_eq!(
        p.protocol_db(&work()),
        Path::new("/tmp/wa-test-root-not-created/accounts/work/protocol.db")
    );
    assert!(p.grant_media(7).starts_with(&p.media_root));
    assert!(p.grant_media(7).ends_with("7"));
}

#[test]
fn every_spec_table_exists_and_migrations_are_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    drop(Store::open(&paths.app_db).unwrap()); // second open must not re-run 001
    let conn = Connection::open(&paths.app_db).unwrap();
    for table in [
        "accounts",
        "chats",
        "contacts",
        "identities",
        "messages",
        "messages_fts",
        "events",
        "subscriptions",
        "grants",
        "policies",
        "outbox",
        "audit_log",
        // 002: index for per-account counts
        "messages_account_ts",
        // 004: chat aliases
        "chat_aliases",
    ] {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{table}");
    }
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 4);
}

#[test]
fn a_version_one_database_upgrades_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    // Roll back to what a v1 build left behind.
    Connection::open(&paths.app_db)
        .unwrap()
        .execute_batch(
            "DROP TABLE chat_aliases;
             DROP INDEX messages_account_ts;
             ALTER TABLE accounts DROP COLUMN description;
             PRAGMA user_version = 1;",
        )
        .unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    let conn = Connection::open(&paths.app_db).unwrap();
    let index: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'messages_account_ts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!((index, version), (1, 4));
}

#[test]
fn a_version_two_database_keeps_its_accounts_and_gains_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let work = AccountLabel::parse("work").unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work, Some("15551234567")).unwrap();
    drop(store);
    // Roll back to what a v2 build left behind.
    Connection::open(&paths.app_db)
        .unwrap()
        .execute_batch(
            "DROP TABLE chat_aliases;
             ALTER TABLE accounts DROP COLUMN description;
             PRAGMA user_version = 2;",
        )
        .unwrap();

    let mut store = Store::open(&paths.app_db).unwrap();
    let rows = store.list_accounts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phone.as_deref(), Some("15551234567"));
    assert_eq!(rows[0].description, None);
    let text = AccountDescription::parse("Sales line").unwrap();
    store.set_account_description(&work, Some(&text)).unwrap();
    assert_eq!(
        store.list_accounts().unwrap()[0].description.as_deref(),
        Some("Sales line")
    );
}

fn seen_chat(account: &AccountLabel, chat: &str, id: &str) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: account.clone(),
        chat: chat.to_owned(),
        chat_alt: None,
        sender: chat.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 1,
        from_me: false,
        is_group: false,
        display_name: None,
        kind: MessageKind::Text,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::History,
        ephemeral_secs: None,
    })
}

#[test]
fn a_version_three_database_keeps_its_data_and_gains_chat_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let work = AccountLabel::parse("work").unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work, Some("15551234567")).unwrap();
    let note = AccountDescription::parse("Sales line").unwrap();
    store.set_account_description(&work, Some(&note)).unwrap();
    store
        .ingest_batch(&[seen_chat(&work, "15550001111@s.whatsapp.net", "m1")], 1)
        .unwrap();
    store.allowlist_add(&work, &chat("15550001111")).unwrap();
    drop(store);
    // Roll back to what a v3 build left behind.
    Connection::open(&paths.app_db)
        .unwrap()
        .execute_batch("DROP TABLE chat_aliases; PRAGMA user_version = 3;")
        .unwrap();

    let mut store = Store::open(&paths.app_db).unwrap();
    let rows = store.list_accounts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phone.as_deref(), Some("15551234567"));
    assert_eq!(rows[0].description.as_deref(), Some("Sales line"));
    assert!(
        store
            .is_allowlisted(&work, "15550001111@s.whatsapp.net")
            .unwrap()
    );
    assert!(store.list_chat_aliases(None).unwrap().is_empty());
    let lead = ChatAlias::parse("lead").unwrap();
    let row = store
        .add_chat_alias(&work, &lead, &chat("15550001111"), 5)
        .unwrap();
    assert_eq!(row.chat, "15550001111@s.whatsapp.net");
    assert_eq!(
        store.resolve_chat_alias(&work, &lead).unwrap().as_deref(),
        Some("15550001111@s.whatsapp.net")
    );
    let version: i64 = Connection::open(&paths.app_db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 4);
}

#[test]
fn a_merge_keeps_one_alias_when_both_sides_had_one() {
    let (_dir, mut store) = store_with(&["work"]);
    let phone = "15557654321@s.whatsapp.net";
    let lid = "99887766554433@lid";
    store
        .ingest_batch(
            &[seen_chat(&work(), phone, "p"), seen_chat(&work(), lid, "l")],
            1,
        )
        .unwrap();
    for (alias, target) in [("by-number", phone), ("by-lid", lid)] {
        store
            .add_chat_alias(&work(), &ChatAlias::parse(alias).unwrap(), &chat(target), 1)
            .unwrap();
    }
    store.learn_identity(&work(), phone, lid).unwrap();
    let left: Vec<(String, String)> = store
        .list_chat_aliases(Some(&work()))
        .unwrap()
        .into_iter()
        .map(|row| (row.alias.as_str().to_owned(), row.chat))
        .collect();
    assert_eq!(left, [("by-number".to_owned(), phone.to_owned())]);
}

#[test]
fn unresolved_aliases_never_reach_the_allowlist_or_queries() {
    let (_dir, mut store) = store_with(&["work"]);
    let alias = chat("work/lead");
    assert_eq!(
        store.allowlist_add(&work(), &alias),
        Err(StoreError::InvalidState)
    );
    assert_eq!(
        store.allowlist_remove(&work(), &alias),
        Err(StoreError::InvalidState)
    );
    assert_eq!(
        store.resolve_chat(&work(), &alias),
        Err(StoreError::InvalidState)
    );
}

#[test]
fn the_database_refuses_an_oversized_description() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store
        .add_account(&AccountLabel::parse("work").unwrap(), None)
        .unwrap();
    drop(store);
    let conn = Connection::open(&paths.app_db).unwrap();
    for bad in ["", &"a".repeat(281)] {
        assert!(
            conn.execute(
                "UPDATE accounts SET description = ?1 WHERE label = 'work'",
                [bad]
            )
            .is_err(),
            "{} characters",
            bad.len()
        );
    }
}

#[test]
fn newer_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    drop(Store::open(&paths.app_db).unwrap());
    Connection::open(&paths.app_db)
        .unwrap()
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    assert!(matches!(
        Store::open(&paths.app_db),
        Err(StoreError::InvalidState)
    ));
}

#[test]
fn fts_index_tracks_message_text() {
    let (dir, store) = store_with(&["work"]);
    drop(store);
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    conn.execute_batch(
        "INSERT INTO messages (account, canonical_chat, canonical_sender, msg_id, wire_chat,
            wire_sender, ts_ms, kind, text, origin)
         VALUES ('work','c','s','m1','c','s',1,'text','hello needle','live');",
    )
    .unwrap();
    let hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'needle'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hits, 1);
    conn.execute_batch("UPDATE messages SET text = NULL")
        .unwrap();
    let hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'needle'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hits, 0);
}

#[test]
fn event_seq_is_never_reused() {
    let (dir, mut store) = store_with(&["work"]);
    let s1 = store
        .set_account_status(&work(), &AccountStatus::Connecting, 1)
        .unwrap();
    Connection::open(dir.path().join("home/app.db"))
        .unwrap()
        .execute("DELETE FROM events", [])
        .unwrap();
    let s2 = store
        .set_account_status(&work(), &AccountStatus::Connected, 2)
        .unwrap();
    assert!(s2 > s1);
}

// ---- grants ----

#[test]
fn grant_token_is_hashed_and_revocable() {
    let (dir, mut store) = store_with(&["work"]);
    let (grant, token) = store.create_grant("/p", &[work()], false).unwrap();
    assert_eq!(token.len(), 64);
    assert!(!dump_table(&dir, "grants").contains(&token));
    assert!(dump_table(&dir, "grants").contains(&plain_sha256(&token)));
    assert_eq!(store.resolve_grant(&token).unwrap(), Some(grant.clone()));
    assert_eq!(store.grant_for_project("/p").unwrap(), Some(grant));
    assert!(store.revoke_grant("/p", 1).unwrap());
    assert_eq!(store.resolve_grant(&token).unwrap(), None);
    assert_eq!(store.grant_for_project("/p").unwrap(), None);
    assert!(!store.revoke_grant("/p", 2).unwrap());
}

#[test]
fn tokens_are_unique_and_garbage_resolves_to_none() {
    let (_dir, mut store) = store_with(&["work"]);
    let (_, t1) = store.create_grant("/a", &[work()], false).unwrap();
    let (_, t2) = store.create_grant("/b", &[work()], true).unwrap();
    assert_ne!(t1, t2);
    for bad in [
        "",
        "x",
        &"0".repeat(64),
        &t1.to_uppercase(),
        &format!("{t1}0"),
    ] {
        assert_eq!(store.resolve_grant(bad).unwrap(), None, "{bad}");
    }
}

#[test]
fn grant_keeps_account_order_and_send_flag() {
    let (_dir, mut store) = store_with(&["work", "personal"]);
    let (grant, token) = store
        .create_grant("/p", &[personal(), work()], true)
        .unwrap();
    assert_eq!(grant.accounts, vec![personal(), work()]);
    assert!(grant.can_send);
    assert_eq!(store.resolve_grant(&token).unwrap().unwrap(), grant);
}

#[test]
fn grant_rejects_unknown_accounts_and_duplicate_active_projects() {
    let (_dir, mut store) = store_with(&["work"]);
    assert_eq!(
        store.create_grant("/p", &[personal()], false),
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store.create_grant("/p", &[], false),
        Err(StoreError::InvalidState)
    );
    let (_, old) = store.create_grant("/p", &[work()], false).unwrap();
    assert_eq!(
        store.create_grant("/p", &[work()], true),
        Err(StoreError::InvalidState)
    );
    // The refused call must not have widened or replaced the existing grant.
    assert!(!store.resolve_grant(&old).unwrap().unwrap().can_send);
    // After revocation the project can be granted again, with a new token.
    assert!(store.revoke_grant("/p", 5).unwrap());
    let (_, new) = store.create_grant("/p", &[work()], false).unwrap();
    assert_ne!(old, new);
    assert_eq!(store.resolve_grant(&old).unwrap(), None);
    assert!(store.resolve_grant(&new).unwrap().is_some());
}

// ---- policy ----

#[test]
fn send_mode_round_trips_and_unknown_account_is_not_found() {
    let (_dir, mut store) = store_with(&["work"]);
    for m in [SendMode::Allowlist, SendMode::Off, SendMode::Approve] {
        store.set_send_mode(&work(), m).unwrap();
        assert_eq!(store.send_mode(&work()).unwrap(), m);
    }
    assert_eq!(store.send_mode(&personal()), Err(StoreError::NotFound));
    assert_eq!(
        store.set_send_mode(&personal(), SendMode::Off),
        Err(StoreError::NotFound)
    );
}

#[test]
fn allowlist_matches_known_identity_only() {
    let (_dir, mut store) = store_with(&["work", "personal"]);
    store
        .allowlist_add(&work(), &chat("+1 555 123 4567"))
        .unwrap();
    store
        .allowlist_add(&work(), &chat("120363000000@g.us"))
        .unwrap();

    // phone entry matches its phone JID, with or without a device suffix
    assert!(
        store
            .is_allowlisted(&work(), "15551234567@s.whatsapp.net")
            .unwrap()
    );
    assert!(
        store
            .is_allowlisted(&work(), "15551234567:12@s.whatsapp.net")
            .unwrap()
    );
    // group JID matches exactly
    assert!(store.is_allowlisted(&work(), "120363000000@g.us").unwrap());

    // unknown LID fails closed, even one that reuses the digits
    assert!(!store.is_allowlisted(&work(), "15551234567@lid").unwrap());
    assert!(!store.is_allowlisted(&work(), "99999999999999@lid").unwrap());
    // near misses
    assert!(
        !store
            .is_allowlisted(&work(), "1555123456@s.whatsapp.net")
            .unwrap()
    );
    assert!(
        !store
            .is_allowlisted(&work(), "155512345678@s.whatsapp.net")
            .unwrap()
    );
    assert!(!store.is_allowlisted(&work(), "15551234567").unwrap());
    assert!(!store.is_allowlisted(&work(), "15551234567@g.us").unwrap());
    assert!(
        !store
            .is_allowlisted(&work(), "120363000000:3@g.us")
            .unwrap()
    );
    assert!(!store.is_allowlisted(&work(), "").unwrap());
    // entries are per account
    assert!(
        !store
            .is_allowlisted(&personal(), "15551234567@s.whatsapp.net")
            .unwrap()
    );
    // unknown account fails closed instead of erroring
    assert!(
        !store
            .is_allowlisted(&label("ghost"), "15551234567@s.whatsapp.net")
            .unwrap()
    );
}

#[test]
fn allowlist_jid_entry_for_a_lid_matches_that_lid_exactly() {
    let (_dir, mut store) = store_with(&["work"]);
    store.allowlist_add(&work(), &chat("777@lid")).unwrap();
    assert!(store.is_allowlisted(&work(), "777@lid").unwrap());
    assert!(!store.is_allowlisted(&work(), "778@lid").unwrap());
    assert!(!store.is_allowlisted(&work(), "777@s.whatsapp.net").unwrap());
}

#[test]
fn allowlist_add_is_idempotent_and_remove_reports_presence() {
    let (_dir, mut store) = store_with(&["work"]);
    let c = chat("15551234567");
    store.allowlist_add(&work(), &c).unwrap();
    store.allowlist_add(&work(), &c).unwrap();
    assert!(store.allowlist_remove(&work(), &c).unwrap());
    assert!(!store.allowlist_remove(&work(), &c).unwrap());
    assert!(
        !store
            .is_allowlisted(&work(), "15551234567@s.whatsapp.net")
            .unwrap()
    );
    assert_eq!(
        store.allowlist_add(&personal(), &c),
        Err(StoreError::NotFound)
    );
}

// ---- audit ----

fn entry(chat_hash: Option<String>, text_hash: Option<String>) -> AuditEntry {
    AuditEntry {
        ts_ms: 5,
        action: "send.denied".to_owned(),
        account: Some(work()),
        grant_id: Some(1),
        chat_hash,
        text_hash,
        outcome: "denied".to_owned(),
    }
}

#[test]
fn audit_never_stores_plaintext() {
    let (dir, mut store) = store_with(&["work"]);
    let seeded_text = "the launch code is swordfish";
    let seeded_chat = "15551234567@s.whatsapp.net";
    store
        .audit(entry(
            Some(store.audit_hash(seeded_chat).unwrap()),
            Some(store.audit_hash(seeded_text).unwrap()),
        ))
        .unwrap();
    let chat_hash = store.audit_hash(seeded_chat).unwrap();
    let text_hash = store.audit_hash(seeded_text).unwrap();
    let salt_hex: String = {
        let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
        let salt: Vec<u8> = conn
            .query_row("SELECT value FROM meta WHERE key = 'audit_salt'", [], |r| {
                r.get(0)
            })
            .unwrap();
        salt.iter().map(|b| format!("{b:02x}")).collect()
    };
    let dump = dump_table(&dir, "audit_log");
    assert!(!dump.contains("swordfish"));
    assert!(!dump.contains("15551234567"));
    assert!(!dump.contains(&salt_hex));
    assert!(dump.contains(&text_hash));
    assert!(dump.contains(&chat_hash));
}

#[test]
fn audit_rejects_plaintext_in_any_string_field() {
    let (dir, mut store) = store_with(&["work"]);
    let good = store.audit_hash("x").unwrap();
    for bad in [
        entry(Some("15551234567@s.whatsapp.net".to_owned()), None),
        entry(None, Some("hello there".to_owned())),
        entry(None, Some(good.to_uppercase())),
        entry(Some(good[..63].to_owned()), None),
    ] {
        assert_eq!(store.audit(bad), Err(StoreError::InvalidState));
    }
    let mut prose = entry(None, None);
    prose.outcome = "denied: hello 15551234567".to_owned();
    assert_eq!(store.audit(prose), Err(StoreError::InvalidState));
    let mut prose = entry(None, None);
    prose.action = String::new();
    assert_eq!(store.audit(prose), Err(StoreError::InvalidState));
    assert_eq!(count(&dir, "SELECT count(*) FROM audit_log"), 0);
}

#[test]
fn audit_hash_is_stable_across_reopen_and_keyed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let first = Store::open(&paths.app_db)
        .unwrap()
        .audit_hash("15551234567")
        .unwrap();
    let again = Store::open(&paths.app_db)
        .unwrap()
        .audit_hash("15551234567")
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(first.len(), 64);
    assert_ne!(first, plain_sha256("15551234567"));
    assert_ne!(
        Store::open(&paths.app_db)
            .unwrap()
            .audit_hash("15551234568")
            .unwrap(),
        first
    );
}

#[test]
fn audit_hash_differs_between_databases() {
    let (_d1, s1) = store_with(&[]);
    let (_d2, s2) = store_with(&[]);
    assert_ne!(
        s1.audit_hash("15551234567").unwrap(),
        s2.audit_hash("15551234567").unwrap()
    );
}

#[test]
fn salt_never_appears_in_debug_or_errors() {
    let (dir, store) = store_with(&[]);
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    let salt: Vec<u8> = conn
        .query_row("SELECT value FROM meta WHERE key = 'audit_salt'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(salt.len(), 32);
    let hex: String = salt.iter().map(|b| format!("{b:02x}")).collect();
    let text = format!(
        "{:?} {}",
        StoreError::InvalidState,
        StoreError::InvalidState
    );
    assert!(!text.contains(&hex));
    drop(store);
}

// ---- purge ----

fn raw_bytes_contain(dir: &tempfile::TempDir, needle: &str) -> bool {
    ["app.db", "app.db-wal"].iter().any(|name| {
        std::fs::read(dir.path().join("home").join(name))
            .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            .unwrap_or(false)
    })
}

fn purge_leaves_no_trace(purge_sql: &str, word: &str) {
    let (dir, store) = store_with(&["work"]);
    drop(store);
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    conn.execute_batch("PRAGMA secure_delete = ON; PRAGMA journal_mode = WAL;")
        .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO messages (account, canonical_chat, canonical_sender, msg_id, wire_chat,
            wire_sender, ts_ms, kind, text, origin)
         VALUES ('work','c','s','m1','c','s',1,'text','keep {word} here','live');"
    ))
    .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    assert!(
        raw_bytes_contain(&dir, word),
        "sanity: word is stored before purge"
    );
    conn.execute_batch(purge_sql).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let hits: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '{word}'"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hits, 0);
    assert!(
        !raw_bytes_contain(&dir, word),
        "purged text still in the file"
    );
}

#[test]
fn deleted_message_text_is_not_recoverable_from_the_file() {
    purge_leaves_no_trace("DELETE FROM messages;", "zyxqwdeleteword");
}

#[test]
fn revoked_message_text_is_not_recoverable_from_the_file() {
    purge_leaves_no_trace("UPDATE messages SET text = NULL;", "zyxqwrevokeword");
}

#[test]
fn schema_supports_durable_ack_bound_and_nullable_outbox_text() {
    let (dir, mut store) = store_with(&["work"]);
    let (grant, _) = store.create_grant("/p", &[work()], true).unwrap();
    let conn = Connection::open(dir.path().join("home/app.db")).unwrap();
    conn.execute(
        "INSERT INTO subscriptions (grant_id, name, filter) VALUES (?1, 's', '{}')",
        [grant.id],
    )
    .unwrap();
    let delivered: i64 = conn
        .query_row("SELECT delivered_seq FROM subscriptions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(delivered, 0);
    conn.execute(
        "INSERT INTO outbox (account, chat, text, state, grant_id) VALUES ('work','c',NULL,'sent',?1)",
        [grant.id],
    )
    .unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    assert!(
        conn.execute(
            "INSERT INTO outbox (account, chat, text, state, grant_id) VALUES ('work','c','t','sent',9999)",
            [],
        )
        .is_err()
    );
}

// ---- handle ----

#[tokio::test]
async fn store_handle_round_trips_values_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let handle = StoreHandle::spawn(open_store(&dir));
    handle.call(|s| s.add_account(&work(), None)).await.unwrap();
    let n = handle.call(|s| Ok(s.list_accounts()?.len())).await.unwrap();
    assert_eq!(n, 1);
    let err = handle
        .call(|s| s.add_account(&work(), None))
        .await
        .unwrap_err();
    assert_eq!(err, StoreError::InvalidState);
}

#[tokio::test]
async fn store_handle_survives_a_panicking_task() {
    let dir = tempfile::tempdir().unwrap();
    let handle = StoreHandle::spawn(open_store(&dir));
    let err = handle
        .call(|_s| -> Result<(), StoreError> { panic!("boom") })
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert!(handle.call(|s| s.list_accounts()).await.unwrap().is_empty());
}

#[test]
fn rotated_token_replaces_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    let label = AccountLabel::parse("rotate").unwrap();
    store.add_account(&label, None).unwrap();
    let (grant, old) = store.create_grant("/p", &[label], false).unwrap();
    let (same, new) = store.rotate_grant("/p").unwrap();
    assert_eq!(same.id, grant.id);
    assert_ne!(old, new);
    assert_eq!(store.resolve_grant(&old).unwrap(), None);
    assert_eq!(store.resolve_grant(&new).unwrap(), Some(grant));
    assert_eq!(store.active_projects().unwrap(), ["/p"]);
    assert_eq!(
        store.rotate_grant("/missing").err(),
        Some(StoreError::NotFound)
    );
}
