//! Probe: does `LAContext.evaluatePolicy(.deviceOwnerAuthentication)` show a
//! prompt when run from a launchd agent? Appends `approved`, `denied`, or
//! `error: <reason>` to the log path given as the only optional argument.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::mpsc;

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LAContext, LAPolicy};

/// `LAError` codes that mean the owner declined: authentication failed (-1),
/// user cancel (-2), user chose the fallback button (-3).
const DENIED_CODES: [isize; 3] = [-1, -2, -3];

fn evaluate() -> String {
    let (tx, rx) = mpsc::channel::<String>();
    let reply = RcBlock::new(move |ok: Bool, err: *mut NSError| {
        let outcome = if ok.as_bool() {
            "approved".to_string()
        } else if err.is_null() {
            "error: no error object".to_string()
        } else {
            // SAFETY: LocalAuthentication passes a valid NSError when `ok` is false.
            let err = unsafe { &*err };
            if DENIED_CODES.contains(&err.code()) {
                "denied".to_string()
            } else {
                format!(
                    "error: {} (code {})",
                    err.localizedDescription(),
                    err.code()
                )
            }
        };
        let _ = tx.send(outcome);
    });
    let reason = NSString::from_str("Plugboard Touch ID probe");
    // SAFETY: the reply block only sends on a channel, so it is Send-safe.
    unsafe {
        let ctx = LAContext::new();
        ctx.evaluatePolicy_localizedReason_reply(
            LAPolicy::DeviceOwnerAuthentication,
            &reason,
            &reply,
        );
        rx.recv()
            .unwrap_or_else(|e| format!("error: reply channel closed: {e}"))
    }
}

fn main() {
    let outcome = evaluate();
    match std::env::args().nth(1) {
        Some(path) => {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap_or_else(|e| panic!("open {path}: {e}"));
            writeln!(f, "{outcome}").expect("write log");
        }
        None => println!("{outcome}"),
    }
}
