//! Runs one WhatsApp account on `whatsapp-rust`.

use super::map::{OwnIdentity, is_admin_revoke, map_history, map_undecryptable, map_with_origin};
use super::net::{AbortOnDrop, RacingDialer, watch_link};
use crate::traits::{
    PairingEvent, SendFailure, SentMessage, SessionError, SessionExit, SessionFactory, SessionSink,
    WhatsAppSession,
};
use async_trait::async_trait;
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, mpsc};
use wa_domain::{AccountLabel, AccountStatus, MediaMeta, Origin, SessionInput};
use whatsapp_rust::InboundDurabilityHook;
use whatsapp_rust::buffa::Message as _;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::transport::TokioWebSocketTransportFactory;
use whatsapp_rust::wacore::types::events::{ConnectFailureReason, LazyHistorySync};
use whatsapp_rust::wacore_binary::JidExt;

/// Largest media file the daemon will download.
const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
/// History is committed in batches this size so a large sync isn't held in memory.
const HISTORY_BATCH: usize = 500;
/// Used when the server reports a ban without saying how long it lasts.
const DEFAULT_BAN_MS: i64 = 3_600_000;
/// Status and terminal events are processed in order from this mailbox.
const EVENT_MAILBOX: usize = 4096;
const SOCKET_READY_WAIT: Duration = Duration::from_secs(15);
/// The only library events this adapter uses.
const EVENT_KINDS: [EventKind; 16] = [
    EventKind::Connected,
    EventKind::Disconnected,
    EventKind::PairingQrCode,
    EventKind::PairingCode,
    EventKind::PairingCodeError,
    EventKind::PairingQrCodesExhausted,
    EventKind::PairSuccess,
    EventKind::PairError,
    EventKind::Messages,
    EventKind::UndecryptableMessage,
    EventKind::HistorySync,
    EventKind::LoggedOut,
    EventKind::TemporaryBan,
    EventKind::ConnectFailure,
    EventKind::ClientOutdated,
    EventKind::StreamReplaced,
];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Default)]
pub struct RealSessionFactory;

impl SessionFactory for RealSessionFactory {
    fn create(&self, label: &AccountLabel, protocol_db: &Path) -> Arc<dyn WhatsAppSession> {
        Arc::new(RealSession {
            account: label.clone(),
            protocol_db: protocol_db.to_path_buf(),
            client: Mutex::new(None),
            terminal: Arc::new(Mutex::new(None)),
        })
    }
}

struct RealSession {
    account: AccountLabel,
    protocol_db: PathBuf,
    client: Mutex<Option<Arc<Client>>>,
    terminal: Arc<Mutex<Option<SessionExit>>>,
}

struct Context {
    account: AccountLabel,
    sink: Arc<dyn SessionSink>,
    terminal: Arc<Mutex<Option<SessionExit>>>,
    /// History runs off the ordered event path, one chunk at a time.
    history: Arc<Semaphore>,
}

impl Context {
    /// Records why the session must stop, and stops it instead of letting the
    /// library reconnect into the same condition.
    fn end(&self, client: &Arc<Client>, exit: SessionExit) {
        let mut terminal = self.terminal.lock().expect("terminal lock");
        if terminal.is_none() {
            *terminal = Some(exit);
        }
        drop(terminal);
        let client = Arc::clone(client);
        tokio::spawn(async move {
            let _ = client.shutdown().await;
        });
    }

    async fn commit(&self, batch: Vec<SessionInput>) {
        if batch
            .iter()
            .all(|input| matches!(input, SessionInput::Ignored))
        {
            return;
        }
        if self.sink.on_batch(batch).await.is_err() {
            tracing::warn!(account = self.account.as_str(), "message commit failed");
        }
    }
}

/// Commits an admin's delete only after group metadata confirms the sender is
/// an admin. If that can't be confirmed, the message is kept: a forged delete
/// must not be able to destroy someone else's message.
async fn verify_admin_revoke(
    account: AccountLabel,
    sink: Arc<dyn SessionSink>,
    client: Arc<Client>,
    message: InboundMessage,
) {
    let info = Arc::clone(&message.info);
    let Ok(metadata) = client.groups().fetch_metadata(&info.source.chat).await else {
        tracing::warn!(
            account = account.as_str(),
            "could not verify an admin delete"
        );
        return;
    };
    let sender = &info.source.sender;
    let alt = info.source.sender_alt.as_ref();
    let is_admin = metadata.participants.iter().any(|p| {
        p.is_admin()
            && [Some(&p.jid), p.phone_number.as_ref()]
                .into_iter()
                .flatten()
                .any(|known| {
                    known.is_same_user_as(sender)
                        || alt.is_some_and(|alt| known.is_same_user_as(alt))
                })
    });
    if !is_admin {
        tracing::warn!(account = account.as_str(), "ignored an unauthorized delete");
        return;
    }
    let input = map_with_origin(&account, &message, Origin::Live);
    if sink.on_batch(vec![input]).await.is_err() {
        tracing::warn!(account = account.as_str(), "message commit failed");
    }
}

/// Splits off admin deletes, which are verified on their own task because a
/// durability hook must not wait on a network request.
fn hold_admin_revokes(
    account: &AccountLabel,
    sink: &Arc<dyn SessionSink>,
    client: &Arc<Client>,
    batch: &[InboundMessage],
) -> Vec<InboundMessage> {
    let mut rest = Vec::with_capacity(batch.len());
    for message in batch {
        if is_admin_revoke(message) {
            tokio::spawn(verify_admin_revoke(
                account.clone(),
                Arc::clone(sink),
                Arc::clone(client),
                message.clone(),
            ));
        } else {
            rest.push(message.clone());
        }
    }
    rest
}

struct Hook {
    account: AccountLabel,
    sink: Arc<dyn SessionSink>,
}

#[async_trait]
impl InboundDurabilityHook for Hook {
    async fn on_messages(
        &self,
        client: Arc<Client>,
        batch: &[InboundMessage],
    ) -> anyhow::Result<()> {
        let inputs: Vec<SessionInput> =
            hold_admin_revokes(&self.account, &self.sink, &client, batch)
                .iter()
                .map(|m| {
                    let origin = if m.info.is_offline {
                        Origin::Offline
                    } else {
                        Origin::Live
                    };
                    map_with_origin(&self.account, m, origin)
                })
                .collect();
        if inputs
            .iter()
            .all(|input| matches!(input, SessionInput::Ignored))
        {
            return Ok(());
        }
        // An error withholds the ack, so WhatsApp can redeliver.
        self.sink
            .on_batch(inputs)
            .await
            .map_err(|_| anyhow::anyhow!("message commit failed"))
    }
}

async fn ingest_history(ctx: &Context, client: &Arc<Client>, lazy: LazyHistorySync) {
    let own = OwnIdentity {
        pn: client.pn().map(|jid| jid.to_string()),
        lid: client.lid().map(|jid| jid.to_string()),
    };
    let account = ctx.account.clone();
    let (tx, mut rx) = mpsc::channel::<Vec<SessionInput>>(2);
    let reader = tokio::task::spawn_blocking(move || {
        let mut stream = lazy.stream();
        while let Ok(Some(conversation)) = stream.next_conversation() {
            let inputs = map_history(&account, &own, &conversation);
            for chunk in inputs.chunks(HISTORY_BATCH) {
                if tx.blocking_send(chunk.to_vec()).is_err() {
                    return;
                }
            }
        }
    });
    while let Some(batch) = rx.recv().await {
        ctx.commit(batch).await;
    }
    let _ = reader.await;
}

async fn handle_event(ctx: Arc<Context>, event: Arc<Event>, client: Arc<Client>) {
    match &*event {
        Event::Connected(_) => ctx.sink.on_status(AccountStatus::Connected),
        Event::Disconnected(_) => ctx.sink.on_status(AccountStatus::Reconnecting),
        Event::PairingQrCode(qr) => ctx.sink.on_pairing(PairingEvent::Qr {
            code: qr.code.clone(),
            ttl_secs: qr.timeout.as_secs() as u32,
        }),
        Event::PairingCode(pair) => ctx.sink.on_pairing(PairingEvent::Code {
            code: pair.code.clone(),
            ttl_secs: pair.timeout.as_secs() as u32,
        }),
        Event::PairingCodeError(_) => ctx
            .sink
            .on_pairing(PairingEvent::Failed("pair code failed".to_owned())),
        Event::PairingQrCodesExhausted(_) => ctx.sink.on_pairing(PairingEvent::Exhausted),
        Event::PairSuccess(_) => ctx.sink.on_pairing(PairingEvent::Linked),
        Event::PairError(_) => ctx
            .sink
            .on_pairing(PairingEvent::Failed("pairing failed".to_owned())),
        // Hook-committed batches are already durable. The rest are recovered
        // messages, for which this event is the only delivery.
        Event::Messages(batch) if !batch.hook_committed => {
            let origin = match batch.origin {
                BatchOrigin::Live => Origin::Recovered,
                BatchOrigin::OfflineDrain => Origin::Offline,
            };
            let messages: Vec<InboundMessage> = batch.iter().cloned().collect();
            let inputs = hold_admin_revokes(&ctx.account, &ctx.sink, &client, &messages)
                .iter()
                .map(|m| map_with_origin(&ctx.account, m, origin))
                .collect();
            ctx.commit(inputs).await;
        }
        Event::UndecryptableMessage(message) => {
            ctx.commit(vec![map_undecryptable(&ctx.account, &message.info)])
                .await;
        }
        // Off the ordered path, so a large sync can't delay a logout or a ban.
        Event::HistorySync(lazy) => {
            let (ctx, client, lazy) = (Arc::clone(&ctx), Arc::clone(&client), (**lazy).clone());
            tokio::spawn(async move {
                let Ok(_turn) = Arc::clone(&ctx.history).acquire_owned().await else {
                    return;
                };
                ingest_history(&ctx, &client, lazy).await;
            });
        }
        Event::LoggedOut(_) => ctx.end(&client, SessionExit::LoggedOut),
        Event::TemporaryBan(ban) => {
            let until_ms = now_ms().saturating_add(ban.expire.num_milliseconds());
            ctx.end(&client, SessionExit::TempBanned { until_ms });
        }
        Event::ConnectFailure(failure) if failure.reason == ConnectFailureReason::TempBanned => {
            let until_ms = now_ms().saturating_add(DEFAULT_BAN_MS);
            ctx.end(&client, SessionExit::TempBanned { until_ms });
        }
        Event::ConnectFailure(failure) if failure.reason.is_logged_out() => {
            ctx.end(&client, SessionExit::LoggedOut);
        }
        Event::ClientOutdated(_) => ctx.end(&client, SessionExit::Outdated),
        Event::StreamReplaced(_) => ctx.end(&client, SessionExit::Replaced),
        _ => {}
    }
}

/// Creates the account directory and database with private permissions before
/// SQLite touches them, so its `-wal` and `-shm` files inherit them.
fn prepare_store(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

impl RealSession {
    fn current(&self) -> Option<Arc<Client>> {
        self.client.lock().expect("client lock").clone()
    }
}

#[async_trait]
impl WhatsAppSession for RealSession {
    async fn run(&self, sink: Arc<dyn SessionSink>) -> SessionExit {
        *self.terminal.lock().expect("terminal lock") = None;
        sink.on_status(AccountStatus::Connecting);
        if prepare_store(&self.protocol_db).is_err() {
            return SessionExit::Failed("cannot prepare protocol store".to_owned());
        }
        let Some(path) = self.protocol_db.to_str() else {
            return SessionExit::Failed("protocol store path is not UTF-8".to_owned());
        };
        let store = match SqliteStore::open(path).await {
            Ok(store) => store,
            Err(_) => return SessionExit::Failed("cannot open protocol store".to_owned()),
        };
        let ctx = Arc::new(Context {
            account: self.account.clone(),
            sink: Arc::clone(&sink),
            terminal: Arc::clone(&self.terminal),
            history: Arc::new(Semaphore::new(1)),
        });
        let link_sink = Arc::clone(&sink);
        let built = Bot::builder()
            .with_backend(store)
            .with_transport_factory(TokioWebSocketTransportFactory::new().with_dialer(RacingDialer))
            .with_inbound_durability_hook(Hook {
                account: self.account.clone(),
                sink,
            })
            .with_event_delivery(EventDelivery::Ordered {
                capacity: EVENT_MAILBOX,
            })
            .on_event_for(&EVENT_KINDS, move |event, client| {
                handle_event(Arc::clone(&ctx), event, client)
            })
            .build()
            .await;
        let bot = match built {
            Ok(bot) => bot,
            Err(_) => return SessionExit::Failed("cannot start WhatsApp client".to_owned()),
        };
        let client = bot.client();
        let link = tokio::spawn(watch_link(Arc::downgrade(&client), link_sink));
        let _link = AbortOnDrop(link.abort_handle());
        *self.client.lock().expect("client lock") = Some(client);
        let reason = bot.run().await;
        *self.client.lock().expect("client lock") = None;
        let terminal = self.terminal.lock().expect("terminal lock").take();
        terminal.unwrap_or(match reason {
            RunCompletionReason::ShutdownRequested => SessionExit::Stopped,
            _ => SessionExit::Failed("connection ended".to_owned()),
        })
    }

    async fn send_text(&self, chat: &str, text: &str) -> Result<SentMessage, SendFailure> {
        let client = self
            .current()
            .ok_or_else(|| SendFailure::Rejected("account is not connected".to_owned()))?;
        let to: Jid = chat
            .parse()
            .map_err(|_| SendFailure::Rejected("invalid chat".to_owned()))?;
        match client.send_text(to, text).await {
            Ok(result) => Ok(SentMessage {
                id: result.message_id.to_string(),
                ts_ms: now_ms(),
            }),
            // These fail before anything is put on the wire.
            Err(
                SendError::MessageRef(_)
                | SendError::InvalidSecret(_)
                | SendError::NotLoggedIn
                | SendError::InvalidRequest(_)
                | SendError::NoRecipientDevice(_),
            ) => Err(SendFailure::Rejected(
                "WhatsApp refused the send".to_owned(),
            )),
            Err(_) => Err(SendFailure::Unknown(
                "send outcome could not be confirmed".to_owned(),
            )),
        }
    }

    async fn download_media(&self, media: &MediaMeta, dest: &Path) -> Result<u64, SessionError> {
        let client = self.current().ok_or(SessionError::NotConnected)?;
        let message = wa::Message::decode_from_slice(&media.media_ref)
            .map_err(|_| SessionError::Failed("invalid media reference".to_owned()))?;
        let limits = DownloadLimits::new(MAX_MEDIA_BYTES + 1024, MAX_MEDIA_BYTES);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)
            .map_err(|_| SessionError::Failed("cannot create media file".to_owned()))?;
        // Streams to disk on the blocking pool, so a large file isn't held in memory.
        let result = if let Some(m) = message.image_message.as_option() {
            client.download_to_writer(m, file, limits).await
        } else if let Some(m) = message.video_message.as_option() {
            client.download_to_writer(m, file, limits).await
        } else if let Some(m) = message.audio_message.as_option() {
            client.download_to_writer(m, file, limits).await
        } else if let Some(m) = message.document_message.as_option() {
            client.download_to_writer(m, file, limits).await
        } else if let Some(m) = message.sticker_message.as_option() {
            client.download_to_writer(m, file, limits).await
        } else {
            drop(file);
            let _ = std::fs::remove_file(dest);
            return Err(SessionError::Unsupported);
        };
        match result {
            Ok(file) => file
                .metadata()
                .map(|meta| meta.len())
                .map_err(|_| SessionError::Failed("cannot read media file".to_owned())),
            Err(_) => {
                let _ = std::fs::remove_file(dest);
                Err(SessionError::Failed("media download failed".to_owned()))
            }
        }
    }

    async fn start_pair_code(&self, phone: &str) -> Result<(), SessionError> {
        let client = self.current().ok_or(SessionError::NotConnected)?;
        let options = PairCodeOptions {
            phone_number: phone.to_owned(),
            ..PairCodeOptions::default()
        };
        client
            .wait_for_socket_ready(SOCKET_READY_WAIT)
            .await
            .map_err(|_| SessionError::NotConnected)?;
        // The code itself arrives through `Event::PairingCode`.
        client
            .pair_with_code(options)
            .await
            .map(|_| ())
            .map_err(|_| SessionError::Failed("pair code failed".to_owned()))
    }

    async fn logout(&self) -> Result<(), SessionError> {
        let client = self.current().ok_or(SessionError::NotConnected)?;
        *self.terminal.lock().expect("terminal lock") = Some(SessionExit::LoggedOut);
        match client.logout().await.deregistration {
            DeregistrationOutcome::Confirmed => Ok(()),
            _ => Err(SessionError::Failed(
                "unlink was not confirmed; remove this device on the phone".to_owned(),
            )),
        }
    }

    async fn shutdown(&self) {
        if let Some(client) = self.current() {
            let _ = client.shutdown().await;
        }
    }

    fn own_jid(&self, chat: &str) -> Option<String> {
        let client = self.current()?;
        let (preferred, other) = if chat.ends_with("@lid") {
            (client.lid(), client.pn())
        } else {
            (client.pn(), client.lid())
        };
        preferred.or(other).map(|jid| jid.to_string())
    }
}
