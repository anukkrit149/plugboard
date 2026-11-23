//! Startup, single-instance locking, and the accept loop.

use crate::handlers::Service;
use crate::server::handle_connection;
use crate::{
    Clock, DaemonError, EventBus, EventRouter, IngestSinkFactory, Notifier, OwnerAuth, SendGate,
    Supervisor, spawn_sweeper,
};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use wa_session::SessionFactory;
use wa_store::{Paths, Store, StoreHandle};

pub struct DaemonDeps {
    pub paths: Paths,
    pub factory: Arc<dyn SessionFactory>,
    pub auth: Arc<dyn OwnerAuth>,
    pub notifier: Arc<dyn Notifier>,
    pub clock: Arc<dyn Clock>,
}

fn io_error(context: &str) -> DaemonError {
    DaemonError::Io(context.to_owned())
}

/// Holds an exclusive lock for this process's lifetime. With it held, any socket
/// file left on disk is stale and safe to replace.
fn acquire_lock(socket: &Path) -> Result<File, DaemonError> {
    let path = socket.with_file_name("daemon.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| io_error("cannot open the daemon lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(_)) => Err(io_error("cannot take the daemon lock")),
    }
}

pub struct DaemonServer {
    listener: UnixListener,
    service: Arc<Service>,
    sweeper: JoinHandle<()>,
    _lock: File,
}

impl DaemonServer {
    /// Recovers state, starts linked accounts, and binds the socket.
    pub async fn bind(deps: DaemonDeps) -> Result<Self, DaemonError> {
        let DaemonDeps {
            paths,
            factory,
            auth,
            notifier,
            clock,
        } = deps;
        paths.ensure()?;
        let lock = acquire_lock(&paths.socket)?;
        let store = StoreHandle::spawn(Store::open(&paths.app_db)?);
        let bus = Arc::new(EventBus::new());
        let sinks = Arc::new(IngestSinkFactory::new(
            store.clone(),
            Arc::clone(&bus),
            Arc::clone(&clock),
            Arc::clone(&notifier),
        ));
        let supervisor = Arc::new(Supervisor::new(
            store.clone(),
            factory,
            paths.clone(),
            notifier,
            Arc::clone(&clock),
            sinks,
        ));
        let status_bus = Arc::clone(&bus);
        supervisor.on_status_event(move |seq| status_bus.publish(seq));
        let gate = Arc::new(SendGate::new(
            store.clone(),
            Arc::clone(&supervisor),
            Arc::clone(&auth),
            Arc::clone(&clock),
        ));
        // Before any client can connect, so nothing races the recovery.
        gate.recover().await?;
        // Only when the tracked list is known, so a read error can't delete files.
        match store.call(|s| s.all_media_paths()).await {
            Ok(tracked) => {
                let tracked: HashSet<PathBuf> = tracked.into_iter().collect();
                let root = paths.media_root.clone();
                let cleaned = tokio::task::spawn_blocking(move || {
                    crate::media::remove_untracked(&root, &tracked);
                })
                .await;
                if cleaned.is_err() {
                    tracing::warn!("media cleanup did not finish");
                }
            }
            Err(_) => tracing::warn!("could not read tracked media"),
        }
        let sweeper = spawn_sweeper(store.clone(), Arc::clone(&clock));
        supervisor.start_all().await?;
        if paths.socket.exists() {
            std::fs::remove_file(&paths.socket)
                .map_err(|_| io_error("cannot replace the stale socket"))?;
        }
        let listener =
            UnixListener::bind(&paths.socket).map_err(|_| io_error("cannot bind the socket"))?;
        std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| io_error("cannot secure the socket"))?;
        let router = Arc::new(EventRouter::new(store.clone(), bus, Arc::clone(&clock)));
        let service = Arc::new(Service::new(
            store, supervisor, gate, router, auth, clock, paths,
        ));
        Ok(Self {
            listener,
            service,
            sweeper,
            _lock: lock,
        })
    }

    /// Accepts clients until the task is dropped or aborted.
    pub async fn serve(self) {
        // SAFETY: `geteuid` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let _guard = SweeperGuard(self.sweeper);
        let _lock = self._lock;
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    let service = Arc::clone(&self.service);
                    tokio::spawn(handle_connection(stream, service, uid));
                }
                Err(_) => {
                    tracing::warn!("socket accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }

    pub(crate) fn service(&self) -> Arc<Service> {
        Arc::clone(&self.service)
    }
}

struct SweeperGuard(JoinHandle<()>);

impl Drop for SweeperGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs until SIGINT or SIGTERM, then stops every account cleanly.
pub async fn run_daemon(deps: DaemonDeps) -> Result<(), DaemonError> {
    use tokio::signal::unix::{SignalKind, signal};
    let server = DaemonServer::bind(deps).await?;
    let service = server.service();
    let mut term =
        signal(SignalKind::terminate()).map_err(|_| io_error("cannot watch for SIGTERM"))?;
    let mut int =
        signal(SignalKind::interrupt()).map_err(|_| io_error("cannot watch for SIGINT"))?;
    let accept = tokio::spawn(server.serve());
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    accept.abort();
    service.stop_all().await;
    Ok(())
}
