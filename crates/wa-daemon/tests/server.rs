use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wa_daemon::{
    DaemonDeps, DaemonError, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock,
};
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, EventFilter, MediaMeta, MessageKind, OutboxState,
    SendMode,
};
use wa_ipc::{
    AdminRequest, BridgeRequest, ErrorCode, Hello, HelloReply, IPC_VERSION, IpcClient, Role,
    read_frame, write_frame,
};
use wa_session::{FakeSession, FakeSessionFactory, PairingEvent, SessionExit};
use wa_store::{Paths, Store};

const PN: &str = "15551234567@s.whatsapp.net";

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

struct Rig {
    _dir: tempfile::TempDir,
    paths: Paths,
    factory: Arc<FakeSessionFactory>,
    auth: Arc<FakeOwnerAuth>,
    token: String,
    grant_id: i64,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn deps(paths: &Paths, factory: &Arc<FakeSessionFactory>, auth: &Arc<FakeOwnerAuth>) -> DaemonDeps {
    DaemonDeps {
        paths: paths.clone(),
        factory: factory.clone(),
        auth: auth.clone(),
        notifier: Arc::new(RecordingNotifier::default()),
        clock: Arc::new(SystemClock),
    }
}

fn seed_message(s: &mut Store, id: &str, kind: MessageKind, media: bool) {
    let input = wa_domain::SessionInput::Message(wa_domain::IncomingMessage {
        account: work(),
        chat: PN.to_owned(),
        chat_alt: None,
        sender: PN.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 1_000,
        from_me: false,
        is_group: false,
        display_name: Some("../../evil.sh".to_owned()),
        kind,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: media.then(|| MediaMeta {
            mime: "image/jpeg".to_owned(),
            size: 3,
            media_ref: vec![1],
        }),
        origin: wa_domain::Origin::Live,
        ephemeral_secs: None,
    });
    s.ingest_batch(&[input], 1).unwrap();
}

async fn rig_with(setup: impl FnOnce(&mut Store)) -> Rig {
    let dir = tempfile::Builder::new()
        .prefix("wa")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = Paths::under(dir.path().join("h"));
    paths.ensure().unwrap();
    let mut s = Store::open(&paths.app_db).unwrap();
    s.add_account(&work(), Some("15551234567")).unwrap();
    s.set_account_status(&work(), &AccountStatus::Connected, 1)
        .unwrap();
    seed_message(&mut s, "photo", MessageKind::Image, true);
    seed_message(&mut s, "once", MessageKind::ViewOnce, false);
    let (grant, token) = s.create_grant("/project", &[work()], true).unwrap();
    setup(&mut s);
    drop(s);
    let factory = Arc::new(FakeSessionFactory::default());
    let auth = Arc::new(FakeOwnerAuth::allow());
    let server = DaemonServer::bind(deps(&paths, &factory, &auth))
        .await
        .unwrap();
    let server = tokio::spawn(server.serve());
    let rig = Rig {
        _dir: dir,
        paths,
        factory,
        auth,
        token,
        grant_id: grant.id,
        server,
    };
    rig.fake().wait_attached().await;
    rig
}

async fn rig() -> Rig {
    rig_with(|_| {}).await
}

impl Rig {
    fn fake(&self) -> Arc<FakeSession> {
        self.factory.session(&work())
    }

    async fn bridge(&self) -> IpcClient {
        IpcClient::connect(
            &self.paths.socket,
            Role::Bridge {
                grant_token: Some(self.token.clone()),
            },
        )
        .await
        .unwrap()
    }

    async fn cli(&self) -> IpcClient {
        IpcClient::connect(&self.paths.socket, Role::Cli)
            .await
            .unwrap()
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.paths.app_db).unwrap()
    }
}

fn data_requests() -> Vec<BridgeRequest> {
    vec![
        BridgeRequest::ListAccounts,
        BridgeRequest::ListChats {
            account: None,
            query: None,
            limit: None,
            cursor: None,
        },
        BridgeRequest::GetMessages {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            limit: None,
            cursor: None,
        },
        BridgeRequest::SearchMessages {
            query: "hello".to_owned(),
            account: None,
            chat: None,
            limit: None,
        },
        BridgeRequest::GetContact {
            account: work(),
            contact: ChatRef::parse(PN).unwrap(),
        },
        BridgeRequest::DownloadMedia {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            message_id: "photo".to_owned(),
        },
        BridgeRequest::CreateSubscription {
            name: "s".to_owned(),
            filter: EventFilter::default(),
        },
        BridgeRequest::ListSubscriptions,
        BridgeRequest::DeleteSubscription {
            name: "s".to_owned(),
        },
        BridgeRequest::WaitForEvents {
            subscription: "s".to_owned(),
            holder: "h".to_owned(),
            ack_through: None,
            timeout_seconds: Some(1),
        },
        BridgeRequest::GetEvents {
            subscription: "s".to_owned(),
            holder: "h".to_owned(),
            ack_through: None,
        },
        BridgeRequest::PeekSubscription {
            subscription: "s".to_owned(),
        },
        BridgeRequest::SendMessage {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            text: "x".to_owned(),
        },
        BridgeRequest::GetSendStatus { outbox_id: 1 },
        BridgeRequest::LinkAccount { label: work() },
    ]
}

#[tokio::test]
async fn version_mismatch_is_refused() {
    let r = rig().await;
    let mut stream = tokio::net::UnixStream::connect(&r.paths.socket)
        .await
        .unwrap();
    write_frame(
        &mut stream,
        &Hello {
            version: IPC_VERSION + 1,
            role: Role::Cli,
        },
    )
    .await
    .unwrap();
    let reply: HelloReply = read_frame(&mut stream).await.unwrap().unwrap();
    match reply {
        HelloReply::Refused(e) => assert_eq!(e.code, ErrorCode::VersionMismatch),
        HelloReply::Ok => panic!("accepted a wrong version"),
    }
}

#[tokio::test]
async fn bridge_without_grant_gets_no_data() {
    let r = rig().await;
    for token in [None, Some("not-a-real-token".to_owned())] {
        let mut c = IpcClient::connect(&r.paths.socket, Role::Bridge { grant_token: token })
            .await
            .unwrap();
        for request in data_requests() {
            assert_eq!(
                c.bridge(request).await.unwrap_err().code,
                ErrorCode::NotConnected
            );
        }
    }
    assert!(r.fake().sent().is_empty());
}

#[tokio::test]
async fn revoked_grant_stops_open_bridge() {
    let r = rig().await;
    let mut bridge = r.bridge().await;
    bridge.bridge(BridgeRequest::ListAccounts).await.unwrap();
    r.cli()
        .await
        .admin(AdminRequest::Disconnect {
            project: "/project".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(
        bridge
            .bridge(BridgeRequest::ListAccounts)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotConnected
    );
}

#[tokio::test]
async fn bridge_role_cannot_invoke_admin() {
    let r = rig().await;
    let mut bridge = r.bridge().await;
    let got = bridge
        .admin(AdminRequest::SetSendMode {
            account: work(),
            mode: SendMode::Allowlist,
        })
        .await;
    assert_eq!(got.unwrap_err().code, ErrorCode::Forbidden);
    let mode: String = r
        .db()
        .query_row(
            "SELECT coalesce((SELECT value FROM policies WHERE kind = 'send_mode'), 'approve')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mode, "approve");
}

#[tokio::test]
async fn cli_role_cannot_read_messages() {
    let r = rig().await;
    let mut cli = r.cli().await;
    assert_eq!(
        cli.bridge(BridgeRequest::ListAccounts)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Forbidden
    );
}

#[tokio::test]
async fn privileged_admin_requires_owner_auth() {
    let r = rig().await;
    r.auth.set_allowed(false);
    let mut cli = r.cli().await;
    let requests = vec![
        AdminRequest::Connect {
            project: "/other".to_owned(),
            accounts: vec![work()],
            allow_send: true,
        },
        AdminRequest::Logout { label: work() },
        AdminRequest::SetSendMode {
            account: work(),
            mode: SendMode::Allowlist,
        },
        AdminRequest::AllowlistAdd {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
        },
    ];
    for request in requests {
        assert_eq!(
            cli.admin(request).await.unwrap_err().code,
            ErrorCode::AuthDenied
        );
    }
    let held = r
        .bridge()
        .await
        .bridge(BridgeRequest::SendMessage {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            text: "x".to_owned(),
        })
        .await
        .unwrap();
    let id = held["outbox_id"].as_i64().unwrap();
    assert_eq!(
        cli.admin(AdminRequest::OutboxApprove { id })
            .await
            .unwrap_err()
            .code,
        ErrorCode::AuthDenied
    );
    assert_eq!(r.fake().logouts(), 0);
    assert!(r.fake().sent().is_empty());
    let db = r.db();
    let grants: i64 = db
        .query_row("SELECT count(*) FROM grants", [], |row| row.get(0))
        .unwrap();
    let policies: i64 = db
        .query_row(
            "SELECT count(*) FROM policies WHERE kind = 'allow'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((grants, policies), (1, 0));
}

#[tokio::test]
async fn connect_returns_token_once_and_scopes_it() {
    let r = rig().await;
    let got = r
        .cli()
        .await
        .admin(AdminRequest::Connect {
            project: "/second".to_owned(),
            accounts: vec![work()],
            allow_send: false,
        })
        .await
        .unwrap();
    let token = got["token"].as_str().unwrap().to_owned();
    let mut bridge = IpcClient::connect(
        &r.paths.socket,
        Role::Bridge {
            grant_token: Some(token),
        },
    )
    .await
    .unwrap();
    bridge.bridge(BridgeRequest::ListAccounts).await.unwrap();
    let refused = bridge
        .bridge(BridgeRequest::SendMessage {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            text: "x".to_owned(),
        })
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::Forbidden);
}

/// The owner's status shows the linked number (product spec P0-6), but never a
/// grant token. Agents never see the number.
#[tokio::test]
async fn status_never_exposes_token_and_agents_never_see_phone() {
    let r = rig().await;
    let status = r.cli().await.admin(AdminRequest::Status).await.unwrap();
    let text = status.to_string();
    assert!(text.contains("work"));
    assert!(!text.contains(&r.token));
    let accounts = r
        .bridge()
        .await
        .bridge(BridgeRequest::ListAccounts)
        .await
        .unwrap()
        .to_string();
    assert!(!accounts.contains("15551234567"));
}

#[tokio::test]
async fn second_daemon_refuses_to_start() {
    let r = rig().await;
    let got = DaemonServer::bind(deps(&r.paths, &r.factory, &r.auth)).await;
    assert!(matches!(got.err(), Some(DaemonError::AlreadyRunning)));
    r.cli().await.admin(AdminRequest::Status).await.unwrap();
}

#[tokio::test]
async fn stale_socket_is_replaced() {
    let dir = tempfile::Builder::new()
        .prefix("wa")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = Paths::under(dir.path().join("h"));
    paths.ensure().unwrap();
    drop(std::os::unix::net::UnixListener::bind(&paths.socket).unwrap());
    assert!(paths.socket.exists());
    let factory = Arc::new(FakeSessionFactory::default());
    let auth = Arc::new(FakeOwnerAuth::allow());
    let server = DaemonServer::bind(deps(&paths, &factory, &auth))
        .await
        .unwrap();
    let task = tokio::spawn(server.serve());
    IpcClient::connect(&paths.socket, Role::Cli)
        .await
        .unwrap()
        .admin(AdminRequest::Status)
        .await
        .unwrap();
    task.abort();
}

#[tokio::test]
async fn socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let r = rig().await;
    let mode = std::fs::metadata(&r.paths.socket)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn link_account_is_limited() {
    let fresh = AccountLabel::parse("fresh").unwrap();
    let in_grant = fresh.clone();
    let r = rig_with(move |s| {
        s.add_account(&in_grant, Some("15559990000")).unwrap();
        s.revoke_grant("/project", 2).unwrap();
    })
    .await;
    let token = {
        let mut s = Store::open(&r.paths.app_db).unwrap();
        s.create_grant("/project", &[work(), fresh.clone()], true)
            .unwrap()
            .1
    };
    let mut bridge = IpcClient::connect(
        &r.paths.socket,
        Role::Bridge {
            grant_token: Some(token),
        },
    )
    .await
    .unwrap();
    for _ in 0..3 {
        let got = bridge
            .bridge(BridgeRequest::LinkAccount {
                label: fresh.clone(),
            })
            .await
            .unwrap();
        assert_eq!(got["code"], "FAKE1234");
    }
    assert_eq!(
        bridge
            .bridge(BridgeRequest::LinkAccount { label: fresh })
            .await
            .unwrap_err()
            .code,
        ErrorCode::RateLimited
    );
}

#[tokio::test]
async fn link_account_requires_stored_phone_and_grant() {
    let r = rig_with(|s| {
        s.add_account(&AccountLabel::parse("nophone").unwrap(), None)
            .unwrap();
        s.create_grant("/np", &[AccountLabel::parse("nophone").unwrap()], false)
            .unwrap();
    })
    .await;
    let mut bridge = r.bridge().await;
    let outside = bridge
        .bridge(BridgeRequest::LinkAccount {
            label: AccountLabel::parse("nophone").unwrap(),
        })
        .await;
    assert_eq!(outside.unwrap_err().code, ErrorCode::AccountNotGranted);
    let (_, token) = {
        let mut s = Store::open(&r.paths.app_db).unwrap();
        s.revoke_grant("/np", 2).unwrap();
        s.create_grant("/np", &[AccountLabel::parse("nophone").unwrap()], false)
            .unwrap()
    };
    let mut scoped = IpcClient::connect(
        &r.paths.socket,
        Role::Bridge {
            grant_token: Some(token),
        },
    )
    .await
    .unwrap();
    let got = scoped
        .bridge(BridgeRequest::LinkAccount {
            label: AccountLabel::parse("nophone").unwrap(),
        })
        .await;
    assert_eq!(got.unwrap_err().code, ErrorCode::Invalid);
}

#[tokio::test]
async fn download_uses_daemon_chosen_path() {
    let r = rig().await;
    r.fake().script_media(vec![1, 2, 3]);
    let mut bridge = r.bridge().await;
    let got = bridge
        .bridge(BridgeRequest::DownloadMedia {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            message_id: "photo".to_owned(),
        })
        .await
        .unwrap();
    let path = PathBuf::from(got["path"].as_str().unwrap());
    assert!(path.starts_with(r.paths.grant_media(r.grant_id)));
    assert_eq!(path.extension().unwrap(), "jpg");
    assert!(!path.to_string_lossy().contains("evil"));
    assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
    let once = bridge
        .bridge(BridgeRequest::DownloadMedia {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            message_id: "once".to_owned(),
        })
        .await;
    assert_eq!(once.unwrap_err().code, ErrorCode::Invalid);
}

#[tokio::test]
async fn disconnect_deletes_grant_media() {
    let r = rig().await;
    r.fake().script_media(vec![1]);
    let got = r
        .bridge()
        .await
        .bridge(BridgeRequest::DownloadMedia {
            account: work(),
            chat: ChatRef::parse(PN).unwrap(),
            message_id: "photo".to_owned(),
        })
        .await
        .unwrap();
    let path = PathBuf::from(got["path"].as_str().unwrap());
    assert!(path.exists());
    r.cli()
        .await
        .admin(AdminRequest::Disconnect {
            project: "/project".to_owned(),
        })
        .await
        .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn login_streams_pairing_events_until_linked() {
    let r = rig_with(|s| {
        s.add_account(&AccountLabel::parse("fresh").unwrap(), None)
            .unwrap();
    })
    .await;
    let fresh = AccountLabel::parse("fresh").unwrap();
    let fake = r.factory.session(&fresh);
    tokio::spawn({
        let fake = fake.clone();
        async move {
            fake.wait_attached().await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            fake.emit_pairing(PairingEvent::Qr {
                code: "qr-data".to_owned(),
                ttl_secs: 20,
            });
            fake.emit_pairing(PairingEvent::Linked);
        }
    });
    let mut events: Vec<Value> = Vec::new();
    r.cli()
        .await
        .admin_stream(
            AdminRequest::Login {
                label: fresh,
                use_phone: false,
            },
            |e| events.push(e),
        )
        .await
        .unwrap();
    assert_eq!(events[0]["kind"], "qr");
    assert_eq!(events[0]["code"], "qr-data");
    assert_eq!(events.last().unwrap()["kind"], "linked");
}

#[tokio::test]
async fn logout_requires_confirmed_unlink_then_removes_keys() {
    let r = rig().await;
    let db = r.paths.protocol_db(&work());
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    std::fs::write(&db, b"keys").unwrap();
    r.cli()
        .await
        .admin(AdminRequest::Logout { label: work() })
        .await
        .unwrap();
    assert_eq!(r.fake().logouts(), 1);
    assert!(!db.exists());
}

#[tokio::test]
async fn startup_recovers_outbox_and_starts_accounts() {
    let dir_probe = rig_with(|s| {
        let g = s.grant_for_project("/project").unwrap().unwrap();
        s.outbox_create(&g, &work(), PN, "x", OutboxState::Sending, 5)
            .unwrap();
    })
    .await;
    let state: String = dir_probe
        .db()
        .query_row("SELECT state FROM outbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "unknown");
    assert_eq!(dir_probe.fake().runs(), 1);
    assert!(dir_probe.fake().sent().is_empty());
}

#[tokio::test]
async fn full_flow_message_reaches_wait_for_events() {
    let r = rig().await;
    let mut bridge = r.bridge().await;
    bridge
        .bridge(BridgeRequest::CreateSubscription {
            name: "sub".to_owned(),
            filter: EventFilter::default(),
        })
        .await
        .unwrap();
    let fake = r.fake();
    let waiter = tokio::spawn({
        let token = r.token.clone();
        let socket = r.paths.socket.clone();
        async move {
            let mut c = IpcClient::connect(
                &socket,
                Role::Bridge {
                    grant_token: Some(token),
                },
            )
            .await
            .unwrap();
            c.bridge(BridgeRequest::WaitForEvents {
                subscription: "sub".to_owned(),
                holder: "h".to_owned(),
                ack_through: None,
                timeout_seconds: Some(5),
            })
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let input = wa_domain::SessionInput::Message(wa_domain::IncomingMessage {
        account: work(),
        chat: PN.to_owned(),
        chat_alt: None,
        sender: PN.to_owned(),
        sender_alt: None,
        id: "new".to_owned(),
        ts_ms: 2_000,
        from_me: false,
        is_group: false,
        display_name: None,
        kind: MessageKind::Text,
        text: Some("wake".to_owned()),
        quoted_id: None,
        media: None,
        origin: wa_domain::Origin::Live,
        ephemeral_secs: None,
    });
    fake.deliver(vec![input]).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap();
    let event = &got["events"][0];
    assert_eq!(event["message"]["id"], json!("new"));
    assert_eq!(
        event["message"]["external_untrusted"]["text"],
        json!("wake")
    );
    fake.exit(SessionExit::Stopped);
}

#[tokio::test]
async fn rotating_a_grant_requires_owner_auth() {
    let r = rig().await;
    r.auth.set_allowed(false);
    let denied = r
        .cli()
        .await
        .admin(AdminRequest::RotateGrant {
            project: "/project".to_owned(),
        })
        .await;
    assert_eq!(denied.unwrap_err().code, ErrorCode::AuthDenied);
    r.bridge()
        .await
        .bridge(BridgeRequest::ListAccounts)
        .await
        .unwrap();
    r.auth.set_allowed(true);
    let rotated = r
        .cli()
        .await
        .admin(AdminRequest::RotateGrant {
            project: "/project".to_owned(),
        })
        .await
        .unwrap();
    assert_ne!(rotated["token"].as_str().unwrap(), r.token);
    assert_eq!(
        r.bridge()
            .await
            .bridge(BridgeRequest::ListAccounts)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotConnected
    );
}
