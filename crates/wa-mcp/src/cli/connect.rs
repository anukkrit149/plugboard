//! Grants one project access and registers it with Claude Code.

use super::install::{InstallEnv, Runner};
use anyhow::{Context, bail};
use serde_json::{Value, json};
use std::path::Path;
use wa_domain::AccountLabel;
use wa_ipc::{AdminRequest, IpcClient, Role};
use wa_store::Paths;

pub const MAIN_SERVER: &str = "whatsapp";
pub const CHANNEL_SERVER: &str = "whatsapp-channel";
pub const GRANT_ENV: &str = "WA_MCP_GRANT";

fn registration(server: &str, token: &str, binary: &str, serve: &[&str]) -> Vec<String> {
    let mut call: Vec<String> = ["claude", "mcp", "add", "--scope", "local", server, "-e"]
        .map(str::to_owned)
        .to_vec();
    call.push(format!("{GRANT_ENV}={token}"));
    call.push("--".to_owned());
    call.push(binary.to_owned());
    call.extend(serve.iter().map(|arg| (*arg).to_owned()));
    call
}

/// Local scope only: a project-scoped `.mcp.json` would put the token in the repo.
pub fn connect_command(token: &str, binary: &str) -> Vec<String> {
    registration(MAIN_SERVER, token, binary, &["serve"])
}

pub fn channel_command(token: &str, binary: &str, subscription: &str) -> Vec<String> {
    registration(
        CHANNEL_SERVER,
        token,
        binary,
        &["serve", "--channel", subscription],
    )
}

/// A stdio config for other MCP clients.
pub fn print_snippet(token: &str, binary: &str, channel: Option<&str>) -> String {
    let server =
        |args: Vec<&str>| json!({ "command": binary, "args": args, "env": { GRANT_ENV: token } });
    let mut servers = serde_json::Map::new();
    servers.insert(MAIN_SERVER.to_owned(), server(vec!["serve"]));
    if let Some(channel) = channel {
        servers.insert(
            CHANNEL_SERVER.to_owned(),
            server(vec!["serve", "--channel", channel]),
        );
    }
    let config = json!({ "mcpServers": Value::Object(servers) });
    format!(
        "{}\n\nDo not commit this configuration. It contains an access token.",
        serde_json::to_string_pretty(&config).unwrap_or_default()
    )
}

/// The security boundary, stated plainly at the moment access is granted.
pub fn connect_warning(paths: &Paths) -> String {
    let root = paths.root.display().to_string();
    let rule_path = format!("/{root}/**");
    format!(
        "Security: Plugboard enforces access for agents using its MCP tools. An agent with \
         unrestricted shell access as your macOS user can bypass this by reading {root} directly.\n\
         Add these deny rules to Claude Code's permissions:\n  \
         Read({rule_path})\n  \
         Edit({rule_path})\n  \
         Bash(plugboard outbox *)\n  \
         Bash(plugboard account *)\n  \
         Bash(plugboard dashboard)\n  \
         Bash(plugboard dashboard *)\n  \
         Bash(plugboard allowlist *)\n  \
         Bash(plugboard alias *)\n  \
         Bash(plugboard mode *)\n  \
         Bash(plugboard connect *)\n  \
         Bash(plugboard logout *)"
    )
}

/// Registers with Claude Code, replacing any previous entry. Returns false if
/// Claude Code isn't available, so the caller can print a config instead.
fn register(runner: &dyn Runner, cwd: &Path, command: &[String]) -> anyhow::Result<bool> {
    let server = command[5].clone();
    let remove = ["mcp", "remove", "--scope", "local", server.as_str()].map(str::to_owned);
    if runner.run("claude", &remove, Some(cwd)).is_err() {
        return Ok(false);
    }
    match runner.run(&command[0], &command[1..], Some(cwd)) {
        Ok(output) if output.success => Ok(true),
        Ok(_) => bail!("Claude Code could not register the {server} server"),
        Err(_) => Ok(false),
    }
}

pub struct ConnectArgs {
    pub accounts: Vec<AccountLabel>,
    pub allow_send: bool,
    pub channel: Option<String>,
    pub print: bool,
}

/// Grants access, or with `--channel`, adds a doorbell to a connected project.
pub async fn connect(
    runner: &dyn Runner,
    env: &InstallEnv,
    project: &Path,
    args: ConnectArgs,
) -> anyhow::Result<Vec<String>> {
    let project_key = project.display().to_string();
    if args.channel.is_some() && !args.accounts.is_empty() {
        bail!(
            "connect the project first, create a subscription with `plugboard subscription add`, \
             then run `plugboard connect --channel <name>`"
        );
    }
    if args.channel.is_none() && args.accounts.is_empty() {
        bail!("name the accounts to grant with --accounts");
    }
    let request = if args.channel.is_some() {
        AdminRequest::RotateGrant {
            project: project_key,
        }
    } else {
        AdminRequest::Connect {
            project: project_key,
            accounts: args.accounts,
            allow_send: args.allow_send,
        }
    };
    let response = IpcClient::connect(&env.paths.socket, Role::Cli)
        .await?
        .admin(request)
        .await?;
    let token = response["token"].as_str().context("no token returned")?;
    let binary = env.binary().display().to_string();
    let channel = args.channel.as_deref();
    let mut lines = Vec::new();
    let mut registered = !args.print;
    if registered {
        registered = register(runner, project, &connect_command(token, &binary))?;
        if let (true, Some(channel)) = (registered, channel) {
            registered = register(runner, project, &channel_command(token, &binary, channel))?;
        }
    }
    if registered {
        lines.push("Connected this project to WhatsApp.".to_owned());
        if let Some(channel) = channel {
            lines.push(format!(
                "Restart Claude Code with: claude --dangerously-load-development-channels \
                 server:{CHANNEL_SERVER}  (subscription {channel})"
            ));
        }
    } else {
        lines.push(print_snippet(token, &binary, channel));
    }
    lines.push(connect_warning(&env.paths));
    Ok(lines)
}

pub async fn disconnect(
    runner: &dyn Runner,
    env: &InstallEnv,
    project: &Path,
) -> anyhow::Result<Vec<String>> {
    let response = IpcClient::connect(&env.paths.socket, Role::Cli)
        .await?
        .admin(AdminRequest::Disconnect {
            project: project.display().to_string(),
        })
        .await?;
    for server in [MAIN_SERVER, CHANNEL_SERVER] {
        let args = ["mcp", "remove", "--scope", "local", server].map(str::to_owned);
        let _ = runner.run("claude", &args, Some(project));
    }
    Ok(vec![if response["revoked"] == true {
        "Disconnected this project.".to_owned()
    } else {
        "This project had no active access.".to_owned()
    }])
}
