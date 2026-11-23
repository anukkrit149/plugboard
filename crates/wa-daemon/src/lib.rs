//! The always-on service: owns WhatsApp sessions, storage, and the send gate.

mod clock;
mod notify;
mod supervisor;

pub use clock::{Clock, SystemClock};
pub use notify::{MacNotifier, Notifier, RecordingNotifier};
pub use supervisor::{SinkFactory, Supervisor};

use wa_session::SessionError;
use wa_store::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("unknown account")]
    UnknownAccount,
    #[error("another daemon is already running")]
    AlreadyRunning,
    #[error("io error: {0}")]
    Io(String),
}
