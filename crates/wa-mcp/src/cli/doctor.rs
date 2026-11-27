//! Checks the install, private permissions, and disk protections.

use super::install::{AGENT_LABEL, InstallEnv, Runner};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use wa_ipc::{AdminRequest, IpcClient, Role};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorFacts {
    pub binary_installed: bool,
    pub agent_loaded: bool,
    pub daemon_reachable: bool,
    pub root_mode: Option<u32>,
    pub db_mode: Option<u32>,
    pub filevault_on: Option<bool>,
    pub time_machine_excluded: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn check(name: &str, ok: bool, fix: &str) -> Check {
    Check {
        name: name.to_owned(),
        ok,
        detail: if ok { "ok".to_owned() } else { fix.to_owned() },
    }
}

pub fn doctor_report(f: &DoctorFacts) -> Vec<Check> {
    vec![
        check("binary", f.binary_installed, "run `plugboard install`"),
        check("launchd agent", f.agent_loaded, "run `plugboard install`"),
        check("daemon", f.daemon_reachable, "run `plugboard install`"),
        check(
            "data directory permissions",
            f.root_mode == Some(0o700),
            "must be 0700; run `plugboard install`",
        ),
        check(
            "database permissions",
            f.db_mode == Some(0o600),
            "must be 0600; run `plugboard install`",
        ),
        check(
            "FileVault",
            f.filevault_on == Some(true),
            "turn on FileVault: local messages rely on it for encryption at rest",
        ),
        check(
            "Time Machine exclusion",
            f.time_machine_excluded == Some(true),
            "run `plugboard install` so private data stays out of backups",
        ),
    ]
}

fn mode(path: &Path) -> Option<u32> {
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

pub async fn gather(runner: &dyn Runner, env: &InstallEnv) -> DoctorFacts {
    let service = format!("gui/{}/{AGENT_LABEL}", env.uid);
    let agent_loaded = runner
        .run("launchctl", &["print".to_owned(), service], None)
        .is_ok_and(|o| o.success);
    let daemon_reachable = match IpcClient::connect(&env.paths.socket, Role::Cli).await {
        Ok(mut client) => client.admin(AdminRequest::Status).await.is_ok(),
        Err(_) => false,
    };
    let filevault_on = runner
        .run("/usr/bin/fdesetup", &["status".to_owned()], None)
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.contains("FileVault is On"));
    let time_machine_excluded = runner
        .run(
            "/usr/bin/tmutil",
            &[
                "isexcluded".to_owned(),
                env.paths.root.display().to_string(),
            ],
            None,
        )
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.contains("[Excluded]"));
    DoctorFacts {
        binary_installed: env.binary().exists(),
        agent_loaded,
        daemon_reachable,
        root_mode: mode(&env.paths.root),
        db_mode: mode(&env.paths.app_db),
        filevault_on,
        time_machine_excluded,
    }
}
