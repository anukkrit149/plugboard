//! Request handling. Agent requests are always scoped by the grant.

use crate::media::{self, DownloadSlots, MEDIA_QUOTA_BYTES};
use crate::{
    AuthError, Clock, DaemonError, EventRouter, GateError, OwnerAuth, SendGate, Supervisor,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use wa_domain::{
    AccountDescription, AccountLabel, AccountStatus, Grant, MAX_DESCRIPTION_CHARS, RefuseReason,
    Seq,
};
use wa_ipc::{AdminRequest, BridgeRequest, ErrorCode, IpcError};
use wa_session::{PairingEvent, SessionError};
use wa_store::{
    AccountCounts, AccountRow, EventBatch, Page, Paths, StoreError, StoreHandle, SubscriptionInfo,
};

const LINK_LIMIT: usize = 3;
const LINK_WINDOW_MS: i64 = 3_600_000;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const PAIR_CODE_WAIT: Duration = Duration::from_secs(30);
const CONNECT_RETRIES: u32 = 40;
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(250);
const DEFAULT_WAIT_SECS: u64 = 50;
const DEFAULT_LIMIT: u32 = 50;
const DOWNLOAD_RETRY_MS: u64 = 2_000;
/// The Watch stream sends at most one round of notices per interval.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// Rechecks counts this often even when nothing signals a change.
const WATCH_RECHECK: Duration = Duration::from_secs(30);
const DAY_MS: i64 = 86_400_000;

/// Local midnight of the day containing `now_ms`, on the daemon's machine.
fn day_start_ms(now_ms: i64) -> i64 {
    use chrono::{Local, NaiveTime, TimeZone};
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .and_then(|now| {
            Local
                .from_local_datetime(&now.date_naive().and_time(NaiveTime::MIN))
                .earliest()
        })
        .map_or(now_ms - now_ms.rem_euclid(DAY_MS), |midnight| {
            midnight.timestamp_millis()
        })
}

fn counts_json(counts: &AccountCounts) -> Value {
    json!({
        "chats": counts.chats,
        "groups": counts.groups,
        "messages": counts.messages,
        "received_today": counts.received_today,
        "last_message_ms": counts.last_message_ms,
    })
}

pub(crate) fn internal() -> IpcError {
    IpcError::new(
        ErrorCode::Internal,
        "the daemon could not complete the request",
    )
}

fn invalid(message: &str) -> IpcError {
    IpcError::new(ErrorCode::Invalid, message)
}

fn store_error(e: StoreError) -> IpcError {
    match e {
        StoreError::NotFound => IpcError::new(ErrorCode::NotFound, "not found"),
        StoreError::AccountNotGranted => IpcError::new(
            ErrorCode::AccountNotGranted,
            "this project has no access to that account",
        ),
        StoreError::SubscriptionBusy => IpcError::new(
            ErrorCode::SubscriptionBusy,
            "another session holds this subscription",
        ),
        StoreError::InvalidAck => invalid("ack_through is outside the delivered range"),
        StoreError::InvalidState => invalid("the request is not valid in the current state"),
        StoreError::TooManyAccounts => invalid("at most four accounts are supported"),
        StoreError::Sqlite(_) | StoreError::Io(_) => internal(),
    }
}

fn daemon_error(e: DaemonError) -> IpcError {
    match e {
        DaemonError::Store(e) => store_error(e),
        DaemonError::UnknownAccount => IpcError::new(ErrorCode::NotFound, "unknown account"),
        DaemonError::Session(SessionError::NotConnected) => {
            IpcError::new(ErrorCode::Unavailable, "the account is not connected")
        }
        _ => internal(),
    }
}

fn gate_error(e: GateError) -> IpcError {
    match e {
        GateError::Refused(RefuseReason::AccountNotGranted) => {
            store_error(StoreError::AccountNotGranted)
        }
        GateError::Refused(RefuseReason::NoSendPermission) => IpcError::new(
            ErrorCode::Forbidden,
            "this project is read-only. The owner can reconnect it with --allow-send.",
        ),
        GateError::Refused(RefuseReason::SendsDisabled) => IpcError::new(
            ErrorCode::Forbidden,
            "sending is turned off for this account",
        ),
        GateError::Refused(RefuseReason::TextTooLong) => invalid("message text is too long"),
        GateError::Refused(RefuseReason::EmptyText) => invalid("message text is empty"),
        GateError::RateLimited(retry) => IpcError {
            code: ErrorCode::RateLimited,
            message: "send rate limit reached".to_owned(),
            retry_after_ms: Some(retry.0),
        },
        GateError::AuthDenied => IpcError::new(ErrorCode::AuthDenied, "owner approval was denied"),
        GateError::AccountUnavailable => {
            IpcError::new(ErrorCode::Unavailable, "the account is not connected")
        }
        GateError::NotFound => IpcError::new(ErrorCode::NotFound, "not found"),
        GateError::InvalidState => invalid("the send is not in a state that allows this"),
        GateError::Store(_) => internal(),
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, IpcError> {
    serde_json::to_value(value).map_err(|_| internal())
}

fn page_json<T: serde::Serialize>(page: &Page<T>) -> Result<Value, IpcError> {
    Ok(json!({ "items": to_json(&page.items)?, "next_cursor": page.next_cursor }))
}

fn batch_json(batch: &EventBatch) -> Result<Value, IpcError> {
    Ok(json!({
        "events": to_json(&batch.events)?,
        "truncated": batch.truncated,
        "more_pending": batch.more_pending,
        "latest_seq": batch.latest_seq.0,
    }))
}

fn subscription_json(info: &SubscriptionInfo) -> Result<Value, IpcError> {
    Ok(json!({
        "name": info.name,
        "filter": to_json(&info.filter)?,
        "acked": info.acked.0,
        "lag": info.lag,
        "leased": info.leased,
    }))
}

fn account_json(row: &AccountRow) -> Result<Value, IpcError> {
    Ok(json!({
        "label": row.label.as_str(),
        "description": row.description,
        "status": to_json(&row.status)?,
        "last_connected_ms": row.last_connected_ms,
        "undecryptable": row.undecryptable,
    }))
}

/// The owner's view of an account. Agents get `account_json`, without the
/// linked number or counts.
fn owner_account_json(row: &AccountRow, counts: &AccountCounts) -> Result<Value, IpcError> {
    let mut value = account_json(row)?;
    value["phone"] = json!(row.phone);
    value["counts"] = counts_json(counts);
    Ok(value)
}

fn pairing_json(event: &PairingEvent) -> Value {
    match event {
        PairingEvent::Qr { code, ttl_secs } => {
            json!({ "kind": "qr", "code": code, "ttl_secs": ttl_secs })
        }
        PairingEvent::Code { code, ttl_secs } => {
            json!({ "kind": "code", "code": code, "ttl_secs": ttl_secs })
        }
        PairingEvent::Exhausted => json!({ "kind": "exhausted" }),
        PairingEvent::Linked => json!({ "kind": "linked" }),
        PairingEvent::Failed(reason) => json!({ "kind": "failed", "reason": reason }),
    }
}

/// How a request relates to pairing on this account.
enum Claim {
    /// This request owns the pairing. Holds the status to restore if it fails.
    New(AccountStatus),
    Joined,
}

/// Only an account with no live link may start pairing.
fn pairable(status: &AccountStatus) -> Result<(), IpcError> {
    match status {
        AccountStatus::Unlinked | AccountStatus::LoggedOut | AccountStatus::Linking => Ok(()),
        _ => Err(invalid(
            "this account is already linked. Run `wa-mcp logout` before linking it again.",
        )),
    }
}

fn random_name() -> Result<String, IpcError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| internal())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) struct Service {
    store: StoreHandle,
    supervisor: Arc<Supervisor>,
    gate: Arc<SendGate>,
    router: Arc<EventRouter>,
    auth: Arc<dyn OwnerAuth>,
    clock: Arc<dyn Clock>,
    paths: Paths,
    link_attempts: Mutex<HashMap<String, Vec<i64>>>,
    downloads: Arc<DownloadSlots>,
}

impl Service {
    pub(crate) fn new(
        store: StoreHandle,
        supervisor: Arc<Supervisor>,
        gate: Arc<SendGate>,
        router: Arc<EventRouter>,
        auth: Arc<dyn OwnerAuth>,
        clock: Arc<dyn Clock>,
        paths: Paths,
    ) -> Self {
        Self {
            store,
            supervisor,
            gate,
            router,
            auth,
            clock,
            paths,
            link_attempts: Mutex::new(HashMap::new()),
            downloads: Arc::default(),
        }
    }

    pub(crate) async fn stop_all(&self) {
        let Ok(rows) = self.store.call(|s| s.list_accounts()).await else {
            return;
        };
        for row in rows {
            self.supervisor.stop(&row.label).await;
        }
    }

    async fn confirm_owner(&self, reason: &str) -> Result<(), IpcError> {
        self.auth.confirm(reason).await.map_err(|e| match e {
            AuthError::Denied => IpcError::new(ErrorCode::AuthDenied, "owner approval was denied"),
            AuthError::Unavailable(_) => {
                IpcError::new(ErrorCode::AuthDenied, "owner approval is unavailable")
            }
        })
    }

    async fn account_row(&self, label: &AccountLabel) -> Result<AccountRow, IpcError> {
        let wanted = label.clone();
        self.store
            .call(move |s| {
                s.list_accounts()?
                    .into_iter()
                    .find(|row| row.label == wanted)
                    .ok_or(StoreError::NotFound)
            })
            .await
            .map_err(store_error)
    }

    pub(crate) async fn handle_bridge(
        &self,
        token: Option<&str>,
        request: BridgeRequest,
    ) -> Result<Value, IpcError> {
        let not_connected = || {
            IpcError::new(
                ErrorCode::NotConnected,
                "this project is not connected. Run `wa-mcp connect --accounts <name>` in it.",
            )
        };
        let token = token.ok_or_else(not_connected)?.to_owned();
        let grant = self
            .store
            .call(move |s| s.resolve_grant(&token))
            .await
            .map_err(store_error)?
            .ok_or_else(not_connected)?;
        self.dispatch_bridge(grant, request).await
    }

    async fn dispatch_bridge(&self, g: Grant, request: BridgeRequest) -> Result<Value, IpcError> {
        let store = &self.store;
        match request {
            BridgeRequest::ListAccounts => {
                let allowed = g.accounts.clone();
                let rows = store
                    .call(move |s| {
                        Ok(s.list_accounts()?
                            .into_iter()
                            .filter(|row| allowed.contains(&row.label))
                            .collect::<Vec<_>>())
                    })
                    .await
                    .map_err(store_error)?;
                let items = rows
                    .iter()
                    .map(account_json)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Value::Array(items))
            }
            BridgeRequest::ListChats {
                account,
                query,
                limit,
                cursor,
            } => {
                let page = store
                    .call(move |s| {
                        s.list_chats(
                            &g,
                            account.as_ref(),
                            query.as_deref(),
                            limit.unwrap_or(DEFAULT_LIMIT),
                            cursor.as_deref(),
                        )
                    })
                    .await
                    .map_err(store_error)?;
                page_json(&page)
            }
            BridgeRequest::GetMessages {
                account,
                chat,
                limit,
                cursor,
            } => {
                let page = store
                    .call(move |s| {
                        s.get_messages(
                            &g,
                            &account,
                            &chat,
                            limit.unwrap_or(DEFAULT_LIMIT),
                            cursor.as_deref(),
                        )
                    })
                    .await
                    .map_err(store_error)?;
                page_json(&page)
            }
            BridgeRequest::SearchMessages {
                query,
                account,
                chat,
                limit,
            } => {
                let found = store
                    .call(move |s| {
                        s.search_messages(
                            &g,
                            &query,
                            account.as_ref(),
                            chat.as_ref(),
                            limit.unwrap_or(DEFAULT_LIMIT),
                        )
                    })
                    .await
                    .map_err(store_error)?;
                to_json(&found)
            }
            BridgeRequest::GetContact { account, contact } => {
                let found = store
                    .call(move |s| s.get_contact(&g, &account, &contact))
                    .await
                    .map_err(store_error)?;
                to_json(&found)
            }
            BridgeRequest::DownloadMedia {
                account,
                chat,
                message_id,
            } => self.download_media(g, account, chat, message_id).await,
            BridgeRequest::CreateSubscription { name, filter } => {
                let info = store
                    .call(move |s| s.create_subscription(&g, &name, filter))
                    .await
                    .map_err(store_error)?;
                subscription_json(&info)
            }
            BridgeRequest::ListSubscriptions => {
                let list = store
                    .call(move |s| s.list_subscriptions(&g))
                    .await
                    .map_err(store_error)?;
                let items = list
                    .iter()
                    .map(subscription_json)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Value::Array(items))
            }
            BridgeRequest::DeleteSubscription { name } => {
                let deleted = store
                    .call(move |s| s.delete_subscription(&g, &name))
                    .await
                    .map_err(store_error)?;
                Ok(json!({ "deleted": deleted }))
            }
            BridgeRequest::WaitForEvents {
                subscription,
                holder,
                ack_through,
                timeout_seconds,
            } => {
                let timeout = Duration::from_secs(timeout_seconds.unwrap_or(DEFAULT_WAIT_SECS));
                let batch = self
                    .router
                    .wait(&g, &subscription, &holder, ack_through, timeout)
                    .await
                    .map_err(daemon_error)?;
                batch_json(&batch)
            }
            BridgeRequest::GetEvents {
                subscription,
                holder,
                ack_through,
            } => {
                let batch = self
                    .router
                    .get(&g, &subscription, &holder, ack_through)
                    .await
                    .map_err(daemon_error)?;
                batch_json(&batch)
            }
            BridgeRequest::PeekSubscription { subscription } => {
                let (count, Seq(latest)) = store
                    .call(move |s| s.peek_new(&g, &subscription))
                    .await
                    .map_err(store_error)?;
                Ok(json!({ "count": count, "latest_seq": latest }))
            }
            BridgeRequest::WatchSubscription {
                subscription,
                after_seq,
                timeout_seconds,
            } => {
                let timeout = Duration::from_secs(timeout_seconds.unwrap_or(DEFAULT_WAIT_SECS));
                let (count, Seq(latest), account) = self
                    .router
                    .watch(&g, &subscription, after_seq, timeout)
                    .await
                    .map_err(daemon_error)?;
                Ok(json!({
                    "count": count,
                    "latest_seq": latest,
                    "account": account.as_ref().map(AccountLabel::as_str),
                }))
            }
            BridgeRequest::SendMessage {
                account,
                chat,
                text,
            } => {
                let result = self
                    .gate
                    .submit(&g, &account, &chat, &text)
                    .await
                    .map_err(gate_error)?;
                Ok(json!({
                    "outbox_id": result.outbox_id,
                    "state": to_json(&result.state)?,
                    "message_id": result.message_id,
                }))
            }
            BridgeRequest::GetSendStatus { outbox_id } => {
                let item = self.gate.status(&g, outbox_id).await.map_err(gate_error)?;
                Ok(json!({
                    "outbox_id": item.id,
                    "state": to_json(&item.state)?,
                    "error": item.error,
                }))
            }
            BridgeRequest::LinkAccount { label } => self.link_account(g, label).await,
        }
    }

    async fn download_media(
        &self,
        g: Grant,
        account: AccountLabel,
        chat: wa_domain::ChatRef,
        message_id: String,
    ) -> Result<Value, IpcError> {
        let grant_id = g.id;
        let lookup = account.clone();
        let (row, media) = self
            .store
            .call(move |s| s.media_for_message(&g, &lookup, &chat, &message_id))
            .await
            .map_err(|e| match e {
                StoreError::InvalidState => invalid("this message has no downloadable media"),
                other => store_error(other),
            })?;
        let (mime, ext) = media::canonical(&media.mime);
        let Some(_slot) = self.downloads.try_begin(row, grant_id) else {
            return Err(IpcError {
                code: ErrorCode::RateLimited,
                message: "another download is in progress; try again shortly".to_owned(),
                retry_after_ms: Some(DOWNLOAD_RETRY_MS),
            });
        };
        let known = self
            .store
            .call(move |s| s.media_file_for(row, grant_id))
            .await
            .map_err(store_error)?;
        if let Some(path) = known {
            match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_file() => {
                    return Ok(json!({
                        "path": path.to_string_lossy(),
                        "mime": mime,
                        "size": meta.len(),
                    }));
                }
                _ => self
                    .store
                    .call(move |s| s.forget_media_file(&path))
                    .await
                    .map_err(store_error)?,
            }
        }
        let quota_full = || IpcError::new(ErrorCode::Unavailable, "the media cache is full");
        let dir = self.paths.grant_media(grant_id);
        let scanned = dir.clone();
        let used = tokio::task::spawn_blocking(move || media::used_bytes(&scanned))
            .await
            .map_err(|_| internal())?;
        if used.saturating_add(media.size) > MEDIA_QUOTA_BYTES {
            return Err(quota_full());
        }
        let session = self
            .supervisor
            .session(&account)
            .ok_or_else(|| IpcError::new(ErrorCode::Unavailable, "the account is not connected"))?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|_| internal())?;
        let path: PathBuf = dir.join(format!("{}.{ext}", random_name()?));
        let size = match session.download_media(&media, &path).await {
            Ok(size) => size,
            Err(e) => {
                let _ = tokio::fs::remove_file(&path).await;
                return Err(daemon_error(DaemonError::Session(e)));
            }
        };
        // The sender's declared size can be wrong, so check what actually arrived.
        if used.saturating_add(size) > MEDIA_QUOTA_BYTES {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(quota_full());
        }
        let now = self.clock.now_ms();
        let recorded = path.clone();
        // If the message was deleted during the download, the file must not stay.
        if let Err(e) = self
            .store
            .call(move |s| s.record_media_file(row, grant_id, &recorded, now))
            .await
        {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(store_error(e));
        }
        Ok(json!({
            "path": path.to_string_lossy(),
            "mime": mime,
            "size": size,
        }))
    }

    fn allow_link_attempt(&self, label: &AccountLabel) -> Result<(), IpcError> {
        let now = self.clock.now_ms();
        let mut attempts = self.link_attempts.lock().expect("link lock");
        let entry = attempts.entry(label.as_str().to_owned()).or_default();
        entry.retain(|at| now - at < LINK_WINDOW_MS);
        if entry.len() >= LINK_LIMIT {
            let retry = LINK_WINDOW_MS - (now - entry[0]);
            return Err(IpcError {
                code: ErrorCode::RateLimited,
                message: "too many link attempts for this account".to_owned(),
                retry_after_ms: Some(retry.max(0) as u64),
            });
        }
        entry.push(now);
        Ok(())
    }

    async fn request_pair_code(&self, label: &AccountLabel, phone: &str) -> Result<(), IpcError> {
        for _ in 0..CONNECT_RETRIES {
            let session = self.supervisor.session(label).ok_or_else(internal)?;
            match session.start_pair_code(phone).await {
                Ok(()) => return Ok(()),
                Err(SessionError::NotConnected) => tokio::time::sleep(CONNECT_RETRY_DELAY).await,
                Err(_) => return Err(IpcError::new(ErrorCode::Unavailable, "pair code failed")),
            }
        }
        Err(IpcError::new(
            ErrorCode::Unavailable,
            "the account did not connect in time",
        ))
    }

    fn current_status(&self, row: &AccountRow) -> AccountStatus {
        self.supervisor
            .status(&row.label)
            .unwrap_or_else(|| row.status.clone())
    }

    async fn delete_protocol_files(&self, label: &AccountLabel) {
        let db = self.paths.protocol_db(label);
        for suffix in ["", "-wal", "-shm"] {
            let mut path = db.clone().into_os_string();
            path.push(suffix);
            let _ = tokio::fs::remove_file(PathBuf::from(path)).await;
        }
    }

    /// Takes the account for pairing. Keys from a logged-out or interrupted link
    /// are removed first, because WhatsApp would reject them.
    async fn claim_pairing(&self, row: &AccountRow, may_join: bool) -> Result<Claim, IpcError> {
        let label = &row.label;
        if !self.supervisor.is_pairing(label) {
            pairable(&self.current_status(row))?;
        }
        if !self.supervisor.claim_pairing(label) {
            return if may_join {
                Ok(Claim::Joined)
            } else {
                Err(invalid("pairing is already in progress for this account"))
            };
        }
        let status = self.current_status(row);
        if let Err(e) = pairable(&status) {
            self.supervisor.release_pairing(label);
            return Err(e);
        }
        if status != AccountStatus::Unlinked {
            self.supervisor.stop(label).await;
            self.delete_protocol_files(label).await;
        }
        self.supervisor
            .set_status_quietly(label, AccountStatus::Linking)
            .await;
        Ok(Claim::New(if status == AccountStatus::Linking {
            AccountStatus::Unlinked
        } else {
            status
        }))
    }

    async fn issue_pair_code(
        &self,
        label: &AccountLabel,
        phone: &str,
    ) -> Result<(String, u32, broadcast::Receiver<PairingEvent>), IpcError> {
        self.supervisor.start(label).await.map_err(daemon_error)?;
        let mut events = self.supervisor.pairing_events(label).ok_or_else(internal)?;
        self.request_pair_code(label, phone).await?;
        let (code, ttl_secs) = tokio::time::timeout(PAIR_CODE_WAIT, async {
            loop {
                match events.recv().await {
                    Ok(PairingEvent::Code { code, ttl_secs }) => return Ok((code, ttl_secs)),
                    Ok(PairingEvent::Failed(_)) | Ok(PairingEvent::Exhausted) => {
                        return Err(IpcError::new(ErrorCode::Unavailable, "pair code failed"));
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Err(internal()),
                }
            }
        })
        .await
        .map_err(|_| IpcError::new(ErrorCode::Unavailable, "pair code timed out"))??;
        Ok((code, ttl_secs, events))
    }

    /// Only for a label the owner created, with its stored number, in this grant,
    /// so a malicious message can't send pairing prompts to arbitrary people.
    async fn link_account(&self, g: Grant, label: AccountLabel) -> Result<Value, IpcError> {
        if !g.accounts.contains(&label) {
            return Err(store_error(StoreError::AccountNotGranted));
        }
        let row = self.account_row(&label).await?;
        let phone = row
            .phone
            .clone()
            .ok_or_else(|| invalid("this account has no stored phone number"))?;
        if !self.supervisor.is_pairing(&label) {
            pairable(&self.current_status(&row))?;
        }
        self.allow_link_attempt(&label)?;
        let claim = self.claim_pairing(&row, true).await?;
        match (claim, self.issue_pair_code(&label, &phone).await) {
            (Claim::New(prior), Ok((code, ttl_secs, events))) => {
                self.stop_if_unlinked(label, prior, events, u64::from(ttl_secs));
                Ok(json!({ "code": code, "ttl_secs": ttl_secs }))
            }
            (Claim::New(prior), Err(e)) => {
                self.supervisor.abandon_pairing(&label, prior).await;
                Err(e)
            }
            (Claim::Joined, Ok((code, ttl_secs, _))) => {
                Ok(json!({ "code": code, "ttl_secs": ttl_secs }))
            }
            (Claim::Joined, Err(e)) => Err(e),
        }
    }

    /// An unused code must not leave an unlinked session running.
    fn stop_if_unlinked(
        &self,
        label: AccountLabel,
        prior: AccountStatus,
        mut events: broadcast::Receiver<PairingEvent>,
        ttl_secs: u64,
    ) {
        let supervisor = Arc::clone(&self.supervisor);
        tokio::spawn(async move {
            let linked = tokio::time::timeout(Duration::from_secs(ttl_secs + 30), async {
                loop {
                    match events.recv().await {
                        Ok(PairingEvent::Linked) => return true,
                        Err(broadcast::error::RecvError::Closed) => return false,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or(false);
            if linked {
                supervisor.finish_pairing(&label).await;
            } else {
                supervisor.abandon_pairing(&label, prior).await;
            }
        });
    }

    /// Streams pairing progress until the account links or pairing ends.
    /// Every account with its counts. A linked number the session learned
    /// after it connected is stored here, so it isn't missed.
    async fn status(&self) -> Result<Value, IpcError> {
        let rows = self
            .store
            .call(|s| s.list_accounts())
            .await
            .map_err(store_error)?;
        let learned: Vec<(AccountLabel, String)> = rows
            .iter()
            .filter_map(|row| {
                let number = self.supervisor.linked_number(&row.label)?;
                (row.phone.as_deref() != Some(number.as_str())).then(|| (row.label.clone(), number))
            })
            .collect();
        let day_start = day_start_ms(self.clock.now_ms());
        let rows = self
            .store
            .call(move |s| {
                for (label, number) in &learned {
                    s.set_account_phone(label, number)?;
                }
                s.list_accounts()?
                    .into_iter()
                    .map(|row| {
                        let counts = s.account_counts(&row.label, day_start)?;
                        Ok((row, counts))
                    })
                    .collect::<Result<Vec<_>, StoreError>>()
            })
            .await
            .map_err(store_error)?;
        let accounts = rows
            .iter()
            .map(|(row, counts)| owner_account_json(row, counts))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({ "accounts": accounts }))
    }

    /// Counts for every account, keyed by label.
    async fn all_counts(&self) -> Result<Vec<(AccountLabel, AccountCounts)>, IpcError> {
        let day_start = day_start_ms(self.clock.now_ms());
        self.store
            .call(move |s| {
                s.list_accounts()?
                    .into_iter()
                    .map(|row| Ok((row.label.clone(), s.account_counts(&row.label, day_start)?)))
                    .collect()
            })
            .await
            .map_err(store_error)
    }

    /// Sends status and count notices for the owner until `out` closes.
    ///
    /// Status notices come from `account.status_changed` events. Count notices
    /// compare each account's counts with the last ones sent, so they also
    /// cover history sync and own sends, which append no events. The stream
    /// wakes on new events, on any message commit, and every
    /// `WATCH_RECHECK` for changes nothing signals, such as expiry or midnight.
    /// The first change is sent at once and later ones at most once per
    /// `WATCH_INTERVAL`, so a burst of messages becomes one notice.
    pub(crate) async fn watch(&self, out: mpsc::Sender<Value>) -> Result<Value, IpcError> {
        let mut changes = self.router.changes();
        let mut touches = self.router.touches();
        changes.borrow_and_update();
        touches.borrow_and_update();
        let mut seen = self
            .store
            .call(|s| s.latest_seq())
            .await
            .map_err(store_error)?;
        let mut sent: HashMap<String, AccountCounts> = self
            .all_counts()
            .await?
            .into_iter()
            .map(|(label, counts)| (label.as_str().to_owned(), counts))
            .collect();
        loop {
            tokio::select! {
                () = out.closed() => return Ok(json!({ "watching": false })),
                changed = changes.changed() => if changed.is_err() {
                    return Err(IpcError::new(ErrorCode::Unavailable, "the daemon is stopping"));
                },
                touched = touches.changed() => if touched.is_err() {
                    return Err(IpcError::new(ErrorCode::Unavailable, "the daemon is stopping"));
                },
                () = tokio::time::sleep(WATCH_RECHECK) => {}
            }
            let after = seen;
            let (latest, status_notices) = self
                .store
                .call(move |s| {
                    let (latest, changed) = s.account_changes(after)?;
                    let rows = s.list_accounts()?;
                    let notices: Vec<Value> = changed
                        .iter()
                        .filter(|change| change.status)
                        .filter_map(|change| {
                            let row = rows.iter().find(|r| r.label == change.account)?;
                            Some(json!({
                                "kind": "account.status_changed",
                                "account": change.account.as_str(),
                                "status": serde_json::to_value(&row.status).unwrap_or(Value::Null),
                            }))
                        })
                        .collect();
                    Ok((latest, notices))
                })
                .await
                .map_err(store_error)?;
            seen = latest;
            let mut notices = status_notices;
            for (label, counts) in self.all_counts().await? {
                if sent.get(label.as_str()) != Some(&counts) {
                    notices.push(json!({
                        "kind": "account.counts_changed",
                        "account": label.as_str(),
                        "counts": counts_json(&counts),
                    }));
                    sent.insert(label.as_str().to_owned(), counts);
                }
            }
            for notice in notices {
                if out.send(notice).await.is_err() {
                    return Ok(json!({ "watching": false }));
                }
            }
            tokio::select! {
                () = out.closed() => return Ok(json!({ "watching": false })),
                () = tokio::time::sleep(WATCH_INTERVAL) => {}
            }
        }
    }

    pub(crate) async fn login(
        &self,
        request: AdminRequest,
        out: mpsc::Sender<Value>,
    ) -> Result<Value, IpcError> {
        let AdminRequest::Login { label, use_phone } = request else {
            return Err(internal());
        };
        let row = self.account_row(&label).await?;
        let phone = if use_phone {
            Some(
                row.phone
                    .clone()
                    .ok_or_else(|| invalid("this account has no stored phone number"))?,
            )
        } else {
            None
        };
        let Claim::New(prior) = self.claim_pairing(&row, false).await? else {
            return Err(internal());
        };
        match self.run_login(&label, phone.as_deref(), &out).await {
            Ok(true) => {
                self.supervisor.finish_pairing(&label).await;
                Ok(json!({ "linked": true }))
            }
            Ok(false) => {
                self.supervisor.abandon_pairing(&label, prior).await;
                Ok(json!({ "linked": false }))
            }
            Err(e) => {
                self.supervisor.abandon_pairing(&label, prior).await;
                Err(e)
            }
        }
    }

    async fn run_login(
        &self,
        label: &AccountLabel,
        phone: Option<&str>,
        out: &mpsc::Sender<Value>,
    ) -> Result<bool, IpcError> {
        self.supervisor.start(label).await.map_err(daemon_error)?;
        let mut events = self.supervisor.pairing_events(label).ok_or_else(internal)?;
        if let Some(phone) = phone {
            self.request_pair_code(label, phone).await?;
        }
        tokio::time::timeout(LOGIN_TIMEOUT, async {
            loop {
                tokio::select! {
                    () = out.closed() => return false,
                    event = events.recv() => match event {
                        Ok(event) => {
                            let done = matches!(
                                event,
                                PairingEvent::Linked
                                    | PairingEvent::Failed(_)
                                    | PairingEvent::Exhausted
                            );
                            let linked = matches!(event, PairingEvent::Linked);
                            if out.send(pairing_json(&event)).await.is_err() {
                                return false;
                            }
                            if done {
                                return linked;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return false,
                    },
                }
            }
        })
        .await
        .map_err(|_| IpcError::new(ErrorCode::Unavailable, "login timed out"))
    }

    /// Restarts an account that stopped because another client replaced it or
    /// the protocol version was too old.
    async fn reconnect(&self, label: AccountLabel) -> Result<Value, IpcError> {
        let row = self.account_row(&label).await?;
        match self.current_status(&row) {
            AccountStatus::Replaced | AccountStatus::Outdated => {}
            _ => {
                return Err(invalid(
                    "only a replaced or outdated account can be reconnected",
                ));
            }
        }
        self.supervisor.start(&label).await.map_err(daemon_error)?;
        self.audit_admin("account.reconnect", Some(label), None)
            .await;
        Ok(json!({ "reconnecting": true }))
    }

    /// No Touch ID: a description changes nothing about who can be messaged.
    /// Empty or blank text clears it.
    async fn set_description(
        &self,
        label: AccountLabel,
        description: Option<String>,
    ) -> Result<Value, IpcError> {
        let description = description
            .filter(|text| !text.trim().is_empty())
            .map(|text| AccountDescription::parse(&text))
            .transpose()
            .map_err(|_| {
                IpcError::new(
                    ErrorCode::Invalid,
                    format!(
                        "a description is one line of at most {MAX_DESCRIPTION_CHARS} characters"
                    ),
                )
            })?;
        let account = label.clone();
        let row = self
            .store
            .call(move |s| {
                s.set_account_description(&account, description.as_ref())?;
                s.list_accounts()?
                    .into_iter()
                    .find(|row| row.label == account)
                    .ok_or(StoreError::NotFound)
            })
            .await
            .map_err(store_error)?;
        self.audit_admin("account.describe", Some(label), None)
            .await;
        account_json(&row)
    }

    pub(crate) async fn handle_admin(&self, request: AdminRequest) -> Result<Value, IpcError> {
        let store = &self.store;
        match request {
            AdminRequest::AddAccount { label, phone } => {
                store
                    .call(move |s| s.add_account(&label, phone.as_deref()))
                    .await
                    .map_err(store_error)?;
                Ok(json!({ "added": true }))
            }
            AdminRequest::Login { .. } => Err(internal()),
            AdminRequest::Logout { label } => self.logout(label).await,
            AdminRequest::Connect {
                project,
                accounts,
                allow_send,
            } => {
                self.confirm_owner("grant a project access to WhatsApp")
                    .await?;
                let (grant, token) = store
                    .call(move |s| s.create_grant(&project, &accounts, allow_send))
                    .await
                    .map_err(store_error)?;
                self.audit_admin("grant.create", None, Some(grant.id)).await;
                Ok(json!({ "grant_id": grant.id, "token": token }))
            }
            AdminRequest::RotateGrant { project } => {
                self.confirm_owner("reissue a project's WhatsApp access")
                    .await?;
                let (grant, token) = store
                    .call(move |s| s.rotate_grant(&project))
                    .await
                    .map_err(store_error)?;
                self.audit_admin("grant.rotate", None, Some(grant.id)).await;
                Ok(json!({ "grant_id": grant.id, "token": token }))
            }
            AdminRequest::Disconnect { project } => self.disconnect(project).await,
            AdminRequest::Reconnect { label } => self.reconnect(label).await,
            AdminRequest::ListChats { account, query } => {
                let page = store
                    .call(move |s| {
                        s.admin_list_chats(account.as_ref(), query.as_deref(), DEFAULT_LIMIT)
                    })
                    .await
                    .map_err(store_error)?;
                page_json(&page)
            }
            AdminRequest::SetDescription { label, description } => {
                self.set_description(label, description).await
            }
            AdminRequest::Status => self.status().await,
            AdminRequest::Watch => Err(internal()),
            AdminRequest::OutboxList => {
                let items = store
                    .call(|s| s.outbox_pending())
                    .await
                    .map_err(store_error)?;
                let items: Vec<Value> = items
                    .iter()
                    .map(|item| {
                        json!({
                            "id": item.id,
                            "account": item.account.as_str(),
                            "chat": item.chat,
                            "text": item.text,
                            "created_ms": item.created_ms,
                        })
                    })
                    .collect();
                Ok(Value::Array(items))
            }
            AdminRequest::OutboxApprove { id } => {
                let result = self.gate.approve(id).await.map_err(gate_error)?;
                Ok(json!({ "outbox_id": result.outbox_id, "state": to_json(&result.state)? }))
            }
            AdminRequest::OutboxDeny { id } => {
                self.gate.deny(id).await.map_err(gate_error)?;
                Ok(json!({ "denied": true }))
            }
            AdminRequest::SetSendMode { account, mode } => {
                self.confirm_owner("change WhatsApp send policy").await?;
                let label = account.clone();
                store
                    .call(move |s| s.set_send_mode(&account, mode))
                    .await
                    .map_err(store_error)?;
                self.audit_admin("policy.mode", Some(label), None).await;
                Ok(json!({ "updated": true }))
            }
            AdminRequest::AllowlistAdd { account, chat } => {
                self.confirm_owner("allow agents to message a WhatsApp chat")
                    .await?;
                let label = account.clone();
                store
                    .call(move |s| s.allowlist_add(&account, &chat))
                    .await
                    .map_err(store_error)?;
                self.audit_admin("policy.allow", Some(label), None).await;
                Ok(json!({ "updated": true }))
            }
            AdminRequest::AllowlistRemove { account, chat } => {
                let label = account.clone();
                let removed = store
                    .call(move |s| s.allowlist_remove(&account, &chat))
                    .await
                    .map_err(store_error)?;
                self.audit_admin("policy.disallow", Some(label), None).await;
                Ok(json!({ "removed": removed }))
            }
            AdminRequest::SubscriptionAdd {
                project,
                name,
                filter,
            } => {
                let info = store
                    .call(move |s| {
                        let grant = s.grant_for_project(&project)?.ok_or(StoreError::NotFound)?;
                        s.create_subscription(&grant, &name, filter)
                    })
                    .await
                    .map_err(store_error)?;
                subscription_json(&info)
            }
        }
    }

    async fn audit_admin(
        &self,
        action: &'static str,
        account: Option<AccountLabel>,
        grant_id: Option<i64>,
    ) {
        let now = self.clock.now_ms();
        let written = self
            .store
            .call(move |s| {
                s.audit(wa_store::AuditEntry {
                    ts_ms: now,
                    action: action.to_owned(),
                    account,
                    grant_id,
                    chat_hash: None,
                    text_hash: None,
                    outcome: "ok".to_owned(),
                })
            })
            .await;
        if written.is_err() {
            tracing::error!("could not write an audit record");
        }
    }

    async fn logout(&self, label: AccountLabel) -> Result<Value, IpcError> {
        self.account_row(&label).await?;
        self.confirm_owner("unlink a WhatsApp account").await?;
        let session = self
            .supervisor
            .session(&label)
            .ok_or_else(|| IpcError::new(ErrorCode::Unavailable, "the account is not connected"))?;
        session.logout().await.map_err(|e| match e {
            SessionError::Failed(message) => IpcError::new(ErrorCode::Unavailable, message),
            other => daemon_error(DaemonError::Session(other)),
        })?;
        self.supervisor.stop(&label).await;
        self.delete_protocol_files(&label).await;
        let (status_label, now) = (label.clone(), self.clock.now_ms());
        self.store
            .call(move |s| s.set_account_status(&status_label, &AccountStatus::LoggedOut, now))
            .await
            .map_err(store_error)?;
        self.audit_admin("account.unlink", Some(label), None).await;
        Ok(json!({ "unlinked": true }))
    }

    async fn disconnect(&self, project: String) -> Result<Value, IpcError> {
        let now = self.clock.now_ms();
        let lookup = project.clone();
        let grant = self
            .store
            .call(move |s| s.grant_for_project(&lookup))
            .await
            .map_err(store_error)?;
        let revoked = self
            .store
            .call(move |s| s.revoke_grant(&project, now))
            .await
            .map_err(store_error)?;
        if let Some(grant) = grant {
            let _ = tokio::fs::remove_dir_all(self.paths.grant_media(grant.id)).await;
            let id = grant.id;
            self.audit_admin("grant.revoke", None, Some(id)).await;
        }
        Ok(json!({ "revoked": revoked }))
    }
}
