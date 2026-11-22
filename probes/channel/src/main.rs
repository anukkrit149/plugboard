//! Probe: an MCP stdio server that declares the experimental `claude/channel`
//! capability and pushes `notifications/claude/channel` about 5 seconds after
//! the client initializes. Stdout carries only JSON-RPC; logs go to stderr.

use std::collections::BTreeMap;
use std::time::Duration;

use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    handler::server::router::tool::ToolRouter,
    model::{CustomNotification, ServerCapabilities, ServerConfig, ServerNotification},
    service::NotificationContext,
    tool, tool_handler, tool_router,
};
use serde_json::json;

#[derive(Clone)]
struct Probe {
    tool_router: ToolRouter<Self>,
}

#[tool_router(router = tool_router)]
impl Probe {
    fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    /// Returns "pong".
    #[tool(description = "Returns pong. Proves the server is reachable.")]
    async fn ping(&self) -> String {
        "pong".to_string()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Probe {
    fn get_info(&self) -> ServerConfig {
        let mut experimental = BTreeMap::new();
        experimental.insert("claude/channel".to_string(), serde_json::Map::new());
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_experimental_with(experimental)
                .enable_tools()
                .build(),
        )
        .with_instructions(
            "Events from wa-probe arrive as <channel> tags. When one arrives, \
             reply with the word PROBE-RECEIVED.",
        )
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let peer = context.peer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let note = CustomNotification::new(
                "notifications/claude/channel",
                Some(json!({
                    "content": "probe",
                    "meta": { "subscription": "probe", "latest_seq": "1" }
                })),
            );
            if let Err(e) = peer
                .send_notification(ServerNotification::CustomNotification(note))
                .await
            {
                eprintln!("probe-channel: send failed: {e}");
            }
        });
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    eprintln!("probe-channel: starting");
    let service = Probe::new().serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
