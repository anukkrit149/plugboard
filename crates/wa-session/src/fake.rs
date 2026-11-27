//! A scriptable in-memory session for tests.

use crate::traits::{
    PairingEvent, SendFailure, SentMessage, SessionError, SessionExit, SessionFactory, SessionSink,
    SinkError, WhatsAppSession,
};
use async_trait::async_trait;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use wa_domain::{AccountLabel, AccountStatus, MediaMeta, SessionInput};

#[derive(Default)]
struct Inner {
    sink: Mutex<Option<Arc<dyn SessionSink>>>,
    attached: Notify,
    exits: Mutex<VecDeque<SessionExit>>,
    exit_ready: Notify,
    send_script: Mutex<VecDeque<Result<SentMessage, SendFailure>>>,
    sent: Mutex<Vec<(String, String)>>,
    media: Mutex<Vec<u8>>,
    runs: AtomicUsize,
    next_id: AtomicUsize,
    logouts: AtomicUsize,
    panic_next: AtomicBool,
    fail_download: AtomicBool,
    downloads: AtomicUsize,
    /// `None` means the default fake number. `Some(None)` means not known yet.
    own_jid: Mutex<Option<Option<String>>>,
}

/// The number the fake session reports as its own unless a test changes it.
pub const FAKE_OWN_JID: &str = "15550000000@s.whatsapp.net";

#[derive(Clone, Default)]
pub struct FakeSession {
    inner: Arc<Inner>,
}

impl FakeSession {
    fn sink(&self) -> Option<Arc<dyn SessionSink>> {
        self.inner.sink.lock().expect("sink lock").clone()
    }

    /// Sets the JID this session reports as its own. `None` means the session
    /// doesn't know it yet, as just after a link.
    pub fn set_own_jid(&self, jid: Option<&str>) {
        *self.inner.own_jid.lock().expect("own jid lock") = Some(jid.map(str::to_owned));
    }

    /// Waits until `run` has attached a sink.
    pub async fn wait_attached(&self) {
        loop {
            let notified = self.inner.attached.notified();
            if self.sink().is_some() {
                return;
            }
            notified.await;
        }
    }

    /// Delivers a batch and returns the sink's result, as the ack path would see it.
    pub async fn deliver(&self, batch: Vec<SessionInput>) -> Result<(), SinkError> {
        self.wait_attached().await;
        let sink = self.sink().expect("attached");
        sink.on_batch(batch).await
    }

    pub async fn learn_identity(&self, phone_jid: &str, lid: &str) {
        self.wait_attached().await;
        let sink = self.sink().expect("attached");
        sink.on_identity(phone_jid.to_owned(), lid.to_owned()).await;
    }

    /// Ends the current or next `run` with `exit`.
    pub fn exit(&self, exit: SessionExit) {
        self.inner.exits.lock().expect("exit lock").push_back(exit);
        self.inner.exit_ready.notify_one();
    }

    /// Makes the next `run` panic, to exercise supervision.
    pub fn panic_next_run(&self) {
        self.inner.panic_next.store(true, Ordering::SeqCst);
    }

    pub fn script_send(&self, result: Result<SentMessage, SendFailure>) {
        self.inner
            .send_script
            .lock()
            .expect("send lock")
            .push_back(result);
    }

    pub fn script_media(&self, bytes: Vec<u8>) {
        *self.inner.media.lock().expect("media lock") = bytes;
    }

    /// Every `(chat, text)` passed to `send_text`, including failed attempts.
    pub fn sent(&self) -> Vec<(String, String)> {
        self.inner.sent.lock().expect("sent lock").clone()
    }

    pub fn set_online(&self, online: bool) {
        if let Some(sink) = self.sink() {
            sink.on_status(if online {
                AccountStatus::Connected
            } else {
                AccountStatus::Reconnecting
            });
        }
    }

    pub fn emit_pairing(&self, event: PairingEvent) {
        if let Some(sink) = self.sink() {
            sink.on_pairing(event);
        }
    }

    /// Makes the next download write partial bytes and then fail.
    pub fn fail_next_download(&self) {
        self.inner.fail_download.store(true, Ordering::SeqCst);
    }

    pub fn downloads(&self) -> usize {
        self.inner.downloads.load(Ordering::SeqCst)
    }

    /// How many times `run` has started.
    pub fn runs(&self) -> usize {
        self.inner.runs.load(Ordering::SeqCst)
    }

    pub fn logouts(&self) -> usize {
        self.inner.logouts.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl WhatsAppSession for FakeSession {
    async fn run(&self, sink: Arc<dyn SessionSink>) -> SessionExit {
        self.inner.runs.fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.inner.panic_next.swap(false, Ordering::SeqCst),
            "fake session panic"
        );
        *self.inner.sink.lock().expect("sink lock") = Some(sink.clone());
        self.inner.attached.notify_waiters();
        sink.on_status(AccountStatus::Connected);
        loop {
            let ready = self.inner.exit_ready.notified();
            if let Some(exit) = self.inner.exits.lock().expect("exit lock").pop_front() {
                *self.inner.sink.lock().expect("sink lock") = None;
                return exit;
            }
            ready.await;
        }
    }

    async fn send_text(&self, chat: &str, text: &str) -> Result<SentMessage, SendFailure> {
        self.inner
            .sent
            .lock()
            .expect("sent lock")
            .push((chat.to_owned(), text.to_owned()));
        let scripted = self
            .inner
            .send_script
            .lock()
            .expect("send lock")
            .pop_front();
        scripted.unwrap_or_else(|| {
            let n = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
            Ok(SentMessage {
                id: format!("fake-{n}"),
                ts_ms: 0,
            })
        })
    }

    async fn download_media(&self, _media: &MediaMeta, dest: &Path) -> Result<u64, SessionError> {
        self.inner.downloads.fetch_add(1, Ordering::SeqCst);
        let bytes = self.inner.media.lock().expect("media lock").clone();
        std::fs::write(dest, &bytes).map_err(|e| SessionError::Failed(e.kind().to_string()))?;
        if self.inner.fail_download.swap(false, Ordering::SeqCst) {
            return Err(SessionError::Failed("partial download".to_owned()));
        }
        Ok(bytes.len() as u64)
    }

    async fn start_pair_code(&self, _phone: &str) -> Result<(), SessionError> {
        let sink = self.sink().ok_or(SessionError::NotConnected)?;
        sink.on_pairing(PairingEvent::Code {
            code: "FAKE1234".to_owned(),
            ttl_secs: 60,
        });
        Ok(())
    }

    async fn logout(&self) -> Result<(), SessionError> {
        self.inner.logouts.fetch_add(1, Ordering::SeqCst);
        self.exit(SessionExit::LoggedOut);
        Ok(())
    }

    async fn shutdown(&self) {
        self.exit(SessionExit::Stopped);
    }

    fn own_jid(&self, _chat: &str) -> Option<String> {
        match self.inner.own_jid.lock().expect("own jid lock").clone() {
            Some(set) => set,
            None => Some(FAKE_OWN_JID.to_owned()),
        }
    }
}

#[derive(Default)]
pub struct FakeSessionFactory {
    sessions: Mutex<HashMap<String, Arc<FakeSession>>>,
}

impl FakeSessionFactory {
    /// The session for `label`, shared with every later `create` for it.
    pub fn session(&self, label: &AccountLabel) -> Arc<FakeSession> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .entry(label.as_str().to_owned())
            .or_default()
            .clone()
    }
}

impl SessionFactory for FakeSessionFactory {
    fn create(&self, label: &AccountLabel, _protocol_db: &Path) -> Arc<dyn WhatsAppSession> {
        self.session(label)
    }
}
