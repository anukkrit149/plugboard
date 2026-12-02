//! Takes over an install from before the project was renamed from wa-mcp to
//! Plugboard: stops the old launchd agent, moves the data, cache and log
//! folders, and points each project's Claude Code registration at the new
//! binary with the token it already has. Every step checks the current state
//! first, so an interrupted install can simply be run again.

use super::connect::{CHANNEL_SERVER, MAIN_SERVER, connect_warning};
use super::install::{
    InstallEnv, LEGACY_AGENT_LABEL, Runner, remove_if_present, service_loaded, wait_until_unloaded,
};
use anyhow::{Context, bail};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use wa_store::Store;

/// Claude Code keeps local-scope MCP servers in this file.
pub fn claude_config_path(home: &Path) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_path_buf())
        .join(".claude.json")
}

/// What `begin` found, so `finish` can report it.
pub(super) struct Takeover {
    found_legacy: bool,
    moved_root: bool,
    /// Projects with an active grant, read only during a takeover.
    connected: Vec<String>,
}

impl Takeover {
    /// Runs before the new layout is created: refuses on conflicting data,
    /// stops the old agent, then moves the folders. Opens the database only
    /// when it found an old install, while no daemon is running.
    pub(super) fn begin(runner: &dyn Runner, env: &InstallEnv) -> anyhow::Result<Self> {
        let moves = planned_moves(env)?;
        let old_service = env.service_for(LEGACY_AGENT_LABEL);
        let old_plist = env.legacy_plist_path();
        let agent_loaded = service_loaded(runner, &old_service);
        let found_legacy =
            agent_loaded || !moves.is_empty() || old_plist.exists() || env.legacy_binary().exists();
        if !found_legacy {
            return Ok(Self {
                found_legacy,
                moved_root: false,
                connected: Vec::new(),
            });
        }
        if agent_loaded {
            runner.run(
                "launchctl",
                &["bootout".to_owned(), old_service.clone()],
                None,
            )?;
            // Its database and socket are about to move.
            if !wait_until_unloaded(runner, &old_service) {
                bail!(
                    "the old wa-mcp daemon is still running. Stop it with \
                     `launchctl bootout {old_service}`, then run `plugboard install` again"
                );
            }
        }
        remove_if_present(&old_plist)?;
        let moved_root = moves.iter().any(|(_, to)| *to == env.paths.root);
        for (from, to) in &moves {
            move_folder(from, to)?;
        }
        let mut connected = Vec::new();
        if env.paths.app_db.exists() {
            let mut store = Store::open(&env.paths.app_db)?;
            relocate_media(env, &mut store)?;
            connected = store.active_projects()?;
        }
        Ok(Self {
            found_legacy,
            moved_root,
            connected,
        })
    }

    /// True if an install from before the rename was found.
    pub(super) fn found_legacy(&self) -> bool {
        self.found_legacy
    }

    /// Runs after the new agent started: fixes registrations, removes the old
    /// binary, and says what changed. `daemon_ready` is whether the new daemon
    /// answered, so the output never claims it runs before it does.
    pub(super) fn finish(
        self,
        runner: &dyn Runner,
        env: &InstallEnv,
        claude_config: &Path,
        daemon_ready: bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut lines = Vec::new();
        if self.found_legacy {
            lines.push("Took over the existing wa-mcp install.".to_owned());
        }
        if self.moved_root {
            lines.push(format!("Moved your data to {}.", env.paths.root.display()));
        }
        let regs = reregister(runner, env, claude_config)?;
        let mut list = |heading: String, projects: &[String]| {
            if !projects.is_empty() {
                lines.push(heading);
                lines.extend(projects.iter().map(|p| format!("  {p}")));
            }
        };
        list(
            "These projects now run plugboard with their existing access. \
             Restart Claude Code in each:"
                .to_owned(),
            &regs.updated,
        );
        list(
            "Claude Code couldn't be run, so these projects still use the old command. \
             Run `plugboard install` again once `claude` works:"
                .to_owned(),
            &regs.pending,
        );
        list(
            "Could not update these projects. In each, run `plugboard disconnect`, \
             then `plugboard connect --accounts <labels>`:"
                .to_owned(),
            &regs.failed,
        );
        let unfound: Vec<String> = self
            .connected
            .into_iter()
            .filter(|project| !regs.registered.contains(project))
            .collect();
        list(
            format!(
                "No Claude Code registration was found for these connected projects. If \
                 another MCP client uses one, change its command to {}:",
                env.binary().display()
            ),
            &unfound,
        );
        if let Some(note) = &regs.unreadable {
            lines.push(note.clone());
        }
        let old_binary = env.legacy_binary();
        if old_binary.exists() && old_binary != env.exe {
            // A rerun needs registrations that still name it to find them.
            if regs.pending.is_empty() && regs.unreadable.is_none() {
                remove_if_present(&old_binary)?;
                lines.push(format!("Removed the old {} command.", old_binary.display()));
            } else {
                lines.push(format!(
                    "Kept {} until every project is updated.",
                    old_binary.display()
                ));
            }
        }
        if self.found_legacy {
            lines.push(
                "Deny rules you added for wa-mcp no longer match anything. \
                 Replace them with the ones below."
                    .to_owned(),
            );
            lines.push(connect_warning(&env.paths));
        } else if lines.is_empty() {
            let access = if daemon_ready {
                "The daemon is running. No project has access yet."
            } else {
                "No project has access yet."
            };
            lines.extend([
                access.to_owned(),
                "Next: `plugboard account add <label>`, `plugboard login <label>`, then run \
                 `plugboard connect --accounts <label>` inside a project."
                    .to_owned(),
            ]);
        }
        Ok(lines)
    }
}

/// The old folders that hold files, each with its new place. Refuses before
/// anything moves if both an old folder and its new place hold files.
fn planned_moves(env: &InstallEnv) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let mut moves = Vec::new();
    for (from, to) in env.paths.legacy_moves(&env.home) {
        match std::fs::symlink_metadata(&from) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read {}", from.display()));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => bail!(
                "{} is not a folder. Move it away, then run `plugboard install` again",
                from.display()
            ),
            Ok(_) => {}
        }
        // An old layout with no files, for example recreated by a leftover
        // wa-mcp binary, has nothing to keep.
        if !holds_files(&from)? {
            remove_empty_tree(&from)?;
            continue;
        }
        if holds_files(&to)? {
            bail!(
                "both {} and {} hold data. Keep one, move the other away, then run \
                 `plugboard install` again",
                from.display(),
                to.display()
            );
        }
        moves.push((from, to));
    }
    Ok(moves)
}

/// A rename keeps the folder's modes and Time Machine exclusion. `ensure`
/// reapplies both afterwards anyway.
fn move_folder(from: &Path, to: &Path) -> anyhow::Result<()> {
    remove_empty_tree(to)?;
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    std::fs::rename(from, to)
        .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))
}

/// The database records media by absolute path. Without this, the new daemon
/// would see the moved files as untracked and delete them.
fn relocate_media(env: &InstallEnv, store: &mut Store) -> anyhow::Result<()> {
    let Some(new_cache) = env.paths.media_root.parent() else {
        return Ok(());
    };
    let old_cache = env
        .paths
        .legacy_moves(&env.home)
        .into_iter()
        .find(|(_, to)| to == new_cache)
        .map(|(from, _)| from);
    if let Some(old_cache) = old_cache {
        store.relocate_media(&old_cache, new_cache)?;
    }
    Ok(())
}

/// True if `path` is anything but a tree of empty folders.
fn holds_files(path: &Path) -> anyhow::Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(true);
    }
    for entry in std::fs::read_dir(path)? {
        if holds_files(&entry?.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Removes a tree of empty folders. `remove_dir` fails rather than delete a
/// file that appeared since `holds_files` looked.
fn remove_empty_tree(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(path)? {
        remove_empty_tree(&entry?.path())?;
    }
    std::fs::remove_dir(path).with_context(|| format!("cannot replace {}", path.display()))
}

#[derive(Default)]
struct Registrations {
    updated: Vec<String>,
    /// `claude` couldn't be run, so nothing was removed and a rerun retries.
    pending: Vec<String>,
    failed: Vec<String>,
    /// Every project with a whatsapp server registered, whatever its command.
    registered: std::collections::HashSet<String>,
    unreadable: Option<String>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Outcome {
    Updated,
    Failed,
    Pending,
}

/// Re-registers every whatsapp server in Claude Code's settings that still
/// runs the old binary, keeping its token and arguments. The store only has
/// token hashes, so those settings are the one place the token can come from.
/// Each project's own settings key is its folder, so no path has to match the
/// store's. Tokens are never printed.
fn reregister(
    runner: &dyn Runner,
    env: &InstallEnv,
    claude_config: &Path,
) -> anyhow::Result<Registrations> {
    let mut result = Registrations::default();
    let config = match std::fs::read_to_string(claude_config) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(config) => config,
            Err(_) => {
                result.unreadable = Some(format!(
                    "Could not read Claude Code's settings in {}, so no project \
                     registration was updated.",
                    claude_config.display()
                ));
                return Ok(result);
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(e) => return Err(e).context("cannot read Claude Code's settings"),
    };
    let Some(projects) = config["projects"].as_object() else {
        return Ok(result);
    };
    let old_binary = env.legacy_binary().display().to_string();
    let new_binary = env.binary().display().to_string();
    for (project, settings) in projects {
        let cwd = Path::new(project);
        let mut outcome = None;
        for server in [MAIN_SERVER, CHANNEL_SERVER] {
            let entry = &settings["mcpServers"][server];
            if entry.is_null() {
                continue;
            }
            result.registered.insert(project.clone());
            // A folder that's gone never starts the server, so leave it.
            if entry["command"].as_str() != Some(old_binary.as_str()) || !cwd.is_dir() {
                continue;
            }
            let this = match add_command(server, entry, &new_binary) {
                None => Outcome::Failed,
                Some(add) => {
                    let remove = ["mcp", "remove", "--scope", "local", server].map(str::to_owned);
                    match runner.run("claude", &remove, Some(cwd)) {
                        Err(_) => Outcome::Pending,
                        Ok(_) => match runner.run("claude", &add, Some(cwd)) {
                            Ok(output) if output.success => Outcome::Updated,
                            _ => Outcome::Failed,
                        },
                    }
                }
            };
            outcome = outcome.max(Some(this));
        }
        match outcome {
            Some(Outcome::Updated) => result.updated.push(project.clone()),
            Some(Outcome::Failed) => result.failed.push(project.clone()),
            Some(Outcome::Pending) => result.pending.push(project.clone()),
            None => {}
        }
    }
    Ok(result)
}

/// `claude mcp add` arguments that run `binary` with the entry's environment
/// and arguments. `None` if the entry isn't plain strings.
fn add_command(server: &str, entry: &Value, binary: &str) -> Option<Vec<String>> {
    let mut call: Vec<String> = ["mcp", "add", "--scope", "local", server]
        .map(str::to_owned)
        .to_vec();
    if let Some(vars) = entry.get("env").filter(|v| !v.is_null()) {
        for (key, value) in vars.as_object()? {
            call.push("-e".to_owned());
            call.push(format!("{key}={}", value.as_str()?));
        }
    }
    call.push("--".to_owned());
    call.push(binary.to_owned());
    if let Some(args) = entry.get("args").filter(|v| !v.is_null()) {
        for arg in args.as_array()? {
            call.push(arg.as_str()?.to_owned());
        }
    }
    Some(call)
}
