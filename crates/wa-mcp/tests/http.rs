//! `plugboard serve --http`: the Bearer check, the loopback-only rules, and a
//! real MCP session over HTTP. Plain HTTP/1.1 over TCP, so no HTTP client
//! crate is needed. No daemon runs: listing tools never reaches it.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use wa_mcp::bridge::{serve_http, serve_http_on};

const TOKEN: &str = concat!(
    "aaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaa"
);

struct Server {
    addr: SocketAddr,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn start() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let socket = dir.path().join("daemon.sock");
    tokio::spawn(async move {
        serve_http_on(listener, socket, TOKEN.to_owned(), async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    Server {
        addr,
        _dir: dir,
        stop: Some(stop),
    }
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

/// One POST to /mcp. `host` is the Host header to send.
async fn post(
    addr: SocketAddr,
    host: &str,
    auth: Option<&str>,
    session: Option<&str>,
    body: &Value,
) -> Reply {
    let body = body.to_string();
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-06-18\r\n\
         Content-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(auth) = auth {
        request.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if let Some(session) = session {
        request.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(&body);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("the server did not finish the response")
        .unwrap();
    parse(&String::from_utf8_lossy(&raw))
}

fn parse(raw: &str) -> Reply {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("no status line");
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let body = if headers.get("transfer-encoding").map(String::as_str) == Some("chunked") {
        dechunk(body)
    } else {
        body.to_owned()
    };
    Reply {
        status,
        headers,
        body,
    }
}

fn dechunk(mut rest: &str) -> String {
    let mut out = String::new();
    while let Some((size, after)) = rest.split_once("\r\n") {
        let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if size == 0 || after.len() < size {
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].trim_start_matches("\r\n");
    }
    out
}

/// The JSON-RPC message in a JSON or SSE body.
fn message(reply: &Reply) -> Value {
    let text = reply
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .find(|data| data.starts_with('{'))
        .unwrap_or(reply.body.trim());
    serde_json::from_str(text).unwrap_or_else(|_| panic!("not JSON-RPC: {}", reply.body))
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "http-test", "version": "0" }
        }
    })
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn a_request_without_the_token_is_refused() {
    let server = start().await;
    let reply = post(server.addr, "127.0.0.1", None, None, &initialize()).await;
    assert_eq!(reply.status, 401, "{}", reply.body);
    assert!(
        reply
            .headers
            .get("www-authenticate")
            .is_some_and(|v| v.starts_with("Bearer"))
    );
}

#[tokio::test]
async fn a_request_with_the_wrong_token_is_refused() {
    let server = start().await;
    for auth in [
        bearer(&"b".repeat(64)),
        bearer(&TOKEN[..63]),
        TOKEN.to_owned(),
    ] {
        let reply = post(server.addr, "127.0.0.1", Some(&auth), None, &initialize()).await;
        assert_eq!(reply.status, 401, "{auth}: {}", reply.body);
    }
}

#[tokio::test]
async fn a_public_host_header_is_refused_even_with_the_token() {
    let server = start().await;
    let auth = bearer(TOKEN);
    let reply = post(
        server.addr,
        "example.ngrok.app",
        Some(&auth),
        None,
        &initialize(),
    )
    .await;
    assert_ne!(reply.status, 200, "{}", reply.body);
    assert!(reply.status >= 400, "{}", reply.status);
}

#[tokio::test]
async fn the_token_opens_a_session_that_lists_the_tools() {
    let server = start().await;
    let auth = bearer(TOKEN);
    let reply = post(server.addr, "127.0.0.1", Some(&auth), None, &initialize()).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(
        message(&reply)["result"]["serverInfo"].is_object(),
        "{}",
        reply.body
    );
    let session = reply
        .headers
        .get("mcp-session-id")
        .expect("no session id")
        .clone();

    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let reply = post(
        server.addr,
        "127.0.0.1",
        Some(&auth),
        Some(&session),
        &initialized,
    )
    .await;
    assert!(reply.status < 300, "{}: {}", reply.status, reply.body);

    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let reply = post(server.addr, "127.0.0.1", Some(&auth), Some(&session), &list).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let tools = message(&reply)["result"]["tools"].clone();
    let names: Vec<&str> = tools
        .as_array()
        .expect("no tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"list_accounts"), "{names:?}");
}

#[tokio::test]
async fn a_non_loopback_address_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let error = serve_http(
        "0.0.0.0:0".parse().unwrap(),
        dir.path().join("daemon.sock"),
        TOKEN.to_owned(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("127.0.0.1"), "{error}");
}
