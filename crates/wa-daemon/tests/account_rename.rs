//! Renaming an account, tested through the daemon socket: the owner renames
//! from the terminal with Touch ID, and a project connected to the account
//! keeps exactly its access under the new name.

use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use wa_daemon::{DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock};
use wa_domain::{
    AccountLabel, AccountStatus, ChatAlias, ChatRef, EventFilter, IncomingMessage, MessageKind,
    Origin, OutboxState, SendMode, SessionInput,
};
use wa_ipc::{AdminRequest, BridgeRequest, ErrorCode, IpcClient, IpcError, Role};
use wa_session::{FakeSession, FakeSessionFactory};
use wa_store::{Paths, Store};

/// Allowlisted on `work`.
const PEER: &str = "15551234567@s.whatsapp.net";
const KEYS: &[u8] = b"protocol keys";

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

fn work() -> AccountLabel {
    label("work")
}

fn sales() -> AccountLabel {
    label("sales")
}

fn other() -> AccountLabel {
    label("other")
}

fn spare() -> AccountLabel {
    label("spare")
}

fn chat(s: &str) -> ChatRef {
    ChatRef::parse(s).unwrap()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn message(account: AccountLabel, id: &str) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account,
        chat: PEER.to_owned(),
        chat_alt: None,
        sender: PEER.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        // Recent, so retention doesn't purge it when the daemon starts.
        ts_ms: now_ms(),
        from_me: false,
        is_group: false,
        display_name: None,
        kind: MessageKind::Text,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    })
}

struct Rig {
    _dir: tempfile::TempDir,
    paths: Paths,
    factory: Arc<FakeSessionFactory>,
    auth: Arc<FakeOwnerAuth>,
    token: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Rig {
    /// `work` is granted to the project with send access, sends in allowlist
    /// mode with `PEER` allowlisted, has the alias `lead` for `PEER`, a
    /// subscription, a held send, and keys on disk. `other` is linked but not
    /// granted. `spare` was never linked. Touch ID refuses until a test
    /// allows it.
    async fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wa")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::under(dir.path().join("h"));
        paths.ensure().unwrap();
        let mut s = Store::open(&paths.app_db).unwrap();
        for account in [work(), other()] {
            s.add_account(&account, None).unwrap();
            s.set_account_status(&account, &AccountStatus::Connected, 1)
                .unwrap();
        }
        s.add_account(&spare(), None).unwrap();
        let (grant, token) = s.create_grant("/project", &[work()], true).unwrap();
        s.create_subscription(
            &grant,
            "inbox",
            EventFilter {
                accounts: Some(vec![work()]),
                chats: None,
                senders: None,
                types: None,
            },
        )
        .unwrap();
        s.ingest_batch(&[message(work(), "m1"), message(other(), "o1")], now_ms())
            .unwrap();
        s.set_send_mode(&work(), SendMode::Allowlist).unwrap();
        s.allowlist_add(&work(), &chat(PEER)).unwrap();
        s.add_chat_alias(&work(), &ChatAlias::parse("lead").unwrap(), &chat(PEER), 1)
            .unwrap();
        s.outbox_create(&grant, &work(), PEER, "held", OutboxState::Pending, 1)
            .unwrap();
        drop(s);
        let keys = paths.protocol_db(&work());
        std::fs::create_dir_all(keys.parent().unwrap()).unwrap();
        std::fs::write(&keys, KEYS).unwrap();
        let factory = Arc::new(FakeSessionFactory::default());
        let auth = Arc::new(FakeOwnerAuth::deny());
        let deps = DaemonDeps {
            paths: paths.clone(),
            factory: factory.clone(),
            auth: auth.clone(),
            notifier: Arc::new(RecordingNotifier::default()),
            clock: Arc::new(SystemClock),
        };
        let server = tokio::spawn(DaemonServer::bind(deps).await.unwrap().serve());
        factory.session(&work()).wait_attached().await;
        Self {
            _dir: dir,
            paths,
            factory,
            auth,
            token,
            server,
        }
    }

    fn fake(&self, account: &AccountLabel) -> Arc<FakeSession> {
        self.factory.session(account)
    }

    async fn cli(&self) -> IpcClient {
        IpcClient::connect(&self.paths.socket, Role::Cli)
            .await
            .unwrap()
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

    async fn owner(&self, request: AdminRequest) -> Result<Value, IpcError> {
        self.cli().await.admin(request).await
    }

    async fn rename(&self, from: AccountLabel, to: &str) -> Result<Value, IpcError> {
        self.owner(AdminRequest::RenameAccount {
            from,
            to: to.to_owned(),
        })
        .await
    }

    async fn agent(&self, request: BridgeRequest) -> Result<Value, IpcError> {
        self.bridge().await.bridge(request).await
    }

    async fn send(&self, account: AccountLabel, to: &str) -> Result<Value, IpcError> {
        self.agent(BridgeRequest::SendMessage {
            account,
            chat: chat(to),
            text: "hi".to_owned(),
        })
        .await
    }

    /// Each event's account, and whether it carries a message.
    async fn read_inbox(&self) -> Vec<(String, bool)> {
        let batch = self
            .agent(BridgeRequest::GetEvents {
                subscription: "inbox".to_owned(),
                holder: "h".to_owned(),
                ack_through: None,
            })
            .await
            .unwrap();
        let events = batch["events"].as_array().unwrap();
        let ack = batch["latest_seq"].clone();
        if !events.is_empty() {
            self.agent(BridgeRequest::GetEvents {
                subscription: "inbox".to_owned(),
                holder: "h".to_owned(),
                ack_through: Some(serde_json::from_value(ack).unwrap()),
            })
            .await
            .unwrap();
        }
        events
            .iter()
            .map(|event| {
                (
                    event["account"].as_str().unwrap().to_owned(),
                    !event["message"].is_null(),
                )
            })
            .collect()
    }

    /// Labels from the owner's status, in order.
    async fn labels(&self) -> Vec<String> {
        self.owner(AdminRequest::Status).await.unwrap()["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["label"].as_str().unwrap().to_owned())
            .collect()
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.paths.app_db).unwrap()
    }

    fn renames_audited(&self) -> Vec<(String, String)> {
        self.db()
            .prepare(
                "SELECT action, account FROM audit_log
                 WHERE action LIKE 'account.rename%' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

fn assert_refused(result: Result<Value, IpcError>, code: ErrorCode, says: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.code, code, "{error:?}");
    assert!(error.message.contains(says), "{}", error.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_without_touch_id_changes_nothing() {
    let rig = Rig::start().await;
    assert_refused(
        rig.rename(work(), "sales").await,
        ErrorCode::AuthDenied,
        "denied",
    );
    let reasons = rig.auth.reasons();
    assert_eq!(reasons.len(), 1);
    assert!(reasons[0].contains("work") && reasons[0].contains("sales"));
    assert_eq!(rig.labels().await, ["other", "spare", "work"]);
    assert_eq!(std::fs::read(rig.paths.protocol_db(&work())).unwrap(), KEYS);
    assert!(!rig.paths.accounts.join("sales").exists());
    assert!(rig.renames_audited().is_empty());
    // The session was never stopped, and the project still sees `work`.
    assert_eq!(rig.fake(&work()).runs(), 1);
    assert_eq!(rig.fake(&sales()).runs(), 0);
    let accounts = rig.agent(BridgeRequest::ListAccounts).await.unwrap();
    assert_eq!(accounts[0]["label"], "work");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_moves_everything_and_the_project_follows() {
    let rig = Rig::start().await;
    rig.auth.set_allowed(true);
    let renamed = rig.rename(work(), " sales ").await.unwrap();
    assert_eq!(renamed["from"], "work");
    assert_eq!(renamed["to"], "sales");
    assert_eq!(rig.labels().await, ["other", "sales", "spare"]);

    // The keys moved with the account.
    assert_eq!(
        std::fs::read(rig.paths.protocol_db(&sales())).unwrap(),
        KEYS
    );
    assert!(!rig.paths.accounts.join("work").exists());

    // The old session stopped and a new one runs under the new label.
    let fresh = rig.fake(&sales());
    fresh.wait_attached().await;
    assert_eq!(fresh.runs(), 1);
    assert_eq!(rig.fake(&work()).runs(), 1);
    assert_eq!(rig.fake(&work()).logouts(), 0);

    // The project's grant names `sales` and nothing more.
    let accounts = rig.agent(BridgeRequest::ListAccounts).await.unwrap();
    let accounts: Vec<&str> = accounts
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["label"].as_str().unwrap())
        .collect();
    assert_eq!(accounts, ["sales"]);
    let page = rig
        .agent(BridgeRequest::GetMessages {
            account: sales(),
            chat: chat(PEER),
            limit: None,
            cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    for account in [work(), other()] {
        let read = rig
            .agent(BridgeRequest::GetMessages {
                account,
                chat: chat(PEER),
                limit: None,
                cursor: None,
            })
            .await;
        assert_eq!(read.unwrap_err().code, ErrorCode::AccountNotGranted);
    }

    // The event stored before the rename arrives under the new name, and so
    // does a message the new session delivers.
    // Status changes from the restart come along too; all of it is `sales`.
    let only_sales = |events: Vec<(String, bool)>| {
        assert!(events.iter().any(|(_, message)| *message), "{events:?}");
        assert!(events.iter().all(|(a, _)| a == "sales"), "{events:?}");
    };
    only_sales(rig.read_inbox().await);
    fresh.deliver(vec![message(sales(), "m2")]).await.unwrap();
    only_sales(rig.read_inbox().await);

    // Allowlist and alias followed: sending to `lead` reaches the new session.
    let sent = rig.send(sales(), "lead").await.unwrap();
    assert_eq!(sent["state"], "sent");
    assert_eq!(fresh.sent().len(), 1);
    assert_eq!(fresh.sent()[0].0, PEER);
    assert_eq!(
        rig.send(other(), PEER).await.unwrap_err().code,
        ErrorCode::AccountNotGranted
    );
    let aliases = rig
        .owner(AdminRequest::AliasList {
            account: Some(sales()),
        })
        .await
        .unwrap();
    assert_eq!(aliases[0]["alias"], "lead");

    // The held send waits under the new name.
    let held = rig.owner(AdminRequest::OutboxList).await.unwrap();
    assert_eq!(held[0]["account"], "sales");

    assert_eq!(
        rig.renames_audited(),
        [
            ("account.rename.from".to_owned(), "work".to_owned()),
            ("account.rename.to".to_owned(), "sales".to_owned()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_keeps_the_send_limits() {
    let rig = Rig::start().await;
    rig.send(work(), PEER).await.unwrap();
    rig.auth.set_allowed(true);
    rig.rename(work(), "sales").await.unwrap();
    rig.fake(&sales()).wait_attached().await;
    // The new label inherits the 5-second gap since the last send.
    let error = rig.send(sales(), PEER).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited, "{error:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_refuses_bad_names_before_asking() {
    let rig = Rig::start().await;
    rig.auth.set_allowed(true);
    assert_refused(
        rig.rename(work(), "other").await,
        ErrorCode::Invalid,
        "already exists",
    );
    assert_refused(
        rig.rename(work(), "Sales Team").await,
        ErrorCode::Invalid,
        "lowercase",
    );
    assert_refused(
        rig.rename(work(), "").await,
        ErrorCode::Invalid,
        "lowercase",
    );
    assert_refused(
        rig.rename(work(), "work").await,
        ErrorCode::Invalid,
        "already called",
    );
    assert_refused(
        rig.rename(label("ghost"), "sales").await,
        ErrorCode::NotFound,
        "no account named ghost",
    );
    std::fs::create_dir_all(rig.paths.accounts.join("stale")).unwrap();
    assert_refused(
        rig.rename(work(), "stale").await,
        ErrorCode::Invalid,
        "folder named stale",
    );
    assert_eq!(rig.auth.calls(), 0);
    assert_eq!(rig.labels().await, ["other", "spare", "work"]);
    assert!(rig.renames_audited().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_is_refused_while_linking() {
    let rig = Rig::start().await;
    rig.auth.set_allowed(true);
    let mut login = rig.cli().await;
    let linking = tokio::spawn(async move {
        let _ = login
            .admin_stream(
                AdminRequest::Login {
                    label: spare(),
                    use_phone: false,
                },
                |_| {},
            )
            .await;
    });
    rig.fake(&spare()).wait_attached().await;
    assert_refused(
        rig.rename(spare(), "backup").await,
        ErrorCode::Invalid,
        "being linked",
    );
    assert_eq!(rig.auth.calls(), 0);
    linking.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_an_unlinked_account_leaves_it_stopped() {
    let rig = Rig::start().await;
    rig.auth.set_allowed(true);
    rig.rename(spare(), "backup").await.unwrap();
    assert_eq!(rig.labels().await, ["backup", "other", "work"]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.fake(&label("backup")).runs(), 0);
    assert_eq!(rig.fake(&spare()).runs(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_rename_an_account() {
    let rig = Rig::start().await;
    rig.auth.set_allowed(true);
    let refused = rig
        .bridge()
        .await
        .admin(AdminRequest::RenameAccount {
            from: work(),
            to: "sales".to_owned(),
        })
        .await;
    assert_refused(refused, ErrorCode::Forbidden, "cannot make that request");
    assert_eq!(rig.auth.calls(), 0);
    assert_eq!(rig.labels().await, ["other", "spare", "work"]);
}
