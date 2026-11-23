//! On-disk layout. Directories are 0700 and files 0600, fixed up even when
//! they already exist with looser modes.

use crate::StoreError;
use std::fs::DirBuilder;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use wa_domain::AccountLabel;

const HOME_VAR: &str = "WA_MCP_HOME";

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub app_db: PathBuf,
    pub socket: PathBuf,
    pub accounts: PathBuf,
    pub media_root: PathBuf,
    pub logs: PathBuf,
    /// Run `tmutil` and write `.metadata_never_index`. Only for the real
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
        let library = home.join("Library");
        let root = library.join("Application Support").join("wa-mcp");
        Ok(Self {
            config: root.join("config.toml"),
            app_db: root.join("app.db"),
            socket: root.join("run").join("daemon.sock"),
            accounts: root.join("accounts"),
            media_root: library.join("Caches").join("wa-mcp").join("grants"),
            logs: library.join("Logs").join("wa-mcp"),
            root,
            system_hooks: true,
        })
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

    /// Spotlight marker plus Time Machine exclusion. Both must succeed: backups
    /// of private messages are a privacy leak, so failure is an error. Messages
    /// carry no path data.
    fn exclude_from_indexing(&self, tmutil: &Path) -> Result<(), StoreError> {
        use std::os::unix::fs::OpenOptionsExt;
        let marker = self.root.join(".metadata_never_index");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&marker)
            .map_err(|_| StoreError::Io("cannot write .metadata_never_index".to_owned()))?;
        crate::schema::set_private(&marker)?;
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
            Path::new("/Users/me/Library/Application Support/wa-mcp")
        );
        assert_eq!(
            p.media_root,
            Path::new("/Users/me/Library/Caches/wa-mcp/grants")
        );
        assert_eq!(p.logs, Path::new("/Users/me/Library/Logs/wa-mcp"));
        assert!(p.system_hooks);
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
        assert!(p.root.join(".metadata_never_index").exists());
    }
}
