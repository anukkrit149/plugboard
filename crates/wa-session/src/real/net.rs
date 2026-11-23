//! Connection helpers: reach WhatsApp on networks with broken IPv6, and notice
//! when a session has really dropped.

use crate::traits::SessionSink;
use async_trait::async_trait;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use wa_domain::AccountStatus;
use whatsapp_rust::Client;
use whatsapp_rust::transport::{BoxedStream, StreamDialer};

/// How long one address gets before the next is tried alongside it.
const CONNECT_STAGGER: Duration = Duration::from_millis(250);
/// How often the session's real state is compared with the reported status.
const LINK_CHECK: Duration = Duration::from_secs(10);

/// Alternates address families, keeping each family's order.
pub(super) fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_is_v6 = addrs.first().is_some_and(SocketAddr::is_ipv6);
    let (preferred, other): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv6() == first_is_v6);
    let mut out = Vec::with_capacity(preferred.len() + other.len());
    let (mut preferred, mut other) = (preferred.into_iter(), other.into_iter());
    loop {
        match (preferred.next(), other.next()) {
            (None, None) => return out,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
}

/// Tries addresses in order, starting the next after `stagger` or as soon as
/// one fails. The first to connect wins and the others are dropped.
pub(super) async fn first_connected<T, F, Fut>(
    addrs: Vec<SocketAddr>,
    stagger: Duration,
    connect: F,
) -> io::Result<T>
where
    T: Send + 'static,
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>> + Send + 'static,
{
    let mut waiting = addrs.into_iter();
    let mut running = JoinSet::new();
    let Some(first) = waiting.next() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no addresses to connect to",
        ));
    };
    running.spawn(connect(first));
    loop {
        let more = waiting.len() > 0;
        tokio::select! {
            biased;
            Some(done) = running.join_next() => {
                let error = match done {
                    Ok(Ok(stream)) => return Ok(stream),
                    Ok(Err(e)) => e,
                    Err(_) => io::Error::other("connect task ended"),
                };
                if let Some(next) = waiting.next() {
                    running.spawn(connect(next));
                } else if running.is_empty() {
                    return Err(error);
                }
            }
            () = tokio::time::sleep(stagger), if more => {
                if let Some(next) = waiting.next() {
                    running.spawn(connect(next));
                }
            }
        }
    }
}

/// Reaches WhatsApp over whichever of IPv6 or IPv4 works on this network.
pub(super) struct RacingDialer;

#[async_trait]
impl StreamDialer for RacingDialer {
    async fn dial(&self, host: &str, port: u16) -> Result<BoxedStream, anyhow::Error> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        let stream = first_connected(interleave(addrs), CONNECT_STAGGER, |addr| async move {
            TcpStream::connect(addr).await
        })
        .await?;
        let _ = stream.set_nodelay(true);
        Ok(Box::new(stream))
    }
}

/// The status to report when the session's logged-in state changes.
pub(super) fn link_transition(was_up: bool, is_up: bool) -> Option<AccountStatus> {
    match (was_up, is_up) {
        (true, false) => Some(AccountStatus::Reconnecting),
        (false, true) => Some(AccountStatus::Connected),
        _ => None,
    }
}

/// Keeps the reported status honest. The library doesn't announce every lost
/// connection, for example across sleep or a network change.
pub(super) async fn watch_link(client: Weak<Client>, sink: Arc<dyn SessionSink>) {
    let mut up = false;
    let mut tick = tokio::time::interval(LINK_CHECK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(client) = client.upgrade() else {
            return;
        };
        let now_up = client.is_logged_in();
        drop(client);
        if let Some(status) = link_transition(up, now_up) {
            sink.on_status(status);
        }
        up = now_up;
    }
}

pub(super) struct AbortOnDrop(pub(super) AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};
    use std::sync::{Arc, Mutex};

    const STAGGER: Duration = Duration::from_millis(250);

    fn v6(n: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, n], 443))
    }

    fn v4(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, n], 443))
    }

    #[test]
    fn interleave_alternates_families_and_keeps_order() {
        assert_eq!(
            interleave(vec![v6(1), v6(2), v4(1), v4(2), v4(3)]),
            vec![v6(1), v4(1), v6(2), v4(2), v4(3)]
        );
        assert_eq!(interleave(vec![v4(1), v6(1)]), vec![v4(1), v6(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_address_does_not_block_the_next() {
        let started = tokio::time::Instant::now();
        let got = first_connected(vec![v6(1), v4(1)], STAGGER, |addr| async move {
            if addr.is_ipv6() {
                std::future::pending::<()>().await;
            }
            Ok(addr)
        })
        .await
        .unwrap();
        assert_eq!(got, v4(1));
        assert_eq!(started.elapsed(), STAGGER);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_address_starts_the_next_at_once() {
        let started = tokio::time::Instant::now();
        let got = first_connected(vec![v6(1), v4(1)], STAGGER, |addr| async move {
            if addr.is_ipv6() {
                return Err(Error::from(ErrorKind::ConnectionRefused));
            }
            Ok(addr)
        })
        .await
        .unwrap();
        assert_eq!(got, v4(1));
        assert!(started.elapsed() < STAGGER);
    }

    #[tokio::test(start_paused = true)]
    async fn a_working_first_address_never_tries_the_next() {
        let tried = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&tried);
        let got = first_connected(vec![v6(1), v4(1)], STAGGER, move |addr| {
            log.lock().unwrap().push(addr);
            async move { Ok(addr) }
        })
        .await
        .unwrap();
        assert_eq!(got, v6(1));
        assert_eq!(*tried.lock().unwrap(), vec![v6(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn all_addresses_failing_returns_an_error() {
        let got: std::io::Result<SocketAddr> =
            first_connected(vec![v6(1), v4(1)], STAGGER, |_| async {
                Err(Error::from(ErrorKind::TimedOut))
            })
            .await;
        assert_eq!(got.unwrap_err().kind(), ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn no_addresses_is_an_error() {
        let got: std::io::Result<SocketAddr> =
            first_connected(Vec::new(), STAGGER, |addr| async move { Ok(addr) }).await;
        assert!(got.is_err());
    }

    #[test]
    fn link_transition_reports_only_real_changes() {
        assert_eq!(
            link_transition(true, false),
            Some(AccountStatus::Reconnecting)
        );
        assert_eq!(link_transition(false, true), Some(AccountStatus::Connected));
        assert_eq!(link_transition(false, false), None);
        assert_eq!(link_transition(true, true), None);
    }
}
