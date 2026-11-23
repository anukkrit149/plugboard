//! Versioned, length-prefixed JSON protocol over the daemon's Unix socket.

mod client;
mod frame;
mod protocol;

pub use client::IpcClient;
pub use frame::{FrameError, MAX_FRAME, read_frame, write_frame};
pub use protocol::{
    AdminRequest, BridgeRequest, ErrorCode, Hello, HelloReply, IPC_VERSION, IpcError, Request,
    RequestBody, Response, ResponseBody, Role,
};
