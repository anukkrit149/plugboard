//! Proof that the owner is present, required for privileged actions.

use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("owner authentication was denied")]
    Denied,
    #[error("owner authentication is unavailable: {0}")]
    Unavailable(String),
}

#[async_trait]
pub trait OwnerAuth: Send + Sync {
    /// `reason` is shown in the system prompt. It must not contain message text.
    async fn confirm(&self, reason: &str) -> Result<(), AuthError>;
}

/// Test double with a switchable answer.
#[derive(Debug)]
pub struct FakeOwnerAuth {
    allowed: AtomicBool,
    calls: AtomicUsize,
    reasons: Mutex<Vec<String>>,
}

impl FakeOwnerAuth {
    pub fn allow() -> Self {
        Self {
            allowed: AtomicBool::new(true),
            calls: AtomicUsize::new(0),
            reasons: Mutex::default(),
        }
    }

    pub fn deny() -> Self {
        Self {
            allowed: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            reasons: Mutex::default(),
        }
    }

    pub fn set_allowed(&self, allowed: bool) {
        self.allowed.store(allowed, Ordering::SeqCst);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The text of every prompt shown so far, oldest first.
    pub fn reasons(&self) -> Vec<String> {
        self.reasons.lock().expect("reasons lock").clone()
    }
}

#[async_trait]
impl OwnerAuth for FakeOwnerAuth {
    async fn confirm(&self, reason: &str) -> Result<(), AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.reasons
            .lock()
            .expect("reasons lock")
            .push(reason.to_owned());
        if self.allowed.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(AuthError::Denied)
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::MacOwnerAuth;

#[cfg(target_os = "macos")]
mod mac {
    use super::{AuthError, OwnerAuth};
    use async_trait::async_trait;
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};
    use std::sync::mpsc;

    /// `LAError` codes for a person declining: failed, user cancel, fallback,
    /// and system cancel.
    const DECLINED: [isize; 4] = [-1, -2, -3, -4];

    /// Touch ID or the macOS password, verified from the launchd context.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct MacOwnerAuth;

    fn evaluate(reason: &str) -> Result<(), AuthError> {
        let (tx, rx) = mpsc::channel::<Result<(), AuthError>>();
        let reply = RcBlock::new(move |ok: Bool, err: *mut NSError| {
            let outcome = if ok.as_bool() {
                Ok(())
            } else if err.is_null() {
                Err(AuthError::Unavailable("no error detail".to_owned()))
            } else {
                // SAFETY: LocalAuthentication passes a valid NSError when `ok` is false.
                let code = unsafe { &*err }.code();
                if DECLINED.contains(&code) {
                    Err(AuthError::Denied)
                } else {
                    Err(AuthError::Unavailable(format!("code {code}")))
                }
            };
            let _ = tx.send(outcome);
        });
        let reason = NSString::from_str(reason);
        // SAFETY: the reply block only sends on a channel.
        unsafe {
            let context = LAContext::new();
            context.evaluatePolicy_localizedReason_reply(
                LAPolicy::DeviceOwnerAuthentication,
                &reason,
                &reply,
            );
        }
        rx.recv()
            .unwrap_or_else(|_| Err(AuthError::Unavailable("no reply".to_owned())))
    }

    #[async_trait]
    impl OwnerAuth for MacOwnerAuth {
        async fn confirm(&self, reason: &str) -> Result<(), AuthError> {
            let reason = reason.to_owned();
            tokio::task::spawn_blocking(move || evaluate(&reason))
                .await
                .unwrap_or_else(|_| Err(AuthError::Unavailable("prompt failed".to_owned())))
        }
    }
}
