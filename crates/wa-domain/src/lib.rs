//! I/O-free domain types shared by every Plugboard crate.

mod event;
mod ids;
mod message;
mod policy;
mod status;

pub use event::{EventFacts, EventFilter, EventRecord, EventType};
pub use ids::{
    AccountDescription, AccountLabel, ChatAlias, ChatRef, DomainError, MAX_ALIAS_CHARS,
    MAX_DESCRIPTION_CHARS, Seq,
};
pub use message::{
    ChatView, ContentState, ExternalContent, IncomingMessage, MediaMeta, MessageKind, MessageView,
    Mutation, Origin, SessionInput,
};
pub use policy::{
    Grant, MAX_SEND_CHARS, OutboxState, RateLimiter, RefuseReason, RetryAfterMs, SendContext,
    SendDecision, SendMode, decide_send,
};
pub use status::AccountStatus;
