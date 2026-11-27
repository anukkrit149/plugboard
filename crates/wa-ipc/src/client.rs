//! Client end of the daemon socket.

use crate::frame::{FrameError, read_frame, write_frame};
use crate::protocol::{
    AdminRequest, BridgeRequest, ErrorCode, Hello, HelloReply, IPC_VERSION, IpcError, Request,
    RequestBody, Response, ResponseBody, Role,
};
use serde_json::Value;
use std::path::Path;
use tokio::net::UnixStream;

fn unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::DaemonUnavailable,
        "the Plugboard daemon is not reachable. Run `plugboard status`.",
    )
}

fn from_frame(e: FrameError) -> IpcError {
    match e {
        FrameError::TooLarge => IpcError::new(ErrorCode::TooLarge, "response is too large"),
        FrameError::Invalid => IpcError::new(ErrorCode::Internal, "invalid daemon response"),
        FrameError::Io(_) => unavailable(),
    }
}

pub struct IpcClient {
    stream: UnixStream,
    next_id: u64,
}

impl IpcClient {
    pub async fn connect(socket: &Path, role: Role) -> Result<Self, IpcError> {
        let mut stream = UnixStream::connect(socket)
            .await
            .map_err(|_| unavailable())?;
        let hello = Hello {
            version: IPC_VERSION,
            role,
        };
        write_frame(&mut stream, &hello).await.map_err(from_frame)?;
        match read_frame::<_, HelloReply>(&mut stream)
            .await
            .map_err(from_frame)?
        {
            Some(HelloReply::Ok) => Ok(Self { stream, next_id: 1 }),
            Some(HelloReply::Refused(e)) => Err(e),
            None => Err(unavailable()),
        }
    }

    async fn call(
        &mut self,
        body: RequestBody,
        mut on_event: impl FnMut(Value),
    ) -> Result<Value, IpcError> {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(&mut self.stream, &Request { id, body })
            .await
            .map_err(from_frame)?;
        loop {
            let response: Response = read_frame(&mut self.stream)
                .await
                .map_err(from_frame)?
                .ok_or_else(unavailable)?;
            if response.id != id {
                return Err(IpcError::new(
                    ErrorCode::Internal,
                    "mismatched daemon response",
                ));
            }
            match response.body {
                ResponseBody::Ok(value) => return Ok(value),
                ResponseBody::Err(e) => return Err(e),
                ResponseBody::Event(value) => on_event(value),
            }
        }
    }

    pub async fn bridge(&mut self, request: BridgeRequest) -> Result<Value, IpcError> {
        self.call(RequestBody::Bridge(request), |_| {}).await
    }

    pub async fn admin(&mut self, request: AdminRequest) -> Result<Value, IpcError> {
        self.call(RequestBody::Admin(request), |_| {}).await
    }

    /// An admin request that reports progress, such as login.
    pub async fn admin_stream(
        &mut self,
        request: AdminRequest,
        on_event: impl FnMut(Value),
    ) -> Result<Value, IpcError> {
        self.call(RequestBody::Admin(request), on_event).await
    }
}
