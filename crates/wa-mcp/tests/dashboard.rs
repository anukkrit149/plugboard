//! The dashboard's HTTP gate, tested in-process with real HTTP requests
//! against a real daemon using the fake WhatsApp session.

use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use wa_daemon::{DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock};
use wa_domain::{
    AccountDescription, AccountLabel, AccountStatus, IncomingMessage, MessageKind, Origin,
    SessionInput,
};
use wa_mcp::cli::{RecordingRunner, mask_phone, open_browser};
use wa_mcp::dashboard::{Dashboard, SECURITY_HEADERS};
use wa_session::{FakeSessionFactory, PairingEvent};
use wa_store::{Paths, Store};

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Writes one request and reads one response, using `Content-Length` to find
/// the end so the connection can stay open for another request.
async fn exchange(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Reply {
    exchange_with_body(stream, method, path, headers, "").await
}

/// [`exchange`] with a request body, for writes.
async fn exchange_with_body(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if method != "GET" && method != "HEAD" {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.unwrap();
        assert_eq!(n, 1, "connection closed mid-response");
        raw.push(byte[0]);
    }
    let head = String::from_utf8(raw).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.trim().to_owned(), value.trim().to_owned())
        })
        .collect();
    let length: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await.unwrap();
    Reply {
        status,
        headers,
        body: String::from_utf8(body).unwrap(),
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    factory: Arc<FakeSessionFactory>,
    /// The daemon's Touch ID stand-in. Allows by default.
    auth: Arc<FakeOwnerAuth>,
    addr: SocketAddr,
    token: String,
    stop: Option<oneshot::Sender<()>>,
    dashboard: tokio::task::JoinHandle<std::io::Result<()>>,
    daemon: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.dashboard.abort();
        self.daemon.abort();
    }
}

impl Rig {
    async fn start() -> Self {
        Self::seeded(|_| {}).await
    }

    /// Starts the daemon after `seed` has filled the store.
    async fn seeded(seed: impl FnOnce(&mut Store)) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wa")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::under(dir.path().join("h"));
        paths.ensure().unwrap();
        let mut store = Store::open(&paths.app_db).unwrap();
        seed(&mut store);
        drop(store);
        let factory = Arc::new(FakeSessionFactory::default());
        // The fake reports this as its own number once it connects.
        factory
            .session(&label("work"))
            .set_own_jid(Some(&format!("{NUMBER}@s.whatsapp.net")));
        let auth = Arc::new(FakeOwnerAuth::allow());
        let deps = DaemonDeps {
            paths: paths.clone(),
            factory: factory.clone(),
            auth: auth.clone(),
            notifier: Arc::new(RecordingNotifier::default()),
            clock: Arc::new(SystemClock),
        };
        let daemon = tokio::spawn(DaemonServer::bind(deps).await.unwrap().serve());
        let mut rig = Self::with_socket(dir, paths.socket, daemon).await;
        rig.factory = factory;
        rig.auth = auth;
        rig
    }

    /// One connected account, `work`, with a linked number and a description.
    async fn with_work() -> Self {
        let rig = Self::seeded(|store| {
            add(store, "work", Some(NUMBER), AccountStatus::Connected);
            store
                .set_account_description(
                    &label("work"),
                    Some(&AccountDescription::parse("Inbound sales leads").unwrap()),
                )
                .unwrap();
        })
        .await;
        rig.factory.session(&label("work")).wait_attached().await;
        rig
    }

    async fn with_socket(
        dir: tempfile::TempDir,
        socket: PathBuf,
        daemon: tokio::task::JoinHandle<()>,
    ) -> Self {
        let dashboard = Dashboard::bind(socket).await.unwrap();
        let addr = dashboard.addr();
        let token = dashboard.token().to_owned();
        assert_eq!(
            dashboard.login_url(),
            format!("http://{addr}/?token={token}")
        );
        let (stop, stopped) = oneshot::channel();
        let dashboard = tokio::spawn(dashboard.serve(async {
            let _ = stopped.await;
        }));
        Self {
            _dir: dir,
            factory: Arc::new(FakeSessionFactory::default()),
            auth: Arc::new(FakeOwnerAuth::allow()),
            addr,
            token,
            stop: Some(stop),
            dashboard,
            daemon,
        }
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.addr.port())
    }

    fn origin(&self) -> String {
        format!("http://{}", self.host())
    }

    fn cookie_name(&self) -> String {
        format!("plugboard_dashboard_{}", self.addr.port())
    }

    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        exchange(&mut stream, method, path, headers).await
    }

    async fn send_body(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        exchange_with_body(&mut stream, method, path, headers, body).await
    }

    /// A JSON POST from the page itself: right Host, its own Origin, and
    /// `cookie`.
    async fn post(&self, path: &str, cookie: &str, body: &Value) -> Reply {
        let host = self.host();
        let origin = self.origin();
        self.send_body(
            "POST",
            path,
            &[
                ("Host", &host),
                ("Cookie", cookie),
                ("Origin", &origin),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await
    }

    /// A JSON write from the page itself, with any method. `None` sends no
    /// body.
    async fn write(&self, method: &str, path: &str, cookie: &str, body: Option<&Value>) -> Reply {
        let host = self.host();
        let origin = self.origin();
        let body = body.map(Value::to_string).unwrap_or_default();
        self.send_body(
            method,
            path,
            &[
                ("Host", &host),
                ("Cookie", cookie),
                ("Origin", &origin),
                ("Content-Type", "application/json"),
            ],
            &body,
        )
        .await
    }

    /// The card for `name` from `/api/accounts`, if there is one.
    async fn card(&self, cookie: &str, name: &str) -> Option<Value> {
        let reply = self.get("/api/accounts", cookie).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        json(&reply)["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|card| card["label"] == name)
            .cloned()
    }

    /// Polls the cards until `name` is in `state`.
    async fn reaches_state(&self, cookie: &str, name: &str, state: &str, window: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + window;
        while tokio::time::Instant::now() < deadline {
            if self
                .card(cookie, name)
                .await
                .is_some_and(|card| card["state"] == state)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// A request from the page itself: right Host, no Origin (as browsers
    /// send for same-origin GETs), and `cookie`.
    async fn get(&self, path: &str, cookie: &str) -> Reply {
        let host = self.host();
        self.send("GET", path, &[("Host", &host), ("Cookie", cookie)])
            .await
    }

    /// Signs in with the token and returns the `Cookie` header to send.
    async fn sign_in(&self) -> String {
        let host = self.host();
        let reply = self
            .send(
                "GET",
                &format!("/?token={}", self.token),
                &[("Host", &host)],
            )
            .await;
        assert_eq!(reply.status, 303, "{}", reply.body);
        let set = reply.header("set-cookie").unwrap();
        set.split(';').next().unwrap().to_owned()
    }

    async fn stop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(3), &mut self.dashboard)
            .await
            .expect("the dashboard must stop within its drain time")
            .unwrap()
            .unwrap();
    }
}

const NUMBER: &str = "447700900123";
const SECRET_TEXT: &str = "secret-message-text";
const SECRET_NAME: &str = "<script>alert('secret-chat-name')</script>";

fn label(name: &str) -> AccountLabel {
    AccountLabel::parse(name).unwrap()
}

fn add(store: &mut Store, name: &str, phone: Option<&str>, status: AccountStatus) {
    store.add_account(&label(name), phone).unwrap();
    store.set_account_status(&label(name), &status, 1).unwrap();
}

/// A text message from a contact whose name is markup.
fn hostile_message(id: &str) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: label("work"),
        chat: "15551234567@s.whatsapp.net".to_owned(),
        chat_alt: None,
        sender: "15551234567@s.whatsapp.net".to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap(),
        from_me: false,
        is_group: false,
        display_name: Some(SECRET_NAME.to_owned()),
        kind: MessageKind::Text,
        text: Some(SECRET_TEXT.to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    })
}

fn json(reply: &Reply) -> Value {
    serde_json::from_str(&reply.body).unwrap_or_else(|_| panic!("not JSON: {}", reply.body))
}

/// An open `/api/events` stream, read as raw bytes. The body is chunked, so
/// reads look for text rather than parse frames.
struct Events {
    stream: TcpStream,
    seen: String,
}

impl Events {
    async fn open(rig: &Rig, cookie: &str) -> Self {
        Self::open_at(rig, cookie, "/api/events").await
    }

    async fn open_at(rig: &Rig, cookie: &str, path: &str) -> Self {
        let mut stream = TcpStream::connect(rig.addr).await.unwrap();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nCookie: {cookie}\r\nAccept: text/event-stream\r\n\r\n",
            rig.host()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut events = Self {
            stream,
            seen: String::new(),
        };
        assert!(events.until("\r\n\r\n", Duration::from_secs(2)).await);
        let head = events.seen.to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains("content-type: text/event-stream"), "{head}");
        // Give the daemon a moment to take its baseline counts, as the
        // daemon's own Watch tests do.
        tokio::time::sleep(Duration::from_millis(300)).await;
        events
    }

    /// Reads until `needle` has arrived. False if it doesn't within `window`
    /// or the stream ends first.
    async fn until(&mut self, needle: &str, window: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + window;
        let mut buf = [0u8; 1024];
        while !self.seen.contains(needle) {
            match tokio::time::timeout_at(deadline, self.stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => self.seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                _ => return false,
            }
        }
        true
    }

    /// Reads until `needle` has arrived `times` times.
    async fn until_count(&mut self, needle: &str, times: usize, window: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + window;
        let mut buf = [0u8; 1024];
        while self.seen.matches(needle).count() < times {
            match tokio::time::timeout_at(deadline, self.stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => self.seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                _ => return false,
            }
        }
        true
    }

    /// True once the server has closed the stream.
    async fn ends_within(&mut self, window: Duration) -> bool {
        let mut buf = [0u8; 1024];
        let deadline = tokio::time::Instant::now() + window;
        loop {
            match tokio::time::timeout_at(deadline, self.stream.read(&mut buf)).await {
                Ok(Ok(0) | Err(_)) => return true,
                Ok(Ok(n)) => self.seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => return false,
            }
        }
    }
}

#[tokio::test]
async fn the_token_signs_in_once_and_leaves_the_url() {
    let rig = Rig::start().await;
    let host = rig.host();
    let path = format!("/?token={}", rig.token);
    let reply = rig.send("GET", &path, &[("Host", &host)]).await;
    assert_eq!(reply.status, 303);
    assert_eq!(reply.header("location"), Some("/"));
    let set = reply.header("set-cookie").unwrap();
    assert!(set.starts_with(&format!("{}=", rig.cookie_name())), "{set}");
    for attribute in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(attribute), "{set}");
    }
    let session = set.split(';').next().unwrap().split_once('=').unwrap().1;
    assert_eq!(session.len(), 64);
    assert_ne!(session, rig.token);

    let cookie = set.split(';').next().unwrap();
    let page = rig.get("/", cookie).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<title>Plugboard dashboard</title>"));

    let again = rig.send("GET", &path, &[("Host", &host)]).await;
    assert_eq!(again.status, 403);
    assert!(again.header("set-cookie").is_none());
}

#[tokio::test]
async fn a_wrong_token_is_refused_and_the_real_one_still_works() {
    let rig = Rig::start().await;
    let host = rig.host();
    for wrong in ["/?token=", "/?token=00", &format!("/?token={}0", rig.token)] {
        let reply = rig.send("GET", wrong, &[("Host", &host)]).await;
        assert_eq!(reply.status, 403, "{wrong}");
        assert!(reply.header("set-cookie").is_none());
    }
    rig.sign_in().await;
}

#[tokio::test]
async fn requests_without_the_session_cookie_are_refused() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let other_port = format!(
        "plugboard_dashboard_1={}",
        cookie.split_once('=').unwrap().1
    );
    let made_up = format!("{}={}", rig.cookie_name(), "a".repeat(64));
    for path in [
        "/",
        "/app.js",
        "/app.css",
        "/api/daemon",
        "/api/accounts",
        "/api/accounts/work/phone",
        "/api/events",
        "/api/chats?account=work",
        "/api/aliases",
        "/missing",
    ] {
        for bad in ["", "other=1", other_port.as_str(), made_up.as_str()] {
            assert_eq!(rig.get(path, bad).await.status, 403, "{path} with {bad:?}");
        }
    }
    // Positive control: the same requests with the session cookie, alongside
    // another local app's cookies as a browser would send them.
    let mixed = format!("theme=dark; {cookie}; other=1");
    for path in [
        "/",
        "/app.js",
        "/app.css",
        "/api/daemon",
        "/api/accounts",
        "/api/chats?account=work",
        "/api/aliases",
    ] {
        assert_eq!(rig.get(path, &mixed).await.status, 200, "{path}");
    }
    assert_eq!(rig.get("/missing", &cookie).await.status, 404);
}

#[tokio::test]
async fn a_wrong_host_is_refused() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let port = rig.addr.port();
    let wrong_port = format!("127.0.0.1:{}", port.wrapping_add(1));
    let rebound = format!("evil.example:{port}");
    for host in [
        "evil.example",
        rebound.as_str(),
        wrong_port.as_str(),
        "127.0.0.1",
    ] {
        let reply = rig
            .send("GET", "/", &[("Host", host), ("Cookie", &cookie)])
            .await;
        assert_eq!(reply.status, 403, "{host}");
    }
    let no_host = rig.send("GET", "/", &[("Cookie", &cookie)]).await;
    assert_eq!(no_host.status, 403);
    let host = rig.host();
    let duplicate = rig
        .send(
            "GET",
            "/",
            &[("Host", &host), ("Host", &host), ("Cookie", &cookie)],
        )
        .await;
    assert_ne!(duplicate.status, 200);
    // `localhost` with the right port is the page's other name.
    let localhost = format!("localhost:{port}");
    let reply = rig
        .send("GET", "/", &[("Host", &localhost), ("Cookie", &cookie)])
        .await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn the_token_is_not_spent_through_a_wrong_host() {
    let rig = Rig::start().await;
    let path = format!("/?token={}", rig.token);
    let reply = rig.send("GET", &path, &[("Host", "evil.example")]).await;
    assert_eq!(reply.status, 403);
    rig.sign_in().await;
}

#[tokio::test]
async fn a_foreign_origin_is_refused_on_reads_and_writes() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let host = rig.host();
    let own = rig.origin();
    let other_name = format!("http://localhost:{}", rig.addr.port());
    let https = format!("https://{host}");
    for method in ["GET", "POST"] {
        for origin in [
            "http://evil.example",
            "null",
            other_name.as_str(),
            https.as_str(),
        ] {
            let reply = rig
                .send(
                    method,
                    "/api/daemon",
                    &[("Host", &host), ("Cookie", &cookie), ("Origin", origin)],
                )
                .await;
            assert_eq!(reply.status, 403, "{method} from {origin}");
        }
    }
    // Positive control: the page's own origin gets through to the route.
    let read = rig
        .send(
            "GET",
            "/api/daemon",
            &[("Host", &host), ("Cookie", &cookie), ("Origin", &own)],
        )
        .await;
    assert_eq!(read.status, 200);
}

#[tokio::test]
async fn writes_must_carry_the_page_origin() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let host = rig.host();
    let own = rig.origin();
    for method in ["POST", "PATCH", "DELETE", "PUT"] {
        let reply = rig
            .send(
                method,
                "/api/missing",
                &[("Host", &host), ("Cookie", &cookie)],
            )
            .await;
        assert_eq!(reply.status, 403, "{method} without Origin");
        // Positive control: with the page's origin the request reaches
        // routing, which has no such route.
        let reply = rig
            .send(
                method,
                "/api/missing",
                &[("Host", &host), ("Cookie", &cookie), ("Origin", &own)],
            )
            .await;
        assert_eq!(reply.status, 404, "{method} with Origin");
    }
    // A real route is guarded the same way.
    let reply = rig
        .send(
            "POST",
            "/api/accounts",
            &[("Host", &host), ("Cookie", &cookie)],
        )
        .await;
    assert_eq!(reply.status, 403, "POST to a real route without Origin");
}

#[tokio::test]
async fn the_token_is_spent_only_by_a_plain_get_from_the_page() {
    let rig = Rig::start().await;
    let host = rig.host();
    let own = rig.origin();
    let path = format!("/?token={}", rig.token);
    let by_post = rig
        .send("POST", &path, &[("Host", &host), ("Origin", &own)])
        .await;
    assert_eq!(by_post.status, 403);
    assert!(by_post.header("set-cookie").is_none());
    let from_elsewhere = rig
        .send(
            "GET",
            &path,
            &[("Host", &host), ("Origin", "http://evil.example")],
        )
        .await;
    assert_eq!(from_elsewhere.status, 403);
    assert!(from_elsewhere.header("set-cookie").is_none());
    // Neither attempt used it up.
    rig.sign_in().await;
}

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let rig = Rig::start().await;
    let host = rig.host();
    let own = rig.origin();
    let path = format!("/?token={}", rig.token);
    let redirect = rig.send("GET", &path, &[("Host", &host)]).await;
    let cookie = redirect
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let replies = vec![
        redirect,
        rig.get("/", &cookie).await,
        rig.get("/app.js", &cookie).await,
        rig.get("/app.css", &cookie).await,
        rig.get("/api/daemon", &cookie).await,
        rig.get("/", "").await,
        rig.get("/missing", &cookie).await,
        rig.send(
            "POST",
            "/api/daemon",
            &[("Host", &host), ("Cookie", &cookie), ("Origin", &own)],
        )
        .await,
    ];
    let statuses: Vec<u16> = replies.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [303, 200, 200, 200, 200, 403, 404, 405]);
    for reply in &replies {
        for (name, value) in SECURITY_HEADERS {
            assert_eq!(
                reply.header(name),
                Some(value),
                "{name} on {}",
                reply.status
            );
        }
    }
    let csp = replies[1].header("content-security-policy").unwrap();
    assert!(csp.contains("script-src 'self'"));
    assert!(!csp.contains("unsafe-inline"));
    assert!(csp.contains("frame-ancestors 'none'"));
}

#[tokio::test]
async fn the_page_loads_its_script_and_style_from_files() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let page = rig.get("/", &cookie).await;
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(
        page.body
            .contains(r#"<script src="/app.js" defer></script>"#)
    );
    assert!(
        page.body
            .contains(r#"<link rel="stylesheet" href="/app.css">"#)
    );
    assert_eq!(page.body.matches("<script").count(), 1);
    assert!(!page.body.contains("<style") && !page.body.contains("style="));
    let script = rig.get("/app.js", &cookie).await;
    assert_eq!(
        script.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert!(!script.body.contains("innerHTML"));
}

#[tokio::test]
async fn the_page_learns_whether_the_daemon_is_running() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let up = rig.get("/api/daemon", &cookie).await;
    assert_eq!(up.header("content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_str::<Value>(&up.body).unwrap()["running"],
        true
    );

    let dir = tempfile::Builder::new()
        .prefix("wa")
        .tempdir_in("/tmp")
        .unwrap();
    let missing = dir.path().join("no-daemon.sock");
    let idle = tokio::spawn(async {});
    let down = Rig::with_socket(dir, missing, idle).await;
    let cookie = down.sign_in().await;
    let reply = down.get("/api/daemon", &cookie).await;
    assert_eq!(
        serde_json::from_str::<Value>(&reply.body).unwrap()["running"],
        false
    );
}

#[tokio::test]
async fn the_port_closes_when_the_dashboard_stops() {
    let mut rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let host = rig.host();
    // A kept-alive connection, as a browser holds one.
    let mut kept = TcpStream::connect(rig.addr).await.unwrap();
    let reply = exchange(
        &mut kept,
        "GET",
        "/api/daemon",
        &[("Host", &host), ("Cookie", &cookie)],
    )
    .await;
    assert_eq!(reply.status, 200);

    rig.stop().await;

    assert!(TcpStream::connect(rig.addr).await.is_err());
    // The kept connection is closed, or refuses what it's sent.
    let request = format!("GET /api/daemon HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n");
    let _ = kept.write_all(request.as_bytes()).await;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), kept.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf);
    assert!(!text.starts_with("HTTP/1.1 200"), "{text}");
}

#[test]
fn no_open_starts_no_browser() {
    let runner = RecordingRunner::default();
    assert!(!open_browser(&runner, "http://127.0.0.1:1/?token=t", false));
    assert!(runner.calls().is_empty());
    assert!(open_browser(&runner, "http://127.0.0.1:1/?token=t", true));
    assert_eq!(
        runner.calls(),
        [vec![
            "open".to_owned(),
            "http://127.0.0.1:1/?token=t".to_owned()
        ]]
    );
}

#[tokio::test]
async fn cards_show_a_masked_number_and_reveal_shows_the_full_one() {
    let rig = Rig::seeded(|store| {
        add(store, "work", Some(NUMBER), AccountStatus::Connected);
        add(store, "spare", None, AccountStatus::Unlinked);
        store
            .set_account_description(
                &label("work"),
                Some(&AccountDescription::parse("Inbound sales leads").unwrap()),
            )
            .unwrap();
    })
    .await;
    rig.factory.session(&label("work")).wait_attached().await;
    let cookie = rig.sign_in().await;

    let reply = rig.get("/api/accounts", &cookie).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert!(!reply.body.contains(NUMBER), "{}", reply.body);
    assert!(!reply.body.contains("7700900"), "{}", reply.body);
    let body = json(&reply);
    let accounts = body["accounts"].as_array().unwrap();
    let work = accounts.iter().find(|a| a["label"] == "work").unwrap();
    assert_eq!(work["phone"], mask_phone(NUMBER));
    assert_eq!(work["description"], "Inbound sales leads");
    assert_eq!(work["state"], "connected");
    // Set again when the fake session connects.
    assert!(work["last_connected_ms"].as_i64().unwrap() > 1);
    assert_eq!(work["undecryptable"], 0);
    assert_eq!(work["counts"]["messages"], 0);
    assert_eq!(work["attention"], Value::Null);
    let spare = accounts.iter().find(|a| a["label"] == "spare").unwrap();
    assert_eq!(spare["phone"], Value::Null);
    assert_eq!(spare["description"], Value::Null);
    assert_eq!(spare["attention"]["tone"], "info");
    assert_eq!(spare["attention"]["command"], "plugboard login spare");

    let reveal = rig.get("/api/accounts/work/phone", &cookie).await;
    assert_eq!(reveal.status, 200);
    assert_eq!(json(&reveal)["phone"], format!("+{NUMBER}"));

    for missing in [
        "/api/accounts/spare/phone",
        "/api/accounts/nobody/phone",
        "/api/accounts/Not%20A%20Label/phone",
    ] {
        let reply = rig.get(missing, &cookie).await;
        assert_eq!(reply.status, 404, "{missing}");
        assert!(!reply.body.contains(NUMBER));
    }
}

#[tokio::test]
async fn troubled_accounts_say_what_to_do() {
    let until = 4_102_444_800_000; // 2100-01-01
    let rig = Rig::seeded(|store| {
        add(store, "gone", None, AccountStatus::LoggedOut);
        add(
            store,
            "banned",
            None,
            AccountStatus::TempBanned { until_ms: until },
        );
        add(store, "old", None, AccountStatus::Outdated);
        add(store, "moved", None, AccountStatus::Replaced);
    })
    .await;
    let cookie = rig.sign_in().await;
    let body = json(&rig.get("/api/accounts", &cookie).await);
    let account = |name: &str| {
        body["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["label"] == name)
            .unwrap()
            .clone()
    };
    for (name, state, command) in [
        ("gone", "logged_out", Some("plugboard login gone")),
        ("banned", "temp_banned", None),
        ("old", "outdated", Some("plugboard reconnect old")),
        ("moved", "replaced", Some("plugboard reconnect moved")),
    ] {
        let card = account(name);
        assert_eq!(card["state"], state, "{name}");
        assert_eq!(card["attention"]["tone"], "problem", "{name}");
        assert!(card["attention"]["message"].as_str().unwrap().len() > 10);
        assert_eq!(card["attention"]["command"].as_str(), command, "{name}");
    }
    assert_eq!(account("banned")["until_ms"], until);
}

#[tokio::test]
async fn a_new_message_reaches_the_page_within_two_seconds() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let mut events = Events::open(&rig, &cookie).await;

    rig.factory
        .session(&label("work"))
        .deliver(vec![hostile_message("m1")])
        .await
        .unwrap();
    assert!(
        events
            .until(r#""kind":"counts""#, Duration::from_secs(2))
            .await,
        "no counts event within 2 s: {}",
        events.seen
    );
    assert!(events.seen.contains("event: account"), "{}", events.seen);
    assert!(
        events.seen.contains(r#""account":"work""#),
        "{}",
        events.seen
    );
    assert!(events.seen.contains(r#""messages":1"#), "{}", events.seen);
}

#[tokio::test]
async fn no_reply_or_event_carries_message_text_or_chat_names() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let mut events = Events::open(&rig, &cookie).await;
    rig.factory
        .session(&label("work"))
        .deliver(vec![hostile_message("m1")])
        .await
        .unwrap();
    // Positive control: the message was stored and announced.
    assert!(
        events
            .until(r#""kind":"counts""#, Duration::from_secs(2))
            .await
    );
    let accounts = rig.get("/api/accounts", &cookie).await;
    assert_eq!(json(&accounts)["accounts"][0]["counts"]["messages"], 1);

    let mut bodies = vec![("events", events.seen.clone()), ("accounts", accounts.body)];
    for path in [
        "/",
        "/app.js",
        "/app.css",
        "/api/daemon",
        "/api/accounts/work/phone",
    ] {
        bodies.push((path, rig.get(path, &cookie).await.body));
    }
    for (path, body) in bodies {
        assert!(!body.contains(SECRET_TEXT), "{path}: {body}");
        assert!(!body.contains("secret-chat-name"), "{path}: {body}");
        assert!(!body.contains("alert("), "{path}: {body}");
    }
}

#[tokio::test]
async fn account_routes_say_when_the_daemon_is_not_running() {
    let dir = tempfile::Builder::new()
        .prefix("wa")
        .tempdir_in("/tmp")
        .unwrap();
    let missing = dir.path().join("no-daemon.sock");
    let idle = tokio::spawn(async {});
    let rig = Rig::with_socket(dir, missing, idle).await;
    let cookie = rig.sign_in().await;
    for path in ["/api/accounts", "/api/accounts/work/phone", "/api/events"] {
        let reply = rig.get(path, &cookie).await;
        assert_eq!(reply.status, 503, "{path}");
        assert!(json(&reply)["error"].as_str().unwrap().contains("daemon"));
    }
}

#[tokio::test]
async fn open_event_streams_end_when_the_dashboard_stops() {
    let mut rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let mut events = Events::open(&rig, &cookie).await;
    rig.stop().await;
    assert!(
        events.ends_within(Duration::from_secs(2)).await,
        "{}",
        events.seen
    );
}

// --- Linking a number from the page ---

const QR_DATA: &str = "2@fake-qr-reference,fake-key";

fn new_account(name: &str, mode: &str) -> Value {
    serde_json::json!({ "label": name, "description": "Support line", "mode": mode })
}

fn pairing_path(name: &str) -> String {
    format!("/api/accounts/{name}/pairing")
}

/// Emits one QR code, then a link, once the account's session starts.
fn link_by_qr(rig: &Rig, name: &str) {
    let fake = rig.factory.session(&label(name));
    tokio::spawn(async move {
        fake.wait_attached().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        fake.emit_pairing(PairingEvent::Qr {
            code: QR_DATA.to_owned(),
            ttl_secs: 20,
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        fake.emit_pairing(PairingEvent::Linked);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qr_linking_streams_an_svg_then_the_card_turns_connected() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let mut cards = Events::open(&rig, &cookie).await;

    let reply = rig
        .post("/api/accounts", &cookie, &new_account("fresh", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert_eq!(json(&reply)["label"], "fresh");
    let card = rig
        .card(&cookie, "fresh")
        .await
        .expect("the account is added");
    assert_eq!(card["description"], "Support line");
    assert_eq!(card["state"], "unlinked");

    link_by_qr(&rig, "fresh");
    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    assert!(
        pairing
            .until("data:image/svg+xml;base64,", Duration::from_secs(5))
            .await,
        "{}",
        pairing.seen
    );
    assert!(
        pairing
            .until(r#""kind":"linked""#, Duration::from_secs(5))
            .await,
        "{}",
        pairing.seen
    );
    assert!(pairing.seen.contains("event: pairing"), "{}", pairing.seen);
    // The QR data reaches the page only as an image.
    assert!(
        !pairing.seen.contains("fake-qr-reference"),
        "{}",
        pairing.seen
    );
    // The response ends (the connection itself stays open for reuse).
    assert!(
        pairing.until("\r\n0\r\n\r\n", Duration::from_secs(2)).await,
        "the stream ends once linking ends: {}",
        pairing.seen
    );

    // The card turns Connected within 5 seconds, and the live stream says so.
    assert!(
        rig.reaches_state(&cookie, "fresh", "connected", Duration::from_secs(5))
            .await
    );
    assert!(
        cards
            .until(r#""state":"connected""#, Duration::from_secs(5))
            .await,
        "{}",
        cards.seen
    );
    assert!(
        cards.seen.contains(r#""account":"fresh""#),
        "{}",
        cards.seen
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_qr_image_is_an_svg_of_the_code() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("fresh", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    link_by_qr(&rig, "fresh");
    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    assert!(
        pairing
            .until(r#""kind":"linked""#, Duration::from_secs(5))
            .await,
        "{}",
        pairing.seen
    );
    let start = pairing.seen.find("base64,").unwrap() + "base64,".len();
    let end = start + pairing.seen[start..].find('"').unwrap();
    let svg = String::from_utf8(decode_base64(&pairing.seen[start..end])).unwrap();
    assert!(svg.contains("<svg"), "{svg}");
    assert!(svg.contains("#000000") && svg.contains("#ffffff"), "{svg}");
    assert!(!svg.contains("<script"), "{svg}");
    assert!(!svg.contains("fake-qr-reference"), "{svg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_new_qr_code_reaches_the_page_as_a_new_image() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("fresh", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let fake = rig.factory.session(&label("fresh"));
    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    fake.wait_attached().await;
    let mut images = Vec::new();
    for n in 0..2 {
        fake.emit_pairing(PairingEvent::Qr {
            code: format!("2@rotation-{n},fake-key"),
            ttl_secs: 20,
        });
        assert!(
            pairing
                .until_count("base64,", n + 1, Duration::from_secs(5))
                .await,
            "{}",
            pairing.seen
        );
    }
    for part in pairing.seen.split("base64,").skip(1) {
        images.push(part.split('"').next().unwrap().to_owned());
    }
    assert_eq!(images.len(), 2, "{}", pairing.seen);
    assert_ne!(images[0], images[1], "a rotated code must draw a new image");
}

fn decode_base64(text: &str) -> Vec<u8> {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for byte in text.bytes().filter(|b| *b != b'=') {
        let value = TABLE.iter().position(|t| *t == byte).expect("base64") as u32;
        bits = (bits << 6) | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pairing_code_is_streamed_for_the_number_entered() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let body = serde_json::json!({ "label": "fresh", "mode": "code", "phone": "+44 7700 900123" });
    let reply = rig.post("/api/accounts", &cookie, &body).await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert_eq!(json(&reply)["mode"], "code");
    let card = rig.card(&cookie, "fresh").await.unwrap();
    assert_eq!(card["phone"], mask_phone(NUMBER));
    assert!(card["description"].is_null());

    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    assert!(
        pairing
            .until(r#""code":"FAKE1234""#, Duration::from_secs(5))
            .await,
        "{}",
        pairing.seen
    );
    assert!(
        pairing.seen.contains(r#""kind":"code""#),
        "{}",
        pairing.seen
    );
    assert!(!pairing.seen.contains(NUMBER), "{}", pairing.seen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_pairing_stream_ends_pairing_so_it_can_start_again() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let body = serde_json::json!({ "label": "fresh", "mode": "code", "phone": NUMBER });
    let reply = rig.post("/api/accounts", &cookie, &body).await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    assert!(
        pairing.until("FAKE1234", Duration::from_secs(5)).await,
        "{}",
        pairing.seen
    );
    assert!(
        rig.reaches_state(&cookie, "fresh", "linking", Duration::from_secs(1))
            .await
    );

    // The tab closes. The daemon gives the account back within seconds,
    // not when its five-minute login timeout ends.
    drop(pairing);
    assert!(
        rig.reaches_state(&cookie, "fresh", "unlinked", Duration::from_secs(3))
            .await,
        "{:?}",
        rig.card(&cookie, "fresh").await
    );

    // So "Link" on the card works straight away.
    let reply = rig
        .post(
            &pairing_path("fresh"),
            &cookie,
            &serde_json::json!({ "mode": "code" }),
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let mut again = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    assert!(
        again.until("FAKE1234", Duration::from_secs(5)).await,
        "{}",
        again.seen
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fifth_account_is_refused_with_a_clear_message() {
    let rig = Rig::seeded(|store| {
        for name in ["one", "two", "three", "four"] {
            add(store, name, None, AccountStatus::Unlinked);
        }
    })
    .await;
    let cookie = rig.sign_in().await;
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("five", "qr"))
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(
        json(&reply)["error"],
        "At most four accounts are supported."
    );
    assert!(rig.card(&cookie, "five").await.is_none());
    // Nothing was left to link.
    let reply = rig.get(&pairing_path("five"), &cookie).await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert_eq!(rig.factory.session(&label("five")).runs(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_input_is_refused_before_anything_is_added() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let cases = [
        (
            serde_json::json!({ "label": "Bad Label", "mode": "qr" }),
            400,
            "label",
        ),
        (
            serde_json::json!({ "label": "fresh", "mode": "qr", "description": "two\nlines" }),
            400,
            "description",
        ),
        (
            serde_json::json!({ "label": "fresh", "mode": "code" }),
            400,
            "phone number",
        ),
        (
            serde_json::json!({ "label": "fresh", "mode": "code", "phone": "12345" }),
            400,
            "phone number",
        ),
        (
            serde_json::json!({ "label": "fresh", "mode": "fax" }),
            400,
            "QR code",
        ),
        (
            serde_json::json!({ "label": "fresh", "mode": "qr", "extra": true }),
            400,
            "JSON",
        ),
        (
            serde_json::json!({ "label": "work", "mode": "qr" }),
            409,
            "already an account",
        ),
    ];
    for (body, status, needle) in cases {
        let reply = rig.post("/api/accounts", &cookie, &body).await;
        assert_eq!(reply.status, status, "{body} -> {}", reply.body);
        let error = json(&reply)["error"].as_str().unwrap().to_owned();
        assert!(error.contains(needle), "{body} -> {error}");
    }
    // Not JSON at all.
    let host = rig.host();
    let origin = rig.origin();
    let reply = rig
        .send_body(
            "POST",
            "/api/accounts",
            &[("Host", &host), ("Cookie", &cookie), ("Origin", &origin)],
            "label=fresh&mode=qr",
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(json(&reply)["error"].is_string());
    assert!(rig.card(&cookie, "fresh").await.is_none());
    // A linked account can't be linked again from the page.
    let reply = rig
        .post(
            &pairing_path("work"),
            &cookie,
            &serde_json::json!({ "mode": "qr" }),
        )
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    let reply = rig
        .post(
            &pairing_path("nobody"),
            &cookie,
            &serde_json::json!({ "mode": "qr" }),
        )
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linking_needs_the_page_origin_and_the_session_cookie() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let host = rig.host();
    let host = host.as_str();
    let own = rig.origin();
    let own = own.as_str();
    let cookie = cookie.as_str();
    let body = new_account("fresh", "qr").to_string();
    let json_type = ("Content-Type", "application/json");
    let refused: [(&str, Vec<(&str, &str)>); 4] = [
        (
            "no Origin",
            vec![("Host", host), ("Cookie", cookie), json_type],
        ),
        (
            "a foreign Origin",
            vec![
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", "http://evil.example"),
                json_type,
            ],
        ),
        (
            "Origin: null",
            vec![
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", "null"),
                json_type,
            ],
        ),
        (
            "no cookie",
            vec![("Host", host), ("Origin", own), json_type],
        ),
    ];
    for (why, headers) in &refused {
        let reply = rig.send_body("POST", "/api/accounts", headers, &body).await;
        assert_eq!(reply.status, 403, "POST /api/accounts with {why}");
        assert!(rig.card(cookie, "fresh").await.is_none(), "{why}");
    }
    // Positive control: the page's own request is accepted.
    let reply = rig
        .send_body(
            "POST",
            "/api/accounts",
            &[
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", own),
                json_type,
            ],
            &body,
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);

    // Starting a link again is guarded the same way.
    let relink = r#"{"mode":"qr"}"#;
    let path = pairing_path("fresh");
    for (why, headers) in &refused {
        let reply = rig.send_body("POST", &path, headers, relink).await;
        assert_eq!(reply.status, 403, "POST {path} with {why}");
    }
    let reply = rig
        .send_body(
            "POST",
            &path,
            &[
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", own),
                json_type,
            ],
            relink,
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);

    // The pairing stream needs the cookie and refuses foreign pages. Neither
    // refusal spends the ticket or starts a session.
    let reply = rig.send("GET", &path, &[("Host", host)]).await;
    assert_eq!(reply.status, 403, "GET {path} without a cookie");
    let reply = rig
        .send(
            "GET",
            &path,
            &[
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", "http://evil.example"),
            ],
        )
        .await;
    assert_eq!(reply.status, 403, "GET {path} from a foreign page");
    assert_eq!(rig.factory.session(&label("fresh")).runs(), 0);
    // Positive control: the page's own stream starts linking.
    let _pairing = Events::open_at(&rig, cookie, &path).await;
    rig.factory.session(&label("fresh")).wait_attached().await;
    assert!(rig.factory.session(&label("fresh")).runs() >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pairing_stream_without_a_ticket_starts_nothing() {
    let rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("fresh", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    rig.factory.session(&label("fresh")).wait_attached().await;
    drop(pairing);
    assert!(
        rig.reaches_state(&cookie, "fresh", "unlinked", Duration::from_secs(3))
            .await
    );
    let runs = rig.factory.session(&label("fresh")).runs();
    // The ticket is spent: a reconnecting EventSource, or another page,
    // gets a 404 and no new session.
    let reply = rig.get(&pairing_path("fresh"), &cookie).await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert!(json(&reply)["error"].is_string());
    let reply = rig.get(&pairing_path("Bad-Label"), &cookie).await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.factory.session(&label("fresh")).runs(), runs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_streams_end_when_the_dashboard_stops() {
    let mut rig = Rig::start().await;
    let cookie = rig.sign_in().await;
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("fresh", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let mut pairing = Events::open_at(&rig, &cookie, &pairing_path("fresh")).await;
    rig.factory.session(&label("fresh")).wait_attached().await;
    rig.stop().await;
    assert!(
        pairing.ends_within(Duration::from_secs(2)).await,
        "{}",
        pairing.seen
    );
}

// Editing from the page: descriptions, labels, and chat aliases.

/// The contact whose name is markup, from `hostile_message`.
const HOSTILE_CHAT: &str = "15551234567@s.whatsapp.net";
const RAVI_CHAT: &str = "15557654321@s.whatsapp.net";
const GROUP_CHAT: &str = "120363000000000001@g.us";

/// A text message on `work` in `chat`, from a sender named `name`.
fn message_in(chat: &str, name: &str, is_group: bool, id: &str) -> SessionInput {
    let SessionInput::Message(mut message) = hostile_message(id) else {
        unreachable!()
    };
    message.chat = chat.to_owned();
    message.is_group = is_group;
    message.sender = if is_group {
        RAVI_CHAT.to_owned()
    } else {
        chat.to_owned()
    };
    message.display_name = Some(name.to_owned());
    SessionInput::Message(message)
}

impl Rig {
    /// `work` with three chats seen: the hostile contact, Ravi, and a group.
    async fn with_chats() -> Self {
        let rig = Self::with_work().await;
        rig.factory
            .session(&label("work"))
            .deliver(vec![
                hostile_message("m1"),
                message_in(RAVI_CHAT, "Ravi", false, "m2"),
                message_in(GROUP_CHAT, "Ravi", true, "m3"),
            ])
            .await
            .unwrap();
        rig
    }

    /// The picker's chats on `account`, waiting up to 2 s for `at_least`.
    async fn chats(&self, cookie: &str, query: &str, at_least: usize) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let reply = self.get(&format!("/api/chats?{query}"), cookie).await;
            assert_eq!(reply.status, 200, "{}", reply.body);
            let body = json(&reply);
            if body["chats"].as_array().unwrap().len() >= at_least
                || tokio::time::Instant::now() >= deadline
            {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn aliases(&self, cookie: &str) -> Vec<Value> {
        let reply = self.get("/api/aliases", cookie).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        json(&reply)["aliases"].as_array().unwrap().clone()
    }
}

fn describe(text: Option<&str>) -> Value {
    serde_json::json!({ "description": text })
}

fn new_label(name: &str) -> Value {
    serde_json::json!({ "label": name })
}

fn new_alias(alias: &str, chat: &str) -> Value {
    serde_json::json!({ "alias": alias, "chat": chat })
}

fn alias_names(aliases: &[Value]) -> Vec<String> {
    aliases
        .iter()
        .map(|a| {
            format!(
                "{}/{}",
                a["account"].as_str().unwrap(),
                a["alias"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn the_description_can_be_set_and_cleared_from_the_page() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let path = "/api/accounts/work";

    let reply = rig
        .write(
            "PATCH",
            path,
            &cookie,
            Some(&describe(Some("  Leads from ads  "))),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(json(&reply)["description"], "Leads from ads");
    assert_eq!(
        rig.card(&cookie, "work").await.unwrap()["description"],
        "Leads from ads"
    );

    // Refused text leaves it as it was.
    let too_long = "x".repeat(281);
    for bad in [
        describe(Some(&too_long)),
        describe(Some("two\nlines")),
        describe(Some("bell\u{7}")),
        describe(Some("\u{202E}reversed")),
        serde_json::json!({ "description": 5 }),
        serde_json::json!({ "description": "x", "label": "other" }),
        serde_json::json!({}),
        serde_json::json!({ "colour": "red" }),
    ] {
        let reply = rig.write("PATCH", path, &cookie, Some(&bad)).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.body);
        assert!(json(&reply)["error"].is_string());
        assert_eq!(
            rig.card(&cookie, "work").await.unwrap()["description"],
            "Leads from ads",
            "{bad}"
        );
    }
    // Exactly 280 characters is allowed.
    let longest = "y".repeat(280);
    let reply = rig
        .write("PATCH", path, &cookie, Some(&describe(Some(&longest))))
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);

    // `null` and blank text both clear it.
    for clear in [describe(None), describe(Some("   "))] {
        let reply = rig.write("PATCH", path, &cookie, Some(&clear)).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(json(&reply)["description"].is_null());
        assert!(rig.card(&cookie, "work").await.unwrap()["description"].is_null());
    }

    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/nobody",
            &cookie,
            Some(&describe(Some("x"))),
        )
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    // Describing never asks for Touch ID.
    assert_eq!(rig.auth.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_through_the_page_asks_for_touch_id_and_denial_changes_nothing() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    // The fake reports this number once `sales` starts.
    rig.factory
        .session(&label("sales"))
        .set_own_jid(Some(&format!("{NUMBER}@s.whatsapp.net")));

    rig.auth.set_allowed(false);
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/work",
            &cookie,
            Some(&new_label("sales")),
        )
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(json(&reply)["error"], "Owner approval was denied.");
    assert_eq!(rig.auth.calls(), 1);
    assert_eq!(
        rig.auth.reasons(),
        ["rename WhatsApp account work to sales"]
    );
    let work = rig.card(&cookie, "work").await.unwrap();
    assert_eq!(work["description"], "Inbound sales leads");
    assert!(rig.card(&cookie, "sales").await.is_none());

    // Refusals the daemon makes before the prompt never show it.
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/work",
            &cookie,
            Some(&new_label("Bad Label")),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.body);
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/work",
            &cookie,
            Some(&new_label("work")),
        )
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert!(
        json(&reply)["error"]
            .as_str()
            .unwrap()
            .contains("already called")
    );
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/nobody",
            &cookie,
            Some(&new_label("sales")),
        )
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert_eq!(rig.auth.calls(), 1);

    // Approved: the card moves to the new label and its routes follow.
    rig.auth.set_allowed(true);
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/work",
            &cookie,
            Some(&new_label(" sales ")),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(json(&reply)["label"], "sales");
    assert_eq!(rig.auth.calls(), 2);
    rig.factory.session(&label("sales")).wait_attached().await;
    assert!(rig.card(&cookie, "work").await.is_none());
    let sales = rig.card(&cookie, "sales").await.unwrap();
    assert_eq!(sales["description"], "Inbound sales leads");
    let phone = rig.get("/api/accounts/sales/phone", &cookie).await;
    assert_eq!(phone.status, 200, "{}", phone.body);
    assert_eq!(json(&phone)["phone"], format!("+{NUMBER}"));
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/sales",
            &cookie,
            Some(&describe(Some("Renamed"))),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        rig.get("/api/accounts/work/phone", &cookie).await.status,
        404
    );
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/work",
            &cookie,
            Some(&describe(Some("x"))),
        )
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    // Renaming to a label that's taken is refused before the prompt.
    let reply = rig
        .post("/api/accounts", &cookie, &new_account("spare", "qr"))
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let reply = rig
        .write(
            "PATCH",
            "/api/accounts/sales",
            &cookie,
            Some(&new_label("spare")),
        )
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(rig.auth.calls(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aliases_are_added_renamed_and_removed_as_the_daemon_allows() {
    let rig = Rig::with_chats().await;
    let cookie = rig.sign_in().await;
    rig.chats(&cookie, "account=work", 3).await;

    let reply = rig
        .write(
            "POST",
            "/api/aliases/work",
            &cookie,
            Some(&new_alias("lead-ravi", RAVI_CHAT)),
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let added = json(&reply);
    assert_eq!(added["account"], "work");
    assert_eq!(added["alias"], "lead-ravi");
    assert_eq!(added["name"], "Ravi");
    assert_eq!(added["is_group"], false);

    // Refused by the daemon: the name is taken, the chat already has one,
    // or the chat was never seen.
    for (body, why) in [
        (new_alias("lead-ravi", GROUP_CHAT), "already in use"),
        (new_alias("ravi-again", RAVI_CHAT), "already has an alias"),
        (
            new_alias("stranger", "15550009999@s.whatsapp.net"),
            "already seen",
        ),
    ] {
        let reply = rig
            .write("POST", "/api/aliases/work", &cookie, Some(&body))
            .await;
        assert_eq!(reply.status, 409, "{body}: {}", reply.body);
        let error = json(&reply)["error"].as_str().unwrap().to_owned();
        assert!(error.contains(why), "{error}");
    }
    // Refused here: not an alias, or not a chat ID from the picker.
    for body in [
        new_alias("Lead Ravi", GROUP_CHAT),
        new_alias("9lead", GROUP_CHAT),
        new_alias(&"a".repeat(33), GROUP_CHAT),
        new_alias("vip", "lead-ravi"),
        new_alias("vip", "work/lead-ravi"),
        new_alias("vip", "15557654321"),
        serde_json::json!({ "alias": "vip", "chat": GROUP_CHAT, "account": "work" }),
    ] {
        let reply = rig
            .write("POST", "/api/aliases/work", &cookie, Some(&body))
            .await;
        assert_eq!(reply.status, 400, "{body}: {}", reply.body);
    }
    let reply = rig
        .write(
            "POST",
            "/api/aliases/nobody",
            &cookie,
            Some(&new_alias("vip", GROUP_CHAT)),
        )
        .await;
    assert_ne!(reply.status / 100, 2, "{}", reply.body);
    assert_eq!(alias_names(&rig.aliases(&cookie).await), ["work/lead-ravi"]);

    // A group can have one too.
    let reply = rig
        .write(
            "POST",
            "/api/aliases/work",
            &cookie,
            Some(&new_alias("vip-group", GROUP_CHAT)),
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert_eq!(json(&reply)["is_group"], true);

    // The picker shows each chat's alias.
    let chats = rig.chats(&cookie, "account=work", 3).await;
    let alias_of = |chats: &Value, id: &str| {
        chats["chats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|chat| chat["id"] == id)
            .unwrap()["alias"]
            .clone()
    };
    assert_eq!(alias_of(&chats, RAVI_CHAT), "lead-ravi");
    assert_eq!(alias_of(&chats, GROUP_CHAT), "vip-group");
    assert!(alias_of(&chats, HOSTILE_CHAT).is_null());

    // Rename keeps the chat; a taken or invalid name is refused.
    let path = "/api/aliases/work/lead-ravi";
    let reply = rig
        .write(
            "PATCH",
            path,
            &cookie,
            Some(&serde_json::json!({ "alias": "vip-group" })),
        )
        .await;
    assert_eq!(reply.status, 409, "{}", reply.body);
    let reply = rig
        .write(
            "PATCH",
            path,
            &cookie,
            Some(&serde_json::json!({ "alias": "Ravi!" })),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.body);
    let reply = rig
        .write(
            "PATCH",
            path,
            &cookie,
            Some(&serde_json::json!({ "alias": "ravi" })),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(json(&reply)["alias"], "ravi");
    assert_eq!(json(&reply)["name"], "Ravi");
    let chats = rig.chats(&cookie, "account=work", 3).await;
    assert_eq!(alias_of(&chats, RAVI_CHAT), "ravi");
    let reply = rig
        .write(
            "PATCH",
            path,
            &cookie,
            Some(&serde_json::json!({ "alias": "other" })),
        )
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);

    // Remove, then removing again finds nothing.
    let reply = rig
        .write("DELETE", "/api/aliases/work/ravi", &cookie, None)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(json(&reply)["removed"], true);
    let reply = rig
        .write("DELETE", "/api/aliases/work/ravi", &cookie, None)
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    let reply = rig
        .write("DELETE", "/api/aliases/work/Not-Valid", &cookie, None)
        .await;
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert_eq!(alias_names(&rig.aliases(&cookie).await), ["work/vip-group"]);
    // No alias change asks for Touch ID.
    assert_eq!(rig.auth.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_names_reach_the_page_only_as_json_strings_and_never_message_text() {
    let rig = Rig::with_chats().await;
    let cookie = rig.sign_in().await;
    let body = rig.chats(&cookie, "account=work", 3).await;
    let reply = rig.get("/api/chats?account=work", &cookie).await;
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert!(!reply.body.contains(SECRET_TEXT), "{}", reply.body);
    let chats = body["chats"].as_array().unwrap();
    assert_eq!(chats.len(), 3, "{body}");
    let hostile = chats
        .iter()
        .find(|chat| chat["id"] == HOSTILE_CHAT)
        .unwrap();
    // The markup is a JSON string: data for `textContent`, nothing more.
    assert_eq!(hostile["name"], SECRET_NAME);
    assert_eq!(hostile["number"], mask_phone("15551234567"));
    for chat in chats {
        let keys: Vec<&str> = chat
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["alias", "id", "is_group", "name", "number"],
            "{chat}"
        );
    }
    let group = chats.iter().find(|chat| chat["id"] == GROUP_CHAT).unwrap();
    assert_eq!(group["is_group"], true);
    assert!(group["number"].is_null());

    // Aliases carry the name the same way.
    let reply = rig
        .write(
            "POST",
            "/api/aliases/work",
            &cookie,
            Some(&new_alias("odd-one", HOSTILE_CHAT)),
        )
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);
    let reply = rig.get("/api/aliases", &cookie).await;
    assert!(!reply.body.contains(SECRET_TEXT), "{}", reply.body);
    assert_eq!(json(&reply)["aliases"][0]["name"], SECRET_NAME);

    // Search narrows by name, and bad searches are refused.
    let found = rig.chats(&cookie, "account=work&q=secret-chat", 1).await;
    let found = found["chats"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["id"], HOSTILE_CHAT);
    for bad in [
        "/api/chats".to_owned(),
        "/api/chats?q=ravi".to_owned(),
        "/api/chats?account=Not%20Valid".to_owned(),
        format!("/api/chats?account=work&q={}", "x".repeat(65)),
    ] {
        assert_eq!(rig.get(&bad, &cookie).await.status, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_chat_picker_returns_at_most_25_chats() {
    let rig = Rig::with_work().await;
    let cookie = rig.sign_in().await;
    let batch: Vec<SessionInput> = (0..30)
        .map(|n| {
            message_in(
                &format!("1555000{n:04}@s.whatsapp.net"),
                &format!("Person {n}"),
                false,
                &format!("m{n}"),
            )
        })
        .collect();
    rig.factory
        .session(&label("work"))
        .deliver(batch)
        .await
        .unwrap();
    let body = rig.chats(&cookie, "account=work", 25).await;
    assert_eq!(body["chats"].as_array().unwrap().len(), 25, "{body}");
    assert_eq!(body["more"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_edit_needs_the_page_origin_and_the_session_cookie() {
    let rig = Rig::with_chats().await;
    let cookie = rig.sign_in().await;
    rig.chats(&cookie, "account=work", 3).await;
    let host = rig.host();
    let host = host.as_str();
    let own = rig.origin();
    let own = own.as_str();
    let cookie = cookie.as_str();
    let json_type = ("Content-Type", "application/json");
    let refused: [(&str, Vec<(&str, &str)>); 4] = [
        (
            "no Origin",
            vec![("Host", host), ("Cookie", cookie), json_type],
        ),
        (
            "a foreign Origin",
            vec![
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", "http://evil.example"),
                json_type,
            ],
        ),
        (
            "Origin: null",
            vec![
                ("Host", host),
                ("Cookie", cookie),
                ("Origin", "null"),
                json_type,
            ],
        ),
        (
            "no cookie",
            vec![("Host", host), ("Origin", own), json_type],
        ),
    ];
    let page = vec![
        ("Host", host),
        ("Cookie", cookie),
        ("Origin", own),
        json_type,
    ];

    // Each write: refused four ways with nothing changed, then accepted.
    let body = describe(Some("Changed")).to_string();
    for (why, headers) in &refused {
        let reply = rig
            .send_body("PATCH", "/api/accounts/work", headers, &body)
            .await;
        assert_eq!(reply.status, 403, "describe with {why}");
        assert_eq!(
            rig.card(cookie, "work").await.unwrap()["description"],
            "Inbound sales leads",
            "{why}"
        );
    }
    let reply = rig
        .send_body("PATCH", "/api/accounts/work", &page, &body)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        rig.card(cookie, "work").await.unwrap()["description"],
        "Changed"
    );

    let body = new_alias("first", RAVI_CHAT).to_string();
    for (why, headers) in &refused {
        let reply = rig
            .send_body("POST", "/api/aliases/work", headers, &body)
            .await;
        assert_eq!(reply.status, 403, "add alias with {why}");
        assert!(rig.aliases(cookie).await.is_empty(), "{why}");
    }
    let reply = rig
        .send_body("POST", "/api/aliases/work", &page, &body)
        .await;
    assert_eq!(reply.status, 201, "{}", reply.body);

    let body = serde_json::json!({ "alias": "second" }).to_string();
    for (why, headers) in &refused {
        let reply = rig
            .send_body("PATCH", "/api/aliases/work/first", headers, &body)
            .await;
        assert_eq!(reply.status, 403, "rename alias with {why}");
        assert_eq!(
            alias_names(&rig.aliases(cookie).await),
            ["work/first"],
            "{why}"
        );
    }
    let reply = rig
        .send_body("PATCH", "/api/aliases/work/first", &page, &body)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);

    for (why, headers) in &refused {
        let reply = rig
            .send_body("DELETE", "/api/aliases/work/second", headers, "")
            .await;
        assert_eq!(reply.status, 403, "remove alias with {why}");
        assert_eq!(
            alias_names(&rig.aliases(cookie).await),
            ["work/second"],
            "{why}"
        );
    }
    let reply = rig
        .send_body("DELETE", "/api/aliases/work/second", &page, "")
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(rig.aliases(cookie).await.is_empty());

    // A refused rename never reaches Touch ID.
    let body = new_label("sales").to_string();
    for (why, headers) in &refused {
        let reply = rig
            .send_body("PATCH", "/api/accounts/work", headers, &body)
            .await;
        assert_eq!(reply.status, 403, "rename with {why}");
        assert!(rig.card(cookie, "work").await.is_some(), "{why}");
    }
    assert_eq!(rig.auth.calls(), 0);
    let reply = rig
        .send_body("PATCH", "/api/accounts/work", &page, &body)
        .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(rig.auth.calls(), 1);
    assert!(rig.card(cookie, "sales").await.is_some());

    // The picker and alias list are reads, but still need the cookie and
    // refuse foreign pages.
    for path in ["/api/chats?account=sales", "/api/aliases"] {
        assert_eq!(
            rig.send("GET", path, &[("Host", host)]).await.status,
            403,
            "{path}"
        );
        let foreign = rig
            .send(
                "GET",
                path,
                &[
                    ("Host", host),
                    ("Cookie", cookie),
                    ("Origin", "http://evil.example"),
                ],
            )
            .await;
        assert_eq!(foreign.status, 403, "{path}");
        assert_eq!(rig.get(path, cookie).await.status, 200, "{path}");
    }
}

/// Labels the manual preview can link: one to add from the page, and the
/// seeded unlinked one.
const PREVIEW_LABELS: [&str; 2] = ["new", "spare"];

/// Lets a person finish a fake link from the page: shows a fresh QR code
/// every 4 seconds on any preview account that is linking, and links it when
/// the printed file is created. Pairing codes come from the fake on its own.
fn drive_manual_links(rig: &Rig) {
    let trigger = rig._dir.path().join("link-now");
    println!(
        "Add a number labelled `new` (or link `spare`), then finish it with:\n  touch {}",
        trigger.display()
    );
    let factory = rig.factory.clone();
    tokio::spawn(async move {
        for n in 0u32.. {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let link = std::fs::remove_file(&trigger).is_ok();
            for name in PREVIEW_LABELS {
                let fake = factory.session(&label(name));
                if link {
                    fake.emit_pairing(PairingEvent::Linked);
                } else if n % 4 == 0 {
                    fake.emit_pairing(PairingEvent::Qr {
                        code: format!("2@preview-{name}-{n},fake-key"),
                        ttl_secs: 4,
                    });
                }
            }
        }
    });
}

/// For looking at the page by hand: serves a dashboard over a fake daemon,
/// prints the sign-in link, and delivers a message every 5 seconds.
/// `cargo test -p wa-mcp --test dashboard manual_preview -- --ignored --nocapture`
/// Set `WA_PREVIEW_EMPTY=1` to see the page with no accounts.
#[tokio::test]
#[ignore = "runs for 10 minutes for a manual browser check"]
async fn manual_preview() {
    if std::env::var_os("WA_PREVIEW_EMPTY").is_some() {
        let rig = Rig::start().await;
        drive_manual_links(&rig);
        println!("http://{}/?token={}", rig.host(), rig.token);
        tokio::time::sleep(Duration::from_secs(600)).await;
        return;
    }
    let rig = Rig::seeded(|store| {
        add(store, "work", Some(NUMBER), AccountStatus::Connected);
        store
            .set_account_description(
                &label("work"),
                Some(&AccountDescription::parse("Inbound sales leads").unwrap()),
            )
            .unwrap();
        add(
            store,
            "support",
            Some("15550001111"),
            AccountStatus::Replaced,
        );
        add(store, "spare", None, AccountStatus::Unlinked);
    })
    .await;
    rig.factory.session(&label("work")).wait_attached().await;
    // A few chats on `work`, so aliases can be added by hand.
    let mut chats = vec![
        message_in(RAVI_CHAT, "Ravi", false, "c1"),
        message_in(GROUP_CHAT, "Ravi", true, "c2"),
    ];
    for (n, name) in ["Asha", "Bilal", "Chen", "Dana"].into_iter().enumerate() {
        chats.push(message_in(
            &format!("1555010{n:04}@s.whatsapp.net"),
            name,
            false,
            &format!("c{}", n + 3),
        ));
    }
    rig.factory
        .session(&label("work"))
        .deliver(chats)
        .await
        .unwrap();
    drive_manual_links(&rig);
    println!("Touch ID is faked and allows. Renaming `work` stops the message every 5 seconds.");
    println!("http://{}/?token={}", rig.host(), rig.token);
    for n in 0..120 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        // After a rename by hand `work` is gone, so a delivery can wait
        // forever or fail. Neither should end the preview.
        let work = rig.factory.session(&label("work"));
        let deliver = work.deliver(vec![hostile_message(&format!("m{n}"))]);
        let _ = tokio::time::timeout(Duration::from_secs(1), deliver).await;
    }
}
