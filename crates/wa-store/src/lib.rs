//! `app.db`: schema, private paths, grants, send policy, audit, durable ingest,
//! and identity merging.
//!
//! Nothing here prints tokens, phone numbers, or message text in errors,
//! `Debug` output, or logs.

mod accounts;
mod aliases;
mod audit;
mod deletion;
mod grants;
mod handle;
mod identity;
mod ingest;
mod outbox;
mod paths;
mod policy;
mod queries;
mod rename;
mod schema;
mod subscriptions;

pub use accounts::{AccountChange, AccountCounts, AccountRow};
pub use aliases::ChatAliasRow;
pub use audit::AuditEntry;
pub use deletion::SweepReport;
pub use handle::StoreHandle;
pub use identity::MergeReport;
pub use ingest::{IngestOutcome, MutationOutcome};
pub use outbox::OutboxItem;
pub use paths::Paths;
pub use queries::Page;
pub use schema::Store;
pub use subscriptions::{EventBatch, Peek, SubscriptionInfo};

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
    #[error("that alias is already in use on this account")]
    AliasTaken,
    #[error("that chat already has an alias on this account")]
    ChatAlreadyAliased,
    #[error("only chats Plugboard has already seen can have an alias")]
    ChatNotSeen,
    #[error("no alias with that name on this account")]
    UnknownAlias,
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
