//! Connection setup, pragmas, and append-only migrations.

use crate::StoreError;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Each entry is applied once, in order. `PRAGMA user_version` records how
/// many have run. Only ever append.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_account_stats.sql"),
    include_str!("../migrations/003_account_descriptions.sql"),
    include_str!("../migrations/004_chat_aliases.sql"),
];

/// The `app.db` handle. Single-writer: wrap it in a `StoreHandle` to share it.
pub struct Store {
    pub(crate) conn: Connection,
    /// Per-install key for audit hashes. Never printed or logged.
    pub(crate) audit_salt: [u8; 32],
}

impl Store {
    /// Open (creating if needed) the database at `path` with private
    /// permissions, apply pragmas, and run pending migrations.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        // Create the file 0600 and tighten an existing one before SQLite
        // touches it, so the -wal and -shm files it derives are private too.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        set_private(path)?;

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn)?;
        let mut store = Self {
            conn,
            audit_salt: [0; 32],
        };
        store.migrate()?;
        store.audit_salt = store.load_or_create_salt()?;
        for suffix in ["-wal", "-shm"] {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            let side = std::path::PathBuf::from(side);
            if side.exists() {
                set_private(&side)?;
            }
        }
        Ok(store)
    }

    fn load_or_create_salt(&self) -> Result<[u8; 32], StoreError> {
        let mut fresh = [0u8; 32];
        getrandom::fill(&mut fresh)
            .map_err(|_| StoreError::Io("no system randomness".to_owned()))?;
        // First writer wins; later opens read the stored value.
        self.conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('audit_salt', ?1)",
            [fresh.as_slice()],
        )?;
        let stored: Vec<u8> =
            self.conn
                .query_row("SELECT value FROM meta WHERE key = 'audit_salt'", [], |r| {
                    r.get(0)
                })?;
        stored.try_into().map_err(|_| StoreError::InvalidState)
    }

    fn migrate(&mut self) -> Result<(), StoreError> {
        let current: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let current = usize::try_from(current).map_err(|_| StoreError::InvalidState)?;
        if current > MIGRATIONS.len() {
            // Database written by a newer build: refuse rather than guess.
            return Err(StoreError::InvalidState);
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(current) {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(sql)?;
            tx.execute_batch(&format!("PRAGMA user_version = {}", index + 1))?;
            tx.commit()?;
        }
        Ok(())
    }
}

fn apply_pragmas(conn: &Connection) -> Result<(), StoreError> {
    // journal_mode returns a row, so it cannot go through execute_batch.
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::InvalidState);
    }
    conn.execute_batch(
        "PRAGMA secure_delete = ON;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = FULL;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8192;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    Ok(())
}

pub(crate) fn set_private(path: &Path) -> Result<(), StoreError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pragmas_are_set() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("app.db")).unwrap();
        let pragma = |name: &str| -> String {
            store
                .conn
                .query_row(&format!("PRAGMA {name}"), [], |r| {
                    r.get::<_, rusqlite::types::Value>(0)
                })
                .map(|v| match v {
                    rusqlite::types::Value::Integer(n) => n.to_string(),
                    rusqlite::types::Value::Text(t) => t,
                    _ => String::new(),
                })
                .unwrap()
        };
        assert_eq!(pragma("journal_mode"), "wal");
        assert_eq!(pragma("secure_delete"), "1");
        assert_eq!(pragma("foreign_keys"), "1");
        assert_eq!(pragma("temp_store"), "2");
        assert_eq!(pragma("synchronous"), "2");
    }
}
