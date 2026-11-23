//! The `whatsapp-rust` implementation of the session boundary.

mod adapter;
mod map;
mod net;

pub use adapter::RealSessionFactory;
pub use map::{
    OwnIdentity, is_admin_revoke, map_history, map_inbound, map_undecryptable, map_with_origin,
};
