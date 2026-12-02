use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use wa_daemon::{DaemonDeps, DaemonServer, FakeOwnerAuth, RecordingNotifier, SystemClock};
use wa_domain::{AccountLabel, AccountStatus, IncomingMessage, MessageKind, Origin, SessionInput};
use wa_ipc::{AdminRequest, BridgeRequest, IpcClient, Role};
use wa_mcp::cli::{
    AGENT_LABEL, DoctorFacts, InstallEnv, KNOWN_LIMITS, RecordingRunner, allowlist_warning,
    channel_command, connect_command, connect_warning, doctor_report, file_subscriber, install,
    install_with, plist, print_snippet, render_status, render_status_at, sanitize, uninstall,
};
use wa_session::FakeSessionFactory;
use wa_store::{Paths, Store};

fn env(dir: &tempfile::TempDir) -> InstallEnv {
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let exe = dir.path().join("built-plugboard");
    std::fs::write(&exe, b"binary").unwrap();
    let paths = Paths::under(dir.path().join("data"));
    paths.ensure().unwrap();
    InstallEnv {
        home,
        uid: 501,
        exe,
        paths,
    }
}

fn commands(runner: &RecordingRunner, program: &str) -> Vec<Vec<String>> {
    runner
        .calls()
        .into_iter()
        .filter(|c| c[0] == program)
        .collect()
}

#[test]
fn plist_uses_label_runatload_keepalive_and_absolute_binary() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let text = plist(&e);
    assert!(text.contains("<string>local.plugboard.daemon</string>"));
    assert!(text.contains("<key>RunAtLoad</key><true/>"));
    assert!(text.contains("<key>KeepAlive</key><true/>"));
    assert!(text.contains(&format!("<string>{}</string>", e.binary().display())));
    assert!(e.binary().is_absolute());
    assert!(text.contains("<string>daemon</string>"));
}

#[test]
fn plist_escapes_xml_in_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = env(&dir);
    e.home = PathBuf::from("/Users/a&b");
    assert!(plist(&e).contains("/Users/a&amp;b/.local/bin/plugboard"));
}

#[test]
fn install_is_idempotent_and_registers_no_mcp_server() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let runner = RecordingRunner::default();
    install(&runner, &e).unwrap();
    install(&runner, &e).unwrap();
    assert_eq!(std::fs::read(e.binary()).unwrap(), b"binary");
    assert!(e.plist_path().exists());
    assert!(commands(&runner, "claude").is_empty());
    let launchctl = commands(&runner, "launchctl");
    assert_eq!(launchctl.iter().filter(|c| c[1] == "bootstrap").count(), 1);
    assert_eq!(launchctl.iter().filter(|c| c[1] == "kickstart").count(), 1);
}

#[test]
fn install_waits_until_a_slow_daemon_answers() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let runner = RecordingRunner::default();
    runner.start_slowly(3);

    let text = install(&runner, &e).unwrap().join("\n");

    assert_eq!(runner.connect_checks(), 4);
    assert!(text.contains("The daemon is running"), "{text}");
}

#[test]
fn install_says_so_when_the_daemon_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let runner = RecordingRunner::default();
    runner.start_slowly(usize::MAX);

    let text = install(&runner, &e).unwrap().join("\n");

    assert!(!text.contains("The daemon is running"), "{text}");
    assert!(text.contains("plugboard status"), "{text}");
}

#[test]
fn first_install_states_the_known_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let runner = RecordingRunner::default();
    let text = install(&runner, &e).unwrap().join("\n");
    let lower = text.to_lowercase();
    assert!(lower.contains("unofficial"), "{text}");
    assert!(lower.contains("ban"), "{text}");
    assert!(lower.contains("spare number"), "{text}");
    assert!(text.contains("macOS only"), "{text}");
    assert!(
        lower.contains("shell access is outside the boundary"),
        "{text}"
    );
    assert!(text.contains("README"), "{text}");
    for line in KNOWN_LIMITS {
        assert!(text.contains(line), "missing {line:?}");
    }
    // The next steps still end the output.
    assert!(text.trim_end().ends_with("inside a project."), "{text}");
}

#[test]
fn reinstall_does_not_repeat_the_known_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let runner = RecordingRunner::default();
    install(&runner, &e).unwrap();
    let again = install(&runner, &e).unwrap().join("\n");
    assert!(!again.contains(KNOWN_LIMITS[0]), "{again}");
    assert!(!again.to_lowercase().contains("unofficial"), "{again}");

    // A running daemon whose files are gone is still not a first install.
    let other = tempfile::tempdir().unwrap();
    let e = env(&other);
    let runner = RecordingRunner::default();
    runner.set_loaded(&e.service_for(AGENT_LABEL));
    let text = install(&runner, &e).unwrap().join("\n");
    assert!(!text.contains(KNOWN_LIMITS[0]), "{text}");
}

#[test]
fn takeover_does_not_print_the_known_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    std::fs::create_dir_all(e.legacy_binary().parent().unwrap()).unwrap();
    std::fs::write(e.legacy_binary(), b"old binary").unwrap();
    let runner = RecordingRunner::default();
    let lines = install_with(&runner, &e, &e.home.join(".claude.json")).unwrap();
    let text = lines.join("\n");
    assert!(
        text.contains("Took over the existing wa-mcp install."),
        "{text}"
    );
    assert!(!text.contains(KNOWN_LIMITS[0]), "{text}");
}

#[test]
fn connect_registers_local_scope_only() {
    let call = connect_command("tok", "/Users/x/.local/bin/plugboard");
    assert_eq!(call[..5], ["claude", "mcp", "add", "--scope", "local"]);
    assert!(call.iter().any(|a| a == "WA_MCP_GRANT=tok"));
    assert_eq!(call[5], "whatsapp");
    assert_eq!(call[call.len() - 1], "serve");
    assert!(!call.iter().any(|a| a == "project" || a == "user"));
}

#[test]
fn connect_print_warns_not_to_commit() {
    let text = print_snippet("tok", "/bin/plugboard", None);
    assert!(text.contains("WA_MCP_GRANT"));
    assert!(text.to_lowercase().contains("do not commit"));
}

#[test]
fn channel_connect_registers_whatsapp_channel() {
    let call = channel_command("tok", "/bin/plugboard", "triage");
    assert_eq!(call[5], "whatsapp-channel");
    assert_eq!(call[call.len() - 3..], ["serve", "--channel", "triage"]);
    assert!(call.iter().any(|a| a == "WA_MCP_GRANT=tok"));
}

#[test]
fn connect_warns_about_shell_boundary_and_prints_deny_rules() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let text = connect_warning(&e.paths);
    assert!(text.to_lowercase().contains("shell"));
    assert!(text.contains(&e.paths.root.display().to_string()));
    assert!(text.contains("Read("));
    assert!(text.contains("Edit("));
    assert!(text.contains("Bash(plugboard outbox"));
    assert!(text.contains("Bash(plugboard allowlist"));
    assert!(text.contains("Bash(plugboard alias *)"));
    // Descriptions reach agents as trusted text, so agents mustn't write them,
    // and `account rename` is the owner's too.
    assert!(text.contains("Bash(plugboard account *)"));
    // The dashboard holds owner power, and `--no-open` prints its sign-in link.
    assert!(text.contains("Bash(plugboard dashboard)"));
    assert!(text.contains("Bash(plugboard dashboard *)"));
}

#[test]
fn allowlist_add_warns_and_warns_more_for_groups() {
    let person = allowlist_warning("15551234567@s.whatsapp.net");
    let group = allowlist_warning("120363000000@g.us");
    assert!(person.to_lowercase().contains("without asking"));
    assert!(!person.to_lowercase().contains("every member"));
    assert!(group.to_lowercase().contains("every member"));
}

#[test]
fn uninstall_keeps_data_without_purge() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(&dir);
    let mut store = Store::open(&e.paths.app_db).unwrap();
    store
        .add_account(&AccountLabel::parse("work").unwrap(), None)
        .unwrap();
    store
        .create_grant("/project", &[AccountLabel::parse("work").unwrap()], false)
        .unwrap();
    drop(store);
    let runner = RecordingRunner::default();
    install(&runner, &e).unwrap();
    uninstall(&runner, &e, false).unwrap();
    assert!(!e.plist_path().exists());
    assert!(!e.binary().exists());
    assert!(e.paths.app_db.exists());
    assert!(
        commands(&runner, "launchctl")
            .iter()
            .any(|c| c[1] == "bootout")
    );
    assert!(
        commands(&runner, "claude")
            .iter()
            .any(|c| c.contains(&"remove".to_owned()) && c.contains(&"whatsapp".to_owned()))
    );
    uninstall(&runner, &e, true).unwrap();
    assert!(!e.paths.root.exists());
}

fn healthy() -> DoctorFacts {
    DoctorFacts {
        binary_installed: true,
        agent_loaded: true,
        daemon_reachable: true,
        root_mode: Some(0o700),
        db_mode: Some(0o600),
        filevault_on: Some(true),
        time_machine_excluded: Some(true),
    }
}

#[test]
fn doctor_flags_filevault_off_and_bad_permissions() {
    assert!(doctor_report(&healthy()).iter().all(|c| c.ok));
    let bad = DoctorFacts {
        filevault_on: Some(false),
        root_mode: Some(0o755),
        db_mode: Some(0o644),
        ..healthy()
    };
    let failed: Vec<String> = doctor_report(&bad)
        .into_iter()
        .filter(|c| !c.ok)
        .map(|c| c.name)
        .collect();
    assert_eq!(failed.len(), 3, "{failed:?}");
    let unknown = DoctorFacts {
        filevault_on: None,
        ..healthy()
    };
    assert!(doctor_report(&unknown).iter().any(|c| !c.ok));
}

#[test]
fn status_never_prints_token() {
    let status = json!({ "accounts": [{
        "label": "work",
        "status": { "state": "connected" },
        "last_connected_ms": 1,
        "undecryptable": 2,
        "token": "seeded-token",
        "phone": "15551234567"
    }]});
    let text = render_status(&status);
    assert!(text.contains("work"));
    assert!(text.contains("connected"));
    assert!(!text.contains("seeded-token"));
    assert!(!text.contains("15551234567"));
}

#[test]
fn status_shows_masked_number_and_counts() {
    let now = 10 * 3_600_000;
    let status = json!({ "accounts": [{
        "label": "sales",
        "status": { "state": "connected" },
        "undecryptable": 0,
        "phone": "919876543210",
        "counts": {
            "chats": 38,
            "groups": 5,
            "messages": 1453,
            "received_today": 12,
            "last_message_ms": now - 5 * 60_000
        }
    }]});
    let text = render_status_at(&status, now);
    assert!(
        text.contains(
            "sales: connected, +91\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}210"
        ),
        "{text}"
    );
    assert!(
        text.contains("38 chats (5 groups), 1453 messages, 12 received today, last 5 min ago"),
        "{text}"
    );
    assert!(!text.contains("9876543"), "{text}");
}

#[test]
fn status_shows_the_description_on_its_own_line() {
    let status = json!({ "accounts": [{
        "label": "sales",
        "status": { "state": "connected" },
        "undecryptable": 0,
        "phone": null,
        "description": "Inbound leads\u{1b}[2J from ads"
    }]});
    assert_eq!(
        render_status_at(&status, 0),
        "sales: connected\n  Inbound leads[2J from ads"
    );
}

#[test]
fn status_without_counts_still_renders() {
    let status = json!({ "accounts": [{
        "label": "work",
        "status": { "state": "unlinked" },
        "undecryptable": 0,
        "phone": null
    }]});
    assert_eq!(render_status_at(&status, 0), "work: unlinked");
}

#[test]
fn terminal_output_strips_control_sequences() {
    assert_eq!(
        sanitize("ok\u{1b}]0;evil\u{7}\u{1b}[2Jtext\n"),
        "ok]0;evil[2Jtext "
    );
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_log_contains_no_seeded_secrets() {
    let dir = tempfile::Builder::new()
        .prefix("wa")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = Paths::under(dir.path().join("h"));
    paths.ensure().unwrap();
    let log = paths.logs.join("daemon.log");
    let _guard = tracing::subscriber::set_default(file_subscriber(&log, "debug").unwrap());
    let work = AccountLabel::parse("work").unwrap();
    let mut store = Store::open(&paths.app_db).unwrap();
    store.add_account(&work, Some("15551234567")).unwrap();
    store
        .set_account_status(&work, &AccountStatus::Connected, 1)
        .unwrap();
    let fresh = AccountLabel::parse("fresh").unwrap();
    store.add_account(&fresh, Some("15551234567")).unwrap();
    let (_, token) = store
        .create_grant("/project", &[work.clone(), fresh.clone()], true)
        .unwrap();
    drop(store);
    let factory = Arc::new(FakeSessionFactory::default());
    let server = DaemonServer::bind(DaemonDeps {
        paths: paths.clone(),
        factory: factory.clone(),
        auth: Arc::new(FakeOwnerAuth::allow()),
        notifier: Arc::new(RecordingNotifier::default()),
        clock: Arc::new(SystemClock),
    })
    .await
    .unwrap();
    let task = tokio::spawn(server.serve());
    let fake = factory.session(&work);
    fake.wait_attached().await;
    let message = SessionInput::Message(IncomingMessage {
        account: work.clone(),
        chat: "15551234567@s.whatsapp.net".to_owned(),
        chat_alt: None,
        sender: "15551234567@s.whatsapp.net".to_owned(),
        sender_alt: None,
        id: "m1".to_owned(),
        ts_ms: 1,
        from_me: false,
        is_group: false,
        display_name: Some("SeededName".to_owned()),
        kind: MessageKind::Text,
        text: Some("seeded-message-text".to_owned()),
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    });
    fake.deliver(vec![message]).await.unwrap();
    let mut client = IpcClient::connect(
        &paths.socket,
        Role::Bridge {
            grant_token: Some(token.clone()),
        },
    )
    .await
    .unwrap();
    let code = client
        .bridge(BridgeRequest::LinkAccount { label: fresh })
        .await
        .unwrap();
    assert_eq!(code["code"], "FAKE1234");
    IpcClient::connect(&paths.socket, Role::Cli)
        .await
        .unwrap()
        .admin(AdminRequest::Status)
        .await
        .unwrap();
    task.abort();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    for secret in [
        "seeded-message-text",
        "SeededName",
        "15551234567",
        "FAKE1234",
        token.as_str(),
    ] {
        assert!(!text.contains(secret), "log contains {secret}");
    }
}
