//! Takes over an install from before the project was renamed from wa-mcp to
//! Plugboard: stops the old launchd agent, moves the data, cache and log
//! folders, and points each project's Claude Code registration at the new
//! binary with the token it already has. Every step checks the current state
//! first, so an interrupted install can simply be run again.

use super::connect::{CHANNEL_SERVER, MAIN_SERVER, connect_warning};
use super::install::{InstallEnv, LEGACY_AGENT_LABEL, Runner, remove_if_present, service_loaded};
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
}

impl Takeover {
    /// Runs before the new layout is created: refuses on conflicting data,
    /// stops the old agent, then moves the folders.
    pub(super) fn begin(runner: &dyn Runner, env: &InstallEnv) -> anyhow::Result<Self> {
        let moves = planned_moves(env)?;
        let old_service = env.service_for(LEGACY_AGENT_LABEL);
        let old_plist = env.legacy_plist_path();
        let agent_loaded = service_loaded(runner, &old_service);
        let found_legacy =
            agent_loaded || !moves.is_empty() || old_plist.exists() || env.legacy_binary().exists();
        if agent_loaded {
            runner.run(
                "launchctl",
                &["bootout".to_owned(), old_service.clone()],
                None,
            )?;
            // Its database and socket are about to move.
            if service_loaded(runner, &old_service) {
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
        relocate_media(env)?;
        Ok(Self {
            found_legacy,
            moved_root,
        })
    }

    /// Runs after the new agent started: fixes registrations, removes the old
    /// binary, and says what changed.
    pub(super) fn finish(
        self,
        runner: &dyn Runner,
        env: &InstallEnv,
        claude_config: &Path,
    ) -> anyhow::Result<Vec<String>> {
        let mut lines = Vec::new();
        if self.found_legacy {
            lines.push("Took over the existing wa-mcp install.".to_owned());
        }
        if self.moved_root {
            lines.push(format!("Moved your data to {}.", env.paths.root.display()));
        }
        let projects = reregister(runner, env, claude_config)?;
        if !projects.updated.is_empty() {
            lines.push(
                "These projects now run plugboard with their existing access. \
                 Restart Claude Code in each:"
                    .to_owned(),
            );
            lines.extend(projects.updated.iter().map(|p| format!("  {p}")));
        }
        if !projects.failed.is_empty() {
            lines.push(
                "Could not update these projects. In each, run `plugboard disconnect`, \
                 then `plugboard connect --accounts <labels>`:"
                    .to_owned(),
            );
            lines.extend(projects.failed.iter().map(|p| format!("  {p}")));
        }
        if self.found_legacy && !projects.unregistered.is_empty() {
            lines.push(format!(
                "These connected projects aren't registered with Claude Code. If another \
                 MCP client uses one, change its command to {}:",
                env.binary().display()
            ));
            lines.extend(projects.unregistered.iter().map(|p| format!("  {p}")));
        }
        if let Some(note) = projects.unreadable {
            lines.push(note);
        }
        let old_binary = env.legacy_binary();
        if old_binary.exists() && old_binary != env.exe {
            remove_if_present(&old_binary)?;
            lines.push(format!("Removed the old {} command.", old_binary.display()));
        }
        if self.found_legacy {
            lines.push(
                "Deny rules you added for wa-mcp no longer match anything. \
                 Replace them with the ones below."
                    .to_owned(),
            );
            lines.push(connect_warning(&env.paths));
        } else if lines.is_empty() {
            lines.extend([
                "The daemon is running. No project has access yet.".to_owned(),
                "Next: `plugboard account add <label>`, `plugboard login <label>`, then run \
                 `plugboard connect --accounts <label>` inside a project."
                    .to_owned(),
            ]);
        }
        Ok(lines)
    }
}

/// The old folders that still exist, each with its new place. Refuses before
/// anything changes if both an old folder and its new place hold files.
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
fn relocate_media(env: &InstallEnv) -> anyhow::Result<()> {
    let Some(new_cache) = env.paths.media_root.parent() else {
        return Ok(());
    };
    let old_cache = env
        .paths
        .legacy_moves(&env.home)
        .into_iter()
        .find(|(_, to)| to == new_cache)
        .map(|(from, _)| from);
    let (Some(old_cache), true) = (old_cache, env.paths.app_db.exists()) else {
        return Ok(());
    };
    Store::open(&env.paths.app_db)?.relocate_media(&old_cache, new_cache)?;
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
    failed: Vec<String>,
    unregistered: Vec<String>,
    unreadable: Option<String>,
}

/// Re-registers every server that still runs the old binary, keeping its
/// token and arguments. The store only has token hashes, so Claude Code's
/// settings are the one place the token can come from. Tokens are never
/// printed.
fn reregister(
    runner: &dyn Runner,
    env: &InstallEnv,
    claude_config: &Path,
) -> anyhow::Result<Registrations> {
    let mut result = Registrations::default();
    if !env.paths.app_db.exists() {
        return Ok(result);
    }
    let projects = Store::open(&env.paths.app_db)?.active_projects()?;
    if projects.is_empty() {
        return Ok(result);
    }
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
        Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(e).context("cannot read Claude Code's settings"),
    };
    let old_binary = env.legacy_binary().display().to_string();
    let new_binary = env.binary().display().to_string();
    for project in projects {
        let servers = &config["projects"][project.as_str()]["mcpServers"];
        let cwd = Path::new(&project);
        let mut registered = false;
        let mut touched = false;
        let mut ok = true;
        for server in [MAIN_SERVER, CHANNEL_SERVER] {
            let entry = &servers[server];
            if entry.is_null() {
                continue;
            }
            registered = true;
            if entry["command"].as_str() != Some(old_binary.as_str()) {
                continue;
            }
            touched = true;
            let Some(add) = add_command(server, entry, &new_binary) else {
                ok = false;
                continue;
            };
            if !cwd.is_dir() {
                ok = false;
                continue;
            }
            let remove = ["mcp", "remove", "--scope", "local", server].map(str::to_owned);
            let removed = runner.run("claude", &remove, Some(cwd));
            let added = removed.and_then(|_| runner.run("claude", &add, Some(cwd)));
            if !added.is_ok_and(|output| output.success) {
                ok = false;
            }
        }
        match (registered, touched, ok) {
            (false, _, _) => result.unregistered.push(project),
            (true, true, true) => result.updated.push(project),
            (true, true, false) => result.failed.push(project),
            (true, false, _) => {}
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
