use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use wa_daemon::{
    Clock, EventBus, FakeOwnerAuth, GateError, IngestSinkFactory, RecordingNotifier, SendGate,
    Supervisor,
};
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, Grant, IncomingMessage, MessageKind, Origin, OutboxState,
    RefuseReason, RetryAfterMs, SendMode, SessionInput,
};
use wa_session::{FakeSession, FakeSessionFactory, SendFailure, SessionExit};
use wa_store::{Paths, Store, StoreHandle};

const PN: &str = "15551234567@s.whatsapp.net";
const LID: &str = "987654321@lid";
const GROUP: &str = "120363000000@g.us";

struct TestClock(AtomicI64);

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn chat(s: &str) -> ChatRef {
    ChatRef::parse(s).unwrap()
}

fn seed(chat: &str, is_group: bool) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: work(),
        chat: chat.to_owned(),
        chat_alt: None,
        sender: PN.to_owned(),
        sender_alt: None,
        id: format!("seed-{chat}"),
        ts_ms: 1,
        from_me: false,
        is_group,
        display_name: None,
        kind: MessageKind::Text,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::History,
        ephemeral_secs: None,
    })
}

struct Rig {
    dir: tempfile::TempDir,
    paths: Paths,
    store: StoreHandle,
    clock: Arc<TestClock>,
    auth: Arc<FakeOwnerAuth>,
    fake: Arc<FakeSession>,
    sup: Arc<Supervisor>,
    gate: SendGate,
    grant: Grant,
    read_only: Grant,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), None).unwrap();
    s.ingest_batch(&[seed(PN, false), seed(GROUP, true)], 1)
        .unwrap();
    let (grant, _) = s.create_grant("/send", &[work()], true).unwrap();
    let (read_only, _) = s.create_grant("/read", &[work()], false).unwrap();
    let store = StoreHandle::spawn(s);
    let clock = Arc::new(TestClock(AtomicI64::new(1_000_000)));
    let factory = Arc::new(FakeSessionFactory::default());
    let fake = factory.session(&work());
    let notifier = Arc::new(RecordingNotifier::default());
    let sinks = IngestSinkFactory::new(
        store.clone(),
        Arc::new(EventBus::new()),
        clock.clone(),
        notifier.clone(),
    );
    let sup = Arc::new(Supervisor::new(
        store.clone(),
        factory,
        paths.clone(),
        notifier,
        clock.clone(),
        Arc::new(sinks),
    ));
    sup.start(&work()).await.unwrap();
    for _ in 0..500 {
        if sup.status(&work()) == Some(AccountStatus::Connected) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(sup.status(&work()), Some(AccountStatus::Connected));
    let auth = Arc::new(FakeOwnerAuth::allow());
    let gate = SendGate::new(store.clone(), sup.clone(), auth.clone(), clock.clone());
    Rig {
        dir,
        paths,
        store,
        clock,
        auth,
        fake,
        sup,
        gate,
        grant,
        read_only,
    }
}

impl Rig {
    fn advance(&self, ms: i64) {
        self.clock.0.fetch_add(ms, Ordering::SeqCst);
    }

    async fn mode(&self, mode: SendMode) {
        self.store
            .call(move |s| s.set_send_mode(&work(), mode))
            .await
            .unwrap();
    }

    async fn allow(&self, jid: &str) {
        let entry = chat(jid);
        self.store
            .call(move |s| s.allowlist_add(&work(), &entry))
            .await
            .unwrap();
    }

    async fn allow_mode(&self, jid: &str) {
        self.mode(SendMode::Allowlist).await;
        self.allow(jid).await;
    }

    async fn state(&self, id: i64) -> OutboxState {
        self.store
            .call(move |s| s.outbox_get(id))
            .await
            .unwrap()
            .unwrap()
            .state
    }

    fn outbox_count(&self) -> i64 {
        rusqlite::Connection::open(&self.paths.app_db)
            .unwrap()
            .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))
            .unwrap()
    }
}

#[tokio::test]
async fn default_mode_holds_until_touch_id() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "hello")
        .await
        .unwrap();
    assert_eq!(held.state, OutboxState::Pending);
    assert!(r.fake.sent().is_empty());

    let sent = r.gate.approve(held.outbox_id).await.unwrap();
    assert_eq!(sent.state, OutboxState::Sent);
    assert!(sent.message_id.is_some());
    assert_eq!(r.fake.sent(), [(PN.to_owned(), "hello".to_owned())]);
    assert_eq!(r.auth.calls(), 1);
}

#[tokio::test]
async fn denied_touch_id_keeps_item_pending() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "hello")
        .await
        .unwrap();
    r.auth.set_allowed(false);
    assert_eq!(
        r.gate.approve(held.outbox_id).await.err(),
        Some(GateError::AuthDenied)
    );
    assert_eq!(r.state(held.outbox_id).await, OutboxState::Pending);
    assert!(r.fake.sent().is_empty());
}

#[tokio::test]
async fn owner_can_deny_a_held_send() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "hello")
        .await
        .unwrap();
    r.gate.deny(held.outbox_id).await.unwrap();
    assert_eq!(r.state(held.outbox_id).await, OutboxState::Denied);
    assert_eq!(
        r.gate.approve(held.outbox_id).await.err(),
        Some(GateError::InvalidState)
    );
    assert!(r.fake.sent().is_empty());
}

#[tokio::test]
async fn second_approval_cannot_send_twice() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "hello")
        .await
        .unwrap();
    r.gate.approve(held.outbox_id).await.unwrap();
    r.advance(10_000);
    assert_eq!(
        r.gate.approve(held.outbox_id).await.err(),
        Some(GateError::InvalidState)
    );
    assert_eq!(r.fake.sent().len(), 1);
}

#[tokio::test]
async fn allowlisted_group_sends_immediately() {
    let r = rig().await;
    r.allow_mode(GROUP).await;
    let sent = r
        .gate
        .submit(&r.grant, &work(), &chat(GROUP), "hi all")
        .await
        .unwrap();
    assert_eq!(sent.state, OutboxState::Sent);
    assert_eq!(r.state(sent.outbox_id).await, OutboxState::Sent);
    assert_eq!(r.fake.sent()[0].0, GROUP);
    assert_eq!(r.auth.calls(), 0);
}

#[tokio::test]
async fn unknown_identity_fails_closed_to_approval() {
    let r = rig().await;
    r.allow_mode(PN).await;
    let seeded = SessionInput::Message(IncomingMessage {
        chat: LID.to_owned(),
        sender: LID.to_owned(),
        id: "lid-seed".to_owned(),
        ..match seed(PN, false) {
            SessionInput::Message(m) => m,
            _ => unreachable!(),
        }
    });
    r.store
        .call(move |s| s.ingest_batch(&[seeded], 2))
        .await
        .unwrap();
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(LID), "hello")
        .await
        .unwrap();
    assert_eq!(held.state, OutboxState::Pending);
    assert!(r.fake.sent().is_empty());
}

#[tokio::test]
async fn new_chat_is_held_even_if_allowlisted() {
    let r = rig().await;
    let stranger = "15559999999@s.whatsapp.net";
    r.allow_mode(stranger).await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(stranger), "hello")
        .await
        .unwrap();
    assert_eq!(held.state, OutboxState::Pending);
    assert!(r.fake.sent().is_empty());
}

#[tokio::test]
async fn read_only_grant_is_refused() {
    let r = rig().await;
    assert_eq!(
        r.gate
            .submit(&r.read_only, &work(), &chat(PN), "hello")
            .await
            .err(),
        Some(GateError::Refused(RefuseReason::NoSendPermission))
    );
    assert_eq!(r.outbox_count(), 0);
}

#[tokio::test]
async fn off_mode_refuses() {
    let r = rig().await;
    r.mode(SendMode::Off).await;
    assert_eq!(
        r.gate
            .submit(&r.grant, &work(), &chat(PN), "hello")
            .await
            .err(),
        Some(GateError::Refused(RefuseReason::SendsDisabled))
    );
}

#[tokio::test]
async fn rate_limit_returns_error_and_creates_no_outbox_row() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.gate
        .submit(&r.grant, &work(), &chat(PN), "one")
        .await
        .unwrap();
    let before = r.outbox_count();
    assert_eq!(
        r.gate
            .submit(&r.grant, &work(), &chat(PN), "two")
            .await
            .err(),
        Some(GateError::RateLimited(RetryAfterMs(5_000)))
    );
    assert_eq!(r.outbox_count(), before);
    assert_eq!(r.fake.sent().len(), 1);
}

#[tokio::test]
async fn phone_and_lid_share_one_chat_limit() {
    let r = rig().await;
    r.store
        .call(|s| s.learn_identity(&work(), PN, LID))
        .await
        .unwrap();
    r.allow_mode(PN).await;
    for i in 0..5 {
        let target = if i % 2 == 0 { PN } else { LID };
        r.gate
            .submit(&r.grant, &work(), &chat(target), "x")
            .await
            .unwrap();
        r.advance(5_000);
    }
    assert!(matches!(
        r.gate.submit(&r.grant, &work(), &chat(LID), "x").await,
        Err(GateError::RateLimited(_))
    ));
}

#[tokio::test]
async fn approval_also_honors_rate_limit() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "held")
        .await
        .unwrap();
    r.allow_mode(PN).await;
    r.gate
        .submit(&r.grant, &work(), &chat(PN), "now")
        .await
        .unwrap();
    assert!(matches!(
        r.gate.approve(held.outbox_id).await,
        Err(GateError::RateLimited(_))
    ));
    assert_eq!(r.state(held.outbox_id).await, OutboxState::Pending);
    r.advance(5_000);
    assert_eq!(
        r.gate.approve(held.outbox_id).await.unwrap().state,
        OutboxState::Sent
    );
}

#[tokio::test]
async fn held_sends_are_capped() {
    let r = rig().await;
    for _ in 0..50 {
        r.gate
            .submit(&r.grant, &work(), &chat(PN), "x")
            .await
            .unwrap();
    }
    assert!(matches!(
        r.gate.submit(&r.grant, &work(), &chat(PN), "x").await,
        Err(GateError::RateLimited(_))
    ));
    assert_eq!(r.outbox_count(), 50);
}

#[tokio::test]
async fn unknown_send_is_never_retried() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.fake
        .script_send(Err(SendFailure::Unknown("timeout".to_owned())));
    let result = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "maybe")
        .await
        .unwrap();
    assert_eq!(result.state, OutboxState::Unknown);
    assert_eq!(r.fake.sent().len(), 1);
    r.advance(60_000);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(r.fake.sent().len(), 1);
}

#[tokio::test]
async fn rejected_send_is_failed() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.fake
        .script_send(Err(SendFailure::Rejected("no".to_owned())));
    let result = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "x")
        .await
        .unwrap();
    assert_eq!(result.state, OutboxState::Failed);
}

#[tokio::test]
async fn disconnected_account_cannot_send() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.fake.exit(SessionExit::LoggedOut);
    for _ in 0..500 {
        if r.sup.status(&work()) == Some(AccountStatus::LoggedOut) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        r.gate.submit(&r.grant, &work(), &chat(PN), "x").await.err(),
        Some(GateError::AccountUnavailable)
    );
    assert_eq!(r.outbox_count(), 0);
}

#[tokio::test]
async fn restart_marks_in_flight_send_unknown() {
    let r = rig().await;
    let g = r.grant.clone();
    let id = r
        .store
        .call(move |s| s.outbox_create(&g, &work(), PN, "x", OutboxState::Sending, 999_000))
        .await
        .unwrap();
    assert_eq!(r.gate.recover().await.unwrap(), 1);
    assert_eq!(r.state(id).await, OutboxState::Unknown);
    assert!(r.fake.sent().is_empty());
}

#[tokio::test]
async fn limiter_survives_restart() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.gate
        .submit(&r.grant, &work(), &chat(PN), "x")
        .await
        .unwrap();
    let restarted = SendGate::new(
        r.store.clone(),
        r.sup.clone(),
        r.auth.clone(),
        r.clock.clone(),
    );
    restarted.recover().await.unwrap();
    assert!(matches!(
        restarted.submit(&r.grant, &work(), &chat(PN), "y").await,
        Err(GateError::RateLimited(_))
    ));
}

#[tokio::test]
async fn status_is_scoped_to_the_grant() {
    let r = rig().await;
    let held = r
        .gate
        .submit(&r.grant, &work(), &chat(PN), "x")
        .await
        .unwrap();
    assert_eq!(
        r.gate.status(&r.grant, held.outbox_id).await.unwrap().state,
        OutboxState::Pending
    );
    assert_eq!(
        r.gate.status(&r.read_only, held.outbox_id).await.err(),
        Some(GateError::NotFound)
    );
}

#[tokio::test]
async fn audit_has_hashes_not_text() {
    let r = rig().await;
    r.allow_mode(PN).await;
    r.gate
        .submit(&r.grant, &work(), &chat(PN), "seeded-secret-text")
        .await
        .unwrap();
    let conn = rusqlite::Connection::open(&r.paths.app_db).unwrap();
    let rows: Vec<String> = conn
        .prepare(
            "SELECT action || '|' || coalesce(chat_hash, '') || '|' || coalesce(text_hash, '')
             FROM audit_log",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!rows.is_empty());
    let dump = rows.join("\n");
    assert!(!dump.contains("seeded-secret-text"));
    assert!(!dump.contains("15551234567"));
    let _ = &r.dir;
}
