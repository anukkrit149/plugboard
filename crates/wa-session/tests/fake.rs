#![cfg(feature = "fake")]

use async_trait::async_trait;
use std::path::Path;
use std::sync::{Arc, Mutex};
use wa_domain::{AccountLabel, AccountStatus, SessionInput};
use wa_session::{
    FakeSession, FakeSessionFactory, PairingEvent, SendFailure, SentMessage, SessionExit,
    SessionFactory, SessionSink, SinkError, WhatsAppSession,
};

#[derive(Default)]
struct RecordingSink {
    fail: bool,
    batches: Mutex<usize>,
    statuses: Mutex<Vec<AccountStatus>>,
    pairing: Mutex<Vec<PairingEvent>>,
    identities: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl SessionSink for RecordingSink {
    async fn on_batch(&self, _batch: Vec<SessionInput>) -> Result<(), SinkError> {
        if self.fail {
            return Err(SinkError("commit failed".to_owned()));
        }
        *self.batches.lock().unwrap() += 1;
        Ok(())
    }
    async fn on_identity(&self, phone_jid: String, lid: String) {
        self.identities.lock().unwrap().push((phone_jid, lid));
    }
    fn on_status(&self, status: AccountStatus) {
        self.statuses.lock().unwrap().push(status);
    }
    fn on_pairing(&self, event: PairingEvent) {
        self.pairing.lock().unwrap().push(event);
    }
}

fn failing_sink() -> Arc<RecordingSink> {
    Arc::new(RecordingSink {
        fail: true,
        ..RecordingSink::default()
    })
}

fn spawn_with(fake: FakeSession, sink: Arc<RecordingSink>) -> tokio::task::JoinHandle<SessionExit> {
    tokio::spawn(async move { fake.run(sink).await })
}

fn input() -> SessionInput {
    SessionInput::Ignored
}

#[tokio::test]
async fn sink_error_is_visible_to_deliverer() {
    let fake = FakeSession::default();
    let run = spawn_with(fake.clone(), failing_sink());
    assert!(fake.deliver(vec![input()]).await.is_err());
    fake.exit(SessionExit::LoggedOut);
    assert_eq!(run.await.unwrap(), SessionExit::LoggedOut);
}

#[tokio::test]
async fn successful_delivery_reaches_sink() {
    let fake = FakeSession::default();
    let sink = Arc::new(RecordingSink::default());
    let run = spawn_with(fake.clone(), sink.clone());
    fake.deliver(vec![input()]).await.unwrap();
    assert_eq!(*sink.batches.lock().unwrap(), 1);
    fake.exit(SessionExit::Stopped);
    run.await.unwrap();
}

#[tokio::test]
async fn online_changes_report_status() {
    let fake = FakeSession::default();
    let sink = Arc::new(RecordingSink::default());
    let run = spawn_with(fake.clone(), sink.clone());
    fake.wait_attached().await;
    fake.set_online(false);
    fake.set_online(true);
    assert_eq!(
        *sink.statuses.lock().unwrap(),
        [
            AccountStatus::Connected,
            AccountStatus::Reconnecting,
            AccountStatus::Connected
        ]
    );
    fake.exit(SessionExit::Stopped);
    run.await.unwrap();
}

#[tokio::test]
async fn sends_follow_the_script_and_are_recorded() {
    let fake = FakeSession::default();
    fake.script_send(Err(SendFailure::Unknown("timeout".to_owned())));
    assert_eq!(
        fake.send_text("c", "first").await,
        Err(SendFailure::Unknown("timeout".to_owned()))
    );
    let sent: SentMessage = fake.send_text("c", "second").await.unwrap();
    assert!(!sent.id.is_empty());
    assert_eq!(
        fake.sent(),
        [
            ("c".to_owned(), "first".to_owned()),
            ("c".to_owned(), "second".to_owned())
        ]
    );
}

#[tokio::test]
async fn pair_code_is_delivered_as_pairing_event() {
    let fake = FakeSession::default();
    let sink = Arc::new(RecordingSink::default());
    let run = spawn_with(fake.clone(), sink.clone());
    fake.wait_attached().await;
    fake.start_pair_code("15551234567").await.unwrap();
    assert!(matches!(
        sink.pairing.lock().unwrap().as_slice(),
        [PairingEvent::Code { .. }]
    ));
    fake.exit(SessionExit::Stopped);
    run.await.unwrap();
}

#[tokio::test]
async fn download_writes_scripted_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f.bin");
    let fake = FakeSession::default();
    fake.script_media(vec![1, 2, 3]);
    let meta = wa_domain::MediaMeta {
        mime: "image/jpeg".to_owned(),
        size: 3,
        media_ref: vec![9],
    };
    assert_eq!(fake.download_media(&meta, &dest).await.unwrap(), 3);
    assert_eq!(std::fs::read(Path::new(&dest)).unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn factory_returns_the_same_session_for_a_label() {
    let factory = FakeSessionFactory::default();
    let work = AccountLabel::parse("work").unwrap();
    let fake = factory.session(&work);
    let created = factory.create(&work, Path::new("/tmp/x.db"));
    fake.script_send(Err(SendFailure::Rejected("no".to_owned())));
    assert!(created.send_text("c", "t").await.is_err());
    assert_eq!(fake.sent().len(), 1);
}

#[test]
fn pairing_debug_never_prints_the_code() {
    let event = PairingEvent::Code {
        code: "ABCD1234".to_owned(),
        ttl_secs: 60,
    };
    assert!(!format!("{event:?}").contains("ABCD1234"));
    let qr = PairingEvent::Qr {
        code: "qr-payload".to_owned(),
        ttl_secs: 20,
    };
    assert!(!format!("{qr:?}").contains("qr-payload"));
}
