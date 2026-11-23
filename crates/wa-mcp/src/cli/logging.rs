//! Daemon logging to a private file.

use serde::Deserialize;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use tracing::Subscriber;
use tracing_subscriber::EnvFilter;

#[derive(Deserialize)]
struct Config {
    log_level: Option<String>,
}

/// The configured level, defaulting to `info`.
pub fn log_level(config: &Path) -> String {
    std::fs::read_to_string(config)
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
        .and_then(|config| config.log_level)
        .unwrap_or_else(|| "info".to_owned())
}

pub fn file_subscriber(path: &Path, level: &str) -> io::Result<impl Subscriber + Send + Sync> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    Ok(tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .finish())
}
