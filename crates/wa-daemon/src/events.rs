//! Wakes waiting agents after a commit and serves durable subscriptions.

use crate::{Clock, DaemonError};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use wa_domain::{AccountLabel, Grant, Seq};
use wa_store::{EventBatch, StoreHandle};

const MAX_WAIT: Duration = Duration::from_secs(50);
const READ_BATCH: u32 = 100;

/// Signals that the event log changed. The value never moves backward, but an
/// older seq still wakes waiters because merges can retype an existing event.
pub struct EventBus {
    tx: watch::Sender<Seq>,
    /// Bumped after every message commit, even one that appends no event,
    /// such as history sync. Only the owner's Watch stream listens.
    touched: watch::Sender<u64>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            tx: watch::channel(Seq(0)).0,
            touched: watch::channel(0).0,
        }
    }

    /// Signals that stored messages changed, with or without new events.
    pub fn touch(&self) {
        self.touched.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub fn touches(&self) -> watch::Receiver<u64> {
        self.touched.subscribe()
    }

    pub fn publish(&self, seq: Seq) {
        self.tx.send_modify(|current| {
            if seq.0 > current.0 {
                *current = seq;
            }
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<Seq> {
        self.tx.subscribe()
    }
}

pub struct EventRouter {
    store: StoreHandle,
    bus: Arc<EventBus>,
    clock: Arc<dyn Clock>,
}

impl EventRouter {
    pub fn new(store: StoreHandle, bus: Arc<EventBus>, clock: Arc<dyn Clock>) -> Self {
        Self { store, bus, clock }
    }

    /// Wakes whenever the event log changes.
    pub fn changes(&self) -> watch::Receiver<Seq> {
        self.bus.subscribe()
    }

    /// Wakes whenever stored messages change, including history sync.
    pub fn touches(&self) -> watch::Receiver<u64> {
        self.bus.touches()
    }

    async fn read(
        &self,
        g: &Grant,
        name: &str,
        holder: &str,
        ack_through: Option<Seq>,
    ) -> Result<EventBatch, DaemonError> {
        let (g, name, holder) = (g.clone(), name.to_owned(), holder.to_owned());
        let now = self.clock.now_ms();
        self.store
            .call(move |s| s.lease_and_read(&g, &name, &holder, ack_through, READ_BATCH, now))
            .await
            .map_err(DaemonError::Store)
    }

    /// Blocks until events are available or `timeout` passes, capped at 50 seconds.
    pub async fn wait(
        &self,
        g: &Grant,
        name: &str,
        holder: &str,
        ack_through: Option<Seq>,
        timeout: Duration,
    ) -> Result<EventBatch, DaemonError> {
        let deadline = Instant::now() + timeout.min(MAX_WAIT);
        let mut changes = self.bus.subscribe();
        let mut ack = ack_through;
        loop {
            // Mark current before reading, so a commit during the read wakes us.
            changes.borrow_and_update();
            let batch = self.read(g, name, holder, ack.take()).await?;
            if !batch.events.is_empty() || batch.truncated {
                return Ok(batch);
            }
            // The scan stopped at its limit, so more of the log is still unread.
            if batch.more_pending && Instant::now() < deadline {
                tokio::task::yield_now().await;
                continue;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => return Ok(batch),
            }
        }
    }

    /// Waits for matching events newer than `after`, without taking the lease
    /// or moving the cursor.
    pub async fn watch(
        &self,
        g: &Grant,
        name: &str,
        after: Seq,
        timeout: Duration,
    ) -> Result<(u32, Seq, Option<AccountLabel>), DaemonError> {
        let deadline = Instant::now() + timeout.min(MAX_WAIT);
        let mut changes = self.bus.subscribe();
        let mut from = after;
        loop {
            changes.borrow_and_update();
            let (grant, subscription) = (g.clone(), name.to_owned());
            let peek = self
                .store
                .call(move |s| s.peek_from(&grant, &subscription, from, true))
                .await?;
            if peek.count > 0 {
                return Ok((peek.count, peek.latest, peek.account));
            }
            from = peek.scanned_through;
            if !peek.reached_end && Instant::now() < deadline {
                tokio::task::yield_now().await;
                continue;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => return Ok((0, from, None)),
            }
        }
    }

    pub async fn get(
        &self,
        g: &Grant,
        name: &str,
        holder: &str,
        ack_through: Option<Seq>,
    ) -> Result<EventBatch, DaemonError> {
        self.read(g, name, holder, ack_through).await
    }
}
