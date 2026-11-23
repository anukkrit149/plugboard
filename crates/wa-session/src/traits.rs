//! The boundary between the daemon and WhatsApp. Everything above this line is
//! tested with a fake session.

use async_trait::async_trait;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use wa_domain::{AccountLabel, AccountStatus, MediaMeta, SessionInput};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("sink error: {0}")]
pub struct SinkError(pub String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("session is not connected")]
    NotConnected,
    #[error("operation is not supported")]
    Unsupported,
    #[error("session error: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionExit {
    Stopped,
    LoggedOut,
    TempBanned { until_ms: i64 },
    Outdated,
    Replaced,
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
pub enum PairingEvent {
    Qr { code: String, ttl_secs: u32 },
    Code { code: String, ttl_secs: u32 },
    Exhausted,
    Linked,
    Failed(String),
}

// A pairing code links a device to the account, so it must never reach a log.
impl fmt::Debug for PairingEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Qr { ttl_secs, .. } => f
                .debug_struct("Qr")
                .field("code", &"<redacted>")
                .field("ttl_secs", ttl_secs)
                .finish(),
            Self::Code { ttl_secs, .. } => f
                .debug_struct("Code")
                .field("code", &"<redacted>")
                .field("ttl_secs", ttl_secs)
                .finish(),
            Self::Exhausted => f.write_str("Exhausted"),
            Self::Linked => f.write_str("Linked"),
            Self::Failed(reason) => f.debug_tuple("Failed").field(reason).finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    pub id: String,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SendFailure {
    /// WhatsApp did not take the message, so it was not sent.
    #[error("send rejected: {0}")]
    Rejected(String),
    /// The message may have reached WhatsApp. Never retry this automatically.
    #[error("send outcome unknown: {0}")]
    Unknown(String),
}

#[async_trait]
pub trait SessionSink: Send + Sync {
    /// Returns `Ok` only after a durable commit. An error withholds the ack.
    async fn on_batch(&self, batch: Vec<SessionInput>) -> Result<(), SinkError>;
    async fn on_identity(&self, phone_jid: String, lid: String);
    fn on_status(&self, status: AccountStatus);
    fn on_pairing(&self, event: PairingEvent);
}

#[async_trait]
pub trait WhatsAppSession: Send + Sync {
    async fn run(&self, sink: Arc<dyn SessionSink>) -> SessionExit;
    async fn send_text(&self, chat: &str, text: &str) -> Result<SentMessage, SendFailure>;
    async fn download_media(&self, media: &MediaMeta, dest: &Path) -> Result<u64, SessionError>;
    async fn start_pair_code(&self, phone: &str) -> Result<(), SessionError>;
    async fn logout(&self) -> Result<(), SessionError>;
    async fn shutdown(&self);
    /// This account's own JID in the addressing `chat` uses, once linked.
    fn own_jid(&self, chat: &str) -> Option<String>;
}

pub trait SessionFactory: Send + Sync {
    fn create(&self, label: &AccountLabel, protocol_db: &Path) -> Arc<dyn WhatsAppSession>;
}
