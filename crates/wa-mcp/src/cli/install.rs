//! Installs the binary and launchd agent. It grants nothing and registers no
//! new MCP server, because access is given per project by `plugboard connect`.
//! It does take over an install from before the rename, see `migrate`.

use super::connect::{CHANNEL_SERVER, MAIN_SERVER};
use super::migrate;
use anyhow::{Context, bail};
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use wa_store::{Paths, Store};

pub const AGENT_LABEL: &str = "local.plugboard.daemon";
/// The launchd label of an install from before the rename.
pub const LEGACY_AGENT_LABEL: &str = "local.wa-mcp.daemon";
const BINARY_NAME: &str = "plugboard";
const LEGACY_BINARY_NAME: &str = "wa-mcp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub success: bool,
    pub stdout: String,
}

/// Runs external commands, so tests never touch launchd or Claude config.
pub trait Runner {
    fn run(&self, program: &str, args: &[String], cwd: Option<&Path>) -> io::Result<RunOutput>;

    /// Waits between checks of something external, such as launchd.
    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// True if a daemon accepts connections on `socket`.
    fn daemon_answers(&self, socket: &Path) -> bool {
        UnixStream::connect(socket).is_ok()
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[String], cwd: Option<&Path>) -> io::Result<RunOutput> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = command.output()?;
        Ok(RunOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    }
}

/// Records commands and simulates which launchd services are loaded.
#[derive(Debug, Default)]
pub struct RecordingRunner {
    calls: Mutex<Vec<Vec<String>>>,
    loaded: Mutex<HashSet<String>>,
    /// Services that stay loaded for this many `print` calls after `bootout`.
    slow_stops: Mutex<HashMap<String, usize>>,
    /// How many socket checks fail before the daemon answers.
    slow_start: Mutex<usize>,
    connect_checks: Mutex<usize>,
    failing: Mutex<Vec<String>>,
    missing: Mutex<Vec<String>>,
}

impl RecordingRunner {
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("calls lock").clone()
    }

    /// Marks a service such as `gui/501/local.wa-mcp.daemon` as loaded.
    pub fn set_loaded(&self, service: &str) {
        self.loaded
            .lock()
            .expect("loaded lock")
            .insert(service.to_owned());
    }

    pub fn is_loaded(&self, service: &str) -> bool {
        self.loaded.lock().expect("loaded lock").contains(service)
    }

    /// Makes `service` still report loaded for `prints` checks after its
    /// `bootout`, the way launchd takes a moment to stop a running daemon.
    pub fn stop_slowly(&self, service: &str, prints: usize) {
        self.slow_stops
            .lock()
            .expect("slow stops lock")
            .insert(service.to_owned(), prints);
    }

    /// Makes the daemon refuse this many socket checks before it answers, the
    /// way it does while startup work runs. `usize::MAX` means never.
    pub fn start_slowly(&self, checks: usize) {
        *self.slow_start.lock().expect("slow start lock") = checks;
    }

    /// How many times something checked whether the daemon answers.
    pub fn connect_checks(&self) -> usize {
        *self.connect_checks.lock().expect("connect checks lock")
    }

    /// Makes every later run of `program` fail as if it wasn't installed.
    pub fn without_program(&self, program: &str) {
        self.missing
            .lock()
            .expect("missing lock")
            .push(program.to_owned());
    }

    /// Makes every later call that has this argument report failure.
    pub fn fail_calls_with(&self, arg: &str) {
        self.failing
            .lock()
            .expect("failing lock")
            .push(arg.to_owned());
    }
}

impl Runner for RecordingRunner {
    fn run(&self, program: &str, args: &[String], _cwd: Option<&Path>) -> io::Result<RunOutput> {
        if self
            .missing
            .lock()
            .expect("missing lock")
            .iter()
            .any(|p| p == program)
        {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not installed"));
        }
        let mut call = vec![program.to_owned()];
        call.extend_from_slice(args);
        let failing = self.failing.lock().expect("failing lock");
        let mut success = !call.iter().any(|arg| failing.contains(arg));
        drop(failing);
        self.calls.lock().expect("calls lock").push(call);
        if program == "launchctl" && success {
            let mut loaded = self.loaded.lock().expect("loaded lock");
            match (args.first().map(String::as_str), args.get(1), args.get(2)) {
                (Some("print"), Some(service), _) => {
                    let mut slow = self.slow_stops.lock().expect("slow stops lock");
                    if let Some(left) = slow.get_mut(service).filter(|_| !loaded.contains(service))
                    {
                        // Booted out but not finished stopping yet.
                        success = *left > 0;
                        *left = left.saturating_sub(1);
                    } else {
                        success = loaded.contains(service);
                    }
                }
                (Some("bootstrap"), Some(domain), Some(plist)) => {
                    let label = Path::new(plist)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    loaded.insert(format!("{domain}/{label}"));
                }
                (Some("bootout"), Some(service), _) => {
                    loaded.remove(service);
                }
                _ => {}
            }
        }
        Ok(RunOutput {
            success,
            stdout: String::new(),
        })
    }

    fn pause(&self, _duration: Duration) {}

    fn daemon_answers(&self, _socket: &Path) -> bool {
        *self.connect_checks.lock().expect("connect checks lock") += 1;
        let mut left = self.slow_start.lock().expect("slow start lock");
        if *left == 0 {
            return true;
        }
        if *left != usize::MAX {
            *left -= 1;
        }
        false
    }
}

#[derive(Debug, Clone)]
pub struct InstallEnv {
    pub home: PathBuf,
    pub uid: u32,
    pub exe: PathBuf,
    pub paths: Paths,
}

impl InstallEnv {
    pub fn discover() -> anyhow::Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(Self {
            home: PathBuf::from(home),
            // SAFETY: `geteuid` has no preconditions.
            uid: unsafe { libc::geteuid() },
            exe: std::env::current_exe().context("cannot find this executable")?,
            paths: Paths::resolve()?,
        })
    }

    pub fn binary(&self) -> PathBuf {
        self.home.join(".local").join("bin").join(BINARY_NAME)
    }

    /// Where an install from before the rename put its binary.
    pub fn legacy_binary(&self) -> PathBuf {
        self.home
            .join(".local")
            .join("bin")
            .join(LEGACY_BINARY_NAME)
    }

    pub fn plist_path(&self) -> PathBuf {
        self.plist_for(AGENT_LABEL)
    }

    pub fn legacy_plist_path(&self) -> PathBuf {
        self.plist_for(LEGACY_AGENT_LABEL)
    }

    fn plist_for(&self, label: &str) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{label}.plist"))
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    /// The launchd target for a label, such as `gui/501/local.plugboard.daemon`.
    pub fn service_for(&self, label: &str) -> String {
        format!("{}/{label}", self.domain())
    }

    fn service(&self) -> String {
        self.service_for(AGENT_LABEL)
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The launchd agent definition.
pub fn plist(env: &InstallEnv) -> String {
    let binary = xml_escape(&env.binary().display().to_string());
    let stderr = xml_escape(&env.paths.logs.join("launchd.err.log").display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{binary}</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>StandardErrorPath</key><string>{stderr}</string>
</dict>
</plist>
"#
    )
}

pub(super) fn service_loaded(runner: &dyn Runner, service: &str) -> bool {
    runner
        .run("launchctl", &["print".to_owned(), service.to_owned()], None)
        .is_ok_and(|output| output.success)
}

/// launchd keeps a booted-out service loaded until its process exits, so this
/// checks again for up to five seconds. True once it is gone.
pub(super) fn wait_until_unloaded(runner: &dyn Runner, service: &str) -> bool {
    const CHECKS: u32 = 50;
    for _ in 0..CHECKS {
        if !service_loaded(runner, service) {
            return true;
        }
        runner.pause(Duration::from_millis(100));
    }
    !service_loaded(runner, service)
}

/// A started daemon accepts connections only after its startup work, such as
/// excluding the data folder from Time Machine, which can take half a minute.
/// Checks for up to a minute. True once it answers.
fn wait_until_answering(runner: &dyn Runner, socket: &Path) -> bool {
    const CHECKS: u32 = 600;
    for check in 0..CHECKS {
        if runner.daemon_answers(socket) {
            return true;
        }
        if check == 0 {
            eprintln!("Waiting for the daemon to start...");
        }
        runner.pause(Duration::from_millis(100));
    }
    false
}

fn is_loaded(runner: &dyn Runner, env: &InstallEnv) -> bool {
    service_loaded(runner, &env.service())
}

fn copy_binary(env: &InstallEnv) -> anyhow::Result<()> {
    let target = env.binary();
    let dir = target.parent().context("invalid install path")?;
    std::fs::create_dir_all(dir).context("cannot create ~/.local/bin")?;
    if env.exe == target {
        return Ok(());
    }
    // Renamed into place so a running daemon keeps its old file intact.
    let temporary = target.with_extension("new");
    std::fs::copy(&env.exe, &temporary).context("cannot copy the plugboard binary")?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&temporary, &target).context("cannot install the plugboard binary")?;
    Ok(())
}

/// Installs or updates, taking over an install from before the rename. Safe
/// to run repeatedly.
pub fn install(runner: &dyn Runner, env: &InstallEnv) -> anyhow::Result<Vec<String>> {
    install_with(runner, env, &migrate::claude_config_path(&env.home))
}

/// `install`, reading Claude Code's settings from `claude_config`.
pub fn install_with(
    runner: &dyn Runner,
    env: &InstallEnv,
    claude_config: &Path,
) -> anyhow::Result<Vec<String>> {
    // The old daemon must be stopped and its data moved before `ensure`
    // creates an empty layout in the new place.
    let takeover = migrate::Takeover::begin(runner, env)?;
    let plist_path = env.plist_path();
    let loaded = is_loaded(runner, env);
    // Looked at before this run writes either file. A reinstall, an upgrade,
    // or a takeover has seen the notice already.
    let first_install =
        !takeover.found_legacy() && !loaded && !env.binary().exists() && !plist_path.exists();
    copy_binary(env)?;
    env.paths.ensure()?;
    std::fs::create_dir_all(plist_path.parent().context("invalid plist path")?)?;
    std::fs::write(&plist_path, plist(env)).context("cannot write the launchd agent")?;
    let args = if loaded {
        vec!["kickstart".to_owned(), "-k".to_owned(), env.service()]
    } else {
        vec![
            "bootstrap".to_owned(),
            env.domain(),
            plist_path.display().to_string(),
        ]
    };
    let started = runner.run("launchctl", &args, None)?;
    if !started.success {
        bail!("launchd could not start the daemon");
    }
    let ready = wait_until_answering(runner, &env.paths.socket);
    let mut lines = vec![format!("Installed {}", env.binary().display())];
    if first_install {
        lines.push(String::new());
        lines.extend(KNOWN_LIMITS.iter().map(|line| (*line).to_owned()));
        lines.push(String::new());
    }
    if !ready {
        lines.push(
            "The daemon has not answered yet. It may still be starting, so check it \
             with `plugboard status` in a minute."
                .to_owned(),
        );
    }
    // Last, so the next steps end the output.
    lines.extend(takeover.finish(runner, env, claude_config, ready)?);
    Ok(lines)
}

/// Shown once, on the first install. The README's "Known limits" has the rest.
pub const KNOWN_LIMITS: &[&str] = &[
    "Before you link a number, know the limits:",
    "  - Unofficial client. Plugboard uses an unofficial WhatsApp library, and a \
     WhatsApp change can break it.",
    "  - Ban risk. WhatsApp can ban any number used with it. Use a spare number \
     you can afford to lose.",
    "  - macOS only for now.",
    "  - Shell access is outside the boundary. An agent that can run any shell \
     command as you can read your messages directly. Add the deny rules that \
     `plugboard connect` prints.",
    "See \"Known limits\" and \"Security\" in the README for more.",
];

/// Removes the agent and known registrations. Data stays unless `purge` is set.
pub fn uninstall(
    runner: &dyn Runner,
    env: &InstallEnv,
    purge: bool,
) -> anyhow::Result<Vec<String>> {
    if is_loaded(runner, env) {
        runner.run("launchctl", &["bootout".to_owned(), env.service()], None)?;
    }
    if env.paths.app_db.exists() {
        let projects = Store::open(&env.paths.app_db)?.active_projects()?;
        for project in projects {
            let cwd = PathBuf::from(&project);
            for server in [MAIN_SERVER, CHANNEL_SERVER] {
                let args = ["mcp", "remove", "--scope", "local", server].map(str::to_owned);
                // The project may be gone, or Claude Code may not be installed.
                let _ = runner.run("claude", &args, cwd.is_dir().then_some(cwd.as_path()));
            }
        }
    }
    remove_if_present(&env.plist_path())?;
    remove_if_present(&env.binary())?;
    let mut lines = vec!["Removed the Plugboard daemon and project registrations.".to_owned()];
    if purge {
        let media = env.paths.media_root.parent().map(Path::to_path_buf);
        for dir in [
            Some(env.paths.root.clone()),
            media,
            Some(env.paths.logs.clone()),
        ]
        .into_iter()
        .flatten()
        {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => bail!("could not remove all Plugboard data"),
            }
        }
        lines.push("Deleted all local messages, keys, and logs.".to_owned());
    } else {
        lines.push(format!(
            "Your data is still in {}. Use --purge to delete it.",
            env.paths.root.display()
        ));
    }
    Ok(lines)
}

pub(super) fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| "could not remove an installed file"),
    }
}
