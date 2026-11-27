//! The durable write path from a session into the store.

use crate::{Clock, EventBus, Notifier, SinkFactory};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use wa_domain::{AccountLabel, AccountStatus, SessionInput};
use wa_session::{PairingEvent, SessionSink, SinkError};
use wa_store::StoreHandle;

const ALERT_INTERVAL_MS: i64 = 3_600_000;

/// Deletes files whose rows have already been purged and committed.
pub(crate) async fn delete_files(paths: Vec<PathBuf>) {
    for path in paths {
        if let Err(e) = tokio::fs::remove_file(&path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not delete a purged media file");
        }
    }
}

pub struct IngestSink {
    label: AccountLabel,
    store: StoreHandle,
    bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    notifier: Arc<dyn Notifier>,
    last_alert_ms: AtomicI64,
}

impl IngestSink {
    fn alert_commit_failure(&self, now: i64) {
        let last = self.last_alert_ms.load(Ordering::Relaxed);
        if (last == 0 || now - last >= ALERT_INTERVAL_MS)
            && self
                .last_alert_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.notifier.notify(
                "WhatsApp MCP",
                &format!(
                    "{} could not save incoming messages. Check disk space.",
                    self.label.as_str()
                ),
            );
        }
    }
}

#[async_trait]
impl SessionSink for IngestSink {
    async fn on_batch(&self, batch: Vec<SessionInput>) -> Result<(), SinkError> {
        let now = self.clock.now_ms();
        let outcome = self
            .store
            .call(move |s| s.ingest_batch(&batch, now))
            .await
            .map_err(|_| {
                tracing::error!(account = self.label.as_str(), "message commit failed");
                self.alert_commit_failure(now);
                SinkError("message commit failed".to_owned())
            })?;
        if let Some(seq) = outcome.latest_seq {
            self.bus.publish(seq);
        }
        self.bus.touch();
        delete_files(outcome.purged_media).await;
        Ok(())
    }

    async fn on_identity(&self, phone_jid: String, lid: String) {
        let label = self.label.clone();
        let result = self
            .store
            .call(move |s| s.learn_identity(&label, &phone_jid, &lid))
            .await;
        match result {
            Ok(report) => {
                if let Some(seq) = report.latest_seq {
                    self.bus.publish(seq);
                }
                delete_files(report.purged_media).await;
            }
            Err(_) => tracing::warn!(account = self.label.as_str(), "identity update failed"),
        }
    }

    fn on_status(&self, _status: AccountStatus) {}

    fn on_pairing(&self, _event: PairingEvent) {}
}

pub struct IngestSinkFactory {
    store: StoreHandle,
    bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    notifier: Arc<dyn Notifier>,
}

impl IngestSinkFactory {
    pub fn new(
        store: StoreHandle,
        bus: Arc<EventBus>,
        clock: Arc<dyn Clock>,
        notifier: Arc<dyn Notifier>,
    ) -> Self {
        Self {
            store,
            bus,
            clock,
            notifier,
        }
    }
}

impl SinkFactory for IngestSinkFactory {
    fn sink(&self, label: &AccountLabel) -> Arc<dyn SessionSink> {
        Arc::new(IngestSink {
            label: label.clone(),
            store: self.store.clone(),
            bus: Arc::clone(&self.bus),
            clock: Arc::clone(&self.clock),
            notifier: Arc::clone(&self.notifier),
            last_alert_ms: AtomicI64::new(0),
        })
    }
}
