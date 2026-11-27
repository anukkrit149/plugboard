//! The only crate that talks to WhatsApp. The rest of the system depends on the
//! `WhatsAppSession` trait, so it can be tested with a fake.

#[cfg(feature = "fake")]
mod fake;
pub mod real;
mod traits;

#[cfg(feature = "fake")]
pub use fake::{FAKE_OWN_JID, FakeSession, FakeSessionFactory};
pub use traits::{
    PairingEvent, SendFailure, SentMessage, SessionError, SessionExit, SessionFactory, SessionSink,
    SinkError, WhatsAppSession,
};
