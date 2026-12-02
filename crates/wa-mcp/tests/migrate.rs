//! `plugboard install` taking over a wa-mcp install. Everything runs under a
//! temp home with a recording runner: no launchd, no Claude Code, and never
//! the real data folder.

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use wa_domain::{AccountLabel, IncomingMessage, MessageKind, Origin, SessionInput};
use wa_mcp::cli::{AGENT_LABEL, InstallEnv, LEGACY_AGENT_LABEL, RecordingRunner, install_with};
use wa_store::{Paths, Store};

const SUBSCRIPTION: &str = "triage";

struct Old {
    dir: tempfile::TempDir,
    env: InstallEnv,
    config: PathBuf,
    project: PathBuf,
    token: String,
    media: PathBuf,
}

fn work() -> AccountLabel {
    AccountLabel::parse("work").unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn message() -> SessionInput {
    SessionInput::Message(IncomingMessage {
        account: work(),
        chat: "15550000000@s.whatsapp.net".to_owned(),
        chat_alt: None,
        sender: "15550000000@s.whatsapp.net".to_owned(),
        sender_alt: None,
        id: "m1".to_owned(),
        ts_ms: 1_000,
        from_me: false,
        is_group: false,
        display_name: None,
        kind: MessageKind::Image,
        text: None,
        quoted_id: None,
        media: None,
        origin: Origin::Live,
        ephemeral_secs: None,
    })
}

fn registration(command: &Path, token: &str, args: &[&str]) -> Value {
    json!({
        "type": "stdio",
        "command": command.display().to_string(),
        "args": args,
        "env": { "WA_MCP_GRANT": token },
    })
}

/// A wa-mcp install as the old version left it: agent loaded, binary and
/// plist in place, data with one connected project, and that project
/// registered in Claude Code with its token.
fn old_install() -> Old {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let library = home.join("Library");
    let exe = dir.path().join("built-plugboard");
    std::fs::write(&exe, b"new binary").unwrap();
    let env = InstallEnv {
        home: home.clone(),
        uid: 501,
        exe,
        paths: Paths::for_home(&home).without_system_hooks(),
    };

    let old_root = library.join("Application Support/wa-mcp.noindex");
    for sub in ["", "run", "accounts/work"] {
        private_dir(&old_root.join(sub));
    }
    std::fs::write(old_root.join("accounts/work/protocol.db"), b"keys").unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project_key = project.display().to_string();
    let mut store = Store::open(&old_root.join("app.db")).unwrap();
    store.add_account(&work(), None).unwrap();
    let (grant, token) = store.create_grant(&project_key, &[work()], false).unwrap();
    store.ingest_batch(&[message()], 1_000).unwrap();
    let media = library
        .join("Caches/wa-mcp/grants")
        .join(grant.id.to_string())
        .join("photo.jpg");
    // The first message in a fresh database is row 1.
    store.record_media_file(1, grant.id, &media, 1_000).unwrap();
    drop(store);
    private_dir(media.parent().unwrap());
    std::fs::write(&media, b"jpeg").unwrap();
    private_dir(&library.join("Logs/wa-mcp"));
    std::fs::write(library.join("Logs/wa-mcp/daemon.log"), b"log").unwrap();

    std::fs::create_dir_all(env.legacy_binary().parent().unwrap()).unwrap();
    std::fs::write(env.legacy_binary(), b"old binary").unwrap();
    std::fs::create_dir_all(env.legacy_plist_path().parent().unwrap()).unwrap();
    std::fs::write(env.legacy_plist_path(), b"<plist/>").unwrap();

    let config = home.join(".claude.json");
    let old = env.legacy_binary();
    let claude = json!({
        "numStartups": 3,
        "projects": {
            project_key.clone(): { "mcpServers": {
                "whatsapp": registration(&old, &token, &["serve"]),
                "whatsapp-channel":
                    registration(&old, &token, &["serve", "--channel", SUBSCRIPTION]),
                "other": { "type": "stdio", "command": "/bin/other", "args": [], "env": {} },
            }},
        },
    });
    std::fs::write(&config, serde_json::to_string(&claude).unwrap()).unwrap();
    Old {
        dir,
        env,
        config,
        project,
        token,
        media,
    }
}

fn claude_calls(runner: &RecordingRunner) -> Vec<Vec<String>> {
    runner
        .calls()
        .into_iter()
        .filter(|c| c[0] == "claude")
        .collect()
}

fn launchctl(runner: &RecordingRunner, verb: &str) -> Vec<Vec<String>> {
    runner
        .calls()
        .into_iter()
        .filter(|c| c[0] == "launchctl" && c[1] == verb)
        .collect()
}

/// What Claude Code does with the recorded `mcp add` calls.
fn apply_registrations(old: &Old) {
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&old.config).unwrap()).unwrap();
    let key = old.project.display().to_string();
    for server in ["whatsapp", "whatsapp-channel"] {
        config["projects"][key.as_str()]["mcpServers"][server]["command"] =
            json!(old.env.binary().display().to_string());
    }
    std::fs::write(&old.config, serde_json::to_string(&config).unwrap()).unwrap();
}

#[test]
fn install_takes_over_a_wa_mcp_install_without_losing_data_or_access() {
    let old = old_install();
    let env = &old.env;
    let runner = RecordingRunner::default();
    let old_service = env.service_for(LEGACY_AGENT_LABEL);
    runner.set_loaded(&old_service);

    let lines = install_with(&runner, env, &old.config).unwrap();

    // The old agent is gone and the new one runs the new binary.
    assert_eq!(
        launchctl(&runner, "bootout"),
        [vec![
            "launchctl".to_owned(),
            "bootout".to_owned(),
            old_service.clone()
        ]]
    );
    assert!(!runner.is_loaded(&old_service));
    assert!(runner.is_loaded(&env.service_for(AGENT_LABEL)));
    assert!(!env.legacy_plist_path().exists());
    assert!(!env.legacy_binary().exists());
    assert_eq!(std::fs::read(env.binary()).unwrap(), b"new binary");
    let plist = std::fs::read_to_string(env.plist_path()).unwrap();
    assert!(plist.contains(&format!("<string>{}</string>", env.binary().display())));
    assert!(plist.contains("Logs/plugboard/launchd.err.log"));

    // Every folder moved, keeping its contents and private modes.
    let library = env.home.join("Library");
    for gone in [
        "Application Support/wa-mcp.noindex",
        "Caches/wa-mcp",
        "Logs/wa-mcp",
    ] {
        assert!(!library.join(gone).exists(), "{gone} is still there");
    }
    assert!(env.paths.root.ends_with("plugboard.noindex"));
    assert_eq!(mode(&env.paths.root), 0o700);
    assert_eq!(mode(&env.paths.app_db), 0o600);
    assert_eq!(mode(&env.paths.media_root), 0o700);
    assert_eq!(mode(&env.paths.logs), 0o700);
    assert_eq!(
        std::fs::read(env.paths.root.join("accounts/work/protocol.db")).unwrap(),
        b"keys"
    );
    assert_eq!(
        std::fs::read(env.paths.logs.join("daemon.log")).unwrap(),
        b"log"
    );

    // The database follows the moved media, so the daemon won't delete it.
    let store = Store::open(&env.paths.app_db).unwrap();
    let media = store.all_media_paths().unwrap();
    assert_eq!(media.len(), 1);
    assert!(media[0].starts_with(&env.paths.media_root));
    assert_ne!(media[0], old.media);
    assert_eq!(std::fs::read(&media[0]).unwrap(), b"jpeg");

    // Both servers are re-registered with the same token, so it still works.
    let new_binary = env.binary().display().to_string();
    let grant_arg = format!("WA_MCP_GRANT={}", old.token);
    let calls = claude_calls(&runner);
    let expected = |server: &str, args: &[&str]| {
        let mut call: Vec<String> = ["claude", "mcp", "add", "--scope", "local", server, "-e"]
            .map(str::to_owned)
            .to_vec();
        call.push(grant_arg.clone());
        call.push("--".to_owned());
        call.push(new_binary.clone());
        call.extend(args.iter().map(|a| (*a).to_owned()));
        call
    };
    let remove = |server: &str| {
        ["claude", "mcp", "remove", "--scope", "local", server]
            .map(str::to_owned)
            .to_vec()
    };
    assert_eq!(
        calls,
        [
            remove("whatsapp"),
            expected("whatsapp", &["serve"]),
            remove("whatsapp-channel"),
            expected("whatsapp-channel", &["serve", "--channel", SUBSCRIPTION]),
        ]
    );
    assert!(store.resolve_grant(&old.token).unwrap().is_some());

    let text = lines.join("\n");
    assert!(
        !text.contains(&old.token),
        "the token must never be printed"
    );
    assert!(text.contains(&old.project.display().to_string()));
    assert!(text.contains("Restart Claude Code"));
    assert!(text.contains("Replace them"));
    assert!(text.contains(&format!("Moved your data to {}", env.paths.root.display())));
}

#[test]
fn running_install_again_after_a_takeover_changes_nothing() {
    let old = old_install();
    let runner = RecordingRunner::default();
    runner.set_loaded(&old.env.service_for(LEGACY_AGENT_LABEL));
    install_with(&runner, &old.env, &old.config).unwrap();
    apply_registrations(&old);

    let again = RecordingRunner::default();
    again.set_loaded(&old.env.service_for(AGENT_LABEL));
    let lines = install_with(&again, &old.env, &old.config).unwrap();

    assert!(claude_calls(&again).is_empty());
    assert!(launchctl(&again, "bootout").is_empty());
    assert_eq!(launchctl(&again, "kickstart").len(), 1);
    assert!(!lines.join("\n").contains("wa-mcp"));
    let store = Store::open(&old.env.paths.app_db).unwrap();
    assert!(store.resolve_grant(&old.token).unwrap().is_some());
    assert_eq!(
        std::fs::read(&store.all_media_paths().unwrap()[0]).unwrap(),
        b"jpeg"
    );
}

#[test]
fn an_interrupted_takeover_finishes_on_the_next_run() {
    let old = old_install();
    let runner = RecordingRunner::default();
    runner.set_loaded(&old.env.service_for(LEGACY_AGENT_LABEL));
    // `claude` can't be run the first time, so nothing is removed.
    runner.without_program("claude");
    let lines = install_with(&runner, &old.env, &old.config).unwrap();
    let text = lines.join("\n");
    assert!(text.contains("Run `plugboard install` again once `claude` works"));
    assert!(
        !text.contains("plugboard disconnect"),
        "no token needs replacing"
    );
    assert!(old.env.paths.app_db.exists());
    // The next run finds the registrations by the old binary's path.
    assert!(old.env.legacy_binary().exists());

    let again = RecordingRunner::default();
    install_with(&again, &old.env, &old.config).unwrap();
    assert!(!old.env.legacy_binary().exists());
    let adds: Vec<_> = claude_calls(&again)
        .into_iter()
        .filter(|c| c[2] == "add")
        .collect();
    assert_eq!(adds.len(), 2);
    assert!(
        adds.iter()
            .all(|c| c.contains(&old.env.binary().display().to_string()))
    );
}

#[test]
fn a_failed_project_does_not_stop_the_others() {
    let old = old_install();
    // A second project whose channel registration Claude Code rejects.
    let second = old.dir.path().join("second");
    std::fs::create_dir_all(&second).unwrap();
    let key = second.display().to_string();
    let token = {
        let mut store = Store::open(
            &old.env
                .home
                .join("Library/Application Support/wa-mcp.noindex/app.db"),
        )
        .unwrap();
        store.create_grant(&key, &[work()], false).unwrap().1
    };
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&old.config).unwrap()).unwrap();
    let binary = old.env.legacy_binary();
    config["projects"][key.as_str()] = json!({ "mcpServers": {
        "whatsapp": registration(&binary, &token, &["serve"]),
        "whatsapp-channel": registration(&binary, &token, &["serve", "--channel", "broken"]),
    }});
    std::fs::write(&old.config, serde_json::to_string(&config).unwrap()).unwrap();

    let runner = RecordingRunner::default();
    runner.fail_calls_with("broken");
    let lines = install_with(&runner, &old.env, &old.config).unwrap();

    let text = lines.join("\n");
    let failed = text
        .split("Could not update these projects")
        .nth(1)
        .unwrap();
    assert!(failed.contains(&key));
    assert!(!failed.contains(&old.project.display().to_string()));
    let updated = text.split("Could not update").next().unwrap();
    assert!(updated.contains(&old.project.display().to_string()));
    assert!(!text.contains(&token) && !text.contains(&old.token));
}

#[test]
fn data_in_both_places_is_refused_before_anything_changes() {
    let old = old_install();
    let env = &old.env;
    Paths::under(&env.paths.root).ensure().unwrap();
    Store::open(&env.paths.app_db).unwrap();
    let runner = RecordingRunner::default();
    let old_service = env.service_for(LEGACY_AGENT_LABEL);
    runner.set_loaded(&old_service);

    let error = install_with(&runner, env, &old.config).unwrap_err();

    assert!(error.to_string().contains("both"), "{error}");
    assert!(
        runner.is_loaded(&old_service),
        "the old daemon keeps running"
    );
    assert!(launchctl(&runner, "bootout").is_empty());
    assert!(
        env.home
            .join("Library/Application Support/wa-mcp.noindex/app.db")
            .exists()
    );
    assert!(env.legacy_plist_path().exists());
    assert!(env.legacy_binary().exists());
    assert!(claude_calls(&runner).is_empty());
}

#[test]
fn an_empty_new_layout_is_replaced_by_the_old_data() {
    let old = old_install();
    // For example from running a plugboard command before installing.
    old.env.paths.ensure().unwrap();
    let runner = RecordingRunner::default();
    install_with(&runner, &old.env, &old.config).unwrap();
    assert!(
        Store::open(&old.env.paths.app_db)
            .unwrap()
            .resolve_grant(&old.token)
            .unwrap()
            .is_some()
    );
}

#[test]
fn install_waits_for_an_old_daemon_that_takes_a_moment_to_stop() {
    let old = old_install();
    let env = &old.env;
    let runner = RecordingRunner::default();
    let old_service = env.service_for(LEGACY_AGENT_LABEL);
    runner.set_loaded(&old_service);
    runner.stop_slowly(&old_service, 3);

    install_with(&runner, env, &old.config).unwrap();

    assert!(!runner.is_loaded(&old_service));
    assert!(runner.is_loaded(&env.service_for(AGENT_LABEL)));
    assert!(
        !env.home
            .join("Library/Application Support/wa-mcp.noindex")
            .exists()
    );
    assert!(env.paths.app_db.exists());
}

#[test]
fn an_old_daemon_that_will_not_stop_is_left_alone() {
    let old = old_install();
    let runner = RecordingRunner::default();
    let old_service = old.env.service_for(LEGACY_AGENT_LABEL);
    runner.set_loaded(&old_service);
    runner.fail_calls_with("bootout");

    let error = install_with(&runner, &old.env, &old.config).unwrap_err();

    assert!(error.to_string().contains("still running"), "{error}");
    assert!(
        old.env
            .home
            .join("Library/Application Support/wa-mcp.noindex")
            .exists()
    );
    assert!(!old.env.paths.root.exists());
}

#[test]
fn an_override_data_root_is_not_moved() {
    let old = old_install();
    let env = InstallEnv {
        paths: Paths::under(old.dir.path().join("override")),
        ..old.env.clone()
    };
    let runner = RecordingRunner::default();
    install_with(&runner, &env, &old.config).unwrap();
    assert!(
        env.home
            .join("Library/Application Support/wa-mcp.noindex/app.db")
            .exists()
    );
    // The agent and binary are still taken over.
    assert!(!env.legacy_plist_path().exists());
    assert!(!env.legacy_binary().exists());
}

#[test]
fn a_plain_reinstall_never_opens_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let exe = dir.path().join("built-plugboard");
    std::fs::write(&exe, b"new binary").unwrap();
    let env = InstallEnv {
        home: home.clone(),
        uid: 501,
        exe,
        paths: Paths::for_home(&home).without_system_hooks(),
    };
    env.paths.ensure().unwrap();
    // Not a database: opening it would fail the install.
    std::fs::write(&env.paths.app_db, b"not sqlite").unwrap();
    let runner = RecordingRunner::default();
    runner.set_loaded(&env.service_for(AGENT_LABEL));
    let lines = install_with(&runner, &env, &home.join(".claude.json")).unwrap();
    assert!(lines.join("\n").contains("No project has access yet"));
    assert_eq!(std::fs::read(&env.paths.app_db).unwrap(), b"not sqlite");
    assert!(claude_calls(&runner).is_empty());
}

#[test]
fn an_empty_old_folder_next_to_real_data_is_removed_not_refused() {
    let old = old_install();
    let runner = RecordingRunner::default();
    install_with(&runner, &old.env, &old.config).unwrap();
    apply_registrations(&old);
    // A leftover wa-mcp binary recreates its empty layout.
    let stale = old
        .env
        .home
        .join("Library/Application Support/wa-mcp.noindex");
    for sub in ["run", "accounts"] {
        private_dir(&stale.join(sub));
    }

    let again = RecordingRunner::default();
    install_with(&again, &old.env, &old.config).unwrap();
    assert!(!stale.exists());
    assert!(
        Store::open(&old.env.paths.app_db)
            .unwrap()
            .resolve_grant(&old.token)
            .unwrap()
            .is_some()
    );
}

#[test]
fn registrations_are_found_by_claude_code_folder_not_by_grant_path() {
    let old = old_install();
    // Claude Code keyed the registration under a subfolder of the project the
    // grant names, for example after connecting from there.
    let sub = old.project.join("app");
    std::fs::create_dir_all(&sub).unwrap();
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&old.config).unwrap()).unwrap();
    let key = old.project.display().to_string();
    let servers = config["projects"][key.as_str()].take();
    config["projects"]
        .as_object_mut()
        .unwrap()
        .remove(key.as_str());
    config["projects"][sub.display().to_string().as_str()] = servers;
    std::fs::write(&old.config, serde_json::to_string(&config).unwrap()).unwrap();

    let runner = RecordingRunner::default();
    let lines = install_with(&runner, &old.env, &old.config).unwrap();

    let adds: Vec<_> = claude_calls(&runner)
        .into_iter()
        .filter(|c| c[2] == "add")
        .collect();
    assert_eq!(adds.len(), 2);
    assert!(lines.join("\n").contains(&sub.display().to_string()));
}
