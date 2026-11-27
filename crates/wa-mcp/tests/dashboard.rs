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
use wa_mcp::cli::{RecordingRunner, open_browser};
use wa_mcp::dashboard::{Dashboard, SECURITY_HEADERS};
use wa_session::FakeSessionFactory;
use wa_store::Paths;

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
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if method != "GET" && method != "HEAD" {
        request.push_str("Content-Length: 0\r\n");
    }
    request.push_str("\r\n");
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
        let dir = tempfile::Builder::new()
            .prefix("wa")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::under(dir.path().join("h"));
        paths.ensure().unwrap();
        let deps = DaemonDeps {
            paths: paths.clone(),
            factory: Arc::new(FakeSessionFactory::default()),
            auth: Arc::new(FakeOwnerAuth::allow()),
            notifier: Arc::new(RecordingNotifier::default()),
            clock: Arc::new(SystemClock),
        };
        let daemon = tokio::spawn(DaemonServer::bind(deps).await.unwrap().serve());
        Self::with_socket(dir, paths.socket, daemon).await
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
        format!("wa_mcp_dashboard_{}", self.addr.port())
    }

    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        exchange(&mut stream, method, path, headers).await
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
    assert!(page.body.contains("<title>wa-mcp dashboard</title>"));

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
    let other_port = format!("wa_mcp_dashboard_1={}", cookie.split_once('=').unwrap().1);
    let made_up = format!("{}={}", rig.cookie_name(), "a".repeat(64));
    for path in ["/", "/app.js", "/app.css", "/api/daemon", "/missing"] {
        for bad in ["", "other=1", other_port.as_str(), made_up.as_str()] {
            assert_eq!(rig.get(path, bad).await.status, 403, "{path} with {bad:?}");
        }
    }
    // Positive control: the same requests with the session cookie, alongside
    // another local app's cookies as a browser would send them.
    let mixed = format!("theme=dark; {cookie}; other=1");
    for path in ["/", "/app.js", "/app.css", "/api/daemon"] {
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
                "/api/accounts",
                &[("Host", &host), ("Cookie", &cookie)],
            )
            .await;
        assert_eq!(reply.status, 403, "{method} without Origin");
        // Positive control: with the page's origin the request reaches
        // routing, which has no such route yet.
        let reply = rig
            .send(
                method,
                "/api/accounts",
                &[("Host", &host), ("Cookie", &cookie), ("Origin", &own)],
            )
            .await;
        assert_eq!(reply.status, 404, "{method} with Origin");
    }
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
