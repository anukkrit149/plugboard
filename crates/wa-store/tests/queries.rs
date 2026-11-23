use rusqlite::{Connection, params};
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, ContentState, EventFilter, EventType, Grant,
    IncomingMessage, MessageKind, Mutation, Origin, OutboxState, Seq, SessionInput,
};
use wa_store::{Paths, Store, StoreError};

const PN: &str = "15551234567@s.whatsapp.net";
const OTHER: &str = "15557654321@s.whatsapp.net";
const LID: &str = "987654321@lid";
const DAY_MS: i64 = 86_400_000;

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn personal() -> AccountLabel {
    AccountLabel::parse("personal").unwrap()
}

fn setup() -> (tempfile::TempDir, Store, Grant) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), None).unwrap();
    s.add_account(&personal(), None).unwrap();
    let (g, _) = s.create_grant("/project", &[work()], true).unwrap();
    (dir, s, g)
}

fn db(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("home/app.db")).unwrap()
}

fn msg(account: AccountLabel, id: &str, chat: &str, text: &str, ts: i64) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account,
        chat: chat.to_owned(),
        chat_alt: None,
        sender: chat.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: ts,
        from_me: false,
        is_group: false,
        display_name: Some("Asha".to_owned()),
        kind: MessageKind::Text,
        text: Some(text.to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    })
}

fn m(id: &str, text: &str) -> SessionInput {
    msg(work(), id, PN, text, 1_000)
}

fn seqs(batch: &wa_store::EventBatch) -> Vec<i64> {
    batch.events.iter().map(|e| e.seq.0).collect()
}

#[test]
fn every_query_is_limited_to_granted_accounts() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(
        &[
            msg(work(), "w1", PN, "sharedword", 1),
            msg(personal(), "p1", OTHER, "sharedword", 2),
        ],
        3,
    )
    .unwrap();
    s.set_account_status(&personal(), &AccountStatus::Connected, 4)
        .unwrap();
    s.create_subscription(&g, "before", EventFilter::default())
        .unwrap();
    let chats = s.list_chats(&g, None, None, 50, None).unwrap();
    assert!(chats.items.iter().all(|c| c.account == work()));
    assert_eq!(chats.items.len(), 1);
    let found = s.search_messages(&g, "sharedword", None, None, 20).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].account, work());
    let other = ChatRef::parse(OTHER).unwrap();
    assert_eq!(
        s.get_messages(&g, &personal(), &other, 10, None).err(),
        Some(StoreError::AccountNotGranted)
    );
    assert_eq!(
        s.get_contact(&g, &personal(), &other).err(),
        Some(StoreError::AccountNotGranted)
    );
    assert_eq!(
        s.list_chats(&g, Some(&personal()), None, 10, None).err(),
        Some(StoreError::AccountNotGranted)
    );
    assert_eq!(
        s.search_messages(&g, "sharedword", Some(&personal()), None, 10)
            .err(),
        Some(StoreError::AccountNotGranted)
    );

    s.ingest_batch(&[msg(personal(), "p2", OTHER, "x", 5), m("w2", "y")], 6)
        .unwrap();
    let batch = s.lease_and_read(&g, "before", "a", None, 10, 7).unwrap();
    assert!(batch.events.iter().all(|e| e.account == work()));
    assert_eq!(batch.events.len(), 1);
}

#[test]
fn subscription_cannot_name_an_ungranted_account() {
    let (_d, mut s, g) = setup();
    let filter = EventFilter {
        accounts: Some(vec![personal()]),
        ..EventFilter::default()
    };
    assert_eq!(
        s.create_subscription(&g, "bad", filter).err(),
        Some(StoreError::AccountNotGranted)
    );
}

#[test]
fn search_treats_fts_syntax_as_literal() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(&[m("m1", "hello world")], 1).unwrap();
    for q in [
        "\"",
        "NEAR(",
        "*",
        "a OR b",
        "text:hello",
        "(",
        "-x",
        "\0",
        "   ",
        "''",
    ] {
        assert!(s.search_messages(&g, q, None, None, 20).is_ok(), "{q:?}");
    }
    assert!(
        s.search_messages(&g, "hello OR nothing", None, None, 20)
            .unwrap()
            .is_empty(),
        "OR must be a literal word, not an operator"
    );
    assert_eq!(
        s.search_messages(&g, "hello world", None, None, 20)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn search_excludes_tombstones() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(&[m("m1", "secretword")], 1).unwrap();
    s.apply_mutation(
        &Mutation::Revoke {
            account: work(),
            chat: PN.to_owned(),
            sender: PN.to_owned(),
            target_id: "m1".to_owned(),
        },
        2,
    )
    .unwrap();
    assert!(
        s.search_messages(&g, "secretword", None, None, 20)
            .unwrap()
            .is_empty()
    );
    let page = s
        .get_messages(&g, &work(), &ChatRef::parse(PN).unwrap(), 10, None)
        .unwrap();
    assert_eq!(page.items[0].state, ContentState::Revoked);
    assert_eq!(page.items[0].external_untrusted.text, None);
}

#[test]
fn views_wrap_external_fields() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(&[m("m1", "hostile text")], 1).unwrap();
    let page = s
        .get_messages(&g, &work(), &ChatRef::parse(PN).unwrap(), 10, None)
        .unwrap();
    let json = serde_json::to_value(&page.items[0]).unwrap();
    assert!(json.get("text").is_none());
    assert_eq!(json["external_untrusted"]["text"], "hostile text");
    assert_eq!(json["external_untrusted"]["display_name"], "Asha");
}

#[test]
fn messages_paginate_newest_first_across_equal_timestamps() {
    let (_d, mut s, g) = setup();
    let batch: Vec<_> = (0..5)
        .map(|i| msg(work(), &format!("m{i}"), PN, "t", 1_000))
        .collect();
    s.ingest_batch(&batch, 1).unwrap();
    let chat = ChatRef::parse(PN).unwrap();
    let first = s.get_messages(&g, &work(), &chat, 2, None).unwrap();
    let second = s
        .get_messages(&g, &work(), &chat, 2, first.next_cursor.as_deref())
        .unwrap();
    let third = s
        .get_messages(&g, &work(), &chat, 2, second.next_cursor.as_deref())
        .unwrap();
    let ids: Vec<_> = [&first, &second, &third]
        .iter()
        .flat_map(|p| p.items.iter().map(|m| m.id.clone()))
        .collect();
    assert_eq!(ids, ["m4", "m3", "m2", "m1", "m0"]);
    assert_eq!(third.next_cursor, None);
    assert_eq!(
        s.get_messages(&g, &work(), &chat, 2, Some("garbage")).err(),
        Some(StoreError::InvalidState)
    );
}

#[test]
fn chats_group_linked_identities() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(
        &[msg(work(), "a", PN, "x", 1), msg(work(), "b", LID, "y", 2)],
        3,
    )
    .unwrap();
    assert_eq!(
        s.list_chats(&g, None, None, 10, None).unwrap().items.len(),
        2
    );
    s.learn_identity(&work(), PN, LID).unwrap();
    let chats = s.list_chats(&g, None, None, 10, None).unwrap();
    assert_eq!(chats.items.len(), 1);
    assert_eq!(chats.items[0].jid, PN);
    assert_eq!(chats.items[0].last_message_ms, Some(2));
    let by_lid = s
        .get_messages(&g, &work(), &ChatRef::parse(LID).unwrap(), 10, None)
        .unwrap();
    assert_eq!(by_lid.items.len(), 2);
}

#[test]
fn page_limit_is_capped_at_two_hundred() {
    let (_d, mut s, g) = setup();
    let batch: Vec<_> = (0..205)
        .map(|i| msg(work(), &format!("m{i}"), PN, "t", i))
        .collect();
    s.ingest_batch(&batch, 1).unwrap();
    let page = s
        .get_messages(&g, &work(), &ChatRef::parse(PN).unwrap(), 9_999, None)
        .unwrap();
    assert_eq!(page.items.len(), 200);
}

#[test]
fn subscription_starts_at_now() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(&[m("old", "x")], 1).unwrap();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    assert!(
        s.lease_and_read(&g, "sub", "a", None, 10, 2)
            .unwrap()
            .events
            .is_empty()
    );
    s.ingest_batch(&[m("new", "x")], 3).unwrap();
    let batch = s.lease_and_read(&g, "sub", "a", None, 10, 4).unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].event_type, EventType::MessageReceived);
    assert_eq!(batch.events[0].message.as_ref().unwrap().id, "new");
}

#[test]
fn second_holder_is_busy_until_lease_expires() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    s.lease_and_read(&g, "sub", "a", None, 10, 0).unwrap();
    assert!(matches!(
        s.lease_and_read(&g, "sub", "b", None, 10, 89_999),
        Err(StoreError::SubscriptionBusy)
    ));
    assert!(s.lease_and_read(&g, "sub", "b", None, 10, 90_000).is_ok());
}

#[test]
fn unacked_events_repeat_and_acked_do_not() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    s.ingest_batch(&[m("a", "x"), m("b", "x")], 1).unwrap();
    let first = s.lease_and_read(&g, "sub", "h", None, 10, 2).unwrap();
    let again = s.lease_and_read(&g, "sub", "h", None, 10, 3).unwrap();
    assert_eq!(seqs(&first), seqs(&again));
    let acked = s
        .lease_and_read(&g, "sub", "h", Some(first.events[0].seq), 10, 4)
        .unwrap();
    assert_eq!(seqs(&acked), [first.events[1].seq.0]);
    let done = s
        .lease_and_read(&g, "sub", "h", Some(first.latest_seq), 10, 5)
        .unwrap();
    assert!(done.events.is_empty());
}

#[test]
fn ack_cannot_move_past_returned_events_or_backward() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    s.ingest_batch(&[m("a", "x"), m("b", "x"), m("c", "x")], 1)
        .unwrap();
    let first = s.lease_and_read(&g, "sub", "h", None, 2, 2).unwrap();
    assert_eq!(first.events.len(), 2);
    let unseen = Seq(first.latest_seq.0 + 1);
    assert_eq!(
        s.lease_and_read(&g, "sub", "h", Some(unseen), 10, 3).err(),
        Some(StoreError::InvalidAck)
    );
    s.lease_and_read(&g, "sub", "h", Some(first.latest_seq), 2, 4)
        .unwrap();
    assert_eq!(
        s.lease_and_read(&g, "sub", "h", Some(first.events[0].seq), 10, 5)
            .err(),
        Some(StoreError::InvalidAck)
    );
    let left = s.lease_and_read(&g, "sub", "h", None, 10, 6).unwrap();
    assert_eq!(left.events.len(), 1);
}

#[test]
fn ack_bound_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), None).unwrap();
    let (g, _) = s.create_grant("/p", &[work()], false).unwrap();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    s.ingest_batch(&[m("a", "x")], 1).unwrap();
    let batch = s.lease_and_read(&g, "sub", "h", None, 10, 2).unwrap();
    drop(s);
    let mut s = Store::open(&paths.app_db).unwrap();
    let after = s
        .lease_and_read(&g, "sub", "h", Some(batch.latest_seq), 10, 3)
        .unwrap();
    assert!(after.events.is_empty());
}

#[test]
fn filters_match_through_linked_identity() {
    let (_d, mut s, g) = setup();
    s.ingest_batch(&[msg(work(), "seed", PN, "x", 1)], 1)
        .unwrap();
    s.learn_identity(&work(), PN, LID).unwrap();
    let filter = EventFilter {
        chats: Some(vec![ChatRef::parse("+1 555 123 4567").unwrap()]),
        ..EventFilter::default()
    };
    s.create_subscription(&g, "sub", filter).unwrap();
    s.ingest_batch(
        &[
            msg(work(), "via-lid", LID, "x", 2),
            msg(work(), "other", OTHER, "x", 3),
        ],
        4,
    )
    .unwrap();
    let batch = s.lease_and_read(&g, "sub", "h", None, 10, 5).unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].message.as_ref().unwrap().id, "via-lid");
}

#[test]
fn nonmatching_events_do_not_hold_the_cursor_back() {
    let (_d, mut s, g) = setup();
    let filter = EventFilter {
        chats: Some(vec![ChatRef::parse(OTHER).unwrap()]),
        ..EventFilter::default()
    };
    s.create_subscription(&g, "sub", filter).unwrap();
    s.ingest_batch(&[m("a", "x")], 1).unwrap();
    let empty = s.lease_and_read(&g, "sub", "h", None, 10, 2).unwrap();
    assert!(empty.events.is_empty());
    assert_eq!(s.list_subscriptions(&g).unwrap()[0].lag, 0);
    assert_eq!(s.list_subscriptions(&g).unwrap()[0].acked, empty.latest_seq);
}

#[test]
fn status_events_carry_status() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    s.set_account_status(&work(), &AccountStatus::LoggedOut, 1)
        .unwrap();
    let batch = s.lease_and_read(&g, "sub", "h", None, 10, 2).unwrap();
    assert_eq!(batch.events[0].status, Some(AccountStatus::LoggedOut));
    assert!(batch.events[0].message.is_none());
}

#[test]
fn cursor_behind_retention_sets_truncated() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    let now = 40 * DAY_MS;
    s.ingest_batch(&[m("old", "x")], now - 31 * DAY_MS).unwrap();
    s.ingest_batch(&[m("new", "x")], now).unwrap();
    s.sweep(now).unwrap();
    let batch = s.lease_and_read(&g, "sub", "h", None, 10, now).unwrap();
    assert!(batch.truncated);
    assert_eq!(batch.events.len(), 1);
    let after = s
        .lease_and_read(&g, "sub", "h", Some(batch.latest_seq), 10, now + 1)
        .unwrap();
    assert!(!after.truncated);
}

#[test]
fn other_grant_cannot_use_subscription() {
    let (_d, mut s, g) = setup();
    let (other, _) = s.create_grant("/other", &[work()], false).unwrap();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    assert_eq!(
        s.lease_and_read(&other, "sub", "h", None, 10, 1).err(),
        Some(StoreError::NotFound)
    );
    assert_eq!(s.peek_new(&other, "sub").err(), Some(StoreError::NotFound));
    assert!(!s.delete_subscription(&other, "sub").unwrap());
    assert!(s.delete_subscription(&g, "sub").unwrap());
}

#[test]
fn peek_counts_without_taking_lease_or_moving_cursor() {
    let (_d, mut s, g) = setup();
    s.create_subscription(&g, "sub", EventFilter::default())
        .unwrap();
    let out = s.ingest_batch(&[m("a", "x"), m("b", "x")], 1).unwrap();
    assert_eq!(s.peek_new(&g, "sub").unwrap(), (2, out.latest_seq.unwrap()));
    assert!(s.lease_and_read(&g, "sub", "h", None, 10, 2).is_ok());
    assert_eq!(s.peek_new(&g, "sub").unwrap().0, 2);
}

#[test]
fn outbox_rejects_illegal_transition_and_interrupted_send_becomes_unknown() {
    let (_d, mut s, g) = setup();
    let id = s
        .outbox_create(&g, &work(), PN, "secret", OutboxState::Sending, 1)
        .unwrap();
    s.outbox_transition(id, OutboxState::Sending, OutboxState::Sent, None, 2)
        .unwrap();
    assert_eq!(
        s.outbox_transition(id, OutboxState::Sent, OutboxState::Pending, None, 3)
            .err(),
        Some(StoreError::InvalidState)
    );
    let item = s.outbox_get(id).unwrap().unwrap();
    assert_eq!(item.state, OutboxState::Sent);
    assert_eq!(item.text, None, "terminal rows keep no text");

    let flying = s
        .outbox_create(&g, &work(), PN, "secret", OutboxState::Sending, 4)
        .unwrap();
    assert_eq!(s.outbox_mark_interrupted(5).unwrap(), 1);
    let item = s.outbox_get(flying).unwrap().unwrap();
    assert_eq!(item.state, OutboxState::Unknown);
    assert_eq!(item.text, None);
    let recent = s.outbox_recent_sends(0).unwrap();
    assert_eq!(recent.len(), 2);
}

#[test]
fn outbox_create_enforces_grant_and_start_state() {
    let (_d, mut s, g) = setup();
    assert_eq!(
        s.outbox_create(&g, &personal(), PN, "x", OutboxState::Pending, 1)
            .err(),
        Some(StoreError::AccountNotGranted)
    );
    assert_eq!(
        s.outbox_create(&g, &work(), PN, "x", OutboxState::Sent, 1)
            .err(),
        Some(StoreError::InvalidState)
    );
    let id = s
        .outbox_create(&g, &work(), PN, "x", OutboxState::Pending, 1)
        .unwrap();
    assert_eq!(s.outbox_pending().unwrap()[0].id, id);
    assert!(
        !format!("{:?}", s.outbox_get(id).unwrap().unwrap()).contains("15551234567"),
        "Debug must not print the chat"
    );
}

#[test]
fn sweep_records_pruned_floor_only_for_removed_events() {
    let (dir, mut s, _g) = setup();
    s.ingest_batch(&[m("a", "x")], 1).unwrap();
    s.sweep(2).unwrap();
    let floor: Option<Vec<u8>> = db(&dir)
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params!["events_pruned_seq"],
            |r| r.get(0),
        )
        .ok();
    assert_eq!(floor, None);
}
