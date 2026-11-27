//! Every outgoing message passes through here. Policy lives in the daemon, so it
//! doesn't depend on any client's permission prompts.

use crate::{AuthError, Clock, DaemonError, OwnerAuth, Supervisor};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use wa_domain::{
    AccountLabel, AccountStatus, ChatRef, Grant, OutboxState, RateLimiter, RefuseReason,
    RetryAfterMs, SendContext, SendDecision, SendMode, decide_send,
};
use wa_session::{SendFailure, SentMessage, WhatsAppSession};
use wa_store::{AuditEntry, OutboxItem, StoreError, StoreHandle};

const LIMITER_WINDOW_MS: i64 = 3_600_000;
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// Stops a looping agent from filling the owner's approval queue.
const MAX_PENDING_PER_ACCOUNT: usize = 50;
const PENDING_RETRY_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitResult {
    pub outbox_id: i64,
    pub state: OutboxState,
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error("send refused: {0:?}")]
    Refused(RefuseReason),
    #[error("rate limited, retry in {} ms", .0.0)]
    RateLimited(RetryAfterMs),
    #[error("owner approval was denied")]
    AuthDenied,
    #[error("account is not connected")]
    AccountUnavailable,
    #[error("not found")]
    NotFound,
    #[error("invalid state")]
    InvalidState,
    #[error("store error: {0}")]
    Store(String),
}

impl From<StoreError> for GateError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => Self::NotFound,
            StoreError::InvalidState => Self::InvalidState,
            StoreError::AccountNotGranted => Self::Refused(RefuseReason::AccountNotGranted),
            other => Self::Store(other.to_string()),
        }
    }
}

pub struct SendGate {
    store: StoreHandle,
    supervisor: Arc<Supervisor>,
    auth: Arc<dyn OwnerAuth>,
    clock: Arc<dyn Clock>,
    limiter: Mutex<RateLimiter>,
}

impl SendGate {
    pub fn new(
        store: StoreHandle,
        supervisor: Arc<Supervisor>,
        auth: Arc<dyn OwnerAuth>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            supervisor,
            auth,
            clock,
            limiter: Mutex::new(RateLimiter::new()),
        }
    }

    fn now(&self) -> (i64, u64) {
        let now = self.clock.now_ms();
        (now, now.max(0) as u64)
    }

    /// Marks sends interrupted by a crash as unknown, and restores rate limits.
    pub async fn recover(&self) -> Result<usize, DaemonError> {
        let (now, _) = self.now();
        let interrupted = self
            .store
            .call(move |s| s.outbox_mark_interrupted(now))
            .await?;
        let since = now.saturating_sub(LIMITER_WINDOW_MS);
        let recent = self
            .store
            .call(move |s| s.outbox_recent_sends(since))
            .await?;
        let mut limiter = self.limiter.lock().await;
        for (account, chat, ms) in recent {
            limiter.record(&account, &chat, ms.max(0) as u64);
        }
        Ok(interrupted)
    }

    /// Carries an account's recent sends over to its new label, so a rename
    /// doesn't reset its rate limits.
    pub async fn rename_account(&self, from: &AccountLabel, to: &AccountLabel) {
        self.limiter.lock().await.rename_account(from, to);
    }

    /// The live session, if the account can send right now.
    fn connected_session(
        &self,
        account: &AccountLabel,
    ) -> Result<Arc<dyn WhatsAppSession>, GateError> {
        if self.supervisor.status(account) != Some(AccountStatus::Connected) {
            return Err(GateError::AccountUnavailable);
        }
        self.supervisor
            .session(account)
            .ok_or(GateError::AccountUnavailable)
    }

    async fn audit(
        &self,
        action: &'static str,
        account: &AccountLabel,
        grant_id: Option<i64>,
        chat: &str,
        text: Option<&str>,
        outcome: &'static str,
    ) {
        let (now, _) = self.now();
        let (account, chat, text) = (account.clone(), chat.to_owned(), text.map(str::to_owned));
        let written = self
            .store
            .call(move |s| {
                let chat_hash = Some(s.audit_hash(&chat)?);
                let text_hash = text.as_deref().map(|t| s.audit_hash(t)).transpose()?;
                s.audit(AuditEntry {
                    ts_ms: now,
                    action: action.to_owned(),
                    account: Some(account),
                    grant_id,
                    chat_hash,
                    text_hash,
                    outcome: outcome.to_owned(),
                })
            })
            .await;
        if written.is_err() {
            tracing::error!("could not write an audit record");
        }
    }

    /// Accepts a send: it goes out now, waits for approval, or is refused.
    pub async fn submit(
        &self,
        g: &Grant,
        a: &AccountLabel,
        chat: &ChatRef,
        text: &str,
    ) -> Result<SubmitResult, GateError> {
        // Before any lookup, so the answer can't reveal which accounts exist.
        if !g.accounts.contains(a) {
            let attempted = String::from(chat.clone());
            self.audit(
                "send.refused",
                a,
                Some(g.id),
                &attempted,
                Some(text),
                "refused",
            )
            .await;
            return Err(GateError::Refused(RefuseReason::AccountNotGranted));
        }
        let (account, target) = (a.clone(), chat.clone());
        let (canonical, exists, allowlisted, mode) = self
            .store
            .call(move |s| {
                let (canonical, exists) = s.resolve_chat(&account, &target)?;
                let allowlisted = s.is_allowlisted(&account, &canonical)?;
                let mode = s.send_mode(&account)?;
                Ok((canonical, exists, allowlisted, mode))
            })
            .await?;
        // A first message to a new chat always needs the owner.
        let decision = decide_send(&SendContext {
            grant: g,
            account: a,
            mode,
            allowlisted: allowlisted && exists,
            text,
        });
        match decision {
            SendDecision::Refuse(reason) => {
                self.audit(
                    "send.refused",
                    a,
                    Some(g.id),
                    &canonical,
                    Some(text),
                    "refused",
                )
                .await;
                Err(GateError::Refused(reason))
            }
            SendDecision::HoldForApproval => self.hold(g, a, &canonical, text).await,
            SendDecision::SendNow => self.send_now(g, a, &canonical, text).await,
        }
    }

    async fn hold(
        &self,
        g: &Grant,
        a: &AccountLabel,
        canonical: &str,
        text: &str,
    ) -> Result<SubmitResult, GateError> {
        let (now, _) = self.now();
        let (grant, account, chat, body) =
            (g.clone(), a.clone(), canonical.to_owned(), text.to_owned());
        let created = self
            .store
            .call(move |s| {
                let pending = s
                    .outbox_pending()?
                    .iter()
                    .filter(|item| item.account == account)
                    .count();
                if pending >= MAX_PENDING_PER_ACCOUNT {
                    return Ok(None);
                }
                s.outbox_create(&grant, &account, &chat, &body, OutboxState::Pending, now)
                    .map(Some)
            })
            .await?;
        let Some(outbox_id) = created else {
            self.audit(
                "send.held",
                a,
                Some(g.id),
                canonical,
                Some(text),
                "queue-full",
            )
            .await;
            return Err(GateError::RateLimited(RetryAfterMs(PENDING_RETRY_MS)));
        };
        self.audit("send.held", a, Some(g.id), canonical, Some(text), "pending")
            .await;
        Ok(SubmitResult {
            outbox_id,
            state: OutboxState::Pending,
            message_id: None,
        })
    }

    async fn send_now(
        &self,
        g: &Grant,
        a: &AccountLabel,
        canonical: &str,
        text: &str,
    ) -> Result<SubmitResult, GateError> {
        let session = self.connected_session(a)?;
        let (now, now_u) = self.now();
        let outbox_id = {
            // Held across the row insert, so concurrent sends can't both pass.
            let mut limiter = self.limiter.lock().await;
            if let Err(retry) = limiter.check(a, canonical, now_u) {
                drop(limiter);
                self.audit(
                    "send.limited",
                    a,
                    Some(g.id),
                    canonical,
                    Some(text),
                    "rate-limited",
                )
                .await;
                return Err(GateError::RateLimited(retry));
            }
            let (grant, account, chat, body) =
                (g.clone(), a.clone(), canonical.to_owned(), text.to_owned());
            let id = self
                .store
                .call(move |s| {
                    s.outbox_create(&grant, &account, &chat, &body, OutboxState::Sending, now)
                })
                .await?;
            limiter.record(a, canonical, now_u);
            id
        };
        self.deliver(outbox_id, Some(g.id), a, canonical, text, session)
            .await
    }

    /// Sends a row already in `Sending`. An unconfirmed outcome is recorded as
    /// unknown and is never retried, because that could send a duplicate.
    async fn deliver(
        &self,
        id: i64,
        grant_id: Option<i64>,
        a: &AccountLabel,
        canonical: &str,
        text: &str,
        session: Arc<dyn WhatsAppSession>,
    ) -> Result<SubmitResult, GateError> {
        let outcome = tokio::time::timeout(SEND_TIMEOUT, session.send_text(canonical, text))
            .await
            .unwrap_or_else(|_| Err(SendFailure::Unknown("send timed out".to_owned())));
        let (now, _) = self.now();
        let sent = outcome.as_ref().ok().cloned();
        let (state, error, message_id, label) = match outcome {
            Ok(sent) => (OutboxState::Sent, None, Some(sent.id), "sent"),
            Err(SendFailure::Rejected(reason)) => {
                (OutboxState::Failed, Some(reason), None, "failed")
            }
            Err(SendFailure::Unknown(reason)) => {
                (OutboxState::Unknown, Some(reason), None, "unknown")
            }
        };
        self.store
            .call(move |s| {
                s.outbox_transition(id, OutboxState::Sending, state, error.as_deref(), now)
            })
            .await?;
        self.audit("send.result", a, grant_id, canonical, Some(text), label)
            .await;
        if let Some(sent) = sent {
            self.record_sent(a, canonical, text, &sent, session.as_ref())
                .await;
        }
        Ok(SubmitResult {
            outbox_id: id,
            state,
            message_id,
        })
    }

    /// Keeps the agent's own message in history. The send already happened, so
    /// a failure here is logged and doesn't change the result.
    async fn record_sent(
        &self,
        a: &AccountLabel,
        canonical: &str,
        text: &str,
        sent: &SentMessage,
        session: &dyn WhatsAppSession,
    ) {
        let Some(own_jid) = session.own_jid(canonical) else {
            tracing::warn!("could not record a sent message: own id unknown");
            return;
        };
        let (now, _) = self.now();
        let (account, chat, body, id, ts_ms) = (
            a.clone(),
            canonical.to_owned(),
            text.to_owned(),
            sent.id.clone(),
            sent.ts_ms,
        );
        let recorded = self
            .store
            .call(move |s| s.record_own_send(&account, &chat, &own_jid, &id, &body, ts_ms, now))
            .await;
        if recorded.is_err() {
            tracing::warn!("could not record a sent message");
        }
    }

    /// The project must still be allowed to send when a held message goes out.
    async fn recheck_permission(&self, item: &OutboxItem) -> Result<(), GateError> {
        let (grant_id, account) = (item.grant_id, item.account.clone());
        let (grant, mode) = self
            .store
            .call(move |s| Ok((s.active_grant(grant_id)?, s.send_mode(&account)?)))
            .await?;
        let grant = grant.ok_or(GateError::InvalidState)?;
        if !grant.accounts.contains(&item.account) {
            return Err(GateError::Refused(RefuseReason::AccountNotGranted));
        }
        if !grant.can_send {
            return Err(GateError::Refused(RefuseReason::NoSendPermission));
        }
        if mode == SendMode::Off {
            return Err(GateError::Refused(RefuseReason::SendsDisabled));
        }
        Ok(())
    }

    /// Sends a held message after the owner confirms in person.
    pub async fn approve(&self, id: i64) -> Result<SubmitResult, GateError> {
        let item = self
            .store
            .call(move |s| s.outbox_get(id))
            .await?
            .ok_or(GateError::NotFound)?;
        if item.state != OutboxState::Pending {
            return Err(GateError::InvalidState);
        }
        let text = item.text.clone().ok_or(GateError::InvalidState)?;
        self.recheck_permission(&item).await?;
        let session = self.connected_session(&item.account)?;
        {
            let limiter = self.limiter.lock().await;
            limiter
                .check(&item.account, &item.chat, self.now().1)
                .map_err(GateError::RateLimited)?;
        }
        let reason = format!("approve a WhatsApp send from {}", item.account.as_str());
        match self.auth.confirm(&reason).await {
            Ok(()) => {}
            Err(AuthError::Denied) | Err(AuthError::Unavailable(_)) => {
                self.audit(
                    "send.approval",
                    &item.account,
                    Some(item.grant_id),
                    &item.chat,
                    None,
                    "denied",
                )
                .await;
                return Err(GateError::AuthDenied);
            }
        }
        // Access or policy may have changed while the prompt was open.
        self.recheck_permission(&item).await?;
        let (now, now_u) = self.now();
        {
            // The prompt can take a while, so the limit is checked again here.
            let mut limiter = self.limiter.lock().await;
            limiter
                .check(&item.account, &item.chat, now_u)
                .map_err(GateError::RateLimited)?;
            // The atomic state change ensures two approvals can't both send.
            self.store
                .call(move |s| {
                    s.outbox_transition(id, OutboxState::Pending, OutboxState::Sending, None, now)
                })
                .await?;
            limiter.record(&item.account, &item.chat, now_u);
        }
        self.deliver(
            id,
            Some(item.grant_id),
            &item.account,
            &item.chat,
            &text,
            session,
        )
        .await
    }

    pub async fn deny(&self, id: i64) -> Result<(), GateError> {
        let (now, _) = self.now();
        let item = self
            .store
            .call(move |s| s.outbox_get(id))
            .await?
            .ok_or(GateError::NotFound)?;
        self.store
            .call(move |s| {
                s.outbox_transition(id, OutboxState::Pending, OutboxState::Denied, None, now)
            })
            .await?;
        self.audit(
            "send.approval",
            &item.account,
            Some(item.grant_id),
            &item.chat,
            None,
            "denied",
        )
        .await;
        Ok(())
    }

    /// A send's state, visible only to the grant that created it.
    pub async fn status(&self, g: &Grant, id: i64) -> Result<OutboxItem, GateError> {
        let item = self
            .store
            .call(move |s| s.outbox_get(id))
            .await?
            .ok_or(GateError::NotFound)?;
        if item.grant_id != g.id {
            return Err(GateError::NotFound);
        }
        Ok(item)
    }
}
