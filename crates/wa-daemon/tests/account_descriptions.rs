//! Account descriptions, tested through the daemon socket: the owner sets
//! them from the terminal, agents read them in `list_accounts`.

use serde_json::Value;
use std::sync::Arc;
use wa_daemon::{DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock};
use wa_domain::{AccountLabel, AccountStatus};
use wa_ipc::{AdminRequest, BridgeRequest, ErrorCode, IpcClient, IpcError, Role};
use wa_session::FakeSessionFactory;
use wa_store::{Paths, Store};

const SALES: &str = "Inbound leads from Instagram ads";

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn other() -> AccountLabel {
    AccountLabel::parse("other").unwrap()
}

struct Rig {
    _dir: tempfile::TempDir,
    paths: Paths,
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
    /// `work` is granted to the project, `other` is not. Touch ID always
    /// refuses, so any request that asks for it fails.
    async fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wa")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::under(dir.path().join("h"));
        paths.ensure().unwrap();
        let mut s = Store::open(&paths.app_db).unwrap();
        for label in [work(), other()] {
            s.add_account(&label, None).unwrap();
            s.set_account_status(&label, &AccountStatus::Connected, 1)
                .unwrap();
        }
        let (_, token) = s.create_grant("/project", &[work()], true).unwrap();
        drop(s);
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
            auth,
            token,
            server,
        }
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

    async fn describe(
        &self,
        label: AccountLabel,
        description: Option<&str>,
    ) -> Result<Value, IpcError> {
        self.cli()
            .await
            .admin(AdminRequest::SetDescription {
                label,
                description: description.map(str::to_owned),
            })
            .await
    }

    /// The description `plugboard status` sees for an account.
    async fn owner_sees(&self, label: &str) -> Value {
        let status = self.cli().await.admin(AdminRequest::Status).await.unwrap();
        status["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["label"] == label)
            .unwrap()["description"]
            .clone()
    }

    /// What an agent's `list_accounts` returns.
    async fn agent_sees(&self) -> Value {
        self.bridge()
            .await
            .bridge(BridgeRequest::ListAccounts)
            .await
            .unwrap()
    }

    fn audit_rows(&self) -> Vec<(String, Option<String>, Option<String>, String)> {
        let conn = rusqlite::Connection::open(&self.paths.app_db).unwrap();
        conn.prepare("SELECT action, account, text_hash, outcome FROM audit_log ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_sets_changes_and_clears_a_description() {
    let rig = Rig::start().await;
    assert_eq!(rig.owner_sees("work").await, Value::Null);

    let updated = rig.describe(work(), Some(SALES)).await.unwrap();
    assert_eq!(updated["label"], "work");
    assert_eq!(updated["description"], SALES);
    assert_eq!(rig.owner_sees("work").await, SALES);

    rig.describe(work(), Some("  Support line 2  "))
        .await
        .unwrap();
    assert_eq!(rig.owner_sees("work").await, "Support line 2");

    rig.describe(work(), None).await.unwrap();
    assert_eq!(rig.owner_sees("work").await, Value::Null);

    rig.describe(work(), Some(SALES)).await.unwrap();
    rig.describe(work(), Some("   ")).await.unwrap();
    assert_eq!(rig.owner_sees("work").await, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn describing_needs_no_touch_id() {
    let rig = Rig::start().await;
    rig.describe(work(), Some(SALES)).await.unwrap();
    assert_eq!(rig.auth.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_281_character_description_is_refused_and_280_fits() {
    let rig = Rig::start().await;
    rig.describe(work(), Some(SALES)).await.unwrap();

    let refused = rig
        .describe(work(), Some(&"a".repeat(281)))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Invalid);
    assert!(refused.message.contains("280"), "{}", refused.message);
    assert_eq!(rig.owner_sees("work").await, SALES);

    // Characters, not bytes: 280 accented letters are 560 bytes.
    let longest = "\u{e9}".repeat(280);
    rig.describe(work(), Some(&longest)).await.unwrap();
    assert_eq!(rig.owner_sees("work").await, longest.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn line_breaks_and_control_characters_are_refused() {
    let rig = Rig::start().await;
    for bad in [
        "line one\nline two",
        "tab\there",
        "bell\u{7}",
        "escape\u{1b}[2J",
        "flip\u{202e}text",
    ] {
        let refused = rig.describe(work(), Some(bad)).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Invalid, "{bad:?}");
    }
    assert_eq!(rig.owner_sees("work").await, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_account_is_not_found() {
    let rig = Rig::start().await;
    let missing = AccountLabel::parse("missing").unwrap();
    let refused = rig.describe(missing, Some(SALES)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_see_descriptions_of_granted_accounts_only() {
    let rig = Rig::start().await;
    rig.describe(work(), Some(SALES)).await.unwrap();
    rig.describe(other(), Some("Private family number"))
        .await
        .unwrap();

    let accounts = rig.agent_sees().await;
    let accounts = accounts.as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["label"], "work");
    assert_eq!(accounts[0]["description"], SALES);
    assert!(accounts[0].get("external_untrusted").is_none());
    assert!(
        !Value::Array(accounts.clone())
            .to_string()
            .contains("family")
    );

    rig.describe(work(), None).await.unwrap();
    assert_eq!(rig.agent_sees().await[0]["description"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_cannot_change_a_description() {
    let rig = Rig::start().await;
    let refused = rig
        .bridge()
        .await
        .admin(AdminRequest::SetDescription {
            label: work(),
            description: Some("Changed by an agent".to_owned()),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Forbidden);
    assert_eq!(rig.owner_sees("work").await, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn description_changes_are_audited_without_their_text() {
    let rig = Rig::start().await;
    rig.describe(work(), Some(SALES)).await.unwrap();
    rig.describe(work(), None).await.unwrap();
    let _ = rig.describe(work(), Some(&"a".repeat(281))).await;

    let describes: Vec<_> = rig
        .audit_rows()
        .into_iter()
        .filter(|(action, ..)| action == "account.describe")
        .collect();
    assert_eq!(describes.len(), 2, "{describes:?}");
    for (_, account, text_hash, outcome) in &describes {
        assert_eq!(account.as_deref(), Some("work"));
        assert_eq!(text_hash, &None);
        assert_eq!(outcome, "ok");
    }
    let dump = format!("{:?}", rig.audit_rows());
    assert!(!dump.contains("Instagram"), "{dump}");
}
