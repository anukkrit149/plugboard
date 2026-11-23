use rusqlite::{Connection, OptionalExtension, params};
use wa_domain::{
    AccountLabel, ChatRef, IncomingMessage, MediaMeta, MessageKind, Mutation, Origin, Seq,
    SessionInput,
};
use wa_store::{MergeReport, MutationOutcome, Paths, Store, StoreError};

const PN: &str = "15551234567@s.whatsapp.net";
const LID: &str = "987654321@lid";
const OTHER_PN: &str = "15557654321@s.whatsapp.net";
const OTHER_LID: &str = "111222333@lid";
const GROUP: &str = "120363000000@g.us";

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn personal() -> AccountLabel {
    AccountLabel::parse("personal").unwrap()
}

fn setup() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work(), None).unwrap();
    store.add_account(&personal(), None).unwrap();
    (dir, store)
}

fn db(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("home/app.db")).unwrap()
}

fn count(dir: &tempfile::TempDir, sql: &str) -> i64 {
    db(dir).query_row(sql, [], |r| r.get(0)).unwrap()
}

fn messages(dir: &tempfile::TempDir) -> i64 {
    count(dir, "SELECT count(*) FROM messages")
}

fn events(dir: &tempfile::TempDir) -> i64 {
    count(dir, "SELECT count(*) FROM events")
}

fn undecryptable(s: &Store) -> u64 {
    s.list_accounts()
        .unwrap()
        .into_iter()
        .find(|row| row.label == work())
        .unwrap()
        .undecryptable
}

fn msg(id: &str, chat: &str, sender: &str) -> IncomingMessage {
    IncomingMessage {
        account: work(),
        chat: chat.to_owned(),
        chat_alt: None,
        sender: sender.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 1_000,
        from_me: false,
        is_group: false,
        display_name: Some("Asha".to_owned()),
        kind: MessageKind::Text,
        text: Some(format!("needle {id}")),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    }
}

fn group_msg(id: &str, sender: &str) -> IncomingMessage {
    IncomingMessage {
        is_group: true,
        ..msg(id, GROUP, sender)
    }
}

fn input(m: IncomingMessage) -> SessionInput {
    SessionInput::Message(m)
}

fn live(id: &str) -> SessionInput {
    input(msg(id, PN, PN))
}

fn from_lid(id: &str) -> SessionInput {
    input(msg(id, LID, LID))
}

fn from_phone(id: &str) -> SessionInput {
    input(msg(id, PN, PN))
}

fn media() -> MediaMeta {
    MediaMeta {
        mime: "image/jpeg".to_owned(),
        size: 42,
        media_ref: vec![1, 2, 3],
    }
}

/// Asserts exactly one row and one event for `id`, and returns that event's seq.
fn single_message_seq(dir: &tempfile::TempDir, id: &str) -> Seq {
    let conn = db(dir);
    let rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM messages WHERE msg_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "exactly one row for the message");
    let seqs: Vec<i64> = conn
        .prepare(
            "SELECT e.seq FROM events e JOIN messages m ON m.id = e.message_id
             WHERE m.msg_id = ?1",
        )
        .unwrap()
        .query_map([id], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(seqs.len(), 1, "exactly one event for the message");
    Seq(seqs[0])
}

/// Every event for message `id`, oldest first, as `(seq, type)`.
fn message_events(dir: &tempfile::TempDir, id: &str) -> Vec<(Seq, String)> {
    db(dir)
        .prepare(
            "SELECT e.seq, e.type FROM events e JOIN messages m ON m.id = e.message_id
             WHERE m.msg_id = ?1 ORDER BY e.seq",
        )
        .unwrap()
        .query_map([id], |r| Ok((Seq(r.get(0)?), r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn column<T: rusqlite::types::FromSql>(dir: &tempfile::TempDir, col: &str, id: &str) -> T {
    db(dir)
        .query_row(
            &format!("SELECT {col} FROM messages WHERE msg_id = ?1"),
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

fn fts_hits(dir: &tempfile::TempDir, word: &str) -> i64 {
    db(dir)
        .query_row(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?1",
            [word],
            |r| r.get(0),
        )
        .unwrap()
}

/// Fails if the external-content index disagrees with the `messages` table.
fn assert_fts_consistent(dir: &tempfile::TempDir) {
    db(dir)
        .execute_batch("INSERT INTO messages_fts(messages_fts, rank) VALUES ('integrity-check', 1)")
        .unwrap();
}

// ---- the brief's core behavior ----

#[test]
fn redelivery_creates_no_second_event() {
    let (dir, mut s) = setup();
    let first = s.ingest_batch(&[live("m1")], 1).unwrap();
    let second = s.ingest_batch(&[live("m1")], 2).unwrap();
    assert_eq!(first.inserted.len(), 1);
    assert_eq!(first.latest_seq, Some(first.inserted[0]));
    assert_eq!((second.inserted.len(), second.duplicates), (0, 1));
    assert_eq!(second.latest_seq, None);
    assert_eq!((messages(&dir), events(&dir)), (1, 1));
    assert_eq!(single_message_seq(&dir, "m1"), first.inserted[0]);
}

#[test]
fn batch_is_all_or_nothing() {
    let (dir, mut s) = setup();
    let conn = db(&dir);
    conn.execute_batch(
        "CREATE TRIGGER fail_m2 BEFORE INSERT ON messages WHEN new.msg_id = 'm2'
         BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
    )
    .unwrap();
    // The first row touches every table the batch can write.
    let first = input(IncomingMessage {
        chat_alt: Some(PN.to_owned()),
        sender_alt: Some(PN.to_owned()),
        kind: MessageKind::Undecryptable,
        ..msg("m1", LID, LID)
    });
    let batch = [first, live("m2")];

    let err = s.ingest_batch(&batch, 5).unwrap_err();
    assert!(matches!(err, StoreError::Sqlite(_)));
    for secret in [PN, LID, "needle", "Asha"] {
        assert!(!err.to_string().contains(secret));
        assert!(!format!("{err:?}").contains(secret));
    }
    for table in ["messages", "events", "chats", "contacts", "identities"] {
        assert_eq!(
            count(&dir, &format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
    assert_eq!(undecryptable(&s), 0);
    assert_fts_consistent(&dir);

    conn.execute_batch("DROP TRIGGER fail_m2").unwrap();
    let retried = s.ingest_batch(&batch, 6).unwrap();
    assert_eq!(retried.inserted.len(), 2);
    assert_eq!(undecryptable(&s), 1);
}

#[test]
fn unknown_account_fails_the_whole_batch() {
    let (dir, mut s) = setup();
    let ghost = input(IncomingMessage {
        account: AccountLabel::parse("ghost").unwrap(),
        ..msg("m2", PN, PN)
    });
    assert!(s.ingest_batch(&[live("m1"), ghost], 1).is_err());
    assert_eq!((messages(&dir), events(&dir)), (0, 0));
}

#[test]
fn history_is_stored_without_live_event() {
    let (dir, mut s) = setup();
    let out = s
        .ingest_batch(
            &[input(IncomingMessage {
                origin: Origin::History,
                ..msg("m1", PN, PN)
            })],
            1,
        )
        .unwrap();
    assert!(out.inserted.is_empty());
    assert_eq!(out.latest_seq, None);
    assert_eq!((messages(&dir), events(&dir)), (1, 0));
    assert_eq!(column::<String>(&dir, "origin", "m1"), "history");
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
    assert_eq!(fts_hits(&dir, "needle"), 1);
}

#[test]
fn offline_and_recovered_each_create_one_event() {
    let (dir, mut s) = setup();
    for (id, origin, name) in [
        ("m1", Origin::Offline, "offline"),
        ("m2", Origin::Recovered, "recovered"),
    ] {
        let m = input(IncomingMessage {
            origin,
            ..msg(id, PN, PN)
        });
        let batch = std::slice::from_ref(&m);
        assert_eq!(s.ingest_batch(batch, 1).unwrap().inserted.len(), 1);
        assert_eq!(s.ingest_batch(batch, 2).unwrap().inserted.len(), 0);
        assert_eq!(column::<String>(&dir, "origin", id), name);
        single_message_seq(&dir, id);
    }
    assert_eq!(
        count(
            &dir,
            "SELECT count(*) FROM events WHERE type = 'message.received' AND payload IS NULL"
        ),
        2
    );
}

#[test]
fn ignored_input_is_not_stored() {
    let (dir, mut s) = setup();
    let out = s.ingest_batch(&[SessionInput::Ignored], 1).unwrap();
    assert!(out.inserted.is_empty());
    assert_eq!(out.duplicates, 0);
    assert_eq!((messages(&dir), events(&dir)), (0, 0));
    assert_eq!(count(&dir, "SELECT count(*) FROM chats"), 0);

    // Ignored inputs don't disturb real messages around them.
    let mixed = [SessionInput::Ignored, live("m1"), SessionInput::Ignored];
    let out = s.ingest_batch(&mixed, 2).unwrap();
    assert_eq!((out.inserted.len(), out.duplicates), (1, 0));
    assert_eq!((messages(&dir), events(&dir)), (1, 1));
}

#[test]
fn decrypted_redelivery_fills_the_placeholder() {
    let (dir, mut s) = setup();
    let placeholder = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        text: None,
        ..msg("m1", LID, LID)
    });
    let first = s.ingest_batch(&[placeholder], 1).unwrap().inserted[0];
    assert_eq!(undecryptable(&s), 1);
    s.learn_identity(&work(), PN, LID).unwrap();

    let decrypted = input(IncomingMessage {
        kind: MessageKind::Image,
        quoted_id: Some("q1".to_owned()),
        media: Some(media()),
        ..msg("m1", PN, PN)
    });
    let out = s.ingest_batch(std::slice::from_ref(&decrypted), 2).unwrap();

    assert_eq!((out.inserted.len(), out.duplicates), (1, 0));
    let update = out.inserted[0];
    assert!(update > first);
    assert_eq!(out.latest_seq, Some(update));
    assert_eq!(
        message_events(&dir, "m1"),
        vec![
            (first, "message.received".to_owned()),
            (update, "message.updated".to_owned()),
        ]
    );

    // Once filled, the same delivery changes nothing and announces nothing.
    let again = s.ingest_batch(&[decrypted], 3).unwrap();
    assert_eq!((again.inserted.len(), again.duplicates), (0, 1));
    assert_eq!(again.latest_seq, None);
    assert_eq!(message_events(&dir, "m1").len(), 2);

    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(column::<String>(&dir, "kind", "m1"), "image");
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
    assert_eq!(column::<String>(&dir, "quoted_id", "m1"), "q1");
    assert_eq!(column::<Vec<u8>>(&dir, "media_ref", "m1"), vec![1, 2, 3]);
    assert_eq!(column::<String>(&dir, "wire_sender", "m1"), LID);
    assert_eq!(undecryptable(&s), 0);
    assert_eq!(fts_hits(&dir, "needle"), 1);
    assert_fts_consistent(&dir);
}

#[test]
fn decrypted_view_once_redelivery_stays_content_free() {
    let (dir, mut s) = setup();
    let placeholder = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        ..msg("m1", PN, PN)
    });
    s.ingest_batch(&[placeholder], 1).unwrap();
    let view_once = input(IncomingMessage {
        kind: MessageKind::ViewOnce,
        text: Some("secretcaption".to_owned()),
        media: Some(media()),
        ..msg("m1", PN, PN)
    });
    let out = s.ingest_batch(&[view_once], 2).unwrap();

    assert_eq!(out.inserted.len(), 1);
    assert_eq!(message_events(&dir, "m1")[1].1, "message.updated");
    assert_eq!(column::<String>(&dir, "state", "m1"), "view_once");
    assert_eq!(column::<Option<String>>(&dir, "text", "m1"), None);
    assert_eq!(column::<Option<Vec<u8>>>(&dir, "media_ref", "m1"), None);
    assert_eq!(fts_hits(&dir, "secretcaption"), 0);
    assert_eq!(undecryptable(&s), 0);
}

fn placeholder(id: &str, jid: &str, origin: Origin) -> SessionInput {
    input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        text: None,
        origin,
        ..msg(id, jid, jid)
    })
}

fn readable(id: &str, jid: &str, origin: Origin) -> SessionInput {
    input(IncomingMessage {
        origin,
        ..msg(id, jid, jid)
    })
}

fn received(seq: Seq) -> (Seq, String) {
    (seq, "message.received".to_owned())
}

fn updated(seq: Seq) -> (Seq, String) {
    (seq, "message.updated".to_owned())
}

#[test]
fn fill_of_a_row_with_an_event_emits_one_update_for_every_origin() {
    for origin in [
        Origin::Live,
        Origin::Offline,
        Origin::Recovered,
        Origin::History,
    ] {
        let (dir, mut s) = setup();
        let first = s
            .ingest_batch(&[placeholder("m1", PN, Origin::Live)], 1)
            .unwrap()
            .inserted[0];
        let fill = readable("m1", PN, origin);
        let out = s.ingest_batch(std::slice::from_ref(&fill), 2).unwrap();

        assert_eq!((out.inserted.len(), out.duplicates), (1, 0), "{origin:?}");
        let update = out.inserted[0];
        assert_eq!(out.latest_seq, Some(update));
        assert_eq!(
            message_events(&dir, "m1"),
            vec![received(first), updated(update)],
            "{origin:?}"
        );
        assert_eq!(column::<String>(&dir, "state", "m1"), "present");
        assert_eq!(undecryptable(&s), 0);

        let again = s.ingest_batch(&[fill], 3).unwrap();
        assert_eq!((again.inserted.len(), again.duplicates), (0, 1));
        assert_eq!(message_events(&dir, "m1").len(), 2);
    }
}

#[test]
fn live_fill_of_a_row_without_an_event_emits_received() {
    for origin in [Origin::Live, Origin::Offline, Origin::Recovered] {
        let (dir, mut s) = setup();
        let first = s
            .ingest_batch(&[placeholder("m1", PN, Origin::History)], 1)
            .unwrap();
        assert!(first.inserted.is_empty());
        let fill = readable("m1", PN, origin);
        let out = s.ingest_batch(std::slice::from_ref(&fill), 2).unwrap();

        assert_eq!((out.inserted.len(), out.duplicates), (1, 0), "{origin:?}");
        assert_eq!(out.latest_seq, Some(out.inserted[0]));
        assert_eq!(
            message_events(&dir, "m1"),
            vec![received(out.inserted[0])],
            "{origin:?}"
        );
        assert_eq!(column::<String>(&dir, "state", "m1"), "present");

        let again = s.ingest_batch(&[fill], 3).unwrap();
        assert_eq!((again.inserted.len(), again.duplicates), (0, 1));
        assert_eq!(message_events(&dir, "m1").len(), 1);
    }
}

#[test]
fn history_fill_of_a_row_without_an_event_emits_nothing() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[placeholder("m1", PN, Origin::History)], 1)
        .unwrap();
    let out = s
        .ingest_batch(&[readable("m1", PN, Origin::History)], 2)
        .unwrap();

    assert!(out.inserted.is_empty());
    assert_eq!(out.latest_seq, None);
    assert_eq!(events(&dir), 0);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
    assert_eq!(undecryptable(&s), 0);
}

#[test]
fn placeholder_and_recovery_in_one_batch_report_both_events() {
    let (dir, mut s) = setup();
    let placeholder = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        ..msg("m1", PN, PN)
    });
    let out = s.ingest_batch(&[placeholder, live("m1")], 1).unwrap();

    assert_eq!((out.inserted.len(), out.duplicates), (2, 0));
    assert_eq!(out.latest_seq, Some(out.inserted[1]));
    let recorded = message_events(&dir, "m1");
    assert_eq!(
        recorded[0],
        (out.inserted[0], "message.received".to_owned())
    );
    assert_eq!(recorded[1], (out.inserted[1], "message.updated".to_owned()));
    assert_eq!(undecryptable(&s), 0);
}

#[test]
fn failed_recovery_event_rolls_back_the_fill() {
    let (dir, mut s) = setup();
    let placeholder = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        ..msg("m1", PN, PN)
    });
    s.ingest_batch(&[placeholder], 1).unwrap();
    let conn = db(&dir);
    conn.execute_batch(
        "CREATE TRIGGER fail_update BEFORE INSERT ON events
         WHEN new.type = 'message.updated'
         BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
    )
    .unwrap();

    assert!(s.ingest_batch(&[live("m1")], 2).is_err());

    assert_eq!(column::<String>(&dir, "state", "m1"), "undecryptable");
    assert_eq!(column::<Option<String>>(&dir, "text", "m1"), None);
    assert_eq!(fts_hits(&dir, "needle"), 0);
    assert_eq!(undecryptable(&s), 1);
    assert_eq!(events(&dir), 1);
    assert_fts_consistent(&dir);

    conn.execute_batch("DROP TRIGGER fail_update").unwrap();
    assert_eq!(s.ingest_batch(&[live("m1")], 3).unwrap().inserted.len(), 1);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
}

#[test]
fn redelivery_never_rewrites_stored_content_or_tombstones() {
    for stored in ["present", "revoked", "expired", "view_once"] {
        let (dir, mut s) = setup();
        s.ingest_batch(&[live("m1")], 1).unwrap();
        if stored != "present" {
            db(&dir)
                .execute("UPDATE messages SET state = ?1, text = NULL", [stored])
                .unwrap();
        }
        let before: Option<String> = column(&dir, "text", "m1");
        let replay = input(IncomingMessage {
            text: Some("replayedword".to_owned()),
            ..msg("m1", PN, PN)
        });
        let out = s.ingest_batch(&[replay], 2).unwrap();

        assert_eq!(out.duplicates, 1, "{stored}");
        assert_eq!(column::<String>(&dir, "state", "m1"), stored);
        assert_eq!(column::<Option<String>>(&dir, "text", "m1"), before);
        assert_eq!(fts_hits(&dir, "replayedword"), 0, "{stored}");
    }
}

#[test]
fn undecryptable_redelivery_leaves_a_placeholder_alone() {
    let (dir, mut s) = setup();
    let placeholder = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        ..msg("m1", PN, PN)
    });
    s.ingest_batch(std::slice::from_ref(&placeholder), 1)
        .unwrap();
    s.ingest_batch(&[placeholder], 2).unwrap();
    assert_eq!(column::<String>(&dir, "state", "m1"), "undecryptable");
    assert_eq!(undecryptable(&s), 1);
    assert_eq!(
        events(&dir),
        1,
        "nothing was recovered, so nothing to announce"
    );
}

#[test]
fn view_once_stores_placeholder_only() {
    let (dir, mut s) = setup();
    let out = s
        .ingest_batch(
            &[input(IncomingMessage {
                kind: MessageKind::ViewOnce,
                text: Some("secretcaption".to_owned()),
                media: Some(media()),
                quoted_id: Some("q1".to_owned()),
                ..msg("m1", PN, PN)
            })],
            1,
        )
        .unwrap();
    assert_eq!(out.inserted.len(), 1);
    assert_eq!(column::<String>(&dir, "state", "m1"), "view_once");
    assert_eq!(column::<String>(&dir, "kind", "m1"), "view_once");
    for col in ["text", "quoted_id", "media_mime"] {
        assert_eq!(column::<Option<String>>(&dir, col, "m1"), None, "{col}");
    }
    assert_eq!(column::<Option<i64>>(&dir, "media_size", "m1"), None);
    assert_eq!(column::<Option<Vec<u8>>>(&dir, "media_ref", "m1"), None);
    assert_eq!(fts_hits(&dir, "secretcaption"), 0);
}

#[test]
fn undecryptable_is_placeholder_and_counted() {
    let (dir, mut s) = setup();
    let m = input(IncomingMessage {
        kind: MessageKind::Undecryptable,
        text: Some("ghosttext".to_owned()),
        media: Some(media()),
        ..msg("m1", PN, PN)
    });
    s.ingest_batch(std::slice::from_ref(&m), 1).unwrap();
    assert_eq!(column::<String>(&dir, "state", "m1"), "undecryptable");
    assert_eq!(column::<Option<String>>(&dir, "text", "m1"), None);
    assert_eq!(column::<Option<Vec<u8>>>(&dir, "media_ref", "m1"), None);
    assert_eq!(undecryptable(&s), 1);

    s.ingest_batch(&[m], 2).unwrap();
    assert_eq!(undecryptable(&s), 1, "redelivery must not count again");
}

#[test]
fn present_message_keeps_content_and_wire_jids() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[input(IncomingMessage {
            kind: MessageKind::Image,
            quoted_id: Some("q1".to_owned()),
            media: Some(media()),
            ..msg(
                "m1",
                "15551234567:3@s.whatsapp.net",
                "15551234567:3@s.whatsapp.net",
            )
        })],
        1,
    )
    .unwrap();
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(column::<String>(&dir, "kind", "m1"), "image");
    assert_eq!(column::<String>(&dir, "quoted_id", "m1"), "q1");
    assert_eq!(column::<String>(&dir, "media_mime", "m1"), "image/jpeg");
    assert_eq!(column::<i64>(&dir, "media_size", "m1"), 42);
    assert_eq!(column::<Vec<u8>>(&dir, "media_ref", "m1"), vec![1, 2, 3]);
    assert_eq!(
        column::<String>(&dir, "wire_sender", "m1"),
        "15551234567:3@s.whatsapp.net"
    );
    assert_eq!(column::<String>(&dir, "canonical_sender", "m1"), PN);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m1"), PN);
}

#[test]
fn oversized_media_length_does_not_poison_the_batch() {
    let (dir, mut s) = setup();
    let m = input(IncomingMessage {
        media: Some(MediaMeta {
            size: u64::MAX,
            ..media()
        }),
        ..msg("m1", PN, PN)
    });
    assert_eq!(s.ingest_batch(&[m], 1).unwrap().inserted.len(), 1);
    assert_eq!(column::<i64>(&dir, "media_size", "m1"), i64::MAX);
}

// ---- dedupe key ----

#[test]
fn device_suffix_does_not_defeat_dedupe() {
    let (dir, mut s) = setup();
    let a = input(msg("m1", GROUP, "15551234567:3@s.whatsapp.net"));
    let b = input(msg("m1", GROUP, "15551234567:9@s.whatsapp.net"));
    assert_eq!(s.ingest_batch(&[a], 1).unwrap().inserted.len(), 1);
    let second = s.ingest_batch(&[b], 2).unwrap();
    assert_eq!((second.inserted.len(), second.duplicates), (0, 1));
    assert_eq!(
        column::<String>(&dir, "wire_sender", "m1"),
        "15551234567:3@s.whatsapp.net"
    );
}

#[test]
fn duplicate_within_one_batch_is_counted_once() {
    let (dir, mut s) = setup();
    let out = s.ingest_batch(&[live("m1"), live("m1")], 1).unwrap();
    assert_eq!((out.inserted.len(), out.duplicates), (1, 1));
    assert_eq!((messages(&dir), events(&dir)), (1, 1));
}

#[test]
fn dedupe_is_enforced_by_the_database() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let raw = db(&dir).execute(
        "INSERT INTO messages (account, canonical_chat, canonical_sender, msg_id, wire_chat,
             wire_sender, ts_ms, kind, origin)
         VALUES ('work', ?1, ?1, 'm1', ?1, ?1, 1, 'text', 'live')",
        [PN],
    );
    assert!(raw.is_err());
}

#[test]
fn same_id_in_other_scopes_is_a_different_message() {
    let (dir, mut s) = setup();
    let batch = [
        input(msg("m1", PN, PN)),
        input(msg("m1", OTHER_PN, OTHER_PN)),
        input(group_msg("m1", PN)),
        input(group_msg("m1", OTHER_PN)),
        input(IncomingMessage {
            account: personal(),
            ..msg("m1", PN, PN)
        }),
    ];
    assert_eq!(s.ingest_batch(&batch, 1).unwrap().inserted.len(), 5);
    assert_eq!((messages(&dir), events(&dir)), (5, 5));
}

#[test]
fn lid_and_phone_stay_separate_without_a_mapping() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[from_lid("m1")], 1).unwrap();
    let out = s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    assert_eq!(out.inserted.len(), 1);
    assert_eq!(messages(&dir), 2);
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 0);
}

// ---- chats and contacts ----

#[test]
fn ingest_upserts_chat_and_contact() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    s.ingest_batch(
        &[input(IncomingMessage {
            ts_ms: 2_000,
            display_name: Some("Asha K".to_owned()),
            ..msg("m2", PN, PN)
        })],
        2,
    )
    .unwrap();
    let conn = db(&dir);
    let (name, last, is_group, canonical): (String, i64, i64, String) = conn
        .query_row(
            "SELECT name, last_message_ms, is_group, canonical_jid FROM chats
             WHERE account = 'work' AND jid = ?1",
            [PN],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (name.as_str(), last, is_group, canonical.as_str()),
        ("Asha K", 2_000, 0, PN)
    );
    let contact: String = conn
        .query_row(
            "SELECT display_name FROM contacts WHERE account = 'work' AND jid = ?1",
            [PN],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(contact, "Asha K");
    assert_eq!(count(&dir, "SELECT count(*) FROM chats"), 1);
    assert_eq!(count(&dir, "SELECT count(*) FROM contacts"), 1);
}

#[test]
fn older_or_nameless_message_never_regresses_chat_or_contact() {
    let (dir, mut s) = setup();
    let newest = input(IncomingMessage {
        ts_ms: 5_000,
        display_name: Some("New Name".to_owned()),
        ..msg("m1", PN, PN)
    });
    let older = input(IncomingMessage {
        ts_ms: 1_000,
        display_name: Some("Old Name".to_owned()),
        origin: Origin::History,
        ..msg("m2", PN, PN)
    });
    let nameless = input(IncomingMessage {
        ts_ms: 6_000,
        display_name: None,
        ..msg("m3", PN, PN)
    });
    s.ingest_batch(&[newest, older, nameless], 1).unwrap();
    let conn = db(&dir);
    let (name, last): (String, i64) = conn
        .query_row("SELECT name, last_message_ms FROM chats", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((name.as_str(), last), ("New Name", 6_000));
    let contact: String = conn
        .query_row("SELECT display_name FROM contacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(contact, "New Name");
}

#[test]
fn sender_push_name_never_names_a_group_or_own_chat() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[
            input(group_msg("m1", PN)),
            input(IncomingMessage {
                from_me: true,
                display_name: Some("Me".to_owned()),
                ..msg("m2", OTHER_PN, "15550000000@s.whatsapp.net")
            }),
        ],
        1,
    )
    .unwrap();
    let conn = db(&dir);
    let name = |jid: &str| -> Option<String> {
        conn.query_row("SELECT name FROM chats WHERE jid = ?1", [jid], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(name(GROUP), None);
    assert_eq!(name(OTHER_PN), None);
    let is_group: i64 = conn
        .query_row("SELECT is_group FROM chats WHERE jid = ?1", [GROUP], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(is_group, 1);
    let own_contact: Option<String> = conn
        .query_row(
            "SELECT display_name FROM contacts WHERE jid = '15550000000@s.whatsapp.net'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten();
    assert_eq!(own_contact, None);
}

// ---- identity learning and merging ----

#[test]
fn learned_mapping_merges_duplicate_and_keeps_earliest_seq() {
    let (dir, mut s) = setup();
    let a = s.ingest_batch(&[from_lid("m1")], 1).unwrap().inserted[0];
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    let report = s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(report.merged_duplicates, 1);
    assert_eq!(report.rewritten, 1);
    assert_eq!(single_message_seq(&dir, "m1"), a);
    assert_eq!(events(&dir), 1);
    // The earliest row keeps its original wire JIDs.
    assert_eq!(column::<String>(&dir, "wire_sender", "m1"), LID);
    assert_eq!(column::<String>(&dir, "canonical_sender", "m1"), PN);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m1"), PN);
    assert_eq!(fts_hits(&dir, "needle"), 1);
    assert_fts_consistent(&dir);
}

#[test]
fn merge_keeps_earliest_when_phone_row_came_first() {
    let (dir, mut s) = setup();
    let a = s.ingest_batch(&[from_phone("m1")], 1).unwrap().inserted[0];
    s.ingest_batch(&[from_lid("m1")], 2).unwrap();
    let report = s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(
        report,
        MergeReport {
            rewritten: 0,
            merged_duplicates: 1,
            latest_seq: None,
        }
    );
    assert_eq!(single_message_seq(&dir, "m1"), a);
    assert_eq!(column::<String>(&dir, "wire_sender", "m1"), PN);
    assert_fts_consistent(&dir);
}

#[test]
fn learn_identity_is_idempotent() {
    let (dir, mut s) = setup();
    let a = s.ingest_batch(&[from_lid("m1")], 1).unwrap().inserted[0];
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    let again = s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(
        again,
        MergeReport {
            rewritten: 0,
            merged_duplicates: 0,
            latest_seq: None,
        }
    );
    assert_eq!(single_message_seq(&dir, "m1"), a);
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 1);
}

#[test]
fn redelivery_after_mapping_is_still_duplicate() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[from_lid("m1")], 1).unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    for again in [from_lid("m1"), from_phone("m1")] {
        let out = s.ingest_batch(&[again], 2).unwrap();
        assert!(out.inserted.is_empty());
        assert_eq!(out.duplicates, 1);
    }
    assert_eq!((messages(&dir), events(&dir)), (1, 1));
}

#[test]
fn merge_handles_group_where_only_sender_changes() {
    let (dir, mut s) = setup();
    let a = s
        .ingest_batch(&[input(group_msg("m1", LID))], 1)
        .unwrap()
        .inserted[0];
    s.ingest_batch(&[input(group_msg("m1", PN))], 2).unwrap();
    s.ingest_batch(&[input(group_msg("m2", LID))], 3).unwrap();
    let report = s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(
        report,
        MergeReport {
            rewritten: 2,
            merged_duplicates: 1,
            latest_seq: None,
        }
    );
    assert_eq!(single_message_seq(&dir, "m1"), a);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m1"), GROUP);
    assert_eq!(column::<String>(&dir, "canonical_sender", "m1"), PN);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m2"), GROUP);
    assert_eq!(column::<String>(&dir, "canonical_sender", "m2"), PN);
}

#[test]
fn merge_collapses_every_chat_and_sender_combination() {
    let (dir, mut s) = setup();
    let a = s
        .ingest_batch(&[input(msg("m1", LID, LID))], 1)
        .unwrap()
        .inserted[0];
    s.ingest_batch(
        &[
            input(msg("m1", PN, LID)),
            input(msg("m1", LID, PN)),
            input(msg("m1", PN, PN)),
        ],
        2,
    )
    .unwrap();
    assert_eq!(messages(&dir), 4);
    let report = s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(report.merged_duplicates, 3);
    assert_eq!(single_message_seq(&dir, "m1"), a);
    assert_eq!(events(&dir), 1);
    assert_eq!(fts_hits(&dir, "needle"), 1);
    assert_fts_consistent(&dir);
}

#[test]
fn merge_only_touches_the_mapped_person_and_account() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[
            from_lid("m1"),
            input(msg("m2", OTHER_LID, OTHER_LID)),
            input(IncomingMessage {
                account: personal(),
                ..msg("m3", LID, LID)
            }),
        ],
        1,
    )
    .unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(column::<String>(&dir, "canonical_chat", "m1"), PN);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m2"), OTHER_LID);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m3"), LID);
}

#[test]
fn merge_rewrites_chat_canonical_id() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[from_lid("m1")], 1).unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    let canonical: String = db(&dir)
        .query_row(
            "SELECT canonical_jid FROM chats WHERE jid = ?1",
            [LID],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(canonical, PN);
}

#[test]
fn merge_keeps_the_only_event_when_earliest_row_was_history() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[input(IncomingMessage {
            origin: Origin::History,
            ..msg("m1", LID, LID)
        })],
        1,
    )
    .unwrap();
    let live_seq = s.ingest_batch(&[from_phone("m1")], 2).unwrap().inserted[0];
    s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(single_message_seq(&dir, "m1"), live_seq);
    assert_eq!(column::<String>(&dir, "origin", "m1"), "history");
}

#[test]
fn merge_repoints_other_events_and_media_files() {
    let (dir, mut s) = setup();
    let (grant, _) = s.create_grant("/p", &[work()], false).unwrap();
    s.ingest_batch(&[from_lid("m1")], 1).unwrap();
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    let conn = db(&dir);
    let loser: i64 = conn
        .query_row("SELECT max(id) FROM messages", [], |r| r.get(0))
        .unwrap();
    let survivor: i64 = conn
        .query_row("SELECT min(id) FROM messages", [], |r| r.get(0))
        .unwrap();
    conn.execute(
        "INSERT INTO events (type, account, message_id, ts_ms)
         VALUES ('message.updated', 'work', ?1, 3)",
        [loser],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO media_files (message_id, grant_id, path) VALUES (?1, ?2, '/cache/f1')",
        params![loser, grant.id],
    )
    .unwrap();

    s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(
        count(
            &dir,
            &format!(
                "SELECT count(*) FROM events
                 WHERE type = 'message.updated' AND message_id = {survivor}"
            )
        ),
        1
    );
    assert_eq!(
        count(&dir, "SELECT count(*) FROM events WHERE message_id IS NULL"),
        0
    );
    assert_eq!(
        count(
            &dir,
            &format!("SELECT count(*) FROM media_files WHERE message_id = {survivor}")
        ),
        1
    );
}

#[test]
fn merge_never_resurrects_content_from_a_tombstone_pair() {
    for tombstone_first in [true, false] {
        let (dir, mut s) = setup();
        s.ingest_batch(&[from_lid("m1")], 1).unwrap();
        s.ingest_batch(&[from_phone("m1")], 2).unwrap();
        let order = if tombstone_first { "min" } else { "max" };
        db(&dir)
            .execute_batch(&format!(
                "UPDATE messages SET state = 'revoked', revoked_ms = 7, text = NULL
                 WHERE id = (SELECT {order}(id) FROM messages)"
            ))
            .unwrap();

        s.learn_identity(&work(), PN, LID).unwrap();

        assert_eq!(messages(&dir), 1);
        assert_eq!(column::<String>(&dir, "state", "m1"), "revoked");
        assert_eq!(column::<i64>(&dir, "revoked_ms", "m1"), 7);
        assert_eq!(column::<Option<String>>(&dir, "text", "m1"), None);
        assert_eq!(fts_hits(&dir, "needle"), 0);
        assert_fts_consistent(&dir);
    }
}

#[test]
fn merge_keeps_the_newest_edit_and_shortest_expiry() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[from_lid("m1")], 1).unwrap();
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    let conn = db(&dir);
    conn.execute_batch(
        "UPDATE messages SET expires_at = 900 WHERE id = (SELECT min(id) FROM messages);
         UPDATE messages SET text = 'edited replacement', edited_ms = 5, expires_at = 500
         WHERE id = (SELECT max(id) FROM messages);",
    )
    .unwrap();

    s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(column::<String>(&dir, "text", "m1"), "edited replacement");
    assert_eq!(column::<i64>(&dir, "edited_ms", "m1"), 5);
    assert_eq!(column::<i64>(&dir, "expires_at", "m1"), 500);
    assert_eq!(fts_hits(&dir, "needle"), 0);
    assert_eq!(fts_hits(&dir, "replacement"), 1);
    assert_fts_consistent(&dir);
}

#[test]
fn merge_keeps_readable_copy_and_corrects_undecryptable_count() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[input(IncomingMessage {
            kind: MessageKind::Undecryptable,
            ..msg("m1", LID, LID)
        })],
        1,
    )
    .unwrap();
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    assert_eq!(undecryptable(&s), 1);

    s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(column::<String>(&dir, "kind", "m1"), "text");
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
    assert_eq!(undecryptable(&s), 0);
    assert_eq!(fts_hits(&dir, "needle"), 1);
    assert_fts_consistent(&dir);
}

#[test]
fn merge_of_two_undecryptable_rows_counts_one() {
    let (dir, mut s) = setup();
    for (chat, ts) in [(LID, 1), (PN, 2)] {
        s.ingest_batch(
            &[input(IncomingMessage {
                kind: MessageKind::Undecryptable,
                ..msg("m1", chat, chat)
            })],
            ts,
        )
        .unwrap();
    }
    assert_eq!(undecryptable(&s), 2);
    s.learn_identity(&work(), PN, LID).unwrap();
    assert_eq!(messages(&dir), 1);
    assert_eq!(undecryptable(&s), 1);
}

#[test]
fn failed_merge_changes_nothing() {
    let (dir, mut s) = setup();
    let a = s.ingest_batch(&[from_lid("m1")], 1).unwrap().inserted[0];
    s.ingest_batch(&[from_phone("m1")], 2).unwrap();
    let conn = db(&dir);
    conn.execute_batch(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON messages
         BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
    )
    .unwrap();

    assert!(s.learn_identity(&work(), PN, LID).is_err());

    assert_eq!((messages(&dir), events(&dir)), (2, 2));
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 0);
    assert_eq!(
        count(
            &dir,
            &format!("SELECT count(*) FROM messages WHERE canonical_sender = '{LID}'")
        ),
        1
    );
    assert_fts_consistent(&dir);

    conn.execute_batch("DROP TRIGGER fail_delete").unwrap();
    assert_eq!(
        s.learn_identity(&work(), PN, LID)
            .unwrap()
            .merged_duplicates,
        1
    );
    assert_eq!(single_message_seq(&dir, "m1"), a);
}

#[test]
fn merge_retypes_the_readable_event_when_the_placeholder_came_first() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    let second = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap()
        .inserted[0];

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(
        report,
        MergeReport {
            rewritten: 1,
            merged_duplicates: 1,
            latest_seq: Some(second),
        }
    );
    let expected = vec![received(first), updated(second)];
    assert_eq!(message_events(&dir, "m1"), expected);
    assert_eq!(events(&dir), 2);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
    assert_eq!(undecryptable(&s), 0);
    assert_fts_consistent(&dir);

    // Idempotent: nothing more is announced, by a relearn or a redelivery.
    assert_eq!(
        s.learn_identity(&work(), PN, LID).unwrap(),
        MergeReport::default()
    );
    let replay = s
        .ingest_batch(&[readable("m1", LID, Origin::Live)], 3)
        .unwrap();
    assert_eq!((replay.inserted.len(), replay.duplicates), (0, 1));
    assert_eq!(message_events(&dir, "m1"), expected);
}

#[test]
fn merge_appends_an_update_when_only_the_kept_placeholder_had_an_event() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    s.ingest_batch(&[readable("m1", PN, Origin::History)], 2)
        .unwrap();

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    let update = report.latest_seq.expect("a new event to announce");
    assert!(update > first);
    let expected = vec![received(first), updated(update)];
    assert_eq!(message_events(&dir, "m1"), expected);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
    assert_eq!(
        s.learn_identity(&work(), PN, LID).unwrap(),
        MergeReport::default()
    );
    assert_eq!(message_events(&dir, "m1"), expected);
}

#[test]
fn merge_appends_an_update_when_the_kept_readable_row_had_no_event() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[readable("m1", PN, Origin::History)], 1)
        .unwrap();
    let placeholder_seq = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 2)
        .unwrap()
        .inserted[0];

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    let update = report.latest_seq.expect("a new event to announce");
    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(placeholder_seq), updated(update)]
    );
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
}

#[test]
fn merge_of_an_unannounced_placeholder_keeps_the_received_event() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[placeholder("m1", LID, Origin::History)], 1)
        .unwrap();
    let live = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap()
        .inserted[0];

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(report.latest_seq, None);
    assert_eq!(message_events(&dir, "m1"), vec![received(live)]);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
}

#[test]
fn merge_with_the_readable_event_first_keeps_the_drop_behavior() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    s.ingest_batch(&[placeholder("m1", LID, Origin::Live)], 2)
        .unwrap();

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(report.latest_seq, None);
    assert_eq!(message_events(&dir, "m1"), vec![received(first)]);
    assert_eq!(events(&dir), 1);
    assert_eq!(column::<String>(&dir, "state", "m1"), "present");
}

#[test]
fn merge_retypes_a_kept_event_newer_than_the_placeholder_event() {
    let (dir, mut s) = setup();
    // The earliest row is readable, but its event is newer than the
    // placeholder's, so a consumer can have seen the placeholder first.
    s.ingest_batch(&[placeholder("m1", LID, Origin::History)], 1)
        .unwrap();
    let placeholder_seq = s
        .ingest_batch(&[placeholder("m1", PN, Origin::Live)], 2)
        .unwrap()
        .inserted[0];
    let readable_seq = s
        .ingest_batch(&[readable("m1", LID, Origin::Live)], 3)
        .unwrap()
        .inserted[0];
    assert!(readable_seq > placeholder_seq);

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(report.latest_seq, Some(readable_seq));
    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(placeholder_seq), updated(readable_seq)]
    );
}

#[test]
fn merge_of_many_copies_emits_exactly_one_update() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    let rest = s
        .ingest_batch(
            &[
                input(msg("m1", PN, LID)),
                input(msg("m1", LID, PN)),
                input(msg("m1", PN, PN)),
            ],
            2,
        )
        .unwrap();
    let last = *rest.inserted.last().unwrap();

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(report.merged_duplicates, 3);
    assert_eq!(report.latest_seq, Some(last));
    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(first), updated(last)]
    );
    assert_eq!(events(&dir), 2);
    assert_eq!(undecryptable(&s), 0);
}

#[test]
fn merge_without_recovery_reports_no_seq() {
    for make in [readable, placeholder] {
        let (dir, mut s) = setup();
        let first = s
            .ingest_batch(&[make("m1", LID, Origin::Live)], 1)
            .unwrap()
            .inserted[0];
        s.ingest_batch(&[make("m1", PN, Origin::Live)], 2).unwrap();

        let report = s.learn_identity(&work(), PN, LID).unwrap();

        assert_eq!(report.merged_duplicates, 1);
        assert_eq!(report.latest_seq, None);
        assert_eq!(message_events(&dir, "m1"), vec![received(first)]);
    }
}

#[test]
fn merge_of_a_placeholder_and_a_tombstone_stays_content_free() {
    for placeholder_first in [true, false] {
        let (dir, mut s) = setup();
        let (first, second) = if placeholder_first {
            (
                placeholder("m1", LID, Origin::Live),
                readable("m1", PN, Origin::Live),
            )
        } else {
            (
                readable("m1", LID, Origin::Live),
                placeholder("m1", PN, Origin::Live),
            )
        };
        s.ingest_batch(&[first], 1).unwrap();
        s.ingest_batch(&[second], 2).unwrap();
        db(&dir)
            .execute_batch(
                "UPDATE messages SET state = 'revoked', revoked_ms = 7, text = NULL
                 WHERE state = 'present'",
            )
            .unwrap();

        let report = s.learn_identity(&work(), PN, LID).unwrap();

        assert_eq!(report.latest_seq, None);
        assert_eq!(column::<String>(&dir, "state", "m1"), "revoked");
        assert_eq!(column::<Option<String>>(&dir, "text", "m1"), None);
        assert_eq!(fts_hits(&dir, "needle"), 0);
        assert_eq!(
            count(
                &dir,
                "SELECT count(*) FROM events WHERE type = 'message.updated'"
            ),
            0
        );
        assert_fts_consistent(&dir);
    }
}

#[test]
fn failed_merge_keeps_event_types() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    let second = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap()
        .inserted[0];
    db(&dir)
        .execute_batch(
            "CREATE TRIGGER fail_delete BEFORE DELETE ON messages
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .unwrap();

    assert!(s.learn_identity(&work(), PN, LID).is_err());

    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(first), received(second)]
    );
    assert_eq!(undecryptable(&s), 1);
}

#[test]
fn ingest_reports_a_retyped_merge_event_for_waking() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    let second = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap()
        .inserted[0];
    let teaches = input(IncomingMessage {
        sender_alt: Some(LID.to_owned()),
        ..msg("m1", PN, PN)
    });

    let out = s.ingest_batch(&[teaches], 3).unwrap();

    assert!(out.inserted.is_empty(), "the retyped event is not new");
    assert_eq!(out.duplicates, 1);
    assert_eq!(out.latest_seq, Some(second));
    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(first), updated(second)]
    );
}

#[test]
fn ingest_reports_an_appended_merge_event() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    s.ingest_batch(&[readable("m1", PN, Origin::History)], 2)
        .unwrap();
    let teaches = input(IncomingMessage {
        sender_alt: Some(LID.to_owned()),
        ..msg("m1", PN, PN)
    });

    let out = s.ingest_batch(&[teaches], 77).unwrap();

    assert_eq!((out.inserted.len(), out.duplicates), (1, 1));
    let update = out.inserted[0];
    assert_eq!(out.latest_seq, Some(update));
    assert_eq!(
        message_events(&dir, "m1"),
        vec![received(first), updated(update)]
    );
    assert_eq!(
        count(
            &dir,
            &format!("SELECT ts_ms FROM events WHERE seq = {}", update.0)
        ),
        77
    );
}

#[test]
fn alt_fields_learn_the_mapping_in_the_same_batch() {
    let (dir, mut s) = setup();
    let first = s.ingest_batch(&[from_lid("m1")], 1).unwrap().inserted[0];
    let with_alt = input(IncomingMessage {
        chat_alt: Some(LID.to_owned()),
        sender_alt: Some("987654321:7@lid".to_owned()),
        ..msg("m1", PN, "15551234567:2@s.whatsapp.net")
    });
    let out = s.ingest_batch(&[with_alt], 2).unwrap();
    assert!(out.inserted.is_empty());
    assert_eq!(out.duplicates, 1);
    assert_eq!(single_message_seq(&dir, "m1"), first);
    let aliases = s.aliases_for(&work(), LID).unwrap();
    assert!(aliases.contains(&PN.to_owned()));
}

#[test]
fn group_chat_alt_is_not_a_person_mapping() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[input(IncomingMessage {
            chat_alt: Some(LID.to_owned()),
            ..group_msg("m1", PN)
        })],
        1,
    )
    .unwrap();
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 0);
    assert_eq!(column::<String>(&dir, "canonical_chat", "m1"), GROUP);
}

#[test]
fn alt_pair_that_is_not_phone_and_lid_is_ignored() {
    let (dir, mut s) = setup();
    s.ingest_batch(
        &[input(IncomingMessage {
            sender_alt: Some(OTHER_PN.to_owned()),
            chat_alt: Some("garbage".to_owned()),
            ..msg("m1", PN, PN)
        })],
        1,
    )
    .unwrap();
    assert_eq!(messages(&dir), 1);
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 0);
}

#[test]
fn mid_batch_merge_reports_only_surviving_seqs() {
    let (dir, mut s) = setup();
    let original = s.ingest_batch(&[from_phone("m1")], 1).unwrap().inserted[0];
    // m1 via LID inserts a row; the next message teaches the mapping, which
    // merges that row back into the original.
    let teaches = input(IncomingMessage {
        sender_alt: Some(PN.to_owned()),
        ..msg("m2", LID, LID)
    });
    let out = s.ingest_batch(&[from_lid("m1"), teaches], 2).unwrap();
    assert_eq!(out.inserted.len(), 1, "only m2 is new");
    assert_eq!(out.duplicates, 1);
    assert_eq!(out.latest_seq, Some(out.inserted[0]));
    assert_eq!(single_message_seq(&dir, "m1"), original);
    assert_eq!(single_message_seq(&dir, "m2"), out.inserted[0]);
}

#[test]
fn conflicting_mapping_keeps_the_first_and_never_blocks_ingest() {
    let (dir, mut s) = setup();
    s.learn_identity(&work(), PN, LID).unwrap();

    // The same phone with another LID, and the same LID with another phone.
    for (phone, lid) in [(PN, OTHER_LID), (OTHER_PN, LID)] {
        assert_eq!(
            s.learn_identity(&work(), phone, lid).unwrap(),
            MergeReport {
                rewritten: 0,
                merged_duplicates: 0,
                latest_seq: None,
            }
        );
    }
    let conflicting = input(IncomingMessage {
        sender_alt: Some(OTHER_LID.to_owned()),
        ..msg("m1", PN, PN)
    });
    assert_eq!(s.ingest_batch(&[conflicting], 1).unwrap().inserted.len(), 1);

    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 1);
    assert!(
        !s.aliases_for(&work(), PN)
            .unwrap()
            .contains(&OTHER_LID.to_owned())
    );
    assert_eq!(s.aliases_for(&work(), OTHER_LID).unwrap(), vec![OTHER_LID]);
}

#[test]
fn learn_identity_rejects_bad_input() {
    let (dir, mut s) = setup();
    for (phone, lid) in [
        (LID, PN),
        (PN, PN),
        (GROUP, LID),
        (PN, GROUP),
        ("15551234567", LID),
        ("15551234567:evil@s.whatsapp.net", LID),
        (PN, "abc@lid"),
    ] {
        assert_eq!(
            s.learn_identity(&work(), phone, lid),
            Err(StoreError::InvalidState)
        );
    }
    assert_eq!(
        s.learn_identity(&AccountLabel::parse("ghost").unwrap(), PN, LID),
        Err(StoreError::NotFound)
    );
    assert_eq!(count(&dir, "SELECT count(*) FROM identities"), 0);
}

#[test]
fn learn_identity_normalizes_device_suffixes() {
    let (dir, mut s) = setup();
    s.learn_identity(&work(), "15551234567:3@s.whatsapp.net", "987654321:4@lid")
        .unwrap();
    let (phone, stored_lid): (String, String) = db(&dir)
        .query_row("SELECT phone_jid, lid FROM identities", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((phone.as_str(), stored_lid.as_str()), (PN, LID));
}

// ---- aliases ----

#[test]
fn aliases_strip_device_and_add_phone_digits() {
    let (_dir, s) = setup();
    assert_eq!(
        s.aliases_for(&work(), "15551234567:3@s.whatsapp.net")
            .unwrap(),
        vec![PN, "15551234567"]
    );
    assert_eq!(
        s.aliases_for(&work(), "987654321:4@lid").unwrap(),
        vec![LID]
    );
}

#[test]
fn aliases_resolve_through_a_mapping_in_both_directions() {
    let (_dir, mut s) = setup();
    s.learn_identity(&work(), PN, LID).unwrap();
    for jid in [PN, LID, "15551234567:9@s.whatsapp.net", "987654321:2@lid"] {
        let mut aliases = s.aliases_for(&work(), jid).unwrap();
        aliases.sort();
        assert_eq!(aliases, vec!["15551234567", PN, LID], "{jid}");
    }
    assert_eq!(s.aliases_for(&personal(), LID).unwrap(), vec![LID]);
}

#[test]
fn aliases_leave_other_inputs_alone() {
    let (_dir, s) = setup();
    assert_eq!(s.aliases_for(&work(), GROUP).unwrap(), vec![GROUP]);
    assert_eq!(
        s.aliases_for(&work(), "120363000000:3@g.us").unwrap(),
        vec!["120363000000:3@g.us"]
    );
    assert_eq!(
        s.aliases_for(&work(), "15551234567:evil@s.whatsapp.net")
            .unwrap(),
        vec!["15551234567:evil@s.whatsapp.net"]
    );
    assert!(s.aliases_for(&work(), "15551234567").unwrap().is_empty());
    assert!(s.aliases_for(&work(), "").unwrap().is_empty());
}

// ---- allowlist through identities ----

#[test]
fn allowlisted_phone_matches_its_linked_lid() {
    let (_dir, mut s) = setup();
    s.allowlist_add(&work(), &ChatRef::parse("+1 555 123 4567").unwrap())
        .unwrap();
    assert!(!s.is_allowlisted(&work(), LID).unwrap(), "unknown mapping");
    s.learn_identity(&work(), PN, LID).unwrap();
    assert!(s.is_allowlisted(&work(), LID).unwrap());
    assert!(s.is_allowlisted(&work(), "987654321:4@lid").unwrap());
    assert!(!s.is_allowlisted(&work(), OTHER_LID).unwrap());
    assert!(!s.is_allowlisted(&personal(), LID).unwrap());
}

#[test]
fn allowlisted_lid_matches_its_linked_phone() {
    let (_dir, mut s) = setup();
    s.allowlist_add(&work(), &ChatRef::parse(LID).unwrap())
        .unwrap();
    assert!(!s.is_allowlisted(&work(), PN).unwrap());
    s.learn_identity(&work(), PN, LID).unwrap();
    assert!(s.is_allowlisted(&work(), PN).unwrap());
    assert!(
        s.is_allowlisted(&work(), "15551234567:5@s.whatsapp.net")
            .unwrap()
    );
}

#[test]
fn allowlist_rejects_a_non_numeric_device_suffix() {
    let (_dir, mut s) = setup();
    s.allowlist_add(&work(), &ChatRef::parse("15551234567").unwrap())
        .unwrap();
    for bad in [
        "15551234567:evil@s.whatsapp.net",
        "15551234567:@s.whatsapp.net",
        "15551234567:1:2@s.whatsapp.net",
        "15551234567:1a@s.whatsapp.net",
    ] {
        assert!(!s.is_allowlisted(&work(), bad).unwrap(), "{bad}");
    }
    assert!(
        s.is_allowlisted(&work(), "15551234567:12@s.whatsapp.net")
            .unwrap()
    );
}

#[test]
fn conflicting_mapping_never_expands_a_phone_allowlist() {
    let (_dir, mut s) = setup();
    s.allowlist_add(&work(), &ChatRef::parse(PN).unwrap())
        .unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    assert!(s.is_allowlisted(&work(), LID).unwrap(), "real mapping");

    // Direct, and through alt fields on an ingested message.
    s.learn_identity(&work(), PN, OTHER_LID).unwrap();
    let conflicting = input(IncomingMessage {
        chat_alt: Some(OTHER_LID.to_owned()),
        sender_alt: Some(OTHER_LID.to_owned()),
        ..msg("m1", PN, PN)
    });
    s.ingest_batch(&[conflicting], 1).unwrap();

    assert!(!s.is_allowlisted(&work(), OTHER_LID).unwrap());
    assert!(!s.is_allowlisted(&work(), "111222333:4@lid").unwrap());
    assert!(s.is_allowlisted(&work(), PN).unwrap());
    assert!(s.is_allowlisted(&work(), LID).unwrap());
}

#[test]
fn conflicting_mapping_never_expands_a_lid_allowlist() {
    let (_dir, mut s) = setup();
    s.allowlist_add(&work(), &ChatRef::parse(LID).unwrap())
        .unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    assert!(s.is_allowlisted(&work(), PN).unwrap(), "real mapping");

    s.learn_identity(&work(), OTHER_PN, LID).unwrap();
    let conflicting = input(IncomingMessage {
        chat_alt: Some(LID.to_owned()),
        sender_alt: Some(LID.to_owned()),
        ..msg("m1", OTHER_PN, OTHER_PN)
    });
    s.ingest_batch(&[conflicting], 1).unwrap();

    assert!(!s.is_allowlisted(&work(), OTHER_PN).unwrap());
    assert!(
        !s.is_allowlisted(&work(), "15557654321:2@s.whatsapp.net")
            .unwrap()
    );
    assert!(s.is_allowlisted(&work(), LID).unwrap());
    assert!(s.is_allowlisted(&work(), PN).unwrap());
}

// ---- mutations ----

#[test]
fn mutation_is_a_no_op_for_now() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[live("m1")], 1).unwrap();
    let revoke = Mutation::Revoke {
        account: work(),
        chat: PN.to_owned(),
        sender: PN.to_owned(),
        target_id: "m1".to_owned(),
    };
    assert_eq!(
        s.apply_mutation(&revoke, 2).unwrap(),
        MutationOutcome::default()
    );
    let out = s
        .ingest_batch(&[SessionInput::Mutation(revoke)], 3)
        .unwrap();
    assert!(out.inserted.is_empty());
    assert!(out.purged_media.is_empty());
    assert_eq!(out.latest_seq, None);
    assert_eq!((messages(&dir), events(&dir)), (1, 1));
    assert_eq!(column::<String>(&dir, "text", "m1"), "needle m1");
}

fn view_once(id: &str, jid: &str) -> SessionInput {
    input(IncomingMessage {
        kind: MessageKind::ViewOnce,
        ..msg(id, jid, jid)
    })
}

#[test]
fn placeholder_merged_with_later_view_once_is_announced() {
    let (dir, mut s) = setup();
    let first = s
        .ingest_batch(&[placeholder("m1", LID, Origin::Live)], 1)
        .unwrap()
        .inserted[0];
    let second = s.ingest_batch(&[view_once("m1", PN)], 2).unwrap().inserted[0];

    let report = s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(column::<String>(&dir, "kind", "m1"), "view_once");
    assert_eq!(column::<String>(&dir, "state", "m1"), "view_once");
    assert_eq!(
        message_events(&dir, "m1"),
        [received(first), updated(second)]
    );
    assert_eq!(report.latest_seq, Some(second));
    assert_eq!(undecryptable(&s), 0);
}

#[test]
fn view_once_merged_with_later_placeholder_stays_view_once() {
    let (dir, mut s) = setup();
    let first = s.ingest_batch(&[view_once("m1", LID)], 1).unwrap().inserted[0];
    s.ingest_batch(&[placeholder("m1", PN, Origin::Live)], 2)
        .unwrap();

    s.learn_identity(&work(), PN, LID).unwrap();

    assert_eq!(column::<String>(&dir, "kind", "m1"), "view_once");
    assert_eq!(column::<String>(&dir, "state", "m1"), "view_once");
    assert_eq!(message_events(&dir, "m1"), [received(first)]);
    assert_eq!(undecryptable(&s), 0);
}

#[test]
fn live_delivery_after_history_is_announced_once() {
    for origin in [Origin::Live, Origin::Offline, Origin::Recovered] {
        let (dir, mut s) = setup();
        s.ingest_batch(&[readable("m1", PN, Origin::History)], 1)
            .unwrap();

        let announced = s.ingest_batch(&[readable("m1", PN, origin)], 2).unwrap();
        assert_eq!(announced.inserted.len(), 1);
        assert_eq!(announced.duplicates, 0);
        assert_eq!(
            message_events(&dir, "m1"),
            [received(announced.inserted[0])]
        );
        assert_ne!(column::<String>(&dir, "origin", "m1"), "history");

        let replay = s.ingest_batch(&[readable("m1", PN, origin)], 3).unwrap();
        assert!(replay.inserted.is_empty());
        assert_eq!(replay.duplicates, 1);
    }
}

#[test]
fn live_redelivery_after_event_retention_is_not_reannounced() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[readable("m1", PN, Origin::History)], 1)
        .unwrap();
    s.ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap();
    db(&dir).execute("DELETE FROM events", []).unwrap();

    let replay = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 3)
        .unwrap();

    assert!(replay.inserted.is_empty());
    assert_eq!(events(&dir), 0);
}

#[test]
fn history_redelivery_of_history_row_stays_silent() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[readable("m1", PN, Origin::History)], 1)
        .unwrap();
    let replay = s
        .ingest_batch(&[readable("m1", PN, Origin::History)], 2)
        .unwrap();
    assert!(replay.inserted.is_empty());
    assert_eq!(events(&dir), 0);
}

#[test]
fn live_fill_of_history_placeholder_is_not_reannounced_after_retention() {
    let (dir, mut s) = setup();
    s.ingest_batch(&[placeholder("m1", PN, Origin::History)], 1)
        .unwrap();
    s.ingest_batch(&[readable("m1", PN, Origin::Live)], 2)
        .unwrap();
    assert_eq!(column::<String>(&dir, "origin", "m1"), "live");
    db(&dir).execute("DELETE FROM events", []).unwrap();

    let replay = s
        .ingest_batch(&[readable("m1", PN, Origin::Live)], 3)
        .unwrap();

    assert!(replay.inserted.is_empty());
}
