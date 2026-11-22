//! `app.db`: schema, private paths, grants, send policy, and audit.
//!
//! Nothing here prints tokens, phone numbers, or message text in errors,
//! `Debug` output, or logs.

mod accounts;
mod audit;
mod grants;
mod handle;
mod paths;
mod policy;
mod schema;

pub use accounts::AccountRow;
pub use audit::{AuditEntry, sha256_hex};
pub use handle::StoreHandle;
pub use paths::Paths;
pub use schema::Store;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("at most four accounts are supported")]
    TooManyAccounts,
    #[error("account is not covered by the grant")]
    AccountNotGranted,
    #[error("subscription is leased by another session")]
    SubscriptionBusy,
    #[error("acknowledgement is outside the delivered range")]
    InvalidAck,
    #[error("not found")]
    NotFound,
    #[error("invalid state")]
    InvalidState,
    #[error("sqlite error: {0}")]
    Sqlite(String),
    #[error("io error: {0}")]
    Io(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e.to_string())
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
