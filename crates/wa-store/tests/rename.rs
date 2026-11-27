//! Renaming an account rewrites the label in every table that stores one.
//! The seeding below must put a row in every table, so a table added by a
//! later migration fails this test until it is seeded and checked here too.

use rusqlite::Connection;
use std::path::PathBuf;
use wa_domain::{
    AccountLabel, AccountStatus, ChatAlias, ChatRef, EventFilter, IncomingMessage, MessageKind,
    Origin, OutboxState, SendMode, SessionInput,
};
use wa_store::{AuditEntry, Paths, Store, StoreError};

const OLD: &str = "oldname";
const NEW: &str = "newname";
const PEER: &str = "15551234567@s.whatsapp.net";
const LID: &str = "99887766554433@lid";
const LID_PHONE: &str = "15557654321@s.whatsapp.net";

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

fn chat(s: &str) -> ChatRef {
    ChatRef::parse(s).unwrap()
}

fn message(account: &str, chat: &str, id: &str) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: label(account),
        chat: chat.to_owned(),
        chat_alt: None,
        sender: chat.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 10,
        from_me: false,
        is_group: false,
        display_name: Some("someone".to_owned()),
        kind: MessageKind::Text,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    })
}

struct Seeded {
    _dir: tempfile::TempDir,
    db: PathBuf,
    store: Store,
    token: String,
    outbox_id: i64,
}

impl Seeded {
    fn conn(&self) -> Connection {
        Connection::open(&self.db).unwrap()
    }

    /// Ordinary tables, leaving out the full-text index, whose rows mirror
    /// `messages`.
    fn tables(&self) -> Vec<String> {
        self.conn()
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name NOT LIKE 'messages_fts%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// `table.column` for every cell holding `needle`, alone or inside JSON.
    fn cells_with(&self, needle: &str) -> Vec<String> {
        let conn = self.conn();
        let mut found = Vec::new();
        for table in self.tables() {
            let columns: Vec<String> = conn
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for column in columns {
                let n: i64 = conn
                    .query_row(
                        &format!(
                            "SELECT count(*) FROM \"{table}\"
                             WHERE typeof(\"{column}\") = 'text' AND instr(\"{column}\", ?1) > 0"
                        ),
                        [needle],
                        |r| r.get(0),
                    )
                    .unwrap();
                if n > 0 {
                    found.push(format!("{table}.{column}"));
                }
            }
        }
        found
    }

    fn audit(&self) -> Vec<(String, Option<String>)> {
        self.conn()
            .prepare("SELECT action, account FROM audit_log ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

/// Four accounts, so the four-account limit is in force during the rename.
/// `keep` shares the grant with the renamed account and must not change.
fn seeded() -> Seeded {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    for account in [OLD, "keep", "third", "fourth"] {
        s.add_account(&label(account), None).unwrap();
        s.set_account_status(&label(account), &AccountStatus::Connected, 1)
            .unwrap();
    }
    let (grant, token) = s
        .create_grant("/project", &[label("keep"), label(OLD)], true)
        .unwrap();
    s.create_subscription(
        &grant,
        "inbox",
        EventFilter {
            accounts: Some(vec![label(OLD), label("keep")]),
            chats: None,
            senders: None,
            types: None,
        },
    )
    .unwrap();
    s.ingest_batch(
        &[
            message(OLD, PEER, "m1"),
            message(OLD, LID, "m2"),
            message("keep", PEER, "k1"),
        ],
        10,
    )
    .unwrap();
    s.learn_identity(&label(OLD), LID_PHONE, LID).unwrap();
    s.set_send_mode(&label(OLD), SendMode::Allowlist).unwrap();
    s.allowlist_add(&label(OLD), &chat(PEER)).unwrap();
    s.add_chat_alias(
        &label(OLD),
        &ChatAlias::parse("lead").unwrap(),
        &chat(PEER),
        10,
    )
    .unwrap();
    let outbox_id = s
        .outbox_create(&grant, &label(OLD), PEER, "draft", OutboxState::Pending, 10)
        .unwrap();
    s.audit(AuditEntry {
        ts_ms: 10,
        action: "policy.mode".to_owned(),
        account: Some(label(OLD)),
        grant_id: None,
        chat_hash: None,
        text_hash: None,
        outcome: "ok".to_owned(),
    })
    .unwrap();
    let db = paths.app_db.clone();
    let rowid: i64 = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT id FROM messages WHERE account = ?1 AND msg_id = 'm1'",
            [OLD],
            |r| r.get(0),
        )
        .unwrap();
    s.record_media_file(rowid, grant.id, &dir.path().join("media.bin"), 10)
        .unwrap();
    Seeded {
        _dir: dir,
        db,
        store: s,
        token,
        outbox_id,
    }
}

#[test]
fn every_table_is_seeded_so_a_new_one_must_be_checked_here() {
    let seeded = seeded();
    let conn = seeded.conn();
    let empty: Vec<String> = seeded
        .tables()
        .into_iter()
        .filter(|table| {
            conn.query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
                == 0
        })
        .collect();
    assert!(
        empty.is_empty(),
        "seed these tables and check how a rename treats them: {empty:?}"
    );
}

#[test]
fn the_label_columns_are_the_ones_reviewed_for_rename() {
    let seeded = seeded();
    let columns: Vec<String> = seeded
        .store
        .account_label_columns()
        .unwrap()
        .into_iter()
        .map(|(table, column)| format!("{table}.{column}"))
        .collect();
    assert_eq!(
        columns,
        [
            "chat_aliases.account",
            "chats.account",
            "contacts.account",
            "events.account",
            "grant_accounts.account",
            "identities.account",
            "messages.account",
            "outbox.account",
            "policies.account",
        ]
    );
}

#[test]
fn rename_moves_every_label_and_keeps_old_audit_rows() {
    let mut seeded = seeded();
    let before_keep = seeded.store.account_counts(&label("keep"), 0).unwrap();
    let before_old = seeded.store.account_counts(&label(OLD), 0).unwrap();
    assert!(before_old.messages >= 2);

    seeded
        .store
        .rename_account(&label(OLD), &label(NEW), 99)
        .unwrap();

    // Nothing but the audit log mentions the old name.
    assert_eq!(seeded.cells_with(OLD), ["audit_log.account"]);
    let fk: i64 = seeded
        .conn()
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk, 0);

    let s = &mut seeded.store;
    let labels: Vec<String> = s
        .list_accounts()
        .unwrap()
        .iter()
        .map(|row| row.label.to_string())
        .collect();
    assert_eq!(labels, ["fourth", "keep", NEW, "third"]);

    // The grant names exactly the renamed account in its old place.
    let grant = s.resolve_grant(&seeded.token).unwrap().unwrap();
    assert_eq!(grant.accounts, [label("keep"), label(NEW)]);
    assert_eq!(s.account_counts(&label(NEW), 0).unwrap(), before_old);
    assert_eq!(s.account_counts(&label("keep"), 0).unwrap(), before_keep);
    let page = s
        .get_messages(&grant, &label(NEW), &chat(PEER), 10, None)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(s.send_mode(&label(NEW)).unwrap(), SendMode::Allowlist);
    assert!(s.is_allowlisted(&label(NEW), PEER).unwrap());
    let aliases = s.list_chat_aliases(Some(&label(NEW))).unwrap();
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases[0].chat, PEER);
    assert_eq!(
        s.outbox_get(seeded.outbox_id).unwrap().unwrap().account,
        label(NEW)
    );
    let subscription = &s.list_subscriptions(&grant).unwrap()[0];
    assert_eq!(
        subscription.filter.accounts,
        Some(vec![label(NEW), label("keep")])
    );
    // Events stored before the rename are delivered under the new name.
    let batch = s
        .lease_and_read(&grant, "inbox", "h", None, 100, 100)
        .unwrap();
    let accounts: Vec<String> = batch
        .events
        .iter()
        .map(|event| event.account.to_string())
        .collect();
    assert!(accounts.iter().any(|a| a == NEW), "{accounts:?}");
    assert!(accounts.iter().all(|a| a == NEW || a == "keep"));

    let audit = seeded.audit();
    assert_eq!(
        audit,
        [
            ("policy.mode".to_owned(), Some(OLD.to_owned())),
            ("account.rename.from".to_owned(), Some(OLD.to_owned())),
            ("account.rename.to".to_owned(), Some(NEW.to_owned())),
        ]
    );
}

#[test]
fn rename_refuses_an_existing_unknown_or_unchanged_label() {
    let mut seeded = seeded();
    let s = &mut seeded.store;
    assert_eq!(
        s.rename_account(&label(OLD), &label("keep"), 1),
        Err(StoreError::InvalidState)
    );
    assert_eq!(
        s.rename_account(&label(OLD), &label(OLD), 1),
        Err(StoreError::InvalidState)
    );
    assert_eq!(
        s.rename_account(&label("missing"), &label(NEW), 1),
        Err(StoreError::NotFound)
    );
    // Nothing changed and nothing was audited.
    assert!(seeded.cells_with(NEW).is_empty());
    assert_eq!(seeded.audit().len(), 1);
    let counts = seeded.store.account_counts(&label(OLD), 0).unwrap();
    assert!(counts.messages >= 2);
}

/// A table a later migration adds is renamed without changing the rename code,
/// whether it has a foreign key to `accounts` or just an `account` column.
#[test]
fn rename_covers_tables_added_later() {
    let mut seeded = seeded();
    seeded
        .conn()
        .execute_batch(&format!(
            "CREATE TABLE later_fk (who TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE);
             CREATE TABLE later_plain (account TEXT NOT NULL);
             INSERT INTO later_fk VALUES ('{OLD}');
             INSERT INTO later_plain VALUES ('{OLD}');"
        ))
        .unwrap();
    seeded
        .store
        .rename_account(&label(OLD), &label(NEW), 99)
        .unwrap();
    assert_eq!(seeded.cells_with(OLD), ["audit_log.account"]);
    let conn = seeded.conn();
    for table in ["later_fk", "later_plain"] {
        let value: String = conn
            .query_row(&format!("SELECT * FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, NEW);
    }
}
