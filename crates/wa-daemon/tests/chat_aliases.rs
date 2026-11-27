//! Chat aliases, tested through the daemon socket: the owner names chats from
//! the terminal, and agents can pass `alias` or `account/alias` as a chat.

use rusqlite::types::ValueRef;
use serde_json::Value;
use std::sync::Arc;
use wa_daemon::{DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock};
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, EventFilter, IncomingMessage, MediaMeta, MessageKind,
    Mutation, Origin, SendMode, SessionInput,
};
use wa_ipc::{AdminRequest, BridgeRequest, ErrorCode, IpcClient, IpcError, Role};
use wa_session::{FakeSession, FakeSessionFactory};
use wa_store::{Paths, Store};

/// Allowlisted on `work`.
const PEER: &str = "15551234567@s.whatsapp.net";
/// Not allowlisted.
const GROUP: &str = "120363000000@g.us";
/// A person first seen only under their LID.
const LID: &str = "99887766554433@lid";
const LID_PHONE: &str = "15557654321@s.whatsapp.net";
const SECRET_NAME: &str = "secret-contact-name";
const SECRET_GROUP: &str = "secret-group-name";

fn label(s: &str) -> AccountLabel {
    AccountLabel::parse(s).unwrap()
}

fn work() -> AccountLabel {
    label("work")
}

fn other() -> AccountLabel {
    label("other")
}

fn chat(s: &str) -> ChatRef {
    ChatRef::parse(s).unwrap()
}

fn seed(account: AccountLabel, chat: &str, sender: &str, id: &str) -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account,
        chat: chat.to_owned(),
        chat_alt: None,
        sender: sender.to_owned(),
        sender_alt: None,
        id: id.to_owned(),
        ts_ms: 1,
        from_me: false,
        is_group: chat.ends_with("@g.us"),
        display_name: Some(SECRET_NAME.to_owned()),
        kind: MessageKind::Text,
        text: Some("hello".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::History,
        ephemeral_secs: None,
    })
}

/// Action, account, chat hash, and text hash.
type AuditRow = (String, Option<String>, Option<String>, Option<String>);

/// A received photo in the `PEER` chat on `work`.
fn photo() -> SessionInput {
    let SessionInput::Message(mut message) = seed(work(), PEER, PEER, "photo") else {
        unreachable!()
    };
    message.kind = MessageKind::Image;
    message.text = None;
    message.media = Some(MediaMeta {
        mime: "image/jpeg".to_owned(),
        size: 3,
        media_ref: vec![1],
    });
    SessionInput::Message(message)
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
    /// `work` is granted to the project and `other` is not. `work` sends in
    /// allowlist mode with only `PEER` allowlisted. Touch ID always refuses,
    /// so any alias request that asked for it would fail.
    async fn start() -> Self {
        Self::start_with(FakeOwnerAuth::deny()).await
    }

    async fn start_with(auth: FakeOwnerAuth) -> Self {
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
        let batch = [
            seed(work(), PEER, PEER, "p1"),
            photo(),
            seed(work(), GROUP, PEER, "g1"),
            SessionInput::Mutation(Mutation::ChatName {
                account: work(),
                chat: GROUP.to_owned(),
                name: SECRET_GROUP.to_owned(),
            }),
            seed(work(), LID, LID, "l1"),
            seed(other(), PEER, PEER, "o1"),
        ];
        s.ingest_batch(&batch, 1).unwrap();
        s.set_send_mode(&work(), SendMode::Allowlist).unwrap();
        s.allowlist_add(&work(), &chat(PEER)).unwrap();
        let (_, token) = s.create_grant("/project", &[work()], true).unwrap();
        drop(s);
        let factory = Arc::new(FakeSessionFactory::default());
        let auth = Arc::new(auth);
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

    fn fake(&self) -> Arc<FakeSession> {
        self.factory.session(&work())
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

    async fn add(
        &self,
        account: AccountLabel,
        alias: &str,
        target: &str,
    ) -> Result<Value, IpcError> {
        self.owner(AdminRequest::AliasAdd {
            account,
            alias: alias.to_owned(),
            chat: chat(target),
        })
        .await
    }

    async fn rename(&self, account: AccountLabel, from: &str, to: &str) -> Result<Value, IpcError> {
        self.owner(AdminRequest::AliasRename {
            account,
            alias: from.to_owned(),
            new_alias: to.to_owned(),
        })
        .await
    }

    async fn remove(&self, account: AccountLabel, alias: &str) -> Result<Value, IpcError> {
        self.owner(AdminRequest::AliasRemove {
            account,
            alias: alias.to_owned(),
        })
        .await
    }

    /// `account/alias -> chat` for every alias, or one account's.
    async fn list(&self, account: Option<AccountLabel>) -> Vec<String> {
        self.owner(AdminRequest::AliasList { account })
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                format!(
                    "{}/{} -> {}",
                    row["account"].as_str().unwrap(),
                    row["alias"].as_str().unwrap(),
                    row["chat"].as_str().unwrap()
                )
            })
            .collect()
    }

    async fn send(&self, account: AccountLabel, to: &str) -> Result<Value, IpcError> {
        self.bridge()
            .await
            .bridge(BridgeRequest::SendMessage {
                account,
                chat: chat(to),
                text: "hi".to_owned(),
            })
            .await
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.paths.app_db).unwrap()
    }

    /// Every send-policy row, in a stable order.
    fn policies(&self) -> Vec<(String, String, String, String)> {
        self.db()
            .prepare("SELECT account, kind, entry, value FROM policies ORDER BY 1, 2, 3")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn audit_rows(&self) -> Vec<AuditRow> {
        self.db()
            .prepare(
                "SELECT action, account, chat_hash, text_hash FROM audit_log
                 WHERE action LIKE 'alias.%' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_adds_lists_renames_and_removes_aliases() {
    let rig = Rig::start().await;
    let added = rig.add(work(), "team", GROUP).await.unwrap();
    assert_eq!(added["account"], "work");
    assert_eq!(added["alias"], "team");
    assert_eq!(added["chat"], GROUP);
    assert_eq!(added["is_group"], true);
    assert_eq!(added["external_untrusted"]["chat_name"], SECRET_GROUP);
    rig.add(work(), "lead", "+1 555 123 4567").await.unwrap();
    rig.add(other(), "inbox", PEER).await.unwrap();

    assert_eq!(
        rig.list(None).await,
        [
            format!("other/inbox -> {PEER}"),
            format!("work/lead -> {PEER}"),
            format!("work/team -> {GROUP}"),
        ]
    );
    assert_eq!(
        rig.list(Some(other())).await,
        [format!("other/inbox -> {PEER}")]
    );

    let renamed = rig.rename(work(), "lead", "lead-ravi").await.unwrap();
    assert_eq!(renamed["alias"], "lead-ravi");
    assert_eq!(renamed["chat"], PEER);
    assert_eq!(rig.remove(work(), "team").await.unwrap()["removed"], true);
    assert_eq!(
        rig.list(Some(work())).await,
        [format!("work/lead-ravi -> {PEER}")]
    );

    // None of it asked for Touch ID, which refuses in this rig.
    assert_eq!(rig.auth.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_aliases_are_refused_with_clear_errors() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    rig.add(work(), "team", GROUP).await.unwrap();

    let taken = rig.add(work(), "lead", LID).await.unwrap_err();
    assert_eq!(taken.code, ErrorCode::Invalid);
    assert!(
        taken.message.contains("already in use"),
        "{}",
        taken.message
    );

    let second = rig.add(work(), "ravi", PEER).await.unwrap_err();
    assert_eq!(second.code, ErrorCode::Invalid);
    assert!(
        second.message.contains("already has an alias"),
        "{}",
        second.message
    );

    let unseen = rig
        .add(work(), "stranger", "15559990000")
        .await
        .unwrap_err();
    assert_eq!(unseen.code, ErrorCode::Invalid);
    assert!(
        unseen.message.contains("already seen"),
        "{}",
        unseen.message
    );

    for bad in [
        "Lead",
        "1lead",
        "-lead",
        "lead_ravi",
        "lead ravi",
        "",
        &"a".repeat(33),
    ] {
        let refused = rig.add(work(), bad, LID).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Invalid, "{bad:?}");
        assert!(refused.message.contains("lowercase"), "{}", refused.message);
    }

    let onto_alias = rig.add(work(), "again", "lead").await.unwrap_err();
    assert_eq!(onto_alias.code, ErrorCode::Invalid);

    let clash = rig.rename(work(), "lead", "team").await.unwrap_err();
    assert_eq!(clash.code, ErrorCode::Invalid);
    let bad_rename = rig.rename(work(), "lead", "Team").await.unwrap_err();
    assert_eq!(bad_rename.code, ErrorCode::Invalid);
    assert_eq!(
        rig.rename(work(), "nobody", "x").await.unwrap_err().code,
        ErrorCode::UnknownAlias
    );
    assert_eq!(
        rig.remove(work(), "nobody").await.unwrap_err().code,
        ErrorCode::UnknownAlias
    );
    assert_eq!(
        rig.add(label("ghost"), "lead", PEER)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    assert_eq!(
        rig.list(Some(work())).await,
        [
            format!("work/lead -> {PEER}"),
            format!("work/team -> {GROUP}")
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_name_can_exist_on_two_accounts() {
    let rig = Rig::start().await;
    rig.add(work(), "inbox", GROUP).await.unwrap();
    rig.add(other(), "inbox", PEER).await.unwrap();
    assert_eq!(
        rig.list(None).await,
        [
            format!("other/inbox -> {PEER}"),
            format!("work/inbox -> {GROUP}")
        ]
    );
    // `work/inbox` is the group, not `other`'s chat with the same name.
    let held = rig.send(work(), "inbox").await.unwrap();
    assert_eq!(held["state"], "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alias_survives_a_phone_number_and_lid_merge() {
    let rig = Rig::start().await;
    let added = rig.add(work(), "new-lead", LID).await.unwrap();
    assert_eq!(added["chat"], LID);

    rig.fake().learn_identity(LID_PHONE, LID).await;
    assert_eq!(
        rig.list(Some(work())).await,
        [format!("work/new-lead -> {LID_PHONE}")]
    );

    // Reads and sends through the alias reach the merged chat.
    let page = rig
        .bridge()
        .await
        .bridge(BridgeRequest::GetMessages {
            account: work(),
            chat: chat("new-lead"),
            limit: None,
            cursor: None,
        })
        .await
        .unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let held = rig.send(work(), "new-lead").await.unwrap();
    assert_eq!(held["state"], "pending");

    // The chat still has one alias, so naming it again is refused.
    let again = rig.add(work(), "second", LID).await.unwrap_err();
    assert!(
        again.message.contains("already has an alias"),
        "{}",
        again.message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alias_changes_leave_send_mode_and_allowlist_alone() {
    let rig = Rig::start().await;
    let before = rig.policies();
    assert!(!before.is_empty());

    rig.add(work(), "team", GROUP).await.unwrap();
    rig.add(work(), "lead", PEER).await.unwrap();
    assert_eq!(rig.policies(), before);
    rig.rename(work(), "team", "vip-group").await.unwrap();
    rig.rename(work(), "lead", "lead-ravi").await.unwrap();
    assert_eq!(rig.policies(), before);
    rig.remove(work(), "vip-group").await.unwrap();
    rig.remove(work(), "lead-ravi").await.unwrap();
    assert_eq!(rig.policies(), before);

    // Naming the group did not let agents message it without approval.
    rig.add(work(), "team", GROUP).await.unwrap();
    assert_eq!(rig.send(work(), "team").await.unwrap()["state"], "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_through_an_alias_follows_the_allowlist() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    rig.add(work(), "team", GROUP).await.unwrap();

    let held = rig.send(work(), "team").await.unwrap();
    assert_eq!(held["state"], "pending");
    assert!(rig.fake().sent().is_empty());

    // One send per chat here: a second within seconds hits the per-chat limit.
    let sent = rig.send(work(), "work/lead").await.unwrap();
    assert_eq!(sent["state"], "sent");
    let to: Vec<String> = rig.fake().sent().into_iter().map(|(jid, _)| jid).collect();
    assert_eq!(to, [PEER]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_alias_is_unknown_alias() {
    let rig = Rig::start().await;
    let missing = rig.send(work(), "nobody").await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::UnknownAlias);
    let read = rig
        .bridge()
        .await
        .bridge(BridgeRequest::GetMessages {
            account: work(),
            chat: chat("work/nobody"),
            limit: None,
            cursor: None,
        })
        .await
        .unwrap_err();
    assert_eq!(read.code, ErrorCode::UnknownAlias);
    assert!(rig.fake().sent().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alias_outside_the_grant_fails_like_any_other_account() {
    let rig = Rig::start().await;
    rig.add(other(), "inbox", PEER).await.unwrap();

    // The same error whether the alias exists, doesn't, or no alias is used.
    let plain = rig.send(other(), PEER).await.unwrap_err();
    assert_eq!(plain.code, ErrorCode::AccountNotGranted);
    for (account, to) in [
        (work(), "other/inbox"),
        (work(), "other/nobody"),
        (other(), "inbox"),
        (other(), "nobody"),
        (work(), "ghost/inbox"),
    ] {
        assert_eq!(rig.send(account, to).await.unwrap_err(), plain, "{to}");
    }

    let read = |chat_ref: &'static str, account: AccountLabel| {
        let rig = &rig;
        async move {
            rig.bridge()
                .await
                .bridge(BridgeRequest::GetMessages {
                    account,
                    chat: chat(chat_ref),
                    limit: None,
                    cursor: None,
                })
                .await
                .unwrap_err()
        }
    };
    let plain_read = read(PEER, other()).await;
    assert_eq!(plain_read.code, ErrorCode::AccountNotGranted);
    assert_eq!(read("other/inbox", work()).await, plain_read);
    assert_eq!(read("other/nobody", work()).await, plain_read);
    assert!(rig.fake().sent().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_filters_store_the_chat_an_alias_names() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    let mut bridge = rig.bridge().await;
    let created = bridge
        .bridge(BridgeRequest::CreateSubscription {
            name: "leads".to_owned(),
            filter: EventFilter {
                chats: Some(vec![chat("lead")]),
                ..EventFilter::default()
            },
        })
        .await
        .unwrap();
    assert_eq!(created["filter"]["chats"][0], PEER);

    let unknown = bridge
        .bridge(BridgeRequest::CreateSubscription {
            name: "ghosts".to_owned(),
            filter: EventFilter {
                chats: Some(vec![chat("nobody")]),
                ..EventFilter::default()
            },
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::UnknownAlias);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alias_changes_are_audited_without_names_or_ids() {
    let rig = Rig::start().await;
    rig.add(work(), "team-secret", GROUP).await.unwrap();
    rig.rename(work(), "team-secret", "vip-secret")
        .await
        .unwrap();
    rig.remove(work(), "vip-secret").await.unwrap();
    let _ = rig.add(work(), "Bad", GROUP).await;

    let rows = rig.audit_rows();
    let actions: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(actions, ["alias.add", "alias.rename", "alias.remove"]);
    for (_, account, chat_hash, text_hash) in &rows {
        assert_eq!(account.as_deref(), Some("work"));
        assert!(chat_hash.as_ref().is_some_and(|h| h.len() == 64));
        assert_eq!(text_hash, &None);
    }
    let dump: String = rig
        .db()
        .prepare("SELECT * FROM audit_log")
        .unwrap()
        .query_map([], |r| {
            Ok((0..8)
                .map(|i| match r.get_ref(i).unwrap() {
                    ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    ValueRef::Integer(n) => n.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|"))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    // The dump is readable text, so a leak would show up.
    assert!(dump.contains("alias.rename|work"), "{dump}");
    for leak in ["secret", "120363000000", SECRET_GROUP, SECRET_NAME] {
        assert!(!dump.contains(leak), "{leak} leaked: {dump}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_cannot_manage_aliases() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    for request in [
        AdminRequest::AliasAdd {
            account: work(),
            alias: "team".to_owned(),
            chat: chat(GROUP),
        },
        AdminRequest::AliasRename {
            account: work(),
            alias: "lead".to_owned(),
            new_alias: "team".to_owned(),
        },
        AdminRequest::AliasRemove {
            account: work(),
            alias: "lead".to_owned(),
        },
        AdminRequest::AliasList { account: None },
    ] {
        let refused = rig.bridge().await.admin(request).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Forbidden);
    }
    assert_eq!(rig.list(None).await, [format!("work/lead -> {PEER}")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_contact_and_media_resolve_an_alias() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    let mut bridge = rig.bridge().await;

    let found = bridge
        .bridge(BridgeRequest::SearchMessages {
            query: "hello".to_owned(),
            account: None,
            chat: Some(chat("lead")),
            limit: None,
        })
        .await
        .unwrap();
    let found = found.as_array().unwrap();
    assert!(!found.is_empty());
    assert!(
        found.iter().all(|message| message["chat"] == PEER),
        "{found:?}"
    );
    let outside = bridge
        .bridge(BridgeRequest::SearchMessages {
            query: "hello".to_owned(),
            account: None,
            chat: Some(chat("other/inbox")),
            limit: None,
        })
        .await
        .unwrap_err();
    assert_eq!(outside.code, ErrorCode::AccountNotGranted);

    let contact = bridge
        .bridge(BridgeRequest::GetContact {
            account: work(),
            contact: chat("work/lead"),
        })
        .await
        .unwrap();
    assert_eq!(contact["jid"], PEER);

    rig.fake().script_media(vec![1, 2, 3]);
    let media = bridge
        .bridge(BridgeRequest::DownloadMedia {
            account: work(),
            chat: chat("lead"),
            message_id: "photo".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(media["mime"], "image/jpeg");
    assert_eq!(rig.fake().downloads(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_allowlist_stores_the_chat_an_alias_names() {
    let rig = Rig::start_with(FakeOwnerAuth::allow()).await;
    rig.add(work(), "team", GROUP).await.unwrap();
    let before = rig.policies();

    rig.owner(AdminRequest::AllowlistAdd {
        account: work(),
        chat: chat("team"),
    })
    .await
    .unwrap();
    let entries: Vec<String> = rig
        .policies()
        .into_iter()
        .filter(|(_, kind, ..)| kind == "allow")
        .map(|(_, _, entry, _)| entry)
        .collect();
    assert!(entries.contains(&GROUP.to_owned()), "{entries:?}");
    assert!(!entries.iter().any(|entry| entry.contains("team")));
    assert_eq!(rig.send(work(), "team").await.unwrap()["state"], "sent");

    // Removing the alias leaves the allowlist entry; removing the entry
    // through the alias restores the original policy.
    rig.remove(work(), "team").await.unwrap();
    rig.add(work(), "team", GROUP).await.unwrap();
    let removed = rig
        .owner(AdminRequest::AllowlistRemove {
            account: work(),
            chat: chat("work/team"),
        })
        .await
        .unwrap();
    assert_eq!(removed["removed"], true);
    assert_eq!(rig.policies(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_alias_is_refused_before_touch_id() {
    let rig = Rig::start().await;
    let refused = rig
        .owner(AdminRequest::AllowlistAdd {
            account: work(),
            chat: chat("nobody"),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::UnknownAlias);
    assert_eq!(rig.auth.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_subscription_filter_resolves_aliases() {
    let rig = Rig::start().await;
    rig.add(work(), "lead", PEER).await.unwrap();
    let created = rig
        .owner(AdminRequest::SubscriptionAdd {
            project: "/project".to_owned(),
            name: "leads".to_owned(),
            filter: EventFilter {
                senders: Some(vec![chat("work/lead")]),
                ..EventFilter::default()
            },
        })
        .await
        .unwrap();
    assert_eq!(created["filter"]["senders"][0], PEER);
}
