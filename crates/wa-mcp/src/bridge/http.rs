//! MCP over streamable HTTP, for clients that can't start a local command,
//! such as a hosted agent reaching this Mac through a tunnel. The tools are
//! the same as over stdio.
//!
//! Two rules keep it from becoming an open door:
//! - It listens on a loopback address only. A tunnel is the one way in, and
//!   rmcp's default `Host` check refuses any non-loopback name, which also
//!   stops DNS rebinding. The tunnel must rewrite `Host` to the local address.
//! - Every request must carry the grant token as `Authorization: Bearer`.
//!   The daemon checks the same token again on every tool call, so
//!   `plugboard disconnect` cuts off a running server.

use super::tools::Bridge;
use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;

/// The MCP endpoint's path.
pub const HTTP_PATH: &str = "/mcp";

/// Serves MCP over HTTP on a loopback `addr` until Ctrl-C.
pub async fn serve_http(addr: SocketAddr, socket: PathBuf, token: String) -> anyhow::Result<()> {
    if !addr.ip().is_loopback() {
        bail!(
            "--http must be a loopback address such as 127.0.0.1:8765. Reach it from outside \
             through a tunnel, never by listening on the network"
        );
    }
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    let local = listener.local_addr()?;
    eprintln!(
        "Serving MCP at http://{local}{HTTP_PATH}. Every request needs the header \
         `Authorization: Bearer <token>`. Press Ctrl-C to stop."
    );
    serve_http_on(listener, socket, token, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// Serves MCP over HTTP on `listener` until `shutdown` completes.
pub async fn serve_http_on(
    listener: TcpListener,
    socket: PathBuf,
    token: String,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let grant = token.clone();
    let mcp = StreamableHttpService::new(
        move || Bridge::new(socket.clone(), Some(grant.clone())).map_err(std::io::Error::other),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new()
        .route_service(HTTP_PATH, mcp)
        .layer(middleware::from_fn_with_state(
            Arc::<str>::from(token),
            require_bearer,
        ));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .context("the HTTP server stopped")
}

async fn require_bearer(State(token): State<Arc<str>>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match given {
        Some(given) if same(given.as_bytes(), token.as_bytes()) => next.run(request).await,
        _ => (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, "Bearer")]).into_response(),
    }
}

/// Compares without stopping at the first difference, so response timing
/// doesn't reveal how much of a guess was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}
