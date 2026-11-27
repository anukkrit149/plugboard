//! One client connection: authenticates, then serves requests in order.

use crate::handlers::{Service, internal};
use std::sync::Arc;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use wa_ipc::{
    AdminRequest, ErrorCode, FrameError, Hello, HelloReply, IPC_VERSION, IpcError, Request,
    RequestBody, Response, ResponseBody, Role, read_frame, write_frame,
};

fn forbidden() -> IpcError {
    IpcError::new(
        ErrorCode::Forbidden,
        "this connection cannot make that request",
    )
}

async fn send(stream: &mut UnixStream, id: u64, body: ResponseBody) -> Result<(), FrameError> {
    match write_frame(stream, &Response { id, body }).await {
        Err(FrameError::TooLarge) => {
            let error = IpcError::new(
                ErrorCode::TooLarge,
                "the response is too large; request a smaller limit",
            );
            write_frame(
                stream,
                &Response {
                    id,
                    body: ResponseBody::Err(error),
                },
            )
            .await
        }
        other => other,
    }
}

fn finish(result: Result<serde_json::Value, IpcError>) -> ResponseBody {
    match result {
        Ok(value) => ResponseBody::Ok(value),
        Err(e) => ResponseBody::Err(e),
    }
}

/// Streams login progress. A client that hangs up ends the login at once, so
/// a closed dashboard tab or a stopped `plugboard login` gives the account back
/// instead of holding it until the login times out.
async fn stream_login(
    stream: &mut UnixStream,
    service: &Arc<Service>,
    id: u64,
    request: AdminRequest,
) -> Result<(), FrameError> {
    let (tx, rx) = mpsc::channel(8);
    let worker = Arc::clone(service);
    let task = tokio::spawn(async move { worker.login(request, tx).await });
    relay(stream, id, rx, task).await
}

/// Streams Watch notices until the client hangs up or the daemon stops.
async fn stream_watch(
    stream: &mut UnixStream,
    service: &Arc<Service>,
    id: u64,
) -> Result<(), FrameError> {
    let (tx, rx) = mpsc::channel(16);
    let worker = Arc::clone(service);
    let task = tokio::spawn(async move { worker.watch(tx).await });
    relay(stream, id, rx, task).await
}

/// Sends a streaming request's events, then its result. The client sends
/// nothing more on this connection while it waits, so any readable byte or
/// EOF means it has gone. Dropping the receiver then tells the task.
async fn relay(
    stream: &mut UnixStream,
    id: u64,
    mut rx: mpsc::Receiver<serde_json::Value>,
    task: tokio::task::JoinHandle<Result<serde_json::Value, IpcError>>,
) -> Result<(), FrameError> {
    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => {
                    if let Err(e) = send(stream, id, ResponseBody::Event(event)).await {
                        drop(rx);
                        let _ = task.await;
                        return Err(e);
                    }
                }
                None => break,
            },
            ready = stream.readable() => {
                let mut probe = [0u8; 1];
                let gone = match ready {
                    Ok(()) => !matches!(
                        stream.try_read(&mut probe),
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                    ),
                    Err(_) => true,
                };
                if gone {
                    drop(rx);
                    let _ = task.await;
                    return Err(FrameError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                }
            }
        }
    }
    let result = task.await.unwrap_or_else(|_| Err(internal()));
    send(stream, id, finish(result)).await
}

pub(crate) async fn handle_connection(mut stream: UnixStream, service: Arc<Service>, uid: u32) {
    // Only this macOS user may talk to the daemon.
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == uid => {}
        _ => return,
    }
    let Ok(Some(hello)) = read_frame::<_, Hello>(&mut stream).await else {
        return;
    };
    if hello.version != IPC_VERSION {
        let error = IpcError::new(
            ErrorCode::VersionMismatch,
            "Plugboard versions don't match. Reinstall with `plugboard install`.",
        );
        let _ = write_frame(&mut stream, &HelloReply::Refused(error)).await;
        return;
    }
    if write_frame(&mut stream, &HelloReply::Ok).await.is_err() {
        return;
    }
    let role = hello.role;
    while let Ok(Some(request)) = read_frame::<_, Request>(&mut stream).await {
        let Request { id, body } = request;
        let written = match (&role, body) {
            (Role::Bridge { grant_token }, RequestBody::Bridge(request)) => {
                // Resolved on every request, so a revoked grant stops at once.
                let result = service.handle_bridge(grant_token.as_deref(), request).await;
                send(&mut stream, id, finish(result)).await
            }
            (Role::Cli, RequestBody::Admin(request @ AdminRequest::Login { .. })) => {
                stream_login(&mut stream, &service, id, request).await
            }
            (Role::Cli, RequestBody::Admin(AdminRequest::Watch)) => {
                stream_watch(&mut stream, &service, id).await
            }
            (Role::Cli, RequestBody::Admin(request)) => {
                let result = service.handle_admin(request).await;
                send(&mut stream, id, finish(result)).await
            }
            _ => send(&mut stream, id, ResponseBody::Err(forbidden())).await,
        };
        if written.is_err() {
            return;
        }
    }
}
