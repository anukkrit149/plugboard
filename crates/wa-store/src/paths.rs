//! On-disk layout. Directories are 0700 and files 0600, fixed up even when
//! they already exist with looser modes.

use crate::StoreError;
use std::fs::DirBuilder;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use wa_domain::AccountLabel;

const HOME_VAR: &str = "WA_MCP_HOME";
/// The folder name under Application Support, Caches and Logs.
const APP_DIR: &str = "plugboard";
/// The name used before the project became Plugboard.
const LEGACY_APP_DIR: &str = "wa-mcp";

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub app_db: PathBuf,
    pub socket: PathBuf,
    pub accounts: PathBuf,
    pub media_root: PathBuf,
    pub logs: PathBuf,
    /// Run `tmutil` to exclude data from backups. Only for the real
    /// default location, never for an override or a test root.
    system_hooks: bool,
}

impl Paths {
    /// Everything under one explicit root. No Time Machine or Spotlight hooks.
    pub fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config: root.join("config.toml"),
            app_db: root.join("app.db"),
            socket: root.join("run").join("daemon.sock"),
            accounts: root.join("accounts"),
            media_root: root.join("cache").join("grants"),
            logs: root.join("logs"),
            root,
            system_hooks: false,
        }
    }

    /// `WA_MCP_HOME` if set and non-empty, otherwise the real macOS layout.
    pub fn resolve() -> Result<Self, StoreError> {
        let override_home = std::env::var_os(HOME_VAR);
        let home = std::env::var_os("HOME");
        Self::from_env_values(override_home.as_deref(), home.as_deref())
    }

    pub(crate) fn from_env_values(
        override_home: Option<&std::ffi::OsStr>,
        home: Option<&std::ffi::OsStr>,
    ) -> Result<Self, StoreError> {
        if let Some(root) = override_home.filter(|v| !v.is_empty()) {
            return Ok(Self::under(root));
        }
        let home = home
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| StoreError::Io("HOME is not set".to_owned()))?;
        Ok(Self::for_home(&home))
    }

    /// The real macOS layout under `home`, with Time Machine exclusion.
    pub fn for_home(home: &Path) -> Self {
        let library = home.join("Library");
        // Spotlight skips `.noindex` folders. A `.metadata_never_index` marker
        // inside the folder does not stop it on current macOS.
        let root = library
            .join("Application Support")
            .join(format!("{APP_DIR}.noindex"));
        Self {
            config: root.join("config.toml"),
            app_db: root.join("app.db"),
            socket: root.join("run").join("daemon.sock"),
            accounts: root.join("accounts"),
            media_root: library.join("Caches").join(APP_DIR).join("grants"),
            logs: library.join("Logs").join(APP_DIR),
            root,
            system_hooks: true,
        }
    }

    /// The same layout without running `tmutil`, for tests.
    pub fn without_system_hooks(mut self) -> Self {
        self.system_hooks = false;
        self
    }

    /// The data, cache and log folders of a wa-mcp install under `home`, each
    /// as (old, new). Empty unless this is the default layout for `home`: an
    /// override root never had the old name in it.
    pub fn legacy_moves(&self, home: &Path) -> Vec<(PathBuf, PathBuf)> {
        if self.root != Self::for_home(home).root {
            return Vec::new();
        }
        let library = home.join("Library");
        let mut moves = vec![(
            library
                .join("Application Support")
                .join(format!("{LEGACY_APP_DIR}.noindex")),
            self.root.clone(),
        )];
        if let Some(cache) = self.media_root.parent() {
            moves.push((
                library.join("Caches").join(LEGACY_APP_DIR),
                cache.to_path_buf(),
            ));
        }
        moves.push((library.join("Logs").join(LEGACY_APP_DIR), self.logs.clone()));
        moves
    }

    /// Create every directory 0700 and tighten any that already exist, plus
    /// existing config and database files (0600).
    pub fn ensure(&self) -> Result<(), StoreError> {
        let run_dir = self.socket.parent().map(Path::to_path_buf);
        let cache_root = self.media_root.parent().map(Path::to_path_buf);
        let mut dirs: Vec<&Path> = vec![&self.root];
        dirs.extend(run_dir.as_deref());
        dirs.push(&self.accounts);
        dirs.extend(cache_root.as_deref());
        dirs.push(&self.media_root);
        dirs.push(&self.logs);
        for dir in dirs {
            ensure_private_dir(dir)?;
        }
        for file in [&self.config, &self.app_db] {
            if file.exists() {
                crate::schema::set_private(file)?;
            }
        }
        if self.system_hooks {
            self.exclude_from_indexing(Path::new("/usr/bin/tmutil"))?;
        }
        Ok(())
    }

    /// Backups of private messages are a privacy leak, so failure is an error.
    fn exclude_from_indexing(&self, tmutil: &Path) -> Result<(), StoreError> {
        let status = std::process::Command::new(tmutil)
            .arg("addexclusion")
            .arg(&self.root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => Ok(()),
            _ => Err(StoreError::Io("tmutil addexclusion failed".to_owned())),
        }
    }

    pub fn protocol_db(&self, a: &AccountLabel) -> PathBuf {
        self.accounts.join(a.as_str()).join("protocol.db")
    }

    pub fn grant_media(&self, id: i64) -> PathBuf {
        self.media_root.join(id.to_string())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(StoreError::InvalidState);
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Err(e) => return Err(e.into()),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn override_wins_and_disables_system_hooks() {
        let p =
            Paths::from_env_values(Some(OsStr::new("/x/home")), Some(OsStr::new("/u"))).unwrap();
        assert_eq!(p.root, Path::new("/x/home"));
        assert_eq!(p.app_db, Path::new("/x/home/app.db"));
        assert!(!p.system_hooks);
    }

    #[test]
    fn empty_override_falls_back_to_the_macos_layout() {
        let p =
            Paths::from_env_values(Some(OsStr::new("")), Some(OsStr::new("/Users/me"))).unwrap();
        assert_eq!(
            p.root,
            Path::new("/Users/me/Library/Application Support/plugboard.noindex")
        );
        assert_eq!(
            p.media_root,
            Path::new("/Users/me/Library/Caches/plugboard/grants")
        );
        assert_eq!(p.logs, Path::new("/Users/me/Library/Logs/plugboard"));
        assert!(p.system_hooks);
    }

    #[test]
    fn legacy_moves_map_each_old_wa_mcp_folder_to_its_new_place() {
        let home = Path::new("/Users/me");
        let p = Paths::for_home(home);
        let lib = "/Users/me/Library";
        let pairs: Vec<(String, String)> = p
            .legacy_moves(home)
            .into_iter()
            .map(|(from, to)| (from.display().to_string(), to.display().to_string()))
            .collect();
        assert_eq!(
            pairs,
            [
                (
                    format!("{lib}/Application Support/wa-mcp.noindex"),
                    format!("{lib}/Application Support/plugboard.noindex"),
                ),
                (
                    format!("{lib}/Caches/wa-mcp"),
                    format!("{lib}/Caches/plugboard"),
                ),
                (
                    format!("{lib}/Logs/wa-mcp"),
                    format!("{lib}/Logs/plugboard")
                ),
            ]
        );
        assert!(!p.clone().without_system_hooks().system_hooks);
    }

    #[test]
    fn an_override_root_has_nothing_to_move() {
        let p = Paths::under("/x/home");
        assert!(p.legacy_moves(Path::new("/Users/me")).is_empty());
        let other = Paths::for_home(Path::new("/Users/someone"));
        assert!(other.legacy_moves(Path::new("/Users/me")).is_empty());
    }

    #[test]
    fn no_home_and_no_override_is_an_error() {
        assert!(Paths::from_env_values(None, None).is_err());
    }

    #[test]
    fn failed_time_machine_exclusion_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = Paths::under(dir.path().join("home"));
        p.ensure().unwrap();
        // Never runs the real tmutil.
        assert!(
            p.exclude_from_indexing(Path::new("/usr/bin/false"))
                .is_err()
        );
        assert!(
            p.exclude_from_indexing(Path::new("/nonexistent/tmutil"))
                .is_err()
        );
        assert!(p.exclude_from_indexing(Path::new("/usr/bin/true")).is_ok());
    }
}
