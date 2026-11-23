//! Owner alerts. Messages carry an account label and status only.

use std::process::{Command, Stdio};
use std::sync::Mutex;

pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

/// Posts through `osascript`. Values travel only as arguments, never inside the
/// script. The native notification crate reported success without showing
/// anything on this platform.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacNotifier;

impl Notifier for MacNotifier {
    fn notify(&self, title: &str, body: &str) {
        let mut command = Command::new("/usr/bin/osascript");
        command
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                title,
                body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A separate thread reaps the child so an alert can't block the daemon.
        std::thread::spawn(move || {
            if command.status().is_err() {
                tracing::warn!("could not post a notification");
            }
        });
    }
}

/// Keeps notifications in memory for tests.
#[derive(Debug, Default)]
pub struct RecordingNotifier {
    notes: Mutex<Vec<(String, String)>>,
}

impl RecordingNotifier {
    pub fn notes(&self) -> Vec<(String, String)> {
        self.notes.lock().expect("notes lock").clone()
    }
}

impl Notifier for RecordingNotifier {
    fn notify(&self, title: &str, body: &str) {
        self.notes
            .lock()
            .expect("notes lock")
            .push((title.to_owned(), body.to_owned()));
    }
}
