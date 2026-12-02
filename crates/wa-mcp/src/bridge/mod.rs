//! A thin MCP server over stdio, or over HTTP for clients that can't start a
//! local command. All state and policy live in the daemon.

mod channel;
mod http;
mod tools;

pub use channel::{doorbell, serve_channel_on, serve_channel_stdio};
pub use http::{HTTP_PATH, serve_http, serve_http_on};

use rmcp::transport::IntoTransport;
use rmcp::{RoleServer, ServiceExt};
use std::path::PathBuf;
use tools::Bridge;

/// Serves MCP on stdin and stdout until the client disconnects.
pub async fn serve_stdio(socket: PathBuf, grant: Option<String>) -> anyhow::Result<()> {
    serve_on(rmcp::transport::stdio(), socket, grant).await
}

/// Serves MCP on any transport.
pub async fn serve_on<T, E, A>(
    transport: T,
    socket: PathBuf,
    grant: Option<String>,
) -> anyhow::Result<()>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let service = Bridge::new(socket, grant)?.serve(transport).await?;
    service.waiting().await?;
    Ok(())
}
