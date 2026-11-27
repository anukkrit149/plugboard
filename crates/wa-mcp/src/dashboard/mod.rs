//! The local dashboard: a short-lived web page on `127.0.0.1`, served by this
//! process while `plugboard dashboard` runs. It talks to the daemon over the Unix
//! socket as an owner, like the other terminal commands, so the daemon itself
//! still opens no network port.
//!
//! Every request passes one gate before it reaches a route:
//!
//! 1. `Host` must be this server's own `127.0.0.1:<port>` or `localhost:<port>`,
//!    which stops DNS-rebinding pages from reaching it.
//! 2. `Origin`, when sent, must be the page's own origin. Requests that change
//!    state must send it.
//! 3. `/?token=…` swaps the one-time token printed in the terminal for a
//!    session cookie, then redirects to `/` so the token leaves the URL.
//! 4. Everything else needs that cookie.
//!
//! The page can link a number (see [`link`]), and edit descriptions, labels,
//! and chat aliases (see [`edit`]). Every one of those changes is a POST,
//! PATCH, or DELETE, so it must carry the page's `Origin`. Renaming an account
//! asks for Touch ID on the Mac, as the terminal does.
//!
//! The gate also adds the security headers to every response it produces.
//! Requests too malformed for the HTTP parser are answered by hyper itself
//! and never reach the gate.

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::future::{Future, IntoFuture};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use wa_ipc::{IpcClient, Role};

mod api;
mod edit;
mod link;

const INDEX_HTML: &str = include_str!("assets/index.html");
const APP_JS: &str = include_str!("assets/app.js");
const APP_CSS: &str = include_str!("assets/app.css");

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// How long in-flight requests get to finish after the dashboard is stopped.
const DRAIN: Duration = Duration::from_secs(1);

/// The headers on every response the gate produces.
pub const SECURITY_HEADERS: [(&str, &str); 7] = [
    ("content-security-policy", CSP),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    ("cache-control", "no-store"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
];

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("no system randomness"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compares in time that doesn't depend on where the strings differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

struct Shared {
    socket: PathBuf,
    hosts: [String; 2],
    /// Cookie names aren't scoped to a port, so the port is in the name:
    /// two dashboards, or another local app, can't overwrite this one's.
    cookie: String,
    token: Mutex<Option<String>>,
    sessions: Mutex<HashSet<String>>,
    /// Linking the page has asked for and not yet started, by account label.
    tickets: Mutex<HashMap<String, link::Ticket>>,
    /// Becomes `true` when the dashboard stops. New requests are refused and
    /// open event streams end.
    halt: watch::Sender<bool>,
}

/// A bound dashboard, not yet serving.
pub struct Dashboard {
    listener: TcpListener,
    addr: SocketAddr,
    token: String,
    shared: Arc<Shared>,
}

impl Dashboard {
    /// Binds `127.0.0.1` on a free port and creates the one-time token.
    /// `socket` is the daemon's socket.
    pub async fn bind(socket: PathBuf) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let token = random_hex()?;
        let port = addr.port();
        let shared = Arc::new(Shared {
            socket,
            hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            cookie: format!("plugboard_dashboard_{port}"),
            token: Mutex::new(Some(token.clone())),
            sessions: Mutex::new(HashSet::new()),
            tickets: Mutex::new(HashMap::new()),
            halt: watch::Sender::new(false),
        });
        Ok(Self {
            listener,
            addr,
            token,
            shared,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The one-time token. Works once, and only until the dashboard stops.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The link that signs the browser in. Uses `127.0.0.1`, not
    /// `localhost`, because only IPv4 is bound.
    pub fn login_url(&self) -> String {
        format!("http://{}/?token={}", self.addr, self.token)
    }

    /// Serves until `shutdown` completes. The port closes at once, open event
    /// streams end, requests already running get a moment to finish, and any
    /// later request on a kept-alive connection is refused.
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let shared = self.shared.clone();
        let mut halted = shared.halt.subscribe();
        let server = axum::serve(self.listener, router(self.shared))
            .with_graceful_shutdown(async move {
                let _ = halted.wait_for(|halted| *halted).await;
            })
            .into_future();
        let mut server = std::pin::pin!(server);
        tokio::select! {
            result = &mut server => return result,
            () = shutdown => {}
        }
        shared.halt.send_replace(true);
        let _ = tokio::time::timeout(DRAIN, server).await;
        Ok(())
    }
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/app.css", get(app_css))
        .route("/api/daemon", get(daemon))
        .route("/api/accounts", get(api::accounts).post(link::add))
        .route("/api/accounts/{label}", patch(edit::patch_account))
        .route("/api/accounts/{label}/phone", get(api::phone))
        .route(
            "/api/accounts/{label}/pairing",
            get(link::pairing).post(link::relink),
        )
        .route("/api/events", get(api::events))
        .route("/api/chats", get(edit::chats))
        .route("/api/aliases", get(edit::aliases))
        .route("/api/aliases/{account}", post(edit::add_alias))
        .route(
            "/api/aliases/{account}/{alias}",
            patch(edit::rename_alias).delete(edit::remove_alias),
        )
        .fallback(not_found)
        .with_state(shared.clone())
        .layer(DefaultBodyLimit::max(link::MAX_BODY))
        // Added last, so it wraps every route, the fallback, and 405s.
        .layer(middleware::from_fn_with_state(shared, gate))
}

async fn index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}

async fn app_js() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}

async fn app_css() -> Response {
    asset("text/css; charset=utf-8", APP_CSS)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// Whether the daemon answers on its socket, so the page can say how to fix it.
async fn daemon(State(shared): State<Arc<Shared>>) -> Response {
    let running = IpcClient::connect(&shared.socket, Role::Cli).await.is_ok();
    axum::Json(json!({ "running": running })).into_response()
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found.").into_response()
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        "Forbidden. Open the link printed by `plugboard dashboard`.",
    )
        .into_response()
}

/// The single value of a header, or `None` if it's missing, repeated, or not
/// text.
fn single<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => Some(None),
        (Some(value), None) => value.to_str().ok().map(Some),
        (Some(_), Some(_)) => None,
    }
}

fn query_token(request: &Request) -> Option<&str> {
    request
        .uri()
        .query()?
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
}

fn has_session(shared: &Shared, headers: &HeaderMap) -> bool {
    let sessions = shared.sessions.lock().expect("sessions lock");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(name, value)| name == shared.cookie && sessions.contains(value))
}

/// Swaps a matching, unused token for a session cookie. A wrong token leaves
/// the real one usable, so a page that guesses can't lock the owner out.
fn exchange(shared: &Shared, offered: &str) -> Response {
    let taken = {
        let mut slot = shared.token.lock().expect("token lock");
        if slot.as_deref().is_some_and(|token| same(token, offered)) {
            slot.take()
        } else {
            None
        }
    };
    if taken.is_none() {
        return forbidden();
    }
    let Ok(session) = random_hex() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    shared
        .sessions
        .lock()
        .expect("sessions lock")
        .insert(session.clone());
    let cookie = format!(
        "{}={session}; Path=/; HttpOnly; SameSite=Strict",
        shared.cookie
    );
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SEE_OTHER;
    let headers = response.headers_mut();
    headers.insert(header::LOCATION, HeaderValue::from_static("/"));
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        headers.insert(header::SET_COOKIE, value);
    }
    response
}

async fn gate(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    let mut response = check(&shared, request, next).await;
    let headers = response.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn check(shared: &Shared, request: Request, next: Next) -> Response {
    if *shared.halt.borrow() {
        return forbidden();
    }
    let headers = request.headers();
    let Some(Some(host)) = single(headers, &header::HOST) else {
        return forbidden();
    };
    if !shared.hosts.iter().any(|allowed| allowed == host) {
        return forbidden();
    }
    let Some(origin) = single(headers, &header::ORIGIN) else {
        return forbidden();
    };
    match origin {
        // `Origin: null` comes from sandboxed and opaque contexts: foreign.
        Some(origin) if origin != format!("http://{host}") => return forbidden(),
        Some(_) => {}
        None if !matches!(*request.method(), Method::GET | Method::HEAD) => return forbidden(),
        None => {}
    }
    if request.uri().path() == "/"
        && let Some(offered) = query_token(&request)
    {
        if request.method() != Method::GET {
            return forbidden();
        }
        return exchange(shared, offered);
    }
    if !has_session(shared, request.headers()) {
        return forbidden();
    }
    next.run(request).await
}
