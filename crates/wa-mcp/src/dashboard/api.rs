//! The account routes: cards, the number reveal, and live events.
//!
//! Every reply is built field by field from what the daemon sends, like
//! `render_status`, so a new daemon field can't reach the browser by accident.
//! The daemon's Status and Watch replies carry no message text or chat names,
//! and the rebuild keeps it that way.

use super::Shared;
use crate::cli::mask_phone;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use wa_domain::AccountLabel;
use wa_ipc::{AdminRequest, IpcClient, Role};

/// How long a request waits on the daemon before giving up.
pub(super) const DAEMON_TIMEOUT: Duration = Duration::from_secs(5);

/// Events waiting for a slow page. Each one only says "something changed",
/// so dropping extras loses nothing.
const EVENT_BUFFER: usize = 16;

pub(super) fn daemon_down() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "The Plugboard daemon isn't running." })),
    )
        .into_response()
}

fn no_number() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "No linked number." })),
    )
        .into_response()
}

/// The accounts in the daemon's Status reply, as the owner sees them.
pub(super) async fn status(shared: &Shared) -> Result<Vec<Value>, Response> {
    let ask = async {
        let mut client = IpcClient::connect(&shared.socket, Role::Cli).await.ok()?;
        client.admin(AdminRequest::Status).await.ok()
    };
    let Ok(Some(reply)) = tokio::time::timeout(DAEMON_TIMEOUT, ask).await else {
        return Err(daemon_down());
    };
    Ok(reply["accounts"].as_array().cloned().unwrap_or_default())
}

fn counts(counts: &Value) -> Value {
    if !counts.is_object() {
        return Value::Null;
    }
    let n = |key: &str| counts[key].as_u64().unwrap_or(0);
    json!({
        "chats": n("chats"),
        "groups": n("groups"),
        "messages": n("messages"),
        "received_today": n("received_today"),
        "last_message_ms": counts["last_message_ms"].as_i64(),
    })
}

/// What the owner should do about a state, in the words the daemon's own
/// alerts use. `problem` states are highlighted on the page.
fn attention(state: &str, label: &str) -> Value {
    let (tone, message, command) = match state {
        "logged_out" => (
            "problem",
            "WhatsApp logged this number out. Link it again with",
            Some(format!("plugboard login {label}")),
        ),
        "temp_banned" => (
            "problem",
            "WhatsApp has temporarily banned this number. Sends are paused until the ban ends.",
            None,
        ),
        "outdated" => (
            "problem",
            "This version of Plugboard is outdated. Upgrade it, then run",
            Some(format!("plugboard reconnect {label}")),
        ),
        "replaced" => (
            "problem",
            "Another client replaced this link, so it stopped. Resume it with",
            Some(format!("plugboard reconnect {label}")),
        ),
        "unlinked" => (
            "info",
            "Not linked yet. Link it with",
            Some(format!("plugboard login {label}")),
        ),
        _ => return Value::Null,
    };
    json!({ "tone": tone, "message": message, "command": command })
}

/// One account card. Only the masked number is included; the full number
/// leaves through the reveal route alone.
fn card(account: &Value) -> Option<Value> {
    let label = AccountLabel::parse(account["label"].as_str()?).ok()?;
    let label = label.as_str();
    let state = account["status"]["state"].as_str().unwrap_or("unknown");
    Some(json!({
        "label": label,
        "description": account["description"].as_str(),
        "phone": account["phone"].as_str().map(mask_phone),
        "state": state,
        "until_ms": account["status"]["until_ms"].as_i64(),
        "last_connected_ms": account["last_connected_ms"].as_i64(),
        "undecryptable": account["undecryptable"].as_u64().unwrap_or(0),
        "counts": counts(&account["counts"]),
        "attention": attention(state, label),
    }))
}

pub(super) async fn accounts(State(shared): State<Arc<Shared>>) -> Response {
    match status(&shared).await {
        Ok(accounts) => {
            let cards: Vec<Value> = accounts.iter().filter_map(card).collect();
            Json(json!({ "accounts": cards })).into_response()
        }
        Err(response) => response,
    }
}

/// The full number, for the reveal click.
pub(super) async fn phone(
    State(shared): State<Arc<Shared>>,
    Path(label): Path<String>,
) -> Response {
    let Ok(label) = AccountLabel::parse(&label) else {
        return no_number();
    };
    let accounts = match status(&shared).await {
        Ok(accounts) => accounts,
        Err(response) => return response,
    };
    let digits: Option<String> = accounts
        .iter()
        .find(|account| account["label"] == label.as_str())
        .and_then(|account| account["phone"].as_str())
        .map(|phone| phone.chars().filter(char::is_ascii_digit).collect());
    match digits {
        Some(digits) if !digits.is_empty() => {
            Json(json!({ "phone": format!("+{digits}") })).into_response()
        }
        _ => no_number(),
    }
}

/// A daemon Watch notice as a page event, or `None` for anything unknown.
fn relay(notice: &Value) -> Option<Event> {
    let label = AccountLabel::parse(notice["account"].as_str()?).ok()?;
    let data = match notice["kind"].as_str()? {
        "account.status_changed" => json!({
            "kind": "status",
            "account": label.as_str(),
            "state": notice["status"]["state"].as_str(),
        }),
        "account.counts_changed" => json!({
            "kind": "counts",
            "account": label.as_str(),
            "counts": counts(&notice["counts"]),
        }),
        _ => return None,
    };
    Some(Event::default().event("account").data(data.to_string()))
}

/// Server-sent events relayed from the daemon's Watch stream. The relay ends
/// when the page goes away, the daemon stops, or the dashboard stops, so it
/// never holds a daemon connection for a closed tab.
pub(super) async fn events(State(shared): State<Arc<Shared>>) -> Response {
    let connect = IpcClient::connect(&shared.socket, Role::Cli);
    let Ok(Ok(mut client)) = tokio::time::timeout(DAEMON_TIMEOUT, connect).await else {
        return daemon_down();
    };
    let (tx, rx) = mpsc::channel::<Event>(EVENT_BUFFER);
    let mut halt = shared.halt.subscribe();
    tokio::spawn(async move {
        let relay_tx = tx.clone();
        let watch = client.admin_stream(AdminRequest::Watch, move |notice| {
            if let Some(event) = relay(&notice) {
                let _ = relay_tx.try_send(event);
            }
        });
        tokio::select! {
            _ = watch => {}
            () = tx.closed() => {}
            _ = halt.wait_for(|halted| *halted) => {}
        }
    });
    let stream = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
