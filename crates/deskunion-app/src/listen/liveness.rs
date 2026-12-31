use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};

use deskunion_proto::ProtoEvent;

use crate::clipboard::ArcConn;

/// How often to probe the peer.
pub(crate) const LIVENESS_INTERVAL: Duration = Duration::from_secs(5);
/// Consecutive unanswered probes before declaring the peer dead (6 × 5 s = 30 s).
pub(crate) const LIVENESS_MAX_MISSES: u32 = 6;

/// Shared between the pinger and read loop of accepted connections.
#[derive(Default)]
pub(crate) struct Liveness {
    pub(crate) heard: HashSet<SocketAddr>,
    pub(crate) probed_at: HashMap<SocketAddr, Instant>,
}

impl Liveness {
    /// Round-trip time in milliseconds of the probe `addr` just answered; each
    /// probe is timed at most once.
    pub(crate) fn answered(&mut self, addr: SocketAddr) -> Option<u32> {
        let sent = self.probed_at.remove(&addr)?;
        Some(u32::try_from(sent.elapsed().as_millis()).unwrap_or(u32::MAX))
    }

    pub(crate) fn remove(&mut self, addr: SocketAddr) {
        self.heard.remove(&addr);
        self.probed_at.remove(&addr);
    }
}

/// Consecutive-miss keepalive counter: tolerates scattered UDP drops and only
/// closes the connection on sustained silence.
#[derive(Default)]
pub(crate) struct MissCounter {
    misses: u32,
}

impl MissCounter {
    pub(crate) fn miss(&mut self) -> bool {
        self.misses += 1;
        self.misses >= LIVENESS_MAX_MISSES
    }

    pub(crate) fn reset(&mut self) {
        self.misses = 0;
    }
}

pub(crate) async fn ping_pong(
    addr: SocketAddr,
    conn: ArcConn,
    ping_response: Rc<RefCell<Liveness>>,
) {
    let mut keepalive = MissCounter::default();
    loop {
        let (buf, len) = ProtoEvent::Ping.into();
        ping_response.borrow_mut().heard.remove(&addr);
        let probed_at = Instant::now();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::warn!("{addr}: send error `{e}`, closing connection");
            let _ = conn.close().await;
            return;
        }
        ping_response.borrow_mut().probed_at.insert(addr, probed_at);
        log::trace!("PING >=>=>=>=>=> {addr}");

        tokio::time::sleep(LIVENESS_INTERVAL).await;

        if ping_response.borrow_mut().heard.remove(&addr) {
            keepalive.reset();
        } else if keepalive.miss() {
            log::warn!(
                "{addr} did not respond to {LIVENESS_MAX_MISSES} consecutive pings, closing connection"
            );
            let _ = conn.close().await;
            return;
        } else {
            log::debug!(
                "{addr} missed ping {}/{LIVENESS_MAX_MISSES}",
                keepalive.misses
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keepalive_tolerates_scattered_losses() {
        let mut keepalive = MissCounter::default();
        for _ in 0..10 {
            assert!(!keepalive.miss());
            keepalive.reset();
        }
        let mut keepalive = MissCounter::default();
        for _ in 0..LIVENESS_MAX_MISSES - 1 {
            assert!(!keepalive.miss());
        }
        assert!(keepalive.miss());
    }

    #[test]
    fn keepalive_resets_on_any_response() {
        let mut keepalive = MissCounter::default();
        for _ in 0..LIVENESS_MAX_MISSES - 1 {
            keepalive.miss();
        }
        keepalive.reset();
        for _ in 0..LIVENESS_MAX_MISSES - 1 {
            assert!(!keepalive.miss());
        }
        assert!(keepalive.miss());
    }

    #[test]
    fn a_probe_is_timed_once_and_only_when_it_was_sent() {
        let addr: SocketAddr = "10.0.0.2:4242".parse().expect("addr");
        let mut liveness = Liveness::default();
        assert_eq!(liveness.answered(addr), None);

        liveness
            .probed_at
            .insert(addr, Instant::now() - Duration::from_millis(40));
        let rtt = liveness.answered(addr).expect("a round trip");
        assert!((40..1000).contains(&rtt), "{rtt}");
        assert_eq!(liveness.answered(addr), None);
    }
}
