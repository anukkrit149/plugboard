use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use wa_daemon::{Clock, Notifier, RecordingNotifier, SinkFactory, Supervisor};
use wa_domain::{AccountLabel, AccountStatus, SessionInput};
use wa_session::{
    FakeSession, FakeSessionFactory, PairingEvent, SessionExit, SessionSink, SinkError,
};
use wa_store::{Paths, Store, StoreHandle};

struct PausedClock(Instant);

impl Clock for PausedClock {
    fn now_ms(&self) -> i64 {
        1_000_000 + self.0.elapsed().as_millis() as i64
    }
}

#[derive(Default)]
struct NullSink {
    batches: Mutex<usize>,
}

#[async_trait]
impl SessionSink for NullSink {
    async fn on_batch(&self, _b: Vec<SessionInput>) -> Result<(), SinkError> {
        *self.batches.lock().unwrap() += 1;
        Ok(())
    }
    async fn on_identity(&self, _p: String, _l: String) {}
    fn on_status(&self, _s: AccountStatus) {}
    fn on_pairing(&self, _e: PairingEvent) {}
}

#[derive(Default)]
struct NullSinks(Arc<NullSink>);

impl SinkFactory for NullSinks {
    fn sink(&self, _l: &AccountLabel) -> Arc<dyn SessionSink> {
        self.0.clone()
    }
}

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

struct Rig {
    _dir: tempfile::TempDir,
    store: StoreHandle,
    factory: Arc<FakeSessionFactory>,
    notifier: Arc<RecordingNotifier>,
    clock: Arc<PausedClock>,
    sup: Supervisor,
}

async fn rig(accounts: &[&str]) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().join("home"));
    paths.ensure().unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    for a in accounts {
        store.add_account(&label(a), None).unwrap();
    }
    let store = StoreHandle::spawn(store);
    let factory = Arc::new(FakeSessionFactory::default());
    let notifier = Arc::new(RecordingNotifier::default());
    let clock = Arc::new(PausedClock(Instant::now()));
    let sup = Supervisor::new(
        store.clone(),
        factory.clone(),
        paths,
        notifier.clone() as Arc<dyn Notifier>,
        clock.clone(),
        Arc::new(NullSinks::default()),
    );
    Rig {
        _dir: dir,
        store,
        factory,
        notifier,
        clock,
        sup,
    }
}

async fn wait_runs(fake: &FakeSession, n: usize) {
    for _ in 0..2_000_000 {
        if fake.runs() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("session never reached {n} runs");
}

async fn wait_status(sup: &Supervisor, l: &AccountLabel, want: AccountStatus) {
    for _ in 0..20_000 {
        if sup.status(l) == Some(want.clone()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("status never became {want:?}, is {:?}", sup.status(l));
}

async fn settle() {
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_session_backs_off_to_five_minutes() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    let expected = [1u64, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300];
    for (i, base) in expected.iter().enumerate() {
        fake.wait_attached().await;
        let before = Instant::now();
        fake.exit(SessionExit::Failed("boom".to_owned()));
        wait_runs(&fake, i + 2).await;
        let waited = before.elapsed();
        assert!(
            waited >= Duration::from_secs(*base),
            "attempt {i}: waited {waited:?}"
        );
        assert!(
            waited <= Duration::from_millis(base * 1100 + 200),
            "attempt {i}: waited {waited:?}"
        );
    }
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn backoff_resets_after_sixty_seconds_connected() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    for n in 0..3 {
        fake.wait_attached().await;
        fake.exit(SessionExit::Failed("boom".to_owned()));
        wait_runs(&fake, n + 2).await;
    }
    fake.wait_attached().await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    let before = Instant::now();
    fake.exit(SessionExit::Failed("boom".to_owned()));
    wait_runs(&fake, 5).await;
    assert!(before.elapsed() <= Duration::from_millis(1_300));
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn logged_out_outdated_and_replaced_do_not_reconnect() {
    for (exit, status) in [
        (SessionExit::LoggedOut, AccountStatus::LoggedOut),
        (SessionExit::Outdated, AccountStatus::Outdated),
        (SessionExit::Replaced, AccountStatus::Replaced),
    ] {
        let r = rig(&["work"]).await;
        let work = label("work");
        let fake = r.factory.session(&work);
        r.sup.start(&work).await.unwrap();
        wait_runs(&fake, 1).await;
        fake.exit(exit);
        wait_status(&r.sup, &work, status).await;
        tokio::time::sleep(Duration::from_secs(3_600)).await;
        assert_eq!(fake.runs(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn temp_ban_waits_until_expiry() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    let until_ms = r.clock.now_ms() + 600_000;
    fake.exit(SessionExit::TempBanned { until_ms });
    wait_status(&r.sup, &work, AccountStatus::TempBanned { until_ms }).await;
    tokio::time::sleep(Duration::from_secs(590)).await;
    assert_eq!(fake.runs(), 1, "reconnected during the ban");
    wait_runs(&fake, 2).await;
    assert!(r.clock.now_ms() >= until_ms);
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn one_account_failure_does_not_affect_another() {
    let r = rig(&["work", "personal"]).await;
    let (work, personal) = (label("work"), label("personal"));
    let (a, b) = (r.factory.session(&work), r.factory.session(&personal));
    r.sup.start(&work).await.unwrap();
    r.sup.start(&personal).await.unwrap();
    wait_runs(&a, 1).await;
    wait_runs(&b, 1).await;
    wait_status(&r.sup, &personal, AccountStatus::Connected).await;
    a.panic_next_run();
    a.exit(SessionExit::Failed("boom".to_owned()));
    wait_runs(&a, 3).await;
    assert_eq!(b.runs(), 1);
    assert_eq!(r.sup.status(&personal), Some(AccountStatus::Connected));
    r.sup.stop(&work).await;
    r.sup.stop(&personal).await;
}

#[tokio::test(start_paused = true)]
async fn panic_in_session_is_supervised() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    fake.panic_next_run();
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 2).await;
    wait_status(&r.sup, &work, AccountStatus::Connected).await;
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn transition_appends_event_and_notifies() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    fake.exit(SessionExit::LoggedOut);
    wait_status(&r.sup, &work, AccountStatus::LoggedOut).await;
    let mut stored = None;
    for _ in 0..500 {
        let l = work.clone();
        let row = r
            .store
            .call(move |s| {
                Ok(s.list_accounts()?
                    .into_iter()
                    .find(|a| a.label == l)
                    .unwrap()
                    .status)
            })
            .await
            .unwrap();
        if row == AccountStatus::LoggedOut {
            stored = Some(row);
            break;
        }
        settle().await;
    }
    assert_eq!(stored, Some(AccountStatus::LoggedOut));
    let notes = r.notifier.notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].1.contains("work"));
}

#[tokio::test(start_paused = true)]
async fn routine_reconnects_do_not_notify() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_status(&r.sup, &work, AccountStatus::Connected).await;
    fake.set_online(false);
    wait_status(&r.sup, &work, AccountStatus::Reconnecting).await;
    fake.set_online(true);
    wait_status(&r.sup, &work, AccountStatus::Connected).await;
    assert!(r.notifier.notes().is_empty());
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn repeated_failures_alert_once() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    for n in 0..7 {
        fake.wait_attached().await;
        fake.exit(SessionExit::Failed("boom".to_owned()));
        wait_runs(&fake, n + 2).await;
    }
    assert_eq!(r.notifier.notes().len(), 1);
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn stop_during_backoff_ends_promptly() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    fake.exit(SessionExit::Failed("boom".to_owned()));
    wait_status(&r.sup, &work, AccountStatus::Reconnecting).await;
    r.sup.stop(&work).await;
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(fake.runs(), 1);
}

#[tokio::test(start_paused = true)]
async fn pairing_events_reach_subscribers() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_runs(&fake, 1).await;
    fake.wait_attached().await;
    let mut rx = r.sup.pairing_events(&work).unwrap();
    fake.emit_pairing(PairingEvent::Linked);
    assert_eq!(rx.recv().await.unwrap(), PairingEvent::Linked);
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn start_all_skips_unlinked_and_logged_out() {
    let r = rig(&["linked", "fresh", "gone"]).await;
    let (linked, fresh, gone) = (label("linked"), label("fresh"), label("gone"));
    for (l, status) in [
        (linked.clone(), AccountStatus::Connected),
        (gone.clone(), AccountStatus::LoggedOut),
    ] {
        r.store
            .call(move |s| s.set_account_status(&l, &status, 1))
            .await
            .unwrap();
    }
    r.sup.start_all().await.unwrap();
    let fake = r.factory.session(&linked);
    wait_runs(&fake, 1).await;
    settle().await;
    assert_eq!(r.factory.session(&fresh).runs(), 0);
    assert_eq!(r.factory.session(&gone).runs(), 0);
    r.sup.stop(&linked).await;
}

#[tokio::test(start_paused = true)]
async fn long_outage_alerts_once() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_status(&r.sup, &work, AccountStatus::Connected).await;
    fake.set_online(false);
    wait_status(&r.sup, &work, AccountStatus::Reconnecting).await;
    tokio::time::sleep(Duration::from_secs(29 * 60)).await;
    assert!(r.notifier.notes().is_empty());
    tokio::time::sleep(Duration::from_secs(3 * 60)).await;
    assert_eq!(r.notifier.notes().len(), 1);
    tokio::time::sleep(Duration::from_secs(3_600)).await;
    assert_eq!(r.notifier.notes().len(), 1);
    r.sup.stop(&work).await;
}

#[tokio::test(start_paused = true)]
async fn start_all_leaves_replaced_and_outdated_stopped() {
    let r = rig(&["replaced", "outdated"]).await;
    let (a, b) = (label("replaced"), label("outdated"));
    for (l, status) in [
        (a.clone(), AccountStatus::Replaced),
        (b.clone(), AccountStatus::Outdated),
    ] {
        r.store
            .call(move |s| s.set_account_status(&l, &status, 1))
            .await
            .unwrap();
    }
    r.sup.start_all().await.unwrap();
    settle().await;
    assert_eq!(r.factory.session(&a).runs(), 0);
    assert_eq!(r.factory.session(&b).runs(), 0);
}

#[tokio::test(start_paused = true)]
async fn outdated_alert_names_the_command_that_resumes_it() {
    let r = rig(&["work"]).await;
    let work = label("work");
    let fake = r.factory.session(&work);
    r.sup.start(&work).await.unwrap();
    wait_status(&r.sup, &work, AccountStatus::Connected).await;
    fake.exit(SessionExit::Outdated);
    wait_status(&r.sup, &work, AccountStatus::Outdated).await;
    let notes = r.notifier.notes();
    assert!(notes[0].1.contains("plugboard reconnect"), "{}", notes[0].1);
}
