use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wa_daemon::{
    Clock, EventBus, EventRouter, IngestSinkFactory, RecordingNotifier, SinkFactory, SystemClock,
    spawn_sweeper,
};
use wa_domain::{
    AccountLabel, ChatRef, EventFilter, Grant, IncomingMessage, MessageKind, Mutation, Origin, Seq,
    SessionInput,
};
use wa_session::{FakeSession, SessionExit, SessionSink, WhatsAppSession};
use wa_store::{EventBatch, Paths, Store, StoreHandle};

const PN: &str = "15551234567@s.whatsapp.net";
const LID: &str = "987654321@lid";

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

struct Rig {
    dir: tempfile::TempDir,
    paths: Paths,
    store: StoreHandle,
    bus: Arc<EventBus>,
    notifier: Arc<RecordingNotifier>,
    router: EventRouter,
    sink: Arc<dyn SessionSink>,
    grant: Grant,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), None).unwrap();
    let (grant, _) = s.create_grant("/p", &[work()], true).unwrap();
    s.create_subscription(&grant, "sub", EventFilter::default())
        .unwrap();
    let store = StoreHandle::spawn(s);
    let bus = Arc::new(EventBus::new());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let notifier = Arc::new(RecordingNotifier::default());
    let factory =
        IngestSinkFactory::new(store.clone(), bus.clone(), clock.clone(), notifier.clone());
    let sink = factory.sink(&work());
    let router = EventRouter::new(store.clone(), bus.clone(), clock);
    Rig {
        dir,
        paths,
        store,
        bus,
        notifier,
        router,
        sink,
        grant,
    }
}

fn message(id: &str, origin: Origin) -> SessionInput {
    SessionInput::Message(IncomingMessage {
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
        origin,
        ephemeral_secs: None,
    })
}

fn live(id: &str) -> SessionInput {
    message(id, Origin::Live)
}

fn offline_batch(ids: &[&str]) -> Vec<SessionInput> {
    ids.iter().map(|id| message(id, Origin::Offline)).collect()
}

fn event_ids(batch: &EventBatch) -> Vec<String> {
    batch
        .events
        .iter()
        .map(|e| e.message.as_ref().unwrap().id.clone())
        .collect()
}

async fn record_media(r: &Rig, id: &str) -> PathBuf {
    let path = r.dir.path().join(format!("{id}.bin"));
    std::fs::write(&path, b"x").unwrap();
    let (msg, file, grant) = (id.to_owned(), path.clone(), r.grant.id);
    let db = r.paths.app_db.clone();
    let row: i64 = rusqlite_row(&db, &msg);
    r.store
        .call(move |s| s.record_media_file(row, grant, &file, 1))
        .await
        .unwrap();
    path
}

fn rusqlite_row(db: &std::path::Path, id: &str) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT id FROM messages WHERE msg_id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

#[tokio::test]
async fn commit_error_suppresses_ack_and_alerts() {
    let r = rig();
    let mut watcher = r.bus.subscribe();
    let unknown = SessionInput::Message(IncomingMessage {
        account: AccountLabel::parse("missing").unwrap(),
        ..match live("m1") {
            SessionInput::Message(m) => m,
            _ => unreachable!(),
        }
    });
    assert!(r.sink.on_batch(vec![unknown]).await.is_err());
    assert!(!watcher.has_changed().unwrap());
    let notes = r.notifier.notes();
    assert_eq!(notes.len(), 1);
    assert!(!notes[0].1.contains("15551234567"));
    let _ = watcher.borrow_and_update();
}

#[tokio::test]
async fn repeated_commit_errors_alert_once() {
    let r = rig();
    let unknown = || {
        SessionInput::Message(IncomingMessage {
            account: AccountLabel::parse("missing").unwrap(),
            ..match live("m1") {
                SessionInput::Message(m) => m,
                _ => unreachable!(),
            }
        })
    };
    for _ in 0..5 {
        assert!(r.sink.on_batch(vec![unknown()]).await.is_err());
    }
    assert_eq!(r.notifier.notes().len(), 1);
}

#[tokio::test]
async fn wait_wakes_after_commit_only() {
    let r = Arc::new(rig());
    let waiter = {
        let r = r.clone();
        tokio::spawn(async move {
            r.router
                .wait(&r.grant, "sub", "h", None, Duration::from_secs(10))
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished());
    r.sink.on_batch(vec![live("m1")]).await.unwrap();
    let batch = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event_ids(&batch), ["m1"]);
}

#[tokio::test]
async fn wait_returns_existing_events_immediately_and_applies_ack_once() {
    let r = rig();
    r.sink.on_batch(vec![live("m1")]).await.unwrap();
    let first = r
        .router
        .wait(&r.grant, "sub", "h", None, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(event_ids(&first), ["m1"]);
    let started = Instant::now();
    let empty = r
        .router
        .wait(
            &r.grant,
            "sub",
            "h",
            Some(first.latest_seq),
            Duration::from_millis(40),
        )
        .await
        .unwrap();
    assert!(empty.events.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(35));
}

#[tokio::test(start_paused = true)]
async fn wait_caps_at_fifty_seconds() {
    let r = rig();
    let started = tokio::time::Instant::now();
    let batch = r
        .router
        .wait(&r.grant, "sub", "h", None, Duration::from_secs(300))
        .await
        .unwrap();
    assert!(batch.events.is_empty());
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(50) && waited < Duration::from_secs(51));
}

#[tokio::test]
async fn bus_never_moves_backward() {
    let bus = EventBus::new();
    let rx = bus.subscribe();
    bus.publish(Seq(10));
    bus.publish(Seq(4));
    assert_eq!(*rx.borrow(), Seq(10));
}

#[tokio::test]
async fn retyped_older_event_still_wakes_a_waiter() {
    let bus = EventBus::new();
    let mut rx = bus.subscribe();
    bus.publish(Seq(10));
    rx.borrow_and_update();
    bus.publish(Seq(4));
    assert!(rx.has_changed().unwrap());
    assert_eq!(*rx.borrow_and_update(), Seq(10));
}

#[tokio::test]
async fn sleep_replay_drains_without_duplicates() {
    let r = rig();
    let fake = FakeSession::default();
    let run = {
        let (fake, sink) = (fake.clone(), r.sink.clone());
        tokio::spawn(async move { fake.run(sink).await })
    };
    fake.wait_attached().await;
    fake.set_online(false);
    fake.set_online(true);
    fake.deliver(offline_batch(&["m1", "m2", "m1"]))
        .await
        .unwrap();
    fake.deliver(offline_batch(&["m2"])).await.unwrap();
    let batch = r
        .router
        .wait(&r.grant, "sub", "h", None, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(event_ids(&batch), ["m1", "m2"]);
    fake.exit(SessionExit::Stopped);
    run.await.unwrap();
}

#[tokio::test]
async fn restart_redelivers_unacked_with_same_seq() {
    let r = rig();
    r.sink.on_batch(vec![live("m1")]).await.unwrap();
    let first = r.router.get(&r.grant, "sub", "h", None).await.unwrap();
    let Rig {
        dir, paths, grant, ..
    } = r;
    let s = Store::open(&paths.app_db).unwrap();
    let store = StoreHandle::spawn(s);
    let router = EventRouter::new(store, Arc::new(EventBus::new()), Arc::new(SystemClock));
    let second = router.get(&grant, "sub", "h", None).await.unwrap();
    assert_eq!(first.events[0].seq, second.events[0].seq);
    drop(dir);
}

#[tokio::test]
async fn sweeper_deletes_media_after_commit() {
    let r = rig();
    let ephemeral = SessionInput::Message(IncomingMessage {
        ts_ms: SystemClock.now_ms() - 1_000,
        ephemeral_secs: Some(3),
        ..match live("m1") {
            SessionInput::Message(m) => m,
            _ => unreachable!(),
        }
    });
    r.sink.on_batch(vec![ephemeral]).await.unwrap();
    let path = record_media(&r, "m1").await;
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let sweeper = spawn_sweeper(r.store.clone(), Arc::new(SystemClock));
    for _ in 0..200 {
        if !path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sweeper.abort();
    assert!(!path.exists());
}

#[tokio::test]
async fn revoke_deletes_downloaded_media_after_commit() {
    let r = rig();
    r.sink.on_batch(vec![live("m1")]).await.unwrap();
    let path = record_media(&r, "m1").await;
    let revoke = SessionInput::Mutation(Mutation::Revoke {
        account: work(),
        chat: PN.to_owned(),
        sender: PN.to_owned(),
        target_id: "m1".to_owned(),
    });
    r.sink.on_batch(vec![revoke]).await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn learned_identity_reaches_store() {
    let r = rig();
    r.sink.on_identity(PN.to_owned(), LID.to_owned()).await;
    let aliases = r.store.call(|s| s.aliases_for(&work(), LID)).await.unwrap();
    assert!(aliases.iter().any(|a| a == PN));
}

#[tokio::test]
async fn wait_and_watch_continue_past_a_long_unmatched_run() {
    let r = rig();
    let other = "15559876543@s.whatsapp.net";
    let (grant, filter) = (
        r.grant.clone(),
        EventFilter {
            chats: Some(vec![ChatRef::parse(other).unwrap()]),
            ..EventFilter::default()
        },
    );
    r.store
        .call(move |s| s.create_subscription(&grant, "filtered", filter))
        .await
        .unwrap();
    let noise: Vec<_> = (0..2_100).map(|i| live(&format!("n{i}"))).collect();
    r.sink.on_batch(noise).await.unwrap();
    let wanted = SessionInput::Message(IncomingMessage {
        chat: other.to_owned(),
        sender: other.to_owned(),
        ..match live("wanted") {
            SessionInput::Message(m) => m,
            _ => unreachable!(),
        }
    });
    r.sink.on_batch(vec![wanted]).await.unwrap();
    let (count, _, _) = r
        .router
        .watch(&r.grant, "filtered", Seq(0), Duration::from_millis(500))
        .await
        .unwrap();
    assert_eq!(count, 1);
    let batch = r
        .router
        .wait(&r.grant, "filtered", "h", None, Duration::from_millis(500))
        .await
        .unwrap();
    assert_eq!(event_ids(&batch), ["wanted"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "latency budget, run in release mode"]
async fn latency_budgets() {
    let r = rig();
    let mut commit = Vec::with_capacity(1_000);
    let mut wake = Vec::with_capacity(1_000);
    let mut ack = None;
    for i in 0..1_000 {
        let t0 = Instant::now();
        r.sink.on_batch(vec![live(&format!("m{i}"))]).await.unwrap();
        let t1 = Instant::now();
        let batch = r
            .router
            .wait(&r.grant, "sub", "h", ack, Duration::from_secs(1))
            .await
            .unwrap();
        let t2 = Instant::now();
        assert_eq!(batch.events.len(), 1);
        ack = Some(batch.latest_seq);
        commit.push(t1 - t0);
        wake.push(t2 - t1);
    }
    commit.sort();
    wake.sort();
    assert!(commit[949] < Duration::from_millis(50), "{:?}", commit[949]);
    assert!(wake[949] < Duration::from_millis(100), "{:?}", wake[949]);
}
