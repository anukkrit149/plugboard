//! Runs each account in its own task. One account failing, panicking, or being
//! banned never affects another.

use crate::{Clock, DaemonError, Notifier};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use wa_domain::{AccountLabel, AccountStatus, Seq, SessionInput};
use wa_session::{
    PairingEvent, SessionExit, SessionFactory, SessionSink, SinkError, WhatsAppSession,
};
use wa_store::{Paths, StoreHandle};

const FIRST_BACKOFF_SECS: u64 = 1;
const MAX_BACKOFF_SECS: u64 = 300;
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
const ALERT_AFTER_FAILURES: u32 = 5;
const STOP_GRACE: Duration = Duration::from_secs(5);
const PAIRING_CHANNEL: usize = 16;
/// Routine reconnects stay quiet. An outage this long tells the owner.
const OUTAGE_ALERT: Duration = Duration::from_secs(30 * 60);

pub trait SinkFactory: Send + Sync {
    fn sink(&self, label: &AccountLabel) -> Arc<dyn SessionSink>;
}

type EventCallback = Arc<dyn Fn(Seq) + Send + Sync>;
type StatusWrite = (AccountLabel, AccountStatus, Option<oneshot::Sender<()>>);

struct Slot {
    session: Arc<dyn WhatsAppSession>,
    status: Option<AccountStatus>,
    pairing: broadcast::Sender<PairingEvent>,
    stop: watch::Sender<bool>,
    running: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
    watchdog: Option<AbortHandle>,
}

struct Inner {
    me: Weak<Inner>,
    runtime: tokio::runtime::Handle,
    factory: Arc<dyn SessionFactory>,
    store: StoreHandle,
    paths: Paths,
    notifier: Arc<dyn Notifier>,
    clock: Arc<dyn Clock>,
    sinks: Arc<dyn SinkFactory>,
    slots: Mutex<HashMap<String, Slot>>,
    status_tx: mpsc::UnboundedSender<StatusWrite>,
    /// Accounts being linked. Their stored status stays `Linking` until it ends,
    /// so a crash mid-pairing can't look like a linked account.
    pairing: Mutex<HashSet<String>>,
}

/// Owner-visible conditions. Routine reconnects, such as after sleep, stay quiet.
fn alert_text(status: &AccountStatus) -> Option<&'static str> {
    match status {
        AccountStatus::LoggedOut => Some("was logged out. Run plugboard login to relink it."),
        AccountStatus::TempBanned { .. } => Some("is temporarily banned. Sends are paused."),
        AccountStatus::Outdated => {
            Some("needs a Plugboard upgrade. After upgrading, run plugboard reconnect.")
        }
        AccountStatus::Replaced => Some(
            "was replaced by another client and has stopped. Run plugboard reconnect to resume.",
        ),
        _ => None,
    }
}

/// The digits of a phone-number JID such as `15550000000:3@s.whatsapp.net`.
/// A LID or anything else yields `None`.
fn number_from_jid(jid: &str) -> Option<String> {
    let user = jid.strip_suffix("@s.whatsapp.net")?;
    let number = user.split(':').next()?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then(|| number.to_owned())
}

impl Inner {
    /// The number this account is linked to, once its session knows it.
    fn linked_number(&self, label: &AccountLabel) -> Option<String> {
        let session = {
            let slots = self.slots.lock().expect("slots lock");
            Arc::clone(&slots.get(label.as_str())?.session)
        };
        // Asking in phone-number addressing returns the phone-number JID.
        number_from_jid(&session.own_jid("0@s.whatsapp.net")?)
    }

    fn transition(&self, label: &AccountLabel, status: AccountStatus) {
        let mut slots = self.slots.lock().expect("slots lock");
        let Some(slot) = slots.get_mut(label.as_str()) else {
            return;
        };
        if slot.status.as_ref() == Some(&status) {
            return;
        }
        slot.status = Some(status.clone());
        if self
            .pairing
            .lock()
            .expect("pairing lock")
            .contains(label.as_str())
        {
            return;
        }
        match status {
            AccountStatus::Connecting | AccountStatus::Reconnecting => {
                if slot.watchdog.is_none() {
                    slot.watchdog = Some(self.arm_watchdog(label));
                }
            }
            _ => {
                if let Some(watchdog) = slot.watchdog.take() {
                    watchdog.abort();
                }
            }
        }
        drop(slots);
        if let Some(text) = alert_text(&status) {
            self.notifier
                .notify("WhatsApp MCP", &format!("{} {text}", label.as_str()));
        }
        let _ = self.status_tx.send((label.clone(), status, None));
    }

    /// Alerts once if the account is still down after `OUTAGE_ALERT`.
    fn arm_watchdog(&self, label: &AccountLabel) -> AbortHandle {
        let (me, label) = (self.me.clone(), label.clone());
        self.runtime
            .spawn(async move {
                tokio::time::sleep(OUTAGE_ALERT).await;
                let Some(inner) = me.upgrade() else {
                    return;
                };
                let down = inner
                    .slots
                    .lock()
                    .expect("slots lock")
                    .get(label.as_str())
                    .is_some_and(|slot| {
                        matches!(
                            slot.status,
                            Some(AccountStatus::Connecting | AccountStatus::Reconnecting)
                        ) && slot.task.as_ref().is_some_and(|task| !task.is_finished())
                    });
                if down {
                    inner.notifier.notify(
                        "WhatsApp MCP",
                        &format!("{} has been offline for 30 minutes.", label.as_str()),
                    );
                }
            })
            .abort_handle()
    }

    fn publish_pairing(&self, label: &AccountLabel, event: PairingEvent) {
        let slots = self.slots.lock().expect("slots lock");
        if let Some(slot) = slots.get(label.as_str()) {
            let _ = slot.pairing.send(event);
        }
    }
}

/// Forwards durable work to the real sink and keeps status and pairing here.
struct SupervisedSink {
    label: AccountLabel,
    inner: Arc<Inner>,
    sink: Arc<dyn SessionSink>,
}

#[async_trait]
impl SessionSink for SupervisedSink {
    async fn on_batch(&self, batch: Vec<SessionInput>) -> Result<(), SinkError> {
        self.sink.on_batch(batch).await
    }

    async fn on_identity(&self, phone_jid: String, lid: String) {
        self.sink.on_identity(phone_jid, lid).await;
    }

    fn on_status(&self, status: AccountStatus) {
        self.inner.transition(&self.label, status);
    }

    fn on_pairing(&self, event: PairingEvent) {
        self.inner.publish_pairing(&self.label, event);
    }
}

fn backoff(attempt: u32) -> Duration {
    let base = FIRST_BACKOFF_SECS
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(MAX_BACKOFF_SECS)
        .min(MAX_BACKOFF_SECS);
    let base_ms = base * 1000;
    let mut random = [0u8; 2];
    let roll = if getrandom::fill(&mut random).is_ok() {
        u64::from(u16::from_le_bytes(random))
    } else {
        0
    };
    // Up to 10% jitter, so accounts don't reconnect in lockstep.
    Duration::from_millis(base_ms + roll * (base_ms / 10) / u64::from(u16::MAX))
}

/// Sleeps unless stopped first. Returns false if stopped.
async fn sleep_or_stop(delay: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        () = tokio::time::sleep(delay) => true,
        _ = stop.wait_for(|stopped| *stopped) => false,
    }
}

async fn wait_for_ban(clock: &dyn Clock, until_ms: i64, stop: &mut watch::Receiver<bool>) -> bool {
    let remaining = until_ms.saturating_sub(clock.now_ms()).max(0) as u64;
    sleep_or_stop(Duration::from_millis(remaining), stop).await
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn supervise(
    inner: Arc<Inner>,
    label: AccountLabel,
    session: Arc<dyn WhatsAppSession>,
    sink: Arc<dyn SessionSink>,
    mut stop: watch::Receiver<bool>,
    running: Arc<AtomicBool>,
    ban_until: Option<i64>,
) {
    if let Some(until_ms) = ban_until
        && !wait_for_ban(inner.clock.as_ref(), until_ms, &mut stop).await
    {
        return;
    }
    let mut attempt = 0u32;
    loop {
        if *stop.borrow() {
            return;
        }
        inner.transition(&label, AccountStatus::Connecting);
        let started = Instant::now();
        running.store(true, Ordering::SeqCst);
        let run = {
            let session = Arc::clone(&session);
            let sink = Arc::clone(&sink);
            tokio::spawn(async move { session.run(sink).await })
        };
        let guard = AbortOnDrop(run.abort_handle());
        let exit = run
            .await
            .unwrap_or_else(|_| SessionExit::Failed("session task ended".to_owned()));
        drop(guard);
        running.store(false, Ordering::SeqCst);

        match exit {
            SessionExit::Stopped => return,
            SessionExit::LoggedOut => {
                inner.transition(&label, AccountStatus::LoggedOut);
                return;
            }
            SessionExit::Outdated => {
                inner.transition(&label, AccountStatus::Outdated);
                return;
            }
            SessionExit::Replaced => {
                inner.transition(&label, AccountStatus::Replaced);
                return;
            }
            SessionExit::TempBanned { until_ms } => {
                inner.transition(&label, AccountStatus::TempBanned { until_ms });
                attempt = 0;
                if !wait_for_ban(inner.clock.as_ref(), until_ms, &mut stop).await {
                    return;
                }
            }
            SessionExit::Failed(_) => {
                if *stop.borrow() {
                    return;
                }
                if started.elapsed() >= HEALTHY_AFTER {
                    attempt = 0;
                }
                attempt = attempt.saturating_add(1);
                inner.transition(&label, AccountStatus::Reconnecting);
                tracing::warn!(account = label.as_str(), attempt, "session ended");
                if attempt == ALERT_AFTER_FAILURES {
                    inner.notifier.notify(
                        "WhatsApp MCP",
                        &format!("{} keeps failing to connect.", label.as_str()),
                    );
                }
                if !sleep_or_stop(backoff(attempt), &mut stop).await {
                    return;
                }
            }
        }
    }
}

pub struct Supervisor {
    inner: Arc<Inner>,
    on_event: Arc<Mutex<Option<EventCallback>>>,
}

impl Supervisor {
    pub fn new(
        store: StoreHandle,
        factory: Arc<dyn SessionFactory>,
        paths: Paths,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
        sinks: Arc<dyn SinkFactory>,
    ) -> Self {
        let (status_tx, mut status_rx) = mpsc::unbounded_channel::<StatusWrite>();
        let on_event: Arc<Mutex<Option<EventCallback>>> = Arc::default();
        let store_for_writer = store.clone();
        let runtime = tokio::runtime::Handle::current();
        let inner = Arc::new_cyclic(|me: &Weak<Inner>| Inner {
            me: me.clone(),
            runtime,
            factory,
            store,
            paths,
            notifier,
            clock,
            sinks,
            slots: Mutex::new(HashMap::new()),
            status_tx,
            pairing: Mutex::new(HashSet::new()),
        });
        // One writer keeps status events in the order they happened.
        let writer_inner = Arc::downgrade(&inner);
        let writer_store = store_for_writer;
        let writer_clock = Arc::clone(&inner.clock);
        let writer_event = Arc::clone(&on_event);
        tokio::spawn(async move {
            while let Some((label, status, done)) = status_rx.recv().await {
                let now = writer_clock.now_ms();
                // Writes queued while the supervisor shuts down are still
                // stored; only the number lookup needs it alive.
                let phone = if matches!(status, AccountStatus::Connected) {
                    writer_inner
                        .upgrade()
                        .and_then(|inner| inner.linked_number(&label))
                } else {
                    None
                };
                let account: AccountLabel = label;
                let result = writer_store
                    .call(move |s| {
                        if let Some(phone) = phone {
                            s.set_account_phone(&account, &phone)?;
                        }
                        s.set_account_status(&account, &status, now)
                    })
                    .await;
                match result {
                    Ok(seq) => {
                        let callback = writer_event.lock().expect("event lock").clone();
                        if let Some(callback) = callback {
                            callback(seq);
                        }
                    }
                    Err(_) => tracing::warn!("could not record an account status"),
                }
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
        });
        Self { inner, on_event }
    }

    /// Called with the seq of each recorded status event, to wake subscribers.
    pub fn on_status_event(&self, callback: impl Fn(Seq) + Send + Sync + 'static) {
        *self.on_event.lock().expect("event lock") = Some(Arc::new(callback));
    }

    /// Starts every linked account. Unlinked and logged-out accounts wait for
    /// `login`, replaced and outdated ones wait for `reconnect`, and a current
    /// ban is waited out first.
    pub async fn start_all(&self) -> Result<(), DaemonError> {
        let rows = self
            .inner
            .store
            .call(|s| s.list_accounts())
            .await
            .map_err(DaemonError::Store)?;
        for row in rows {
            self.start_for_status(&row.label, &row.status);
        }
        Ok(())
    }

    /// Starts an account the way daemon startup would for this status.
    pub fn start_for_status(&self, label: &AccountLabel, status: &AccountStatus) {
        match status {
            AccountStatus::Unlinked
            | AccountStatus::LoggedOut
            | AccountStatus::Linking
            | AccountStatus::Replaced
            | AccountStatus::Outdated => {}
            AccountStatus::TempBanned { until_ms } => self.spawn(label, Some(*until_ms)),
            _ => self.spawn(label, None),
        }
    }

    /// Whether the account's session task is still running.
    pub fn is_running(&self, label: &AccountLabel) -> bool {
        self.inner
            .slots
            .lock()
            .expect("slots lock")
            .get(label.as_str())
            .and_then(|slot| slot.task.as_ref())
            .is_some_and(|task| !task.is_finished())
    }

    /// Drops everything held for a stopped account, so a renamed account
    /// leaves nothing behind under its old label. Call `stop` first.
    pub fn forget(&self, label: &AccountLabel) {
        let slot = self
            .inner
            .slots
            .lock()
            .expect("slots lock")
            .remove(label.as_str());
        if let Some(mut slot) = slot {
            if let Some(watchdog) = slot.watchdog.take() {
                watchdog.abort();
            }
            if let Some(task) = slot.task.take() {
                task.abort();
            }
        }
    }

    /// Starts an account. Does nothing if it is already running.
    pub async fn start(&self, label: &AccountLabel) -> Result<(), DaemonError> {
        let known = label.clone();
        let exists = self
            .inner
            .store
            .call(move |s| Ok(s.list_accounts()?.iter().any(|row| row.label == known)))
            .await
            .map_err(DaemonError::Store)?;
        if !exists {
            return Err(DaemonError::UnknownAccount);
        }
        self.spawn(label, None);
        Ok(())
    }

    fn spawn(&self, label: &AccountLabel, ban_until: Option<i64>) {
        let mut slots = self.inner.slots.lock().expect("slots lock");
        if slots
            .get(label.as_str())
            .and_then(|slot| slot.task.as_ref())
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let session = self
            .inner
            .factory
            .create(label, &self.inner.paths.protocol_db(label));
        let (stop, stop_rx) = watch::channel(false);
        let running = Arc::new(AtomicBool::new(false));
        let pairing = slots.get(label.as_str()).map_or_else(
            || broadcast::channel(PAIRING_CHANNEL).0,
            |s| s.pairing.clone(),
        );
        let status = slots.get(label.as_str()).and_then(|s| s.status.clone());
        if let Some(watchdog) = slots
            .get_mut(label.as_str())
            .and_then(|slot| slot.watchdog.take())
        {
            watchdog.abort();
        }
        let sink: Arc<dyn SessionSink> = Arc::new(SupervisedSink {
            label: label.clone(),
            inner: Arc::clone(&self.inner),
            sink: self.inner.sinks.sink(label),
        });
        let task = tokio::spawn(supervise(
            Arc::clone(&self.inner),
            label.clone(),
            Arc::clone(&session),
            sink,
            stop_rx,
            Arc::clone(&running),
            ban_until,
        ));
        slots.insert(
            label.as_str().to_owned(),
            Slot {
                session,
                status,
                pairing,
                stop,
                running,
                task: Some(task),
                watchdog: None,
            },
        );
    }

    /// Stops an account and waits for its task to end.
    pub async fn stop(&self, label: &AccountLabel) {
        let (session, running, task) = {
            let mut slots = self.inner.slots.lock().expect("slots lock");
            let Some(slot) = slots.get_mut(label.as_str()) else {
                return;
            };
            let _ = slot.stop.send(true);
            (
                Arc::clone(&slot.session),
                Arc::clone(&slot.running),
                slot.task.take(),
            )
        };
        if running.load(Ordering::SeqCst) {
            session.shutdown().await;
        }
        if let Some(mut task) = task
            && tokio::time::timeout(STOP_GRACE, &mut task).await.is_err()
        {
            task.abort();
        }
        // After the task ends, so a late status can't leave a timer running.
        let mut slots = self.inner.slots.lock().expect("slots lock");
        if let Some(watchdog) = slots
            .get_mut(label.as_str())
            .and_then(|slot| slot.watchdog.take())
        {
            watchdog.abort();
        }
    }

    pub fn is_pairing(&self, label: &AccountLabel) -> bool {
        self.inner
            .pairing
            .lock()
            .expect("pairing lock")
            .contains(label.as_str())
    }

    /// Claims an account for linking. False if a pairing is already under way.
    pub fn claim_pairing(&self, label: &AccountLabel) -> bool {
        self.inner
            .pairing
            .lock()
            .expect("pairing lock")
            .insert(label.as_str().to_owned())
    }

    pub fn release_pairing(&self, label: &AccountLabel) {
        self.inner
            .pairing
            .lock()
            .expect("pairing lock")
            .remove(label.as_str());
    }

    /// Records a status without alerting and returns once it is stored.
    pub async fn set_status_quietly(&self, label: &AccountLabel, status: AccountStatus) {
        if let Some(slot) = self
            .inner
            .slots
            .lock()
            .expect("slots lock")
            .get_mut(label.as_str())
        {
            slot.status = Some(status.clone());
        }
        let (done, stored) = oneshot::channel();
        if self
            .inner
            .status_tx
            .send((label.clone(), status, Some(done)))
            .is_ok()
        {
            let _ = stored.await;
        }
    }

    /// Ends a successful pairing and stores the session's current status.
    pub async fn finish_pairing(&self, label: &AccountLabel) {
        self.release_pairing(label);
        if let Some(status) = self.status(label) {
            self.set_status_quietly(label, status).await;
        }
    }

    /// Stops an unfinished pairing and puts back the status it started from.
    pub async fn abandon_pairing(&self, label: &AccountLabel, prior: AccountStatus) {
        self.stop(label).await;
        self.release_pairing(label);
        self.set_status_quietly(label, prior).await;
    }

    /// The number this account's session is linked to, if it knows it.
    pub fn linked_number(&self, label: &AccountLabel) -> Option<String> {
        self.inner.linked_number(label)
    }

    pub fn session(&self, label: &AccountLabel) -> Option<Arc<dyn WhatsAppSession>> {
        let slots = self.inner.slots.lock().expect("slots lock");
        slots.get(label.as_str()).map(|s| Arc::clone(&s.session))
    }

    pub fn status(&self, label: &AccountLabel) -> Option<AccountStatus> {
        let slots = self.inner.slots.lock().expect("slots lock");
        slots.get(label.as_str()).and_then(|s| s.status.clone())
    }

    pub fn pairing_events(
        &self,
        label: &AccountLabel,
    ) -> Option<broadcast::Receiver<PairingEvent>> {
        let slots = self.inner.slots.lock().expect("slots lock");
        slots.get(label.as_str()).map(|s| s.pairing.subscribe())
    }
}
