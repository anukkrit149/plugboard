//! Downloaded media: safe file types, disk limits, and cleanup after a crash.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_DOWNLOADS: usize = 2;
pub(crate) const MEDIA_QUOTA_BYTES: u64 = 1024 * 1024 * 1024;

/// The type and extension to report. The sender's text is never passed through.
pub(crate) fn canonical(mime: &str) -> (&'static str, &'static str) {
    match mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/jpeg" => ("image/jpeg", "jpg"),
        "image/png" => ("image/png", "png"),
        "image/webp" => ("image/webp", "webp"),
        "image/gif" => ("image/gif", "gif"),
        "video/mp4" => ("video/mp4", "mp4"),
        "audio/ogg" => ("audio/ogg", "ogg"),
        "audio/mpeg" => ("audio/mpeg", "mp3"),
        "audio/mp4" => ("audio/mp4", "m4a"),
        "application/pdf" => ("application/pdf", "pdf"),
        "text/plain" => ("text/plain", "txt"),
        _ => ("application/octet-stream", "bin"),
    }
}

/// Bytes used by regular files directly inside a grant's media directory.
pub(crate) fn used_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(fs::Metadata::is_file)
        .fold(0, |total, meta| total.saturating_add(meta.len()))
}

/// Removes files the store doesn't track, such as a download cut off by a crash.
pub(crate) fn remove_untracked(media_root: &Path, tracked: &HashSet<PathBuf>) {
    let Ok(grants) = fs::read_dir(media_root) else {
        return;
    };
    for grant in grants.flatten() {
        if !grant.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(grant.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if file.file_type().is_ok_and(|kind| kind.is_file()) && !tracked.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Limits concurrent downloads and stops two fetching the same file.
#[derive(Default)]
pub(crate) struct DownloadSlots {
    active: Mutex<HashSet<(i64, i64)>>,
}

pub(crate) struct DownloadGuard {
    slots: Arc<DownloadSlots>,
    key: (i64, i64),
}

impl DownloadSlots {
    pub(crate) fn try_begin(self: &Arc<Self>, message: i64, grant: i64) -> Option<DownloadGuard> {
        let key = (message, grant);
        let mut active = self.active.lock().expect("download lock");
        if active.len() >= MAX_DOWNLOADS || !active.insert(key) {
            return None;
        }
        Some(DownloadGuard {
            slots: Arc::clone(self),
            key,
        })
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        self.slots
            .active
            .lock()
            .expect("download lock")
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_capped_and_the_same_file_runs_once() {
        let slots = Arc::new(DownloadSlots::default());
        let first = slots.try_begin(1, 1).expect("first download");
        assert!(slots.try_begin(1, 1).is_none());
        let second = slots.try_begin(2, 1).expect("second download");
        assert!(slots.try_begin(3, 1).is_none());
        drop(first);
        assert!(slots.try_begin(3, 1).is_some());
        drop(second);
    }
}
