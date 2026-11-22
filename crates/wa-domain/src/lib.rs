//! I/O-free domain types shared by every wa-mcp crate.

mod event;
mod ids;
mod message;
mod status;

pub use event::{EventFacts, EventFilter, EventRecord, EventType};
pub use ids::{AccountLabel, ChatRef, DomainError, Seq};
pub use message::{
    ChatView, ContentState, ExternalContent, IncomingMessage, MediaMeta, MessageKind, MessageView,
    Mutation, Origin, SessionInput,
};
pub use status::AccountStatus;
