//! Linked number, per-account counts, and the owner's Watch stream, tested
//! through the daemon socket.

use chrono::{Local, NaiveTime, TimeZone};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use wa_daemon::{Clock, DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier};
use wa_domain::SessionInput;
use wa_domain::{AccountLabel, AccountStatus, IncomingMessage, MessageKind, Mutation, Origin};
use wa_ipc::{AdminRequest, BridgeRequest, IpcClient, Role};
use wa_session::PairingEvent;
use wa_session::{FakeSession, FakeSessionFactory};
use wa_store::{Paths, Store};

const PEER: &str = "15551234567@s.whatsapp.net";
const OTHER: &str = "15552223333@s.whatsapp.net";
const GROUP: &str = "120363000000@g.us";
const SECRET_TEXT: &str = "secret-message-text";
const SECRET_NAME: &str = "secret-contact-name";
const SECRET_GROUP: &str = "secret-group-name";
/// The fake session reports this as its own number.
const FAKE_OWN_NUMBER: &str = "15550000000";

const HOUR_MS: i64 = 3_600_000;

fn fresh() -> AccountLabel {
    AccountLabel::parse("fresh").unwrap()
}

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

/// Local midnight today, computed independently of the daemon.
fn local_midnight_ms() -> i64 {
    let today = Local::now().date_naive();
    Local
        .from_local_datetime(&today.and_time(NaiveTime::MIN))
        .earliest()
        .unwrap()
        .timestamp_millis()
}

/// Always local noon today, so "today" never depends on when the test runs.
struct NoonClock(i64);

impl Clock for NoonClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

fn message(
    chat: &str,
    sender: &str,
    id: &str,
    ts_ms: i64,
    origin: Origin,
    from_me: bool,
) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: work(),
        chat: chat.to_owned(),
        chat_alt: None,
        sender: sender.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms,
        from_me,
        is_group: chat.ends_with("@g.us"),
        display_name: Some(SECRET_NAME.to_owned()),
        kind: MessageKind::Text,
        text: Some(SECRET_TEXT.to_owned()),
        quoted_id: None,
        media: None,
        origin,
        ephemeral_secs: None,
    })
}

struct Rig {
    _dir: tempfile::TempDir,
    paths: Paths,
    factory: Arc<FakeSessionFactory>,
    token: String,
    noon: i64,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Rig {
    async fn start(phone: Option<&str>, setup: impl FnOnce(&mut Store, i64)) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wa")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::under(dir.path().join("h"));
        paths.ensure().unwrap();
        let noon = local_midnight_ms() + 12 * HOUR_MS;
        let mut s = Store::open(&paths.app_db).unwrap();
        s.add_account(&work(), phone).unwrap();
        s.set_account_status(&work(), &AccountStatus::Connected, 1)
            .unwrap();
        let (_, token) = s.create_grant("/project", &[work()], true).unwrap();
        setup(&mut s, noon);
        drop(s);
        let factory = Arc::new(FakeSessionFactory::default());
        let deps = DaemonDeps {
            paths: paths.clone(),
            factory: factory.clone(),
            auth: Arc::new(FakeOwnerAuth::allow()),
            notifier: Arc::new(RecordingNotifier::default()),
            clock: Arc::new(NoonClock(noon)),
        };
        let server = tokio::spawn(DaemonServer::bind(deps).await.unwrap().serve());
        let rig = Self {
            _dir: dir,
            paths,
            factory,
            token,
            noon,
            server,
        };
        rig.fake().wait_attached().await;
        rig
    }

    fn fake(&self) -> Arc<FakeSession> {
        self.factory.session(&work())
    }

    async fn cli(&self) -> IpcClient {
        IpcClient::connect(&self.paths.socket, Role::Cli)
            .await
            .unwrap()
    }

    async fn account(&self) -> Value {
        let status = self.cli().await.admin(AdminRequest::Status).await.unwrap();
        status["accounts"][0].clone()
    }

    /// The status, once the linked number has been recorded.
    async fn linked_account(&self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let account = self.account().await;
            if !account["phone"].is_null() || Instant::now() > deadline {
                return account;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Starts a Watch stream. Notices arrive on the returned channel.
    async fn watch(&self) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut client = self.cli().await;
        tokio::spawn(async move {
            let _ = client
                .admin_stream(AdminRequest::Watch, move |notice| {
                    let _ = tx.send(notice);
                })
                .await;
        });
        // Let the daemon subscribe before anything is delivered.
        tokio::time::sleep(Duration::from_millis(100)).await;
        rx
    }
}

/// Collects every notice that arrives within `window`.
async fn collect(rx: &mut mpsc::UnboundedReceiver<Value>, window: Duration) -> Vec<Value> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    while let Ok(Some(notice)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        out.push(notice);
    }
    out
}

fn of_kind<'a>(notices: &'a [Value], kind: &str) -> Vec<&'a Value> {
    notices.iter().filter(|n| n["kind"] == kind).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_the_linked_number_after_a_qr_link() {
    let rig = Rig::start(None, |_, _| {}).await;
    let account = rig.linked_account().await;
    assert_eq!(account["phone"], FAKE_OWN_NUMBER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_number_replaces_the_number_typed_for_pairing() {
    let rig = Rig::start(Some("+1 555 000 0000"), |_, _| {}).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut account = rig.account().await;
    while account["phone"] != FAKE_OWN_NUMBER && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        account = rig.account().await;
    }
    assert_eq!(account["phone"], FAKE_OWN_NUMBER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counts_chats_groups_and_messages() {
    let rig = Rig::start(None, |s, noon| {
        let yesterday = noon - 24 * HOUR_MS;
        let before_midnight = noon - 12 * HOUR_MS - 60_000;
        let batch = [
            // Counted today: received live or offline, still present.
            message(
                PEER,
                PEER,
                "live-today",
                noon - HOUR_MS,
                Origin::Live,
                false,
            ),
            message(
                PEER,
                PEER,
                "offline-today",
                noon - 2 * HOUR_MS,
                Origin::Offline,
                false,
            ),
            message(
                GROUP,
                OTHER,
                "group-today",
                noon - 3 * HOUR_MS,
                Origin::Live,
                false,
            ),
            // Not today: history, own sends, yesterday, just before midnight, deleted.
            message(
                PEER,
                PEER,
                "history-today",
                noon - HOUR_MS,
                Origin::History,
                false,
            ),
            message(
                PEER,
                "me@s.whatsapp.net",
                "mine-today",
                noon,
                Origin::Live,
                true,
            ),
            message(PEER, PEER, "live-yesterday", yesterday, Origin::Live, false),
            message(
                PEER,
                PEER,
                "before-midnight",
                before_midnight,
                Origin::Live,
                false,
            ),
            message(
                PEER,
                PEER,
                "deleted-today",
                noon - HOUR_MS,
                Origin::Live,
                false,
            ),
        ];
        s.ingest_batch(&batch, noon).unwrap();
        let revoke = SessionInput::Mutation(Mutation::Revoke {
            account: work(),
            chat: PEER.to_owned(),
            sender: PEER.to_owned(),
            target_id: "deleted-today".to_owned(),
        });
        s.ingest_batch(&[revoke], noon).unwrap();
    })
    .await;
    let counts = rig.account().await["counts"].clone();
    assert_eq!(counts["chats"], 2, "{counts}");
    assert_eq!(counts["groups"], 1, "{counts}");
    assert_eq!(counts["messages"], 8, "{counts}");
    assert_eq!(counts["received_today"], 3, "{counts}");
    assert_eq!(counts["last_message_ms"], rig.noon, "{counts}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_account_has_zero_counts() {
    let rig = Rig::start(None, |_, _| {}).await;
    let counts = rig.account().await["counts"].clone();
    assert_eq!(
        counts,
        json!({
            "chats": 0,
            "groups": 0,
            "messages": 0,
            "received_today": 0,
            "last_message_ms": null
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counts_stay_fast_with_many_messages() {
    let rig = Rig::start(None, |s, noon| {
        let batch: Vec<SessionInput> = (0..100_000)
            .map(|i| {
                let chat = format!("1555{:07}@s.whatsapp.net", i % 500);
                message(
                    &chat,
                    &chat,
                    &format!("m{i}"),
                    noon - i64::from(i) * 1_000,
                    Origin::Live,
                    false,
                )
            })
            .collect();
        for chunk in batch.chunks(5_000) {
            s.ingest_batch(chunk, noon).unwrap();
        }
    })
    .await;
    let mut cli = rig.cli().await;
    let status = cli.admin(AdminRequest::Status).await.unwrap();
    assert_eq!(status["accounts"][0]["counts"]["messages"], 100_000);
    // Best of five, so other tests sharing the machine don't decide the result.
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let started = Instant::now();
        cli.admin(AdminRequest::Status).await.unwrap();
        best = best.min(started.elapsed());
    }
    eprintln!("Status with 100,000 messages took {best:?} (best of 5)");
    assert!(best < Duration::from_millis(50), "Status took {best:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_reports_new_messages_within_two_seconds() {
    let rig = Rig::start(None, |_, _| {}).await;
    let mut rx = rig.watch().await;
    let sent = Instant::now();
    rig.fake()
        .deliver(vec![message(
            PEER,
            PEER,
            "new",
            rig.noon,
            Origin::Live,
            false,
        )])
        .await
        .unwrap();
    let notice = loop {
        let notice = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("no notice within 2 seconds")
            .unwrap();
        if notice["kind"] == "account.counts_changed" {
            break notice;
        }
    };
    assert!(sent.elapsed() < Duration::from_secs(2));
    assert_eq!(notice["account"], "work");
    assert_eq!(notice["counts"]["messages"], 1);
    assert_eq!(notice["counts"]["received_today"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_coalesces_bursts_to_one_notice_per_second() {
    let rig = Rig::start(None, |_, _| {}).await;
    let mut rx = rig.watch().await;
    for i in 0..20 {
        rig.fake()
            .deliver(vec![message(
                PEER,
                PEER,
                &format!("b{i}"),
                rig.noon,
                Origin::Live,
                false,
            )])
            .await
            .unwrap();
    }
    let notices = collect(&mut rx, Duration::from_millis(1_500)).await;
    let counts = of_kind(&notices, "account.counts_changed");
    assert!(!counts.is_empty());
    assert!(counts.len() <= 2, "{} notices in 1.5 s", counts.len());
    // Nothing is lost: a later notice catches up with every message.
    let later = collect(&mut rx, Duration::from_millis(1_200)).await;
    let last = of_kind(&later, "account.counts_changed")
        .last()
        .copied()
        .or(counts.last().copied())
        .unwrap()
        .clone();
    assert_eq!(last["counts"]["messages"], 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_reports_status_changes() {
    let rig = Rig::start(None, |_, _| {}).await;
    let mut rx = rig.watch().await;
    rig.fake().set_online(false);
    let notices = collect(&mut rx, Duration::from_secs(2)).await;
    let status = of_kind(&notices, "account.status_changed");
    assert!(
        status
            .iter()
            .any(|n| n["account"] == "work" && n["status"]["state"] == "reconnecting"),
        "{notices:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_watch_never_carry_message_content() {
    let rig = Rig::start(None, |s, noon| {
        let name = SessionInput::Mutation(Mutation::ChatName {
            account: work(),
            chat: GROUP.to_owned(),
            name: SECRET_GROUP.to_owned(),
        });
        let batch = [message(GROUP, OTHER, "g", noon, Origin::Live, false), name];
        s.ingest_batch(&batch, noon).unwrap();
    })
    .await;
    let mut rx = rig.watch().await;
    rig.fake()
        .deliver(vec![message(
            PEER,
            PEER,
            "w",
            rig.noon,
            Origin::Live,
            false,
        )])
        .await
        .unwrap();
    rig.fake().set_online(false);
    let notices = collect(&mut rx, Duration::from_millis(1_500)).await;
    assert!(!notices.is_empty());
    let status = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    let seen = format!("{status} {notices:?}");
    for secret in [SECRET_TEXT, SECRET_NAME, SECRET_GROUP] {
        assert!(!seen.contains(secret), "{secret} leaked");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_never_see_the_linked_number_or_counts() {
    let rig = Rig::start(None, |_, _| {}).await;
    assert_eq!(rig.linked_account().await["phone"], FAKE_OWN_NUMBER);
    let mut bridge = IpcClient::connect(
        &rig.paths.socket,
        Role::Bridge {
            grant_token: Some(rig.token.clone()),
        },
    )
    .await
    .unwrap();
    let accounts = bridge.bridge(BridgeRequest::ListAccounts).await.unwrap();
    let text = accounts.to_string();
    assert!(!text.contains(FAKE_OWN_NUMBER), "{text}");
    assert!(!text.contains("counts"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_is_refused_to_agents() {
    let rig = Rig::start(None, |_, _| {}).await;
    let mut bridge = IpcClient::connect(
        &rig.paths.socket,
        Role::Bridge {
            grant_token: Some(rig.token.clone()),
        },
    )
    .await
    .unwrap();
    let refused = tokio::time::timeout(
        Duration::from_secs(2),
        bridge.admin_stream(AdminRequest::Watch, |_| {}),
    )
    .await
    .expect("watch must be refused, not served");
    assert!(refused.is_err());
}

/// Links `fresh` through the real Login flow: a QR code or pairing code, then
/// `linked`, once the daemon attaches to the new session.
async fn link_fresh(rig: &Rig, use_phone: bool) -> Vec<Value> {
    let fake = rig.factory.session(&fresh());
    tokio::spawn({
        let fake = fake.clone();
        async move {
            fake.wait_attached().await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            if !use_phone {
                fake.emit_pairing(PairingEvent::Qr {
                    code: "qr-data".to_owned(),
                    ttl_secs: 20,
                });
            }
            // The daemon asks for a pairing code on a 250 ms retry once the
            // session attaches, so give that a chance before linking.
            let settle = if use_phone { 600 } else { 30 };
            tokio::time::sleep(Duration::from_millis(settle)).await;
            fake.emit_pairing(PairingEvent::Linked);
        }
    });
    let mut events = Vec::new();
    let result = rig
        .cli()
        .await
        .admin_stream(
            AdminRequest::Login {
                label: fresh(),
                use_phone,
            },
            |e| events.push(e),
        )
        .await
        .unwrap();
    assert_eq!(result["linked"], true, "{events:?}");
    events
}

fn fresh_account(status: &Value) -> Value {
    status["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["label"] == "fresh")
        .unwrap()
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qr_login_from_scratch_records_the_linked_number() {
    let rig = Rig::start(None, |s, _| s.add_account(&fresh(), None).unwrap()).await;
    let before = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert!(fresh_account(&before)["phone"].is_null());
    let events = link_fresh(&rig, false).await;
    assert_eq!(events[0]["kind"], "qr");
    let after = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert_eq!(fresh_account(&after)["phone"], FAKE_OWN_NUMBER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_code_login_records_the_linked_number() {
    let rig = Rig::start(None, |s, _| {
        s.add_account(&fresh(), Some("+1 555 000 0000")).unwrap();
    })
    .await;
    let events = link_fresh(&rig, true).await;
    assert!(events.iter().any(|e| e["kind"] == "code"), "{events:?}");
    let after = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert_eq!(fresh_account(&after)["phone"], FAKE_OWN_NUMBER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_number_learned_after_connecting_is_still_recorded() {
    let rig = Rig::start(None, |s, _| s.add_account(&fresh(), None).unwrap()).await;
    // The session doesn't know its own number when the link completes.
    rig.factory.session(&fresh()).set_own_jid(None);
    link_fresh(&rig, false).await;
    let status = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert!(fresh_account(&status)["phone"].is_null());
    // It learns it later, with no further status change.
    rig.factory
        .session(&fresh())
        .set_own_jid(Some("15557654321:4@s.whatsapp.net"));
    let status = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert_eq!(fresh_account(&status)["phone"], "15557654321");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lid_is_never_recorded_as_the_number() {
    let rig = Rig::start(None, |s, _| s.add_account(&fresh(), None).unwrap()).await;
    rig.factory
        .session(&fresh())
        .set_own_jid(Some("987654321@lid"));
    link_fresh(&rig, false).await;
    let status = rig.cli().await.admin(AdminRequest::Status).await.unwrap();
    assert!(fresh_account(&status)["phone"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_reports_history_sync_which_appends_no_events() {
    let rig = Rig::start(None, |_, _| {}).await;
    let mut rx = rig.watch().await;
    let history: Vec<SessionInput> = (0..30)
        .map(|i| {
            message(
                PEER,
                PEER,
                &format!("h{i}"),
                rig.noon - HOUR_MS,
                Origin::History,
                false,
            )
        })
        .collect();
    rig.fake().deliver(history).await.unwrap();
    let notice = loop {
        let notice = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("history sync produced no notice within 2 seconds")
            .unwrap();
        if notice["kind"] == "account.counts_changed" {
            break notice;
        }
    };
    assert_eq!(notice["counts"]["messages"], 30);
    assert_eq!(notice["counts"]["received_today"], 0);
    assert_eq!(notice["counts"]["chats"], 1);
}
