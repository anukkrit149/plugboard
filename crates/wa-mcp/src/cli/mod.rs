//! The `plugboard` command line.

mod account;
mod alias;
mod connect;
mod dashboard;
mod doctor;
mod install;
mod logging;
mod migrate;
mod outbox;
mod status;

pub use alias::{alias_name, parse_alias_target, render_alias_saved, render_aliases};
pub use connect::{ConnectArgs, channel_command, connect_command, connect_warning, print_snippet};
pub use dashboard::open_browser;
pub use doctor::{Check, DoctorFacts, doctor_report};
pub use install::{
    AGENT_LABEL, InstallEnv, KNOWN_LIMITS, LEGACY_AGENT_LABEL, RecordingRunner, RunOutput, Runner,
    SystemRunner, install, install_with, plist, uninstall,
};
pub use logging::{file_subscriber, log_level};
pub use migrate::claude_config_path;
pub use outbox::{allowlist_removed_message, allowlist_warning, render_chats, render_outbox};
pub use status::{mask_phone, render_status, render_status_at, sanitize};

use crate::bridge::{serve_channel_stdio, serve_http, serve_stdio};
use anyhow::{Context, bail};
use clap::{Parser, Subcommand, ValueEnum};
use connect::GRANT_ENV;
use std::path::PathBuf;
use std::sync::Arc;
use wa_daemon::{DaemonDeps, MacNotifier, MacOwnerAuth, SystemClock, run_daemon};
use wa_domain::{
    AccountDescription, AccountLabel, ChatRef, EventFilter, MAX_DESCRIPTION_CHARS, SendMode,
};
use wa_ipc::{AdminRequest, IpcClient, Role};
use wa_session::real::RealSessionFactory;
use wa_store::Paths;

#[derive(Parser)]
#[command(name = "plugboard", version, about = "Local WhatsApp MCP daemon")]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the background daemon (started by launchd).
    Daemon,
    /// Run the MCP stdio bridge (started by an MCP client).
    Serve {
        /// Serve a Claude Code channel doorbell for this subscription.
        #[arg(long)]
        channel: Option<String>,
        /// Serve MCP over HTTP on this loopback address, such as
        /// 127.0.0.1:8765, for a client that reaches it through a tunnel.
        /// Needs the grant token in WA_MCP_GRANT.
        #[arg(long, value_name = "ADDR", conflicts_with = "channel")]
        http: Option<std::net::SocketAddr>,
    },
    /// Install the binary and background daemon.
    Install,
    /// Remove the daemon. Data stays unless --purge is given.
    Uninstall {
        #[arg(long)]
        purge: bool,
    },
    /// Manage accounts.
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Link an account with a QR code, or a pairing code with --phone.
    Login {
        label: String,
        #[arg(long)]
        phone: bool,
    },
    /// Resume an account that was replaced by another client or was outdated.
    Reconnect { label: String },
    /// Find chats and their IDs, for example to allowlist a group.
    Chats {
        /// Part of a chat name or ID.
        query: Option<String>,
        #[arg(long)]
        account: Option<String>,
    },
    /// Unlink an account and delete its keys (Touch ID).
    Logout { label: String },
    /// Give the current project access (Touch ID).
    Connect {
        #[arg(long, value_delimiter = ',')]
        accounts: Vec<String>,
        #[arg(long)]
        allow_send: bool,
        #[arg(long)]
        channel: Option<String>,
        /// Print a config for other MCP clients instead of registering.
        #[arg(long)]
        print: bool,
    },
    /// Revoke the current project's access.
    Disconnect,
    /// Show the health of every account.
    Status,
    /// Open the local dashboard in your browser until Ctrl-C.
    Dashboard {
        /// Print the sign-in link instead of opening a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Check the install, permissions, and disk protections.
    Doctor,
    /// Review messages waiting for approval.
    Outbox {
        #[command(subcommand)]
        command: Option<OutboxCommand>,
    },
    /// Set an account's send mode (Touch ID).
    Mode { account: String, mode: ModeArg },
    /// Name chats, so you and agents can use `account/alias` instead of a number.
    Alias {
        #[command(subcommand)]
        command: AliasCommand,
    },
    /// Manage chats agents may message without approval.
    Allowlist {
        #[command(subcommand)]
        command: AllowlistCommand,
    },
    /// Manage event subscriptions for the current project.
    Subscription {
        #[command(subcommand)]
        command: SubscriptionCommand,
    },
}

#[derive(Subcommand)]
enum AccountCommand {
    /// Create an account label.
    Add {
        label: String,
        #[arg(long)]
        phone: Option<String>,
    },
    /// Say what an account is for. Agents see this in `list_accounts`.
    Describe {
        label: String,
        /// One line, up to 280 characters.
        #[arg(required_unless_present = "clear")]
        text: Option<String>,
        /// Remove the description.
        #[arg(long, conflicts_with = "text")]
        clear: bool,
    },
    /// Give an account a new label (Touch ID). Its messages, aliases, send
    /// policy and project access move with it.
    Rename { label: String, new_label: String },
}

#[derive(Subcommand)]
enum AliasCommand {
    /// Name a chat Plugboard has already seen, for example `sales/lead-ravi <chat>`.
    Add {
        /// account/alias
        target: String,
        /// A phone number or chat ID from `plugboard chats`.
        chat: String,
    },
    /// Rename an alias. It keeps pointing at the same chat.
    Rename {
        /// account/alias
        target: String,
        new_name: String,
    },
    /// Remove an alias. The chat and its send policy stay as they are.
    Remove {
        /// account/alias
        target: String,
    },
    /// List aliases.
    List {
        #[arg(long)]
        account: Option<String>,
    },
}

#[derive(Subcommand)]
enum OutboxCommand {
    /// Send a held message (Touch ID).
    Approve { id: i64 },
    /// Discard a held message.
    Deny { id: i64 },
}

#[derive(Subcommand)]
enum AllowlistCommand {
    /// Allow immediate sends to a chat (Touch ID).
    Add { account: String, chat: String },
    /// Require approval for a chat again.
    Remove { account: String, chat: String },
}

#[derive(Subcommand)]
enum SubscriptionCommand {
    /// Create a subscription.
    Add {
        name: String,
        #[arg(long, value_delimiter = ',')]
        accounts: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        chats: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        senders: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Off,
    Approve,
    Allowlist,
}

fn label(value: &str) -> anyhow::Result<AccountLabel> {
    AccountLabel::parse(value)
        .map_err(|_| anyhow::anyhow!("account labels use lowercase letters, digits, `-`, and `_`"))
}

fn description(text: Option<String>) -> anyhow::Result<Option<String>> {
    text.map(|text| {
        AccountDescription::parse(&text)
            .map(String::from)
            .map_err(|_| {
                anyhow::anyhow!(
                    "a description is one line of 1 to {MAX_DESCRIPTION_CHARS} characters"
                )
            })
    })
    .transpose()
}

fn labels(values: &[String]) -> anyhow::Result<Vec<AccountLabel>> {
    values.iter().map(|value| label(value)).collect()
}

fn chat(value: &str) -> anyhow::Result<ChatRef> {
    ChatRef::parse(value)
        .map_err(|_| anyhow::anyhow!("not a valid phone number, chat ID, or account/alias"))
}

fn chats(values: &[String]) -> anyhow::Result<Option<Vec<ChatRef>>> {
    if values.is_empty() {
        return Ok(None);
    }
    values
        .iter()
        .map(|value| chat(value))
        .collect::<anyhow::Result<Vec<_>>>()
        .map(Some)
}

fn project_dir() -> anyhow::Result<PathBuf> {
    std::env::current_dir()
        .context("cannot read the current directory")?
        .canonicalize()
        .context("cannot resolve the current directory")
}

async fn admin(paths: &Paths, request: AdminRequest) -> anyhow::Result<serde_json::Value> {
    Ok(IpcClient::connect(&paths.socket, Role::Cli)
        .await?
        .admin(request)
        .await?)
}

fn print_lines(lines: Vec<String>) {
    for line in lines {
        println!("{line}");
    }
}

async fn run_daemon_command(paths: Paths) -> anyhow::Result<()> {
    paths.ensure()?;
    let subscriber = file_subscriber(&paths.logs.join("daemon.log"), &log_level(&paths.config))?;
    tracing::subscriber::set_global_default(subscriber).context("cannot start logging")?;
    run_daemon(DaemonDeps {
        paths,
        factory: Arc::new(RealSessionFactory),
        auth: Arc::new(MacOwnerAuth),
        notifier: Arc::new(MacNotifier),
        clock: Arc::new(SystemClock),
    })
    .await?;
    Ok(())
}

/// Parses arguments and runs the command.
pub async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let runner = SystemRunner;
    match cli.command {
        Command::Daemon => run_daemon_command(Paths::resolve()?).await,
        Command::Serve { channel, http } => {
            let paths = Paths::resolve()?;
            let grant = std::env::var(GRANT_ENV).ok().filter(|t| !t.is_empty());
            match (channel, http) {
                (Some(name), _) => serve_channel_stdio(paths.socket, grant, name).await,
                (None, Some(addr)) => {
                    let token = grant.with_context(|| {
                        format!(
                            "set {GRANT_ENV} to the token from \
                             `plugboard connect --accounts <labels> --print`"
                        )
                    })?;
                    serve_http(addr, paths.socket, token).await
                }
                (None, None) => serve_stdio(paths.socket, grant).await,
            }
        }
        Command::Install => {
            print_lines(install(&runner, &InstallEnv::discover()?)?);
            Ok(())
        }
        Command::Uninstall { purge } => {
            print_lines(uninstall(&runner, &InstallEnv::discover()?, purge)?);
            Ok(())
        }
        Command::Account {
            command: AccountCommand::Add { label: name, phone },
        } => {
            let paths = Paths::resolve()?;
            let phone = phone
                .map(|raw| match ChatRef::parse(&raw) {
                    Ok(ChatRef::Phone(digits)) => Ok(digits),
                    _ => bail!("not a valid phone number"),
                })
                .transpose()?;
            admin(
                &paths,
                AdminRequest::AddAccount {
                    label: label(&name)?,
                    phone,
                },
            )
            .await?;
            println!("Added {name}. Link it with `plugboard login {name}`.");
            Ok(())
        }
        Command::Account {
            command:
                AccountCommand::Describe {
                    label: name,
                    text,
                    clear,
                },
        } => {
            let description = if clear { None } else { description(text)? };
            let cleared = description.is_none();
            admin(
                &Paths::resolve()?,
                AdminRequest::SetDescription {
                    label: label(&name)?,
                    description,
                },
            )
            .await?;
            if cleared {
                println!("Cleared the description of {name}.");
            } else {
                println!("Updated the description of {name}.");
            }
            Ok(())
        }
        Command::Account {
            command:
                AccountCommand::Rename {
                    label: name,
                    new_label,
                },
        } => {
            let reply = admin(
                &Paths::resolve()?,
                AdminRequest::RenameAccount {
                    from: label(&name)?,
                    to: new_label,
                },
            )
            .await?;
            let to = reply["to"].as_str().unwrap_or_default();
            println!(
                "Renamed {name} to {to}. Projects connected to it keep their access under the new name."
            );
            Ok(())
        }
        Command::Login { label: name, phone } => {
            account::login(&Paths::resolve()?, label(&name)?, phone).await
        }
        Command::Logout { label: name } => {
            admin(
                &Paths::resolve()?,
                AdminRequest::Logout {
                    label: label(&name)?,
                },
            )
            .await?;
            println!("Unlinked {name} and deleted its keys.");
            Ok(())
        }
        Command::Connect {
            accounts,
            allow_send,
            channel,
            print,
        } => {
            let env = InstallEnv::discover()?;
            let lines = connect::connect(
                &runner,
                &env,
                &project_dir()?,
                ConnectArgs {
                    accounts: labels(&accounts)?,
                    allow_send,
                    channel,
                    print,
                },
            )
            .await?;
            print_lines(lines);
            Ok(())
        }
        Command::Disconnect => {
            let env = InstallEnv::discover()?;
            print_lines(connect::disconnect(&runner, &env, &project_dir()?).await?);
            Ok(())
        }
        Command::Reconnect { label: name } => {
            admin(
                &Paths::resolve()?,
                AdminRequest::Reconnect {
                    label: label(&name)?,
                },
            )
            .await?;
            println!("Reconnecting {name}.");
            Ok(())
        }
        Command::Chats { query, account } => {
            let account = account.as_deref().map(label).transpose()?;
            let found = admin(
                &Paths::resolve()?,
                AdminRequest::ListChats { account, query },
            )
            .await?;
            println!("{}", render_chats(&found));
            Ok(())
        }
        Command::Status => {
            let status = admin(&Paths::resolve()?, AdminRequest::Status).await?;
            println!("{}", render_status(&status));
            Ok(())
        }
        Command::Dashboard { no_open } => {
            dashboard::run(&runner, &Paths::resolve()?, !no_open).await
        }
        Command::Doctor => {
            let env = InstallEnv::discover()?;
            let report = doctor_report(&doctor::gather(&runner, &env).await);
            let healthy = report.iter().all(|check| check.ok);
            for check in report {
                let mark = if check.ok { "ok " } else { "FAIL" };
                println!("{mark} {}: {}", check.name, check.detail);
            }
            if !healthy {
                bail!("some checks failed");
            }
            Ok(())
        }
        Command::Outbox { command } => {
            let paths = Paths::resolve()?;
            match command {
                None => {
                    let items = admin(&paths, AdminRequest::OutboxList).await?;
                    println!("{}", render_outbox(&items));
                }
                Some(OutboxCommand::Approve { id }) => {
                    let result = admin(&paths, AdminRequest::OutboxApprove { id }).await?;
                    println!(
                        "Message {id}: {}",
                        result["state"].as_str().unwrap_or("unknown")
                    );
                }
                Some(OutboxCommand::Deny { id }) => {
                    admin(&paths, AdminRequest::OutboxDeny { id }).await?;
                    println!("Message {id} was denied.");
                }
            }
            Ok(())
        }
        Command::Mode { account, mode } => {
            let mode = match mode {
                ModeArg::Off => SendMode::Off,
                ModeArg::Approve => SendMode::Approve,
                ModeArg::Allowlist => SendMode::Allowlist,
            };
            admin(
                &Paths::resolve()?,
                AdminRequest::SetSendMode {
                    account: label(&account)?,
                    mode,
                },
            )
            .await?;
            println!("Updated the send mode for {account}.");
            Ok(())
        }
        Command::Alias { command } => {
            let paths = Paths::resolve()?;
            match command {
                AliasCommand::Add { target, chat: raw } => {
                    let (account, alias) = parse_alias_target(&target)?;
                    let chat = chat(&raw)?;
                    if chat.is_alias() {
                        bail!(
                            "point the alias at a phone number or chat ID; `plugboard chats` lists them"
                        );
                    }
                    let row = admin(
                        &paths,
                        AdminRequest::AliasAdd {
                            account,
                            alias,
                            chat,
                        },
                    )
                    .await?;
                    println!("{}", render_alias_saved("Added", &row));
                }
                AliasCommand::Rename { target, new_name } => {
                    let (account, alias) = parse_alias_target(&target)?;
                    let row = admin(
                        &paths,
                        AdminRequest::AliasRename {
                            account,
                            alias,
                            new_alias: alias_name(&new_name)?,
                        },
                    )
                    .await?;
                    println!("{}", render_alias_saved("Renamed to", &row));
                }
                AliasCommand::Remove { target } => {
                    let (account, alias) = parse_alias_target(&target)?;
                    admin(&paths, AdminRequest::AliasRemove { account, alias }).await?;
                    println!("Removed {}.", sanitize(&target));
                }
                AliasCommand::List { account } => {
                    let account = account.as_deref().map(label).transpose()?;
                    let rows = admin(&paths, AdminRequest::AliasList { account }).await?;
                    println!("{}", render_aliases(&rows));
                }
            }
            Ok(())
        }
        Command::Allowlist { command } => {
            let paths = Paths::resolve()?;
            match command {
                AllowlistCommand::Add { account, chat: raw } => {
                    println!("{}", allowlist_warning(&raw));
                    admin(
                        &paths,
                        AdminRequest::AllowlistAdd {
                            account: label(&account)?,
                            chat: chat(&raw)?,
                        },
                    )
                    .await?;
                    println!("Added to the allowlist.");
                }
                AllowlistCommand::Remove { account, chat: raw } => {
                    let result = admin(
                        &paths,
                        AdminRequest::AllowlistRemove {
                            account: label(&account)?,
                            chat: chat(&raw)?,
                        },
                    )
                    .await?;
                    println!("{}", allowlist_removed_message(&result));
                }
            }
            Ok(())
        }
        Command::Subscription {
            command:
                SubscriptionCommand::Add {
                    name,
                    accounts,
                    chats: chat_values,
                    senders,
                },
        } => {
            let filter = EventFilter {
                accounts: (!accounts.is_empty())
                    .then(|| labels(&accounts))
                    .transpose()?,
                chats: chats(&chat_values)?,
                senders: chats(&senders)?,
                types: None,
            };
            admin(
                &Paths::resolve()?,
                AdminRequest::SubscriptionAdd {
                    project: project_dir()?.display().to_string(),
                    name: name.clone(),
                    filter,
                },
            )
            .await?;
            println!("Created subscription {name}.");
            Ok(())
        }
    }
}
