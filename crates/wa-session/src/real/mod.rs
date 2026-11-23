//! The `whatsapp-rust` implementation of the session boundary.

mod adapter;
mod map;

pub use adapter::RealSessionFactory;
pub use map::{OwnIdentity, map_history, map_inbound, map_undecryptable, map_with_origin};
