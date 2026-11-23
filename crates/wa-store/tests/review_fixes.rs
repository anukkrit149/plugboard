use rusqlite::{Connection, params};
use wa_domain::{
    AccountLabel, ChatRef, EventFilter, Grant, IncomingMessage, MessageKind, Mutation, Origin,
    OutboxState, Seq, SessionInput,
};
use wa_store::{Paths, Store, StoreError};

const PN: &str = "15551234567@s.whatsapp.net";
const LID: &str = "987654321@lid";
const OTHER: &str = "15557654321@s.whatsapp.net";
const GROUP: &str = "120363000000@g.us";
const DAY: u32 = 86_400;
const DAY_MS: i64 = 86_400_000;
const MAX_FRAME: usize = 1_048_576;

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn setup() -> (tempfile::TempDir, Store, Grant) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), None).unwrap();
    let (g, _) = s.create_grant("/p", &[work()], true).unwrap();
    (dir, s, g)
}

fn db(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("home/app.db")).unwrap()
}

fn base(id: &str) -> IncomingMessage {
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
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    }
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

fn timer(secs: Option<u32>) -> Mutation {
    Mutation::ChatTimer {
        account: work(),
        chat: PN.to_owned(),
        secs,
    }
}

#[test]
fn one_message_timer_does_not_change_the_chat() {
    let (dir, mut s, _g) = setup();
    let attacker = IncomingMessage {
        ephemeral_secs: Some(1),
        ..base("attacker")
    };
    s.ingest_batch(&[SessionInput::Message(attacker)], 1_000)
        .unwrap();
    for (id, origin) in [("live", Origin::Live), ("offline", Origin::Offline)] {
        let plain = IncomingMessage {
            ts_ms: 2_000,
            origin,
            ..base(id)
        };
        s.ingest_batch(&[SessionInput::Message(plain)], 2_000)
            .unwrap();
        assert_eq!(expires(&dir, id), None, "{id}");
    }
    s.sweep(100_000).unwrap();
    let text: Option<String> = db(&dir)
        .query_row("SELECT text FROM messages WHERE msg_id = 'live'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(text.as_deref(), Some("hello"));
}

#[test]
fn only_replays_inherit_a_valid_chat_timer() {
    let (dir, mut s, _g) = setup();
    s.ingest_batch(&[SessionInput::Message(base("seed"))], 1)
        .unwrap();
    s.apply_mutation(&timer(Some(DAY)), 2).unwrap();
    for (id, origin, want) in [
        ("live", Origin::Live, None),
        ("offline", Origin::Offline, Some(5_000 + DAY_MS)),
        ("recovered", Origin::Recovered, Some(5_000 + DAY_MS)),
        ("history", Origin::History, None),
    ] {
        let m = IncomingMessage {
            ts_ms: 5_000,
            origin,
            ..base(id)
        };
        s.ingest_batch(&[SessionInput::Message(m)], 6_000).unwrap();
        assert_eq!(expires(&dir, id), want, "{id}");
    }
}

#[test]
fn implausibly_short_chat_timer_is_ignored() {
    let (dir, mut s, _g) = setup();
    s.ingest_batch(&[SessionInput::Message(base("seed"))], 1)
        .unwrap();
    s.apply_mutation(&timer(Some(1)), 2).unwrap();
    let m = IncomingMessage {
        ts_ms: 5_000,
        origin: Origin::Offline,
        ..base("after")
    };
    s.ingest_batch(&[SessionInput::Message(m)], 6_000).unwrap();
    assert_eq!(expires(&dir, "after"), None);
}

#[test]
fn large_event_batches_fit_a_frame_and_all_arrive() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    let batch: Vec<_> = (0..20)
        .map(|i| {
            SessionInput::Message(IncomingMessage {
                text: Some("x".repeat(60_000)),
                ..base(&format!("m{i}"))
            })
        })
        .collect();
    s.ingest_batch(&batch, 1).unwrap();
    let mut seen = 0;
    let mut ack = None;
    for _ in 0..25 {
        let got = s.lease_and_read(&g, "sub", "h", ack, 100, 2).unwrap();
        if got.events.is_empty() {
            break;
        }
        assert!(serde_json::to_vec(&got.events).unwrap().len() < MAX_FRAME);
        seen += got.events.len();
        ack = Some(got.latest_seq);
    }
    assert_eq!(seen, 20);
}

#[test]
fn oversized_text_and_names_are_capped_on_valid_boundaries() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    let huge = IncomingMessage {
        text: Some("é".repeat(1_000_000)),
        display_name: Some("n".repeat(10_000)),
        ..base("huge")
    };
    s.ingest_batch(&[SessionInput::Message(huge)], 1).unwrap();
    let got = s.lease_and_read(&g, "sub", "h", None, 10, 2).unwrap();
    let view = got.events[0].message.as_ref().unwrap();
    let text = view.external_untrusted.text.as_ref().unwrap();
    assert!(text.len() <= 65_536 && text.ends_with('é'));
    assert!(view.external_untrusted.display_name.as_ref().unwrap().len() <= 256);
    assert!(serde_json::to_vec(&got.events).unwrap().len() < MAX_FRAME);
}

#[test]
fn message_pages_and_search_fit_a_frame() {
    let (_d, mut s, g) = setup();
    let batch: Vec<_> = (0..30)
        .map(|i| {
            SessionInput::Message(IncomingMessage {
                ts_ms: i,
                text: Some(format!("needle {}", "y".repeat(60_000))),
                ..base(&format!("m{i}"))
            })
        })
        .collect();
    s.ingest_batch(&batch, 1).unwrap();
    let chat = ChatRef::parse(PN).unwrap();
    let mut cursor: Option<String> = None;
    let mut total = 0;
    loop {
        let page = s
            .get_messages(&g, &work(), &chat, 200, cursor.as_deref())
            .unwrap();
        assert!(serde_json::to_vec(&page.items).unwrap().len() < MAX_FRAME);
        total += page.items.len();
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(total, 30);
    let found = s.search_messages(&g, "needle", None, None, 200).unwrap();
    assert!(!found.is_empty());
    assert!(serde_json::to_vec(&found).unwrap().len() < MAX_FRAME);
}

fn raw_events(dir: &tempfile::TempDir, n: i64) {
    let mut conn = db(dir);
    let tx = conn.transaction().unwrap();
    for _ in 0..n {
        tx.execute(
            "INSERT INTO events (type, account, ts_ms) VALUES ('message.received', 'work', 5)",
            [],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn chat_filter(jid: &str) -> EventFilter {
    EventFilter {
        chats: Some(vec![ChatRef::parse(jid).unwrap()]),
        ..EventFilter::default()
    }
}

#[test]
fn narrow_filters_examine_a_bounded_window_and_still_find_events() {
    let (dir, mut s, g) = setup();
    s.create_subscription(&g, "sub", chat_filter(PN)).unwrap();
    raw_events(&dir, 5_000);
    s.ingest_batch(&[SessionInput::Message(base("wanted"))], 6)
        .unwrap();
    let first = s.lease_and_read(&g, "sub", "h", None, 10, 7).unwrap();
    assert!(first.events.is_empty());
    assert!(first.more_pending);
    let mut found = None;
    for _ in 0..10 {
        let got = s.lease_and_read(&g, "sub", "h", None, 10, 8).unwrap();
        if !got.events.is_empty() {
            found = Some(got);
            break;
        }
    }
    assert_eq!(
        found.unwrap().events[0].message.as_ref().unwrap().id,
        "wanted"
    );
}

#[test]
fn peek_resumes_from_its_scan_position() {
    let (dir, mut s, g) = setup();
    s.create_subscription(&g, "sub", chat_filter(PN)).unwrap();
    raw_events(&dir, 5_000);
    s.ingest_batch(&[SessionInput::Message(base("wanted"))], 6)
        .unwrap();
    let mut from = Seq(0);
    let mut hit = None;
    for _ in 0..10 {
        let peek = s.peek_from(&g, "sub", from, false).unwrap();
        if peek.count > 0 {
            hit = Some(peek);
            break;
        }
        assert!(peek.scanned_through.0 > from.0);
        from = peek.scanned_through;
    }
    let hit = hit.unwrap();
    assert_eq!(hit.count, 1);
    assert_eq!(hit.account, Some(work()));
}

#[test]
fn channel_peek_rejects_an_unfiltered_subscription() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "open", EventFilter::default())
        .unwrap();
    assert_eq!(
        s.peek_from(&g, "open", Seq(0), true).err(),
        Some(StoreError::InvalidState)
    );
    assert!(s.peek_from(&g, "open", Seq(0), false).is_ok());
}

#[test]
fn truncation_is_reported_once_without_new_events() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    let now = 40 * DAY_MS;
    s.ingest_batch(&[SessionInput::Message(base("old"))], now - 31 * DAY_MS)
        .unwrap();
    s.sweep(now).unwrap();
    assert!(
        s.lease_and_read(&g, "sub", "h", None, 10, now)
            .unwrap()
            .truncated
    );
    assert!(
        !s.lease_and_read(&g, "sub", "h", None, 10, now + 1)
            .unwrap()
            .truncated
    );
}

#[test]
fn allowlist_remove_works_through_a_linked_identity() {
    let (_d, mut s, _g) = setup();
    s.allowlist_add(&work(), &ChatRef::parse(PN).unwrap())
        .unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    assert!(s.is_allowlisted(&work(), LID).unwrap());
    assert!(
        s.allowlist_remove(&work(), &ChatRef::parse(LID).unwrap())
            .unwrap()
    );
    assert!(!s.is_allowlisted(&work(), PN).unwrap());
    assert!(
        !s.allowlist_remove(&work(), &ChatRef::parse(OTHER).unwrap())
            .unwrap()
    );
}

#[test]
fn revoking_a_grant_denies_its_pending_sends() {
    let (dir, mut s, g) = setup();
    let id = s
        .outbox_create(&g, &work(), PN, "secret", OutboxState::Pending, 1)
        .unwrap();
    s.revoke_grant("/p", 2).unwrap();
    let item = s.outbox_get(id).unwrap().unwrap();
    assert_eq!(item.state, OutboxState::Denied);
    assert_eq!(item.text, None);
    assert_eq!(s.active_grant(g.id).unwrap(), None);
    let _ = dir;
}

#[test]
fn group_name_is_stored_and_searchable() {
    let (_d, mut s, g) = setup();
    let name = Mutation::ChatName {
        account: work(),
        chat: GROUP.to_owned(),
        name: "Project Falcon".to_owned(),
    };
    s.apply_mutation(&name, 1).unwrap();
    let found = s.list_chats(&g, None, Some("falcon"), 10, None).unwrap();
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].jid, GROUP);
    assert!(found.items[0].is_group);
    assert_eq!(
        found.items[0].external_untrusted.chat_name.as_deref(),
        Some("Project Falcon")
    );
}

#[test]
fn media_lookups_support_reuse_and_reconciliation() {
    let (dir, mut s, g) = setup();
    s.ingest_batch(&[SessionInput::Message(base("m1"))], 1)
        .unwrap();
    let row: i64 = db(&dir)
        .query_row("SELECT id FROM messages", [], |r| r.get(0))
        .unwrap();
    let path = dir.path().join("a.jpg");
    s.record_media_file(row, g.id, &path, 1).unwrap();
    assert_eq!(s.media_file_for(row, g.id).unwrap(), Some(path.clone()));
    assert_eq!(s.all_media_paths().unwrap(), [path]);
}

#[test]
fn fts_is_only_rewritten_when_text_changes() {
    let (dir, _s, _g) = setup();
    let sql: String = db(&dir)
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'messages_fts_au'",
            params![],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sql.contains("UPDATE OF text"));
}
