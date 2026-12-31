mod dial;
mod session;

use std::{cell::Cell, net::SocketAddr, rc::Rc, time::Duration};

use deskunion_proto::{ClipboardTextFragment, MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::{
    sync::{Mutex, watch},
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;
use webrtc_dtls::{conn::DTLSConn, crypto::Certificate};

use crate::clipboard::{ArcConn, ClipboardTransport};
use crate::config::{AudioSettings, local_commit};
use crate::retry::{Backoff, RetryNotice};

#[cfg(test)]
pub(crate) use dial::connect;
pub(crate) use dial::{DeskunionConnectionError, ServerTarget};
#[cfg(test)]
pub(crate) use session::{recv_audio_frame, send_audio_batch};

pub(crate) enum ConnectionEvent {
    Message {
        addr: SocketAddr,
        event: ProtoEvent,
    },
    PeerAlive {
        addr: SocketAddr,
    },
    ClipboardText {
        addr: SocketAddr,
        fragment: ClipboardTextFragment,
        payload: Vec<u8>,
    },
    ClipboardAck {
        addr: SocketAddr,
        transfer_id: u32,
    },
    Connected {
        addr: SocketAddr,
        fingerprint: String,
        target: ServerTarget,
    },
    Disconnected {
        addr: SocketAddr,
    },
    Retrying(RetryNotice),
    ServerFingerprintMismatch {
        expected: String,
        got: String,
    },
    #[cfg(feature = "audio")]
    AudioError {
        addr: SocketAddr,
        error: String,
    },
}

enum SupervisorCmd {
    SetTarget(Option<ServerTarget>),
    ReconnectNow,
    Close(SocketAddr),
    Terminate,
}

struct Shared {
    conn: Mutex<Option<(SocketAddr, ArcConn)>>,
    backoff: Cell<Backoff>,
}

/// Client-side persistent DTLS transport managed by a single sequential
/// supervisor task (`run_supervisor`). Because dialing, backoff waits,
/// active sessions, and reconnect commands are all driven by one actor loop,
/// reconnect requests and post-disconnect redials cannot race or get lost.
pub(crate) struct DeskunionConnection {
    cert: Certificate,
    shared: Rc<Shared>,
    cmd_tx: Sender<SupervisorCmd>,
    recv_rx: Receiver<ConnectionEvent>,
    clipboard: ClipboardTransport,
    supervisor: Option<JoinHandle<()>>,
}

impl DeskunionConnection {
    pub(crate) fn new(cert: Certificate, audio: watch::Receiver<AudioSettings>) -> Self {
        let (recv_tx, recv_rx) = channel();
        let (cmd_tx, cmd_rx) = channel();
        let shared = Rc::new(Shared {
            conn: Mutex::new(None),
            backoff: Cell::new(Backoff::default()),
        });
        let clipboard = ClipboardTransport::default();
        let supervisor = spawn_local(run_supervisor(
            cert.clone(),
            shared.clone(),
            clipboard.clone(),
            cmd_rx,
            recv_tx,
            audio,
        ));
        Self {
            cert,
            shared,
            cmd_tx,
            recv_rx,
            clipboard,
            supervisor: Some(supervisor),
        }
    }

    pub(crate) async fn recv(&mut self) -> ConnectionEvent {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("reply {event} >->->->->- {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conn = {
            let current = self.shared.conn.lock().await;
            current
                .as_ref()
                .filter(|(a, _)| *a == addr)
                .map(|(_, conn)| conn.clone())
        };
        if let Some(conn) = conn {
            let _ = conn.send(&buf[..len]).await;
        }
    }

    pub(crate) fn send_clipboard_text(&self, addr: SocketAddr, transfer_id: u32, text: &str) {
        let shared = self.shared.clone();
        self.clipboard
            .send_text(addr, transfer_id, text, move |target_addr| {
                let shared = shared.clone();
                async move {
                    shared
                        .conn
                        .lock()
                        .await
                        .as_ref()
                        .filter(|(connected_addr, _)| *connected_addr == target_addr)
                        .map(|(_, conn)| conn.clone())
                }
            });
    }

    pub(crate) fn acknowledge_clipboard_text(&self, addr: SocketAddr, transfer_id: u32) {
        self.clipboard.acknowledge(addr, transfer_id);
    }

    pub(crate) fn send_clipboard_ack(&self, addr: SocketAddr, transfer_id: u32) {
        let shared = self.shared.clone();
        self.clipboard
            .send_ack(addr, transfer_id, move |target_addr| {
                let shared = shared.clone();
                async move {
                    shared
                        .conn
                        .lock()
                        .await
                        .as_ref()
                        .filter(|(connected_addr, _)| *connected_addr == target_addr)
                        .map(|(_, conn)| conn.clone())
                }
            });
    }

    pub(crate) fn clear_clipboard_text(&self) {
        self.clipboard.cancel();
    }

    pub(crate) async fn set_server(&self, target: Option<ServerTarget>) {
        let _ = self.cmd_tx.send(SupervisorCmd::SetTarget(target));
    }

    pub(crate) async fn reconnect_now(&self) {
        let _ = self.cmd_tx.send(SupervisorCmd::ReconnectNow);
    }

    pub(crate) async fn close(&self, addr: SocketAddr) {
        let _ = self.cmd_tx.send(SupervisorCmd::Close(addr));
    }

    pub(crate) async fn terminate(&mut self) {
        self.clipboard.cancel();
        let _ = self.cmd_tx.send(SupervisorCmd::Terminate);
        if let Some(mut supervisor) = self.supervisor.take()
            && tokio::time::timeout(Duration::from_millis(800), &mut supervisor)
                .await
                .is_err()
        {
            supervisor.abort();
        }
        if let Some((addr, conn)) = self.shared.conn.lock().await.take() {
            close_conn_bounded(&conn, addr).await;
        }
    }

    pub(crate) async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        let conns = self.shared.conn.lock().await;
        let (_, conn) = conns.as_ref().filter(|(a, _)| *a == addr)?;
        peer_fingerprint(conn).await
    }

    pub(crate) fn test_connection(
        &self,
        hostname: String,
        port: u16,
        pinned: Option<String>,
    ) -> impl std::future::Future<Output = Result<(), DeskunionConnectionError>> + use<> {
        dial::test_connection(self.cert.clone(), hostname, port, pinned)
    }

    #[cfg(test)]
    fn set_backoff(&self, backoff: Backoff) {
        self.shared.backoff.set(backoff);
    }
}

impl Drop for DeskunionConnection {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(SupervisorCmd::Terminate);
        if let Some(supervisor) = self.supervisor.take() {
            supervisor.abort();
        }
    }
}

async fn peer_fingerprint(conn: &ArcConn) -> Option<String> {
    let conn: &DTLSConn = conn.as_any().downcast_ref()?;
    let certs = conn.connection_state().await.peer_certificates;
    let cert = certs.first()?;
    Some(crate::crypto::generate_fingerprint(cert))
}

async fn pin_matches_live(conn: &ArcConn, pinned: Option<&str>) -> bool {
    match pinned {
        None => true,
        Some(pinned) => peer_fingerprint(conn)
            .await
            .is_some_and(|current| pinned.eq_ignore_ascii_case(&current)),
    }
}

fn log_dial_failure(last: &mut Option<String>, error: &DeskunionConnectionError, delay: Duration) {
    let text = error.to_string();
    if last.as_deref() == Some(text.as_str()) {
        log::debug!("still unable to reach the server: {text}; retrying in {delay:?}");
    } else {
        log::warn!("unable to reach the server: {text}; retrying in {delay:?}");
        *last = Some(text);
    }
}

enum DialOutcome {
    Connected(ArcConn, SocketAddr),
    Failed(DeskunionConnectionError),
    Interrupted(SupervisorCmd),
    Stop,
}

async fn dial_interruptible(
    target: &ServerTarget,
    cert: &Certificate,
    cmd_rx: &mut Receiver<SupervisorCmd>,
) -> DialOutcome {
    let dial_fut = async {
        let addrs = dial::resolve_target(target).await;
        if addrs.is_empty() {
            return Err(DeskunionConnectionError::Unresolved);
        }
        log::info!("connecting to server ... (ips: {addrs:?})");
        dial::connect_any(&addrs, cert.clone(), target.fingerprint.clone()).await
    };
    tokio::pin!(dial_fut);

    loop {
        tokio::select! {
            result = &mut dial_fut => {
                return match result {
                    Ok((conn, addr)) => DialOutcome::Connected(conn, addr),
                    Err(err) => DialOutcome::Failed(err),
                };
            }
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd @ (SupervisorCmd::SetTarget(_) | SupervisorCmd::ReconnectNow | SupervisorCmd::Terminate)) => {
                    return DialOutcome::Interrupted(cmd);
                }
                Some(SupervisorCmd::Close(_)) => {}
                None => return DialOutcome::Stop,
            }
        }
    }
}

enum WaitOutcome {
    Elapsed,
    Interrupted(SupervisorCmd),
    Stop,
}

async fn wait_interruptible(delay: Duration, cmd_rx: &mut Receiver<SupervisorCmd>) -> WaitOutcome {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return WaitOutcome::Elapsed,
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd @ (SupervisorCmd::SetTarget(_) | SupervisorCmd::ReconnectNow | SupervisorCmd::Terminate)) => {
                    return WaitOutcome::Interrupted(cmd);
                }
                Some(SupervisorCmd::Close(_)) => {}
                None => return WaitOutcome::Stop,
            }
        }
    }
}

async fn stop_active_session(
    clipboard: &ClipboardTransport,
    session_cancel: &CancellationToken,
    conn: &ArcConn,
    addr: SocketAddr,
    session_task: &mut session::AbortOnDrop,
) {
    clipboard.cancel();
    session_cancel.cancel();
    close_conn_bounded(conn, addr).await;
    session_task
        .finish_or_abort_mut(Duration::from_millis(300), "session", addr)
        .await;
}

async fn close_conn_bounded(conn: &ArcConn, addr: SocketAddr) {
    #[cfg(feature = "audio")]
    session::send_audio_stop_bounded(conn, addr).await;
    #[cfg(not(feature = "audio"))]
    let _ = addr;
    let _ = tokio::time::timeout(Duration::from_millis(250), conn.close()).await;
}

async fn run_supervisor(
    cert: Certificate,
    shared: Rc<Shared>,
    clipboard: ClipboardTransport,
    mut cmd_rx: Receiver<SupervisorCmd>,
    tx: Sender<ConnectionEvent>,
    audio_watch: watch::Receiver<AudioSettings>,
) {
    let mut target: Option<ServerTarget> = None;
    let mut last_error: Option<String> = None;
    let mut last_notice: Option<RetryNotice> = None;
    let mut pending_cmd: Option<SupervisorCmd> = None;

    'supervisor: loop {
        // Apply any queued command first.
        while let Some(cmd) = pending_cmd.take() {
            match cmd {
                SupervisorCmd::SetTarget(new_target) => {
                    if target != new_target {
                        clipboard.cancel();
                        shared.backoff.set(Backoff::default());
                        last_error = None;
                        last_notice = None;
                        target = new_target;
                    }
                }
                SupervisorCmd::ReconnectNow => {
                    shared.backoff.set(Backoff::default());
                    last_error = None;
                    last_notice = None;
                }
                SupervisorCmd::Close(_) => {}
                SupervisorCmd::Terminate => break 'supervisor,
            }
        }

        // Wait until a server target is configured.
        let Some(current_target) = target.clone() else {
            match cmd_rx.recv().await {
                Some(cmd) => {
                    pending_cmd = Some(cmd);
                    continue;
                }
                None => break,
            }
        };

        if current_target.ips.is_empty() && current_target.hostname.is_none() {
            target = None;
            continue;
        }

        // Dial the configured target; any ReconnectNow/SetTarget/Terminate cancels in-flight dials immediately.
        let (conn, addr) = match dial_interruptible(&current_target, &cert, &mut cmd_rx).await {
            DialOutcome::Connected(conn, addr) => (conn, addr),
            DialOutcome::Interrupted(cmd) => {
                pending_cmd = Some(cmd);
                continue;
            }
            DialOutcome::Stop => break,
            DialOutcome::Failed(error) => {
                let awaiting_authorization =
                    matches!(error, DeskunionConnectionError::AuthorizationRequired);
                if let DeskunionConnectionError::ServerFingerprintMismatch { expected, got } =
                    &error
                    && last_error.as_deref() != Some(error.to_string().as_str())
                    && tx
                        .send(ConnectionEvent::ServerFingerprintMismatch {
                            expected: expected.clone(),
                            got: got.clone(),
                        })
                        .is_err()
                {
                    break;
                }
                let delay = if awaiting_authorization
                    || matches!(
                        error,
                        DeskunionConnectionError::ServerFingerprintMismatch { .. }
                    ) {
                    dial::AUTHORIZATION_RETRY_INTERVAL
                } else {
                    let mut backoff = shared.backoff.get();
                    let delay = backoff.next_delay();
                    shared.backoff.set(backoff);
                    delay
                };
                log_dial_failure(&mut last_error, &error, delay);
                let notice = RetryNotice::new(delay, awaiting_authorization);
                if last_notice != Some(notice) {
                    last_notice = Some(notice);
                    if tx.send(ConnectionEvent::Retrying(notice)).is_err() {
                        break;
                    }
                }
                match wait_interruptible(delay, &mut cmd_rx).await {
                    WaitOutcome::Elapsed => continue,
                    WaitOutcome::Interrupted(cmd) => {
                        pending_cmd = Some(cmd);
                        continue;
                    }
                    WaitOutcome::Stop => break,
                }
            }
        };

        // Handshake succeeded: reset backoff and publish Connected.
        shared.backoff.set(Backoff::default());
        last_error = None;
        last_notice = None;
        let fingerprint = peer_fingerprint(&conn).await.unwrap_or_default();
        log::info!("connected to server @ {addr}");
        shared.conn.lock().await.replace((addr, conn.clone()));
        if tx
            .send(ConnectionEvent::Connected {
                addr,
                fingerprint,
                target: current_target.clone(),
            })
            .is_err()
        {
            close_conn_bounded(&conn, addr).await;
            break;
        }

        let (buf, len) = ProtoEvent::Hello {
            commit: local_commit(),
        }
        .into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("hello send to {addr} failed: {e}");
        }

        // Run the active session while listening for supervisor commands.
        let session_cancel = CancellationToken::new();
        let mut session_task = session::AbortOnDrop::new(spawn_local(session::run_session(
            addr,
            conn.clone(),
            tx.clone(),
            audio_watch.clone(),
            session_cancel.clone(),
        )));

        let mut terminate_after = false;
        loop {
            tokio::select! {
                _ = session_task.wait() => {
                    break;
                }
                cmd = cmd_rx.recv() => match cmd {
                    Some(SupervisorCmd::SetTarget(new_target)) => {
                        if target == new_target {
                            continue;
                        }
                        let keep_session = match (target.as_ref(), new_target.as_ref()) {
                            (Some(old), Some(new)) if !old.endpoint_differs(new) => {
                                pin_matches_live(&conn, new.fingerprint.as_deref()).await
                            }
                            _ => false,
                        };
                        target = new_target;
                        if keep_session {
                            continue;
                        }
                        shared.backoff.set(Backoff::default());
                        stop_active_session(
                            &clipboard,
                            &session_cancel,
                            &conn,
                            addr,
                            &mut session_task,
                        )
                        .await;
                        break;
                    }
                    Some(SupervisorCmd::ReconnectNow) => {
                        log::info!("reconnecting to server on demand (closing {addr})");
                        shared.backoff.set(Backoff::default());
                        stop_active_session(
                            &clipboard,
                            &session_cancel,
                            &conn,
                            addr,
                            &mut session_task,
                        )
                        .await;
                        break;
                    }
                    Some(SupervisorCmd::Close(close_addr)) => {
                        if close_addr == addr {
                            log::info!("closing connection to {addr}");
                            shared.backoff.set(Backoff::default());
                            stop_active_session(
                                &clipboard,
                                &session_cancel,
                                &conn,
                                addr,
                                &mut session_task,
                            )
                            .await;
                            break;
                        }
                    }
                    Some(SupervisorCmd::Terminate) | None => {
                        terminate_after = true;
                        stop_active_session(
                            &clipboard,
                            &session_cancel,
                            &conn,
                            addr,
                            &mut session_task,
                        )
                        .await;
                        break;
                    }
                }
            }
        }

        {
            let mut current = shared.conn.lock().await;
            if matches!(current.as_ref(), Some((a, _)) if *a == addr) {
                current.take();
            }
        }
        if tx.send(ConnectionEvent::Disconnected { addr }).is_err() || terminate_after {
            break;
        }
        // Loop immediately back to top: if `target` is still `Some(_)`, auto-reconnect starts at once.
        if target.is_some() {
            log::debug!("redialing server ...");
        }
    }

    if let Some((addr, conn)) = shared.conn.lock().await.take() {
        close_conn_bounded(&conn, addr).await;
    }
}

#[cfg(test)]
mod test {
    use std::cell::RefCell;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::{Arc, OnceLock};

    use deskunion_proto::MAX_DATAGRAM_SIZE;
    use tokio::net::UdpSocket;
    use webrtc_util::Conn;

    use super::dial::{error_rank, local_bind_addr, merge_addrs, resolve_target, verify_server};
    use super::*;

    fn test_audio_watch() -> watch::Receiver<AudioSettings> {
        let (_tx, rx) = watch::channel(AudioSettings {
            send: false,
            receive: false,
            bitrate: 96_000,
            buffer_ms: 80,
            capture_device: None,
            playback_device: None,
        });
        rx
    }

    #[test]
    fn dial_socket_binds_the_routed_interface() {
        let v4 = local_bind_addr("127.0.0.1:4242".parse().expect("addr"));
        assert_eq!(v4.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(v4.port(), 0);
        assert!(!v4.ip().is_unspecified());
    }

    #[test]
    fn dial_socket_matches_the_peer_address_family() {
        let v6 = local_bind_addr("[::1]:4242".parse().expect("addr"));
        assert!(v6.is_ipv6(), "{v6} should be IPv6");
        assert_eq!(v6.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    }

    fn server_cert() -> Vec<u8> {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
        cert.certificate[0].to_vec()
    }

    #[test]
    fn an_unpinned_server_is_trusted_on_first_use() {
        let rejected = OnceLock::new();
        assert!(verify_server(&[server_cert()], None, &rejected).is_ok());
        assert!(rejected.get().is_none());
    }

    #[test]
    fn a_server_showing_its_pinned_certificate_is_accepted() {
        let cert = server_cert();
        let pin = crate::crypto::generate_fingerprint(&cert).to_uppercase();
        let rejected = OnceLock::new();
        assert!(verify_server(&[cert], Some(&pin), &rejected).is_ok());
        assert!(rejected.get().is_none());
    }

    #[test]
    fn a_server_with_another_certificate_is_refused() {
        let cert = server_cert();
        let shown = crate::crypto::generate_fingerprint(&cert);
        let pin = crate::crypto::generate_fingerprint(&server_cert());
        let rejected = OnceLock::new();
        assert!(verify_server(&[cert], Some(&pin), &rejected).is_err());
        assert_eq!(rejected.get(), Some(&shown));
        assert!(verify_server(&[], None, &OnceLock::new()).is_err());
    }

    #[test]
    fn an_impostor_outranks_every_other_dial_error() {
        let mismatch = DeskunionConnectionError::ServerFingerprintMismatch {
            expected: "a".into(),
            got: "b".into(),
        };
        let authorization = DeskunionConnectionError::AuthorizationRequired;
        assert!(error_rank(&mismatch) > error_rank(&authorization));
        assert!(error_rank(&authorization) > error_rank(&DeskunionConnectionError::Timeout));
    }

    #[test]
    fn a_new_pin_alone_keeps_the_endpoint() {
        let target = ServerTarget {
            hostname: Some("desk".into()),
            ips: Vec::new(),
            port: 4242,
            fingerprint: None,
        };
        let pinned = ServerTarget {
            fingerprint: Some("ab:cd".into()),
            ..target.clone()
        };
        assert!(!target.endpoint_differs(&pinned));
        let moved = ServerTarget {
            port: 4243,
            ..target.clone()
        };
        assert!(target.endpoint_differs(&moved));
        let shouted = ServerTarget {
            hostname: Some("DESK".into()),
            ..target.clone()
        };
        assert!(!target.endpoint_differs(&shouted), "host names ignore case");
    }

    #[test]
    fn merge_keeps_manual_addresses_first_and_drops_repeats() {
        let manual: SocketAddr = "10.0.0.2:4242".parse().expect("addr");
        let other: SocketAddr = "10.0.0.3:4242".parse().expect("addr");
        assert_eq!(
            merge_addrs(vec![manual], vec![other, manual]),
            vec![manual, other]
        );
        assert!(merge_addrs(Vec::new(), Vec::new()).is_empty());
    }

    #[tokio::test]
    async fn the_target_resolves_a_literal_host_next_to_the_manual_addresses() {
        let target = ServerTarget {
            hostname: Some("127.0.0.1".to_owned()),
            ips: vec!["10.0.0.2".parse().expect("ip")],
            port: 4242,
            fingerprint: None,
        };
        assert_eq!(
            resolve_target(&target).await,
            vec![
                "10.0.0.2:4242".parse::<SocketAddr>().expect("addr"),
                "127.0.0.1:4242".parse::<SocketAddr>().expect("addr"),
            ]
        );
    }

    #[tokio::test]
    async fn a_dial_that_fails_after_the_target_was_cleared_is_not_announced() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let silent = UdpSocket::bind("127.0.0.1:0").await.expect("socket");
                let port = silent.local_addr().expect("addr").port();
                let cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let mut connection = DeskunionConnection::new(cert, test_audio_watch());
                connection
                    .set_server(Some(ServerTarget {
                        hostname: None,
                        ips: vec!["127.0.0.1".parse().expect("ip")],
                        port,
                        fingerprint: None,
                    }))
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                connection.set_server(None).await;

                let event = tokio::time::timeout(Duration::from_secs(2), connection.recv()).await;
                assert!(
                    event.is_err(),
                    "unexpected event after the target was cleared"
                );
                connection.terminate().await;
                drop(silent);
            })
            .await;
    }

    #[tokio::test]
    async fn a_failed_dial_is_announced_and_reconnect_now_skips_the_wait() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let silent = UdpSocket::bind("127.0.0.1:0").await.expect("socket");
                let port = silent.local_addr().expect("addr").port();
                let sources = Rc::new(RefCell::new(std::collections::HashSet::new()));
                let seen = sources.clone();
                spawn_local(async move {
                    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
                    while let Ok((_, from)) = silent.recv_from(&mut buf).await {
                        seen.borrow_mut().insert(from);
                    }
                });

                let cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let mut connection = DeskunionConnection::new(cert, test_audio_watch());
                connection
                    .set_server(Some(ServerTarget {
                        hostname: None,
                        ips: vec!["127.0.0.1".parse().expect("ip")],
                        port,
                        fingerprint: None,
                    }))
                    .await;

                // Wait briefly so the supervisor processes SetTarget before we push backoff forward.
                tokio::time::sleep(Duration::from_millis(50)).await;
                connection.set_backoff(Backoff::after(400));
                let event = tokio::time::timeout(
                    dial::DEFAULT_CONNECTION_TIMEOUT + Duration::from_secs(3),
                    connection.recv(),
                )
                .await
                .expect("a retry notice");
                let ConnectionEvent::Retrying(notice) = event else {
                    panic!("expected a retry notice");
                };
                assert_eq!(notice.in_secs, 30);
                assert!(!notice.awaiting_authorization);
                assert_eq!(sources.borrow().len(), 1);

                connection.reconnect_now().await;
                tokio::time::timeout(Duration::from_secs(3), async {
                    while sources.borrow().len() < 2 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .expect("a second dial right after reconnect_now");

                connection.terminate().await;
            })
            .await;
    }

    /// Regression test: clicking Reconnect while a dial is already in flight
    /// cancels the in-flight attempt immediately and starts a fresh dial instead
    /// of losing the wake-up and sleeping in backoff.
    #[tokio::test]
    async fn reconnect_now_during_inflight_dial_starts_fresh_attempt_immediately() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let silent = UdpSocket::bind("127.0.0.1:0").await.expect("socket");
                let port = silent.local_addr().expect("addr").port();
                let sources = Rc::new(RefCell::new(std::collections::HashSet::new()));
                let seen = sources.clone();
                spawn_local(async move {
                    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
                    while let Ok((_, from)) = silent.recv_from(&mut buf).await {
                        seen.borrow_mut().insert(from);
                    }
                });

                let cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let mut connection = DeskunionConnection::new(cert, test_audio_watch());
                connection
                    .set_server(Some(ServerTarget {
                        hostname: None,
                        ips: vec!["127.0.0.1".parse().expect("ip")],
                        port,
                        fingerprint: None,
                    }))
                    .await;

                tokio::time::timeout(Duration::from_secs(2), async {
                    while sources.borrow().is_empty() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("first dial packets");

                // First dial is still in flight (5 s timeout). ReconnectNow must cancel it and dial immediately.
                connection.reconnect_now().await;
                tokio::time::timeout(Duration::from_secs(2), async {
                    while sources.borrow().len() < 2 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("fresh dial immediately after in-flight ReconnectNow");

                connection.terminate().await;
            })
            .await;
    }

    #[derive(Default)]
    struct SinkConn;

    #[async_trait::async_trait]
    impl Conn for SinkConn {
        async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
            Ok(())
        }
        async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
            Err(webrtc_util::Error::ErrUseClosedNetworkConn)
        }
        async fn recv_from(&self, _buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
            Err(webrtc_util::Error::ErrUseClosedNetworkConn)
        }
        async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
            Ok(buf.len())
        }
        async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> webrtc_util::Result<usize> {
            self.send(buf).await
        }
        fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
            Ok("127.0.0.1:9".parse().expect("addr"))
        }
        fn remote_addr(&self) -> Option<SocketAddr> {
            None
        }
        async fn close(&self) -> webrtc_util::Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
            self
        }
    }

    #[tokio::test]
    async fn batching_drains_the_queue_without_waiting_for_more() {
        let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
        let conn: ArcConn = Arc::new(SinkConn);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.send((1, 20, vec![0u8; 40])).await.expect("queue frame");
        let mut audio_rx = Some(rx);
        let mut sent = 0u64;

        let started = std::time::Instant::now();
        send_audio_batch(&conn, addr, &mut audio_rx, (0, 0, vec![0u8; 40]), &mut sent).await;
        let elapsed = started.elapsed();

        assert_eq!(sent, 2, "the queued follow-up should have been drained");
        assert!(
            elapsed < Duration::from_millis(10),
            "batching waited {elapsed:?} for frames that had not arrived"
        );
    }

    #[cfg(feature = "audio")]
    struct BlockingSendConn {
        send_started: Arc<tokio::sync::Notify>,
    }

    #[cfg(feature = "audio")]
    #[async_trait::async_trait]
    impl Conn for BlockingSendConn {
        async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
            Ok(())
        }
        async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
            Ok(1)
        }
        async fn recv_from(&self, _buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
            std::future::pending().await
        }
        async fn send(&self, _buf: &[u8]) -> webrtc_util::Result<usize> {
            self.send_started.notify_one();
            std::future::pending().await
        }
        async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> webrtc_util::Result<usize> {
            self.send(buf).await
        }
        fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
            Ok("127.0.0.1:9".parse().expect("addr"))
        }
        fn remote_addr(&self) -> Option<SocketAddr> {
            None
        }
        async fn close(&self) -> webrtc_util::Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
            self
        }
    }

    #[cfg(feature = "audio")]
    #[tokio::test(flavor = "current_thread")]
    async fn blocked_audio_send_allows_concurrent_connection_receive() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let send_started = Arc::new(tokio::sync::Notify::new());
                let conn: ArcConn = Arc::new(BlockingSendConn {
                    send_started: send_started.clone(),
                });
                let (audio_tx, audio_rx) = tokio::sync::mpsc::channel(1);
                audio_tx
                    .send((0, 0, vec![0u8; 40]))
                    .await
                    .expect("queue audio frame");
                let audio_task = spawn_local(session::forward_audio_frames(
                    conn.clone(),
                    "127.0.0.1:4242".parse().expect("addr"),
                    audio_rx,
                ));
                tokio::time::timeout(Duration::from_millis(10), send_started.notified())
                    .await
                    .expect("audio task did not reach its blocked send");

                let receive_task = spawn_local(async move {
                    let mut buf = [0; 1];
                    conn.recv(&mut buf).await
                });
                let received = tokio::time::timeout(Duration::from_millis(10), receive_task)
                    .await
                    .expect("blocked audio send starved connection receive")
                    .expect("connection receive task was cancelled")
                    .expect("connection receive failed");
                assert_eq!(received, 1);
                audio_task.abort();
            })
            .await;
    }
}
