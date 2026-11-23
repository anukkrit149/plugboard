//! Applies message expiry and retention at startup and every minute.

use crate::Clock;
use crate::ingest::delete_files;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use wa_store::StoreHandle;

const SWEEP_EVERY: Duration = Duration::from_secs(60);

pub fn spawn_sweeper(store: StoreHandle, clock: Arc<dyn Clock>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(SWEEP_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let now = clock.now_ms();
            match store.call(move |s| s.sweep(now)).await {
                Ok(report) => delete_files(report.media_paths).await,
                Err(_) => tracing::warn!("retention sweep failed"),
            }
        }
    })
}
