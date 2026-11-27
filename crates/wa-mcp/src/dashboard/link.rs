//! Linking a number from the page: add an account, then stream its pairing.
//!
//! Only a POST can start pairing, and the gate makes every POST carry the
//! page's own `Origin`. The POST checks the input, adds the account, and
//! leaves a one-use ticket. The page's event stream spends the ticket and
//! runs the daemon's Login on its own connection. A stream without a ticket
//! starts nothing, so an `EventSource` reconnecting on its own, or a GET from
//! another page, can never send a pairing prompt to a phone.
//!
//! The stream ends when the page goes away, linking ends, or the dashboard
//! stops. Its daemon connection is dropped with it, which ends the pairing.

use super::Shared;
use super::api::{DAEMON_TIMEOUT, daemon_down, status};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use qrcode::QrCode;
use qrcode::render::svg;
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use wa_domain::{AccountDescription, AccountLabel, MAX_DESCRIPTION_CHARS};
use wa_ipc::{AdminRequest, ErrorCode, IpcClient, IpcError, Role};

/// The largest request body any dashboard route accepts.
pub(super) const MAX_BODY: usize = 4096;

/// What a label may be, for the page.
pub(super) const LABEL_RULE: &str = "A label is up to 32 lowercase letters, digits, hyphens, or \
     underscores, starting with a letter or digit.";

/// What a description may be, for the page.
pub(super) fn description_rule() -> String {
    format!("A description is one line of at most {MAX_DESCRIPTION_CHARS} characters.")
}

/// How long the page has to open the pairing stream after asking to link.
const TICKET_TTL: Duration = Duration::from_secs(60);

/// Pairing events waiting for a slow page. There are only a few per minute.
const PAIRING_BUFFER: usize = 8;

/// QR data longer than this isn't from WhatsApp, so it isn't drawn.
const MAX_QR_DATA: usize = 1024;

/// The longest pairing code passed to the page. WhatsApp's are 8 characters,
/// sometimes shown with a hyphen.
const MAX_CODE: usize = 16;

/// The longest code lifetime passed to the page, in seconds.
const MAX_TTL_SECS: u64 = 600;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Qr,
    Code,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Qr => "qr",
            Self::Code => "code",
        }
    }
}

/// Permission for one pairing stream, left by a POST from the page.
pub(super) struct Ticket {
    mode: Mode,
    issued: Instant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewAccount {
    label: String,
    #[serde(default)]
    description: Option<String>,
    mode: String,
    #[serde(default)]
    phone: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Relink {
    mode: String,
}

pub(super) fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

pub(super) fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message)
}

fn mode(raw: &str) -> Option<Mode> {
    match raw {
        "qr" => Some(Mode::Qr),
        "code" => Some(Mode::Code),
        _ => None,
    }
}

fn bad_mode() -> Response {
    bad_request("Choose a QR code or a pairing code.")
}

/// The digits of a full international number, or `None`. Spaces, hyphens,
/// dots, brackets, and a leading `+` are allowed around them.
fn phone_digits(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let raw = raw.strip_prefix('+').unwrap_or(raw);
    if !raw
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.' | '(' | ')'))
    {
        return None;
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (7..=15).contains(&digits.len()).then_some(digits)
}

/// A daemon message as a sentence for the page.
fn sentence(message: &str) -> String {
    let message = message.trim();
    let mut chars = message.chars();
    let Some(first) = chars.next() else {
        return "Something went wrong. Try again.".to_owned();
    };
    let mut text: String = first.to_uppercase().chain(chars).collect();
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

/// What the page says when the daemon refuses. Only messages written for the
/// owner are passed on; anything else gets a general one.
fn refusal_text(e: &IpcError) -> String {
    match e.code {
        ErrorCode::Invalid
        | ErrorCode::Unavailable
        | ErrorCode::AuthDenied
        | ErrorCode::UnknownAlias => sentence(&e.message),
        ErrorCode::NotFound => "There's no account with that label.".to_owned(),
        ErrorCode::DaemonUnavailable => "The Plugboard daemon isn't running.".to_owned(),
        _ => "The daemon couldn't do that. Try again.".to_owned(),
    }
}

/// The daemon's refusal as a page reply. A Touch ID denial is a 409, not a
/// 403: the page reads 403 as "this page has expired".
pub(super) fn refused(e: &IpcError) -> Response {
    let status = match e.code {
        ErrorCode::Invalid | ErrorCode::AuthDenied => StatusCode::CONFLICT,
        ErrorCode::NotFound | ErrorCode::UnknownAlias => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, &refusal_text(e))
}

/// One owner request to the daemon. `Err` is the page's reply when the
/// daemon can't be reached.
pub(super) async fn ask(
    shared: &Shared,
    request: AdminRequest,
) -> Result<Result<Value, IpcError>, Response> {
    let ask = async {
        let mut client = IpcClient::connect(&shared.socket, Role::Cli).await?;
        client.admin(request).await
    };
    match tokio::time::timeout(DAEMON_TIMEOUT, ask).await {
        Ok(Err(e)) if e.code == ErrorCode::DaemonUnavailable => Err(daemon_down()),
        Ok(result) => Ok(result),
        Err(_) => Err(daemon_down()),
    }
}

fn issue(shared: &Shared, label: &AccountLabel, mode: Mode) -> Response {
    shared.tickets.lock().expect("tickets lock").insert(
        label.as_str().to_owned(),
        Ticket {
            mode,
            issued: Instant::now(),
        },
    );
    (
        StatusCode::CREATED,
        Json(json!({ "label": label.as_str(), "mode": mode.name() })),
    )
        .into_response()
}

/// `POST /api/accounts`: adds an account and lets the page start linking it.
pub(super) async fn add(
    State(shared): State<Arc<Shared>>,
    body: Result<Json<NewAccount>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return bad_request("Send a label and how to link, as JSON.");
    };
    let Ok(label) = AccountLabel::parse(body.label.trim()) else {
        return bad_request(LABEL_RULE);
    };
    let description = match body.description.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => match AccountDescription::parse(text) {
            Ok(description) => Some(description),
            Err(_) => return bad_request(&description_rule()),
        },
    };
    let Some(mode) = mode(&body.mode) else {
        return bad_mode();
    };
    let phone = match mode {
        Mode::Qr => None,
        Mode::Code => match body.phone.as_deref().and_then(phone_digits) {
            Some(digits) => Some(digits),
            None => {
                return bad_request(
                    "Enter the full phone number with its country code, like +44 7700 900123.",
                );
            }
        },
    };
    let accounts = match status(&shared).await {
        Ok(accounts) => accounts,
        Err(response) => return response,
    };
    if accounts
        .iter()
        .any(|account| account["label"] == label.as_str())
    {
        return error(
            StatusCode::CONFLICT,
            &format!("There's already an account called {label}."),
        );
    }
    let added = ask(
        &shared,
        AdminRequest::AddAccount {
            label: label.clone(),
            phone,
        },
    )
    .await;
    match added {
        Err(response) => return response,
        Ok(Err(e)) => return refused(&e),
        Ok(Ok(_)) => {}
    }
    if let Some(description) = description {
        let set = ask(
            &shared,
            AdminRequest::SetDescription {
                label: label.clone(),
                description: Some(description.as_str().to_owned()),
            },
        )
        .await;
        match set {
            Err(response) => return response,
            Ok(Err(e)) => return refused(&e),
            Ok(Ok(_)) => {}
        }
    }
    issue(&shared, &label, mode)
}

/// `POST /api/accounts/{label}/pairing`: links an account that was added but
/// isn't linked, or that WhatsApp logged out. A pairing code goes to the
/// number already saved for it.
pub(super) async fn relink(
    State(shared): State<Arc<Shared>>,
    Path(label): Path<String>,
    body: Result<Json<Relink>, JsonRejection>,
) -> Response {
    let Ok(label) = AccountLabel::parse(&label) else {
        return error(StatusCode::NOT_FOUND, "There's no account with that label.");
    };
    let Ok(Json(body)) = body else {
        return bad_request("Send how to link, as JSON.");
    };
    let Some(mode) = mode(&body.mode) else {
        return bad_mode();
    };
    let accounts = match status(&shared).await {
        Ok(accounts) => accounts,
        Err(response) => return response,
    };
    let Some(account) = accounts
        .iter()
        .find(|account| account["label"] == label.as_str())
    else {
        return error(StatusCode::NOT_FOUND, "There's no account with that label.");
    };
    if !matches!(
        account["status"]["state"].as_str(),
        Some("unlinked" | "logged_out")
    ) {
        return error(StatusCode::CONFLICT, "This account is already linked.");
    }
    if mode == Mode::Code && !account["phone"].is_string() {
        return error(
            StatusCode::CONFLICT,
            "This account has no saved number, so link it with a QR code.",
        );
    }
    issue(&shared, &label, mode)
}

fn no_ticket() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "Nothing to link. Start again with Add number.",
    )
}

/// Standard base64, for the QR image's `data:` URI.
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(TABLE[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The QR code as an SVG `data:` URI, drawn by the same encoder as the
/// terminal's. Always dark on white with a quiet zone, so phones read it in
/// dark mode too. The SVG holds only squares, never the QR data as text.
fn qr_image(data: &str) -> Option<String> {
    if data.is_empty() || data.len() > MAX_QR_DATA {
        return None;
    }
    let code = QrCode::new(data.as_bytes()).ok()?;
    let image = code
        .render::<svg::Color>()
        .min_dimensions(264, 264)
        .quiet_zone(true)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Some(format!(
        "data:image/svg+xml;base64,{}",
        base64(image.as_bytes())
    ))
}

fn ttl(event: &Value) -> u64 {
    event["ttl_secs"].as_u64().unwrap_or(0).min(MAX_TTL_SECS)
}

fn pairing_event(data: &Value) -> Event {
    Event::default().event("pairing").data(data.to_string())
}

/// A daemon QR or code notice as a page event, rebuilt from known fields.
fn progress(event: &Value) -> Option<Event> {
    let data = match event["kind"].as_str()? {
        "qr" => json!({
            "kind": "qr",
            "image": qr_image(event["code"].as_str()?)?,
            "ttl_secs": ttl(event),
        }),
        "code" => {
            let code = event["code"].as_str()?;
            let plain = !code.is_empty()
                && code.len() <= MAX_CODE
                && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if !plain {
                return None;
            }
            json!({ "kind": "code", "code": code, "ttl_secs": ttl(event) })
        }
        _ => return None,
    };
    Some(pairing_event(&data))
}

/// How linking ended, for the page. `last` is the daemon's final notice kind.
fn outcome(result: &Result<Value, IpcError>, last: Option<&str>) -> Event {
    let data = match (result, last) {
        (Ok(reply), _) if reply["linked"] == true => json!({ "kind": "linked" }),
        (Ok(_), Some("exhausted")) => json!({
            "kind": "exhausted",
            "message": "The QR codes expired before one was scanned. Try again.",
        }),
        (Ok(_), _) => json!({
            "kind": "failed",
            "message": "Linking didn't finish. Try again.",
        }),
        (Err(e), _) => json!({ "kind": "failed", "message": refusal_text(e) }),
    };
    pairing_event(&data)
}

/// `GET /api/accounts/{label}/pairing`: spends the ticket and streams QR
/// codes or the pairing code, then how linking ended.
pub(super) async fn pairing(
    State(shared): State<Arc<Shared>>,
    Path(label): Path<String>,
) -> Response {
    let Ok(label) = AccountLabel::parse(&label) else {
        return no_ticket();
    };
    let ticket = shared
        .tickets
        .lock()
        .expect("tickets lock")
        .remove(label.as_str());
    let Some(ticket) = ticket.filter(|ticket| ticket.issued.elapsed() < TICKET_TTL) else {
        return no_ticket();
    };
    let connect = IpcClient::connect(&shared.socket, Role::Cli);
    let Ok(Ok(mut client)) = tokio::time::timeout(DAEMON_TIMEOUT, connect).await else {
        return daemon_down();
    };
    let (tx, rx) = mpsc::channel::<Event>(PAIRING_BUFFER);
    let mut halt = shared.halt.subscribe();
    tokio::spawn(async move {
        let progress_tx = tx.clone();
        let login = async move {
            let mut last: Option<String> = None;
            let request = AdminRequest::Login {
                label,
                use_phone: ticket.mode == Mode::Code,
            };
            let result = client
                .admin_stream(request, |event| {
                    last = event["kind"].as_str().map(str::to_owned);
                    if let Some(event) = progress(&event) {
                        let _ = progress_tx.try_send(event);
                    }
                })
                .await;
            outcome(&result, last.as_deref())
        };
        // Dropping `login` drops its daemon connection, which ends pairing.
        let ended = tokio::select! {
            ended = login => Some(ended),
            () = tx.closed() => None,
            _ = halt.wait_for(|halted| *halted) => None,
        };
        if let Some(ended) = ended {
            tokio::select! {
                _ = tx.send(ended) => {}
                _ = halt.wait_for(|halted| *halted) => {}
            }
        }
    });
    let stream = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn phone_numbers_need_a_country_code_and_digits_only() {
        assert_eq!(
            phone_digits("+44 7700 900123").as_deref(),
            Some("447700900123")
        );
        assert_eq!(
            phone_digits("(415) 555-0100").as_deref(),
            Some("4155550100")
        );
        assert_eq!(phone_digits("12345"), None);
        assert_eq!(phone_digits("44770090012345678"), None);
        assert_eq!(phone_digits("+44 7700 abc"), None);
        assert_eq!(phone_digits("447700900123@s.whatsapp.net"), None);
    }

    #[test]
    fn daemon_messages_become_sentences() {
        assert_eq!(
            sentence("at most four accounts are supported"),
            "At most four accounts are supported."
        );
        assert_eq!(sentence("Already done."), "Already done.");
    }
}
