#[cfg(feature = "audio")]
pub(crate) mod audio_rx;
mod liveness;
mod session;

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use deskunion_ipc::ClientHandle;
use deskunion_proto::{ClipboardTextFragment, MAX_EVENT_SIZE, ProtoEvent};
use futures::{Stream, StreamExt};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use thiserror::Error;
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    task::{JoinHandle, spawn_local},
};
use webrtc_dtls::{
    config::{ClientAuthType::RequireAnyClientCert, Config, ExtendedMasterSecretType},
    crypto::Certificate,
    listener::listen,
};
use webrtc_util::{Error, conn::Listener};

use crate::client::ClientManager;
use crate::clipboard::{ArcConn, ClipboardTransport};
use crate::config::AudioSettings;
use crate::crypto;

#[cfg(feature = "audio")]
#[allow(unused_imports)]
pub(crate) use audio_rx::AudioRxState;
use liveness::{Liveness, ping_pong};
use session::read_loop;

#[derive(Error, Debug)]
pub enum ListenerCreationError {
    #[error(transparent)]
    WebrtcUtil(#[from] webrtc_util::Error),
    #[error(transparent)]
    WebrtcDtls(#[from] webrtc_dtls::Error),
}

#[derive(Debug, Error)]
pub(crate) enum SendError {
    #[error("client {0} is not connected")]
    NotConnected(ClientHandle),
    #[error("emulation is disabled on client {0}")]
    EmulationDisabled(ClientHandle),
}

pub(crate) struct AcceptedConn {
    pub(crate) addr: SocketAddr,
    pub(crate) fingerprint: String,
    pub(crate) conn: ArcConn,
}

pub(crate) enum ListenEvent {
    ComputerName {
        addr: SocketAddr,
        name: String,
    },
    Msg {
        event: ProtoEvent,
        addr: SocketAddr,
    },
    ClipboardText {
        fragment: ClipboardTextFragment,
        payload: Vec<u8>,
        addr: SocketAddr,
    },
    ClipboardAck {
        addr: SocketAddr,
        transfer_id: u32,
    },
    Accept {
        addr: SocketAddr,
        fingerprint: String,
    },
    Rejected {
        fingerprint: String,
    },
    Latency {
        addr: SocketAddr,
        rtt_ms: u32,
    },
    Disconnected {
        addr: SocketAddr,
    },
    #[cfg_attr(not(feature = "audio"), allow(dead_code))]
    AudioStream {
        addr: SocketAddr,
        active: bool,
        latency_ms: u32,
        packets_lost: u64,
        level: f32,
    },
    #[cfg(feature = "audio")]
    AudioError {
        addr: SocketAddr,
        error: String,
    },
}

pub(crate) struct DeskunionListener {
    listen_rx: Receiver<ListenEvent>,
    listen_tx: Sender<ListenEvent>,
    listen_task: JoinHandle<()>,
    conns: Rc<AsyncMutex<Vec<AcceptedConn>>>,
    client_manager: ClientManager,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
    clipboard: ClipboardTransport,
}

type VerifyPeerCertificateFn = Arc<
    dyn (Fn(&[Vec<u8>], &[CertificateDer<'static>]) -> Result<(), webrtc_dtls::Error>)
        + Send
        + Sync,
>;

const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Close any earlier DTLS session belonging to the same peer fingerprint so
/// reconnecting from a new ephemeral port immediately evicts the stale session,
/// pinger, and audio receiver instead of waiting 30 s for keepalive timeout.
async fn evict_superseded_conns(
    conns: &Rc<AsyncMutex<Vec<AcceptedConn>>>,
    fingerprint: &str,
    new_addr: SocketAddr,
) {
    let stale: Vec<(SocketAddr, ArcConn)> = {
        let guard = conns.lock().await;
        guard
            .iter()
            .filter(|entry| entry.fingerprint == fingerprint && entry.addr != new_addr)
            .map(|entry| (entry.addr, entry.conn.clone()))
            .collect()
    };
    for (old_addr, old_conn) in stale {
        log::info!(
            "evicting superseded connection {old_addr} for {fingerprint} (replaced by {new_addr})"
        );
        spawn_local(async move {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, old_conn.close()).await;
        });
    }
}

impl DeskunionListener {
    pub(crate) async fn new(
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        client_manager: ClientManager,
        audio_watch: watch::Receiver<AudioSettings>,
    ) -> Result<Self, ListenerCreationError> {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, mut request_port_change_rx) = channel();
        let (port_changed_tx, port_changed) = channel();
        let connection_attempts: Arc<Mutex<VecDeque<String>>> = Default::default();

        let authorized = authorized_keys.clone();
        let verify_peer_certificate: Option<VerifyPeerCertificateFn> = {
            let connection_attempts = connection_attempts.clone();
            Some(Arc::new(
                move |certs: &[Vec<u8>], _chains: &[CertificateDer<'static>]| {
                    let cert = certs.first().ok_or(webrtc_dtls::Error::ErrNoCertificates)?;
                    let fingerprint = crypto::generate_fingerprint(cert);
                    if authorized.read().expect("lock").contains_key(&fingerprint) {
                        Ok(())
                    } else {
                        connection_attempts
                            .lock()
                            .expect("lock")
                            .push_back(fingerprint);
                        Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
                    }
                },
            ))
        };
        let cfg = Config {
            certificates: vec![cert.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: RequireAnyClientCert,
            verify_peer_certificate,
            ..Default::default()
        };

        let listen_addr = SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
        let mut listener = listen(listen_addr, cfg.clone()).await?;

        let conns: Rc<AsyncMutex<Vec<AcceptedConn>>> = Rc::new(AsyncMutex::new(Vec::new()));
        let ping_response: Rc<RefCell<Liveness>> = Default::default();

        let conns_clone = conns.clone();
        let listen_task: JoinHandle<()> = {
            let listen_tx = listen_tx.clone();
            let connection_attempts = connection_attempts.clone();
            let ping_response = ping_response.clone();
            spawn_local(async move {
                loop {
                    let sleep = tokio::time::sleep(Duration::from_secs(2));
                    tokio::select! {
                        /* workaround for https://github.com/webrtc-rs/webrtc/issues/614 */
                        _ = sleep => continue,
                        c = listener.accept() => match c {
                            Ok((conn, addr)) => {
                                log::info!("dtls client connected, ip: {addr}");
                                let dtls_conn: &webrtc_dtls::conn::DTLSConn =
                                    conn.as_any().downcast_ref().expect("dtls conn");
                                let certs = dtls_conn.connection_state().await.peer_certificates;
                                let Some(cert) = certs.first() else {
                                    let _ = conn.close().await;
                                    continue;
                                };
                                let fingerprint = crypto::generate_fingerprint(cert);
                                {
                                    let mut guard = conns_clone.lock().await;
                                    guard.push(AcceptedConn {
                                        addr,
                                        fingerprint: fingerprint.clone(),
                                        conn: conn.clone(),
                                    });
                                }
                                if listen_tx
                                    .send(ListenEvent::Accept {
                                        addr,
                                        fingerprint: fingerprint.clone(),
                                    })
                                    .is_err()
                                {
                                    let _ = conn.close().await;
                                    break;
                                }
                                evict_superseded_conns(&conns_clone, &fingerprint, addr).await;
                                let pinger =
                                    spawn_local(ping_pong(addr, conn.clone(), ping_response.clone()));
                                spawn_local(read_loop(
                                    conns_clone.clone(),
                                    addr,
                                    conn,
                                    listen_tx.clone(),
                                    ping_response.clone(),
                                    pinger,
                                    audio_watch.clone(),
                                ));
                            }
                            Err(e) => {
                                if let Error::Std(ref e) = e {
                                    if let Some(e) = e.0.downcast_ref::<webrtc_dtls::Error>() {
                                        match e {
                                            webrtc_dtls::Error::ErrVerifyDataMismatch => {
                                                if let Some(fingerprint) =
                                                    connection_attempts.lock().expect("lock").pop_front()
                                                    && listen_tx
                                                        .send(ListenEvent::Rejected { fingerprint })
                                                        .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            _ => log::warn!("accept: {e}"),
                                        }
                                    } else {
                                        log::warn!("accept: {e:?}");
                                    }
                                } else {
                                    log::warn!("accept: {e:?}");
                                }
                            }
                        },
                        port = request_port_change_rx.recv() => {
                            let Some(port) = port else { break };
                            let listen_addr =
                                SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
                            match listen(listen_addr, cfg.clone()).await {
                                Ok(new_listener) => {
                                    let _ = listener.close().await;
                                    listener = new_listener;
                                    let _ = port_changed_tx.send(Ok(port));
                                }
                                Err(e) => {
                                    log::warn!("unable to change port: {e}");
                                    let _ = port_changed_tx.send(Err(e.into()));
                                }
                            }
                        }
                    }
                }
            })
        };

        Ok(Self {
            conns,
            listen_rx,
            listen_tx,
            listen_task,
            client_manager,
            port_changed,
            request_port_change,
            clipboard: ClipboardTransport::default(),
        })
    }

    pub(crate) fn request_port_change(&mut self, port: u16) {
        self.request_port_change.send(port).expect("channel closed");
    }

    pub(crate) async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        self.port_changed.recv().await.expect("channel closed")
    }

    pub(crate) async fn connected_addrs(&self) -> Vec<SocketAddr> {
        self.conns.lock().await.iter().map(|c| c.addr).collect()
    }

    pub(crate) async fn terminate(&mut self) {
        self.listen_task.abort();
        let conns: Vec<ArcConn> = {
            let guard = self.conns.lock().await;
            guard.iter().map(|entry| entry.conn.clone()).collect()
        };
        for conn in conns {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, conn.close()).await;
        }
        self.listen_tx.close();
    }

    async fn find_conn(&self, addr: SocketAddr) -> Option<ArcConn> {
        let conns = self.conns.lock().await;
        conns
            .iter()
            .find(|entry| entry.addr == addr)
            .map(|entry| entry.conn.clone())
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), SendError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        let Some(addr) = self.client_manager.active_addr(handle) else {
            return Err(SendError::NotConnected(handle));
        };
        if !self.client_manager.alive(handle) {
            return Err(SendError::EmulationDisabled(handle));
        }
        let Some(conn) = self.find_conn(addr).await else {
            return Err(SendError::NotConnected(handle));
        };
        if let Err(e) = conn.send(buf).await {
            log::warn!("client {handle} failed to send: {e}");
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, conn.close()).await;
            return Err(SendError::NotConnected(handle));
        }
        log::trace!("{event} >=>=>=>=>=> {addr}");
        Ok(())
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let matching: Vec<ArcConn> = {
            let conns = self.conns.lock().await;
            conns
                .iter()
                .filter(|entry| entry.addr == addr)
                .map(|entry| entry.conn.clone())
                .collect()
        };
        for conn in matching {
            let _ = conn.send(&buf[..len]).await;
        }
    }

    pub(crate) fn send_clipboard_text(&self, addr: SocketAddr, transfer_id: u32, text: &str) {
        let conns = self.conns.clone();
        self.clipboard
            .send_text(addr, transfer_id, text, move |target_addr| {
                let conns = conns.clone();
                async move {
                    conns
                        .lock()
                        .await
                        .iter()
                        .find(|entry| entry.addr == target_addr)
                        .map(|entry| entry.conn.clone())
                }
            });
    }

    pub(crate) fn clear_clipboard_text(&self) {
        self.clipboard.cancel();
    }

    pub(crate) fn acknowledge_clipboard_text(&self, addr: SocketAddr, transfer_id: u32) {
        self.clipboard.acknowledge(addr, transfer_id);
    }

    pub(crate) fn send_clipboard_ack(&self, addr: SocketAddr, transfer_id: u32) {
        let conns = self.conns.clone();
        self.clipboard
            .send_ack(addr, transfer_id, move |target_addr| {
                let conns = conns.clone();
                async move {
                    conns
                        .lock()
                        .await
                        .iter()
                        .find(|entry| entry.addr == target_addr)
                        .map(|entry| entry.conn.clone())
                }
            });
    }
}

impl Stream for DeskunionListener {
    type Item = ListenEvent;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.listen_rx.poll_next_unpin(cx)
    }
}

#[cfg(test)]
mod test {
    use deskunion_proto::{Datagram, MAX_DATAGRAM_SIZE, decode};
    use webrtc_util::Conn;

    use super::liveness::LIVENESS_INTERVAL;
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

    fn ephemeral_port() -> u16 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .map(|s| s.local_addr().expect("addr").port())
            .expect("bind")
    }

    #[derive(Default)]
    struct DeadReadConn {
        sends: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl Conn for DeadReadConn {
        async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
            Ok(())
        }
        async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
            Err(Error::ErrUseClosedNetworkConn)
        }
        async fn recv_from(&self, _buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
            Err(Error::ErrUseClosedNetworkConn)
        }
        async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
            self.sends
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
    async fn read_loop_cancels_pinger_on_exit() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                let conn: ArcConn = Arc::new(DeadReadConn::default());
                let conns: Rc<AsyncMutex<Vec<AcceptedConn>>> = Default::default();
                conns.lock().await.push(AcceptedConn {
                    addr,
                    fingerprint: "aa:bb".into(),
                    conn: conn.clone(),
                });
                let (tx, mut rx) = channel();
                let ping_response: Rc<RefCell<Liveness>> = Default::default();

                let sends = conn.clone();
                let pinger = spawn_local(ping_pong(addr, conn.clone(), ping_response.clone()));
                let read = spawn_local(read_loop(
                    conns,
                    addr,
                    conn,
                    tx,
                    ping_response,
                    pinger,
                    test_audio_watch(),
                ));
                read.await.expect("read_loop");

                assert!(matches!(
                    rx.recv().await,
                    Some(ListenEvent::Disconnected { .. })
                ));
                let sends_at_exit = sends
                    .as_any()
                    .downcast_ref::<DeadReadConn>()
                    .expect("dead read conn")
                    .sends
                    .load(std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(LIVENESS_INTERVAL + Duration::from_secs(2)).await;
                let sends_later = sends
                    .as_any()
                    .downcast_ref::<DeadReadConn>()
                    .expect("dead read conn")
                    .sends
                    .load(std::sync::atomic::Ordering::Relaxed);
                assert_eq!(
                    sends_at_exit, sends_later,
                    "pinger kept pinging after its connection died"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn read_loop_survives_a_channel_closed_by_terminate() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                let conn: ArcConn = Arc::new(DeadReadConn::default());
                let conns: Rc<AsyncMutex<Vec<AcceptedConn>>> = Default::default();
                conns.lock().await.push(AcceptedConn {
                    addr,
                    fingerprint: "aa:bb".into(),
                    conn: conn.clone(),
                });
                let (mut tx, rx) = channel();
                let ping_response: Rc<RefCell<Liveness>> = Default::default();

                tx.close();
                drop(rx);

                let pinger = spawn_local(ping_pong(addr, conn.clone(), ping_response.clone()));
                let read = spawn_local(read_loop(
                    conns,
                    addr,
                    conn,
                    tx,
                    ping_response,
                    pinger,
                    test_audio_watch(),
                ));
                read.await.expect("read_loop panicked on a closed channel");
            })
            .await;
    }

    #[tokio::test]
    async fn unpaired_device_cannot_be_addressed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let listener = DeskunionListener::new(
                    ephemeral_port(),
                    cert,
                    Default::default(),
                    ClientManager::default(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");
                let result = listener
                    .send(ProtoEvent::Enter(deskunion_proto::Position::Left), 0)
                    .await;
                assert!(matches!(result, Err(SendError::NotConnected(0))));
            })
            .await;
    }

    /// Reconnecting an already-connected client via `reconnect_now()` must
    /// cleanly close the previous session and establish a new DTLS session
    /// without getting stuck, and the listener must evict the superseded
    /// connection immediately.
    #[tokio::test]
    async fn reconnect_now_replaces_active_session_and_evicts_stale_peer() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server_cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("server cert");
                let client_cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("client cert");
                let fingerprint = crypto::certificate_fingerprint(&client_cert);
                let authorized = Arc::new(RwLock::new(HashMap::from([(
                    fingerprint.clone(),
                    "test".to_owned(),
                )])));
                let port = ephemeral_port();
                let mut listener = DeskunionListener::new(
                    port,
                    server_cert,
                    authorized,
                    ClientManager::default(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");

                let mut dialer =
                    crate::connect::DeskunionConnection::new(client_cert, test_audio_watch());
                dialer
                    .set_server(Some(crate::connect::ServerTarget {
                        hostname: None,
                        ips: vec!["127.0.0.1".parse().unwrap()],
                        port,
                        fingerprint: None,
                    }))
                    .await;

                // Wait for first session on both sides.
                tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        if matches!(
                            dialer.recv().await,
                            crate::connect::ConnectionEvent::Connected { .. }
                        ) {
                            break;
                        }
                    }
                })
                .await
                .expect("initial client connect");
                let first_addr = tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        if let ListenEvent::Accept { addr, .. } =
                            listener.next().await.expect("accept")
                        {
                            break addr;
                        }
                    }
                })
                .await
                .expect("initial server accept");

                // Trigger on-demand reconnect while connected.
                dialer.reconnect_now().await;

                let mut saw_disconnect = false;
                tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        match dialer.recv().await {
                            crate::connect::ConnectionEvent::Disconnected { .. } => {
                                saw_disconnect = true;
                            }
                            crate::connect::ConnectionEvent::Connected { .. } if saw_disconnect => {
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("reconnect_now should disconnect and immediately reconnect");

                // Listener accepts the new session and evicts the old one.
                let mut second_addr = None;
                let mut evicted_first = false;
                tokio::time::timeout(Duration::from_secs(6), async {
                    while second_addr.is_none() || !evicted_first {
                        match listener.next().await.expect("event") {
                            ListenEvent::Accept { addr, .. } if addr != first_addr => {
                                second_addr = Some(addr);
                            }
                            ListenEvent::Disconnected { addr } if addr == first_addr => {
                                evicted_first = true;
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("listener should accept replacement and evict stale session");
                assert_ne!(second_addr, Some(first_addr));

                dialer.terminate().await;
                listener.terminate().await;
            })
            .await;
    }

    #[tokio::test]
    async fn the_listener_reports_how_long_the_pong_took() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server_cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let client_cert =
                    Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate");
                let authorized = Arc::new(RwLock::new(HashMap::from([(
                    crypto::certificate_fingerprint(&client_cert),
                    "test".to_owned(),
                )])));
                let port = ephemeral_port();
                let mut listener = DeskunionListener::new(
                    port,
                    server_cert,
                    authorized,
                    ClientManager::default(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");
                let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
                let (conn, _) = crate::connect::connect(addr, client_cert, None)
                    .await
                    .map_err(|(_, e)| e)
                    .expect("connect");

                let mut buf = [0u8; MAX_DATAGRAM_SIZE];
                let received = tokio::time::timeout(Duration::from_secs(5), conn.recv(&mut buf))
                    .await
                    .expect("the ping")
                    .expect("recv");
                assert!(matches!(
                    decode(&buf[..received]),
                    Ok(Datagram::Event(ProtoEvent::Ping))
                ));
                tokio::time::sleep(Duration::from_millis(120)).await;
                let (pong, len) = ProtoEvent::Pong(true).into();
                conn.send(&pong[..len]).await.expect("pong");

                let rtt_ms = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let ListenEvent::Latency { rtt_ms, .. } =
                            listener.next().await.expect("event")
                        {
                            break rtt_ms;
                        }
                    }
                })
                .await
                .expect("a latency report");
                assert!((120..2000).contains(&rtt_ms), "{rtt_ms}");

                conn.close().await.expect("close");
                listener.terminate().await;
            })
            .await;
    }

    #[tokio::test]
    async fn the_dialer_refuses_a_server_that_is_not_the_pinned_one() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("server certificate");
                let server_fingerprint = crypto::certificate_fingerprint(&server_cert);
                let client_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("client certificate");
                let authorized = Arc::new(RwLock::new(HashMap::from([(
                    crypto::certificate_fingerprint(&client_cert),
                    "test".to_owned(),
                )])));
                let port = ephemeral_port();
                let mut listener = DeskunionListener::new(
                    port,
                    server_cert,
                    authorized,
                    ClientManager::default(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");
                spawn_local(async move { while listener.next().await.is_some() {} });

                let mut dialer =
                    crate::connect::DeskunionConnection::new(client_cert, test_audio_watch());
                let impostor_pin = crypto::certificate_fingerprint(
                    &Certificate::generate_self_signed(["ignored".to_owned()])
                        .expect("other certificate"),
                );
                let target = crate::connect::ServerTarget {
                    hostname: None,
                    ips: vec!["127.0.0.1".parse().unwrap()],
                    port,
                    fingerprint: Some(impostor_pin.clone()),
                };
                dialer.set_server(Some(target.clone())).await;
                let (expected, got) = tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        match dialer.recv().await {
                            crate::connect::ConnectionEvent::ServerFingerprintMismatch {
                                expected,
                                got,
                            } => break (expected, got),
                            crate::connect::ConnectionEvent::Connected { .. } => {
                                panic!("connected to a server that is not the pinned one")
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("a mismatch report");
                assert_eq!(expected, impostor_pin);
                assert_eq!(got, server_fingerprint);

                dialer
                    .set_server(Some(crate::connect::ServerTarget {
                        fingerprint: Some(server_fingerprint.clone()),
                        ..target
                    }))
                    .await;
                let fingerprint = tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        if let crate::connect::ConnectionEvent::Connected { fingerprint, .. } =
                            dialer.recv().await
                        {
                            break fingerprint;
                        }
                    }
                })
                .await
                .expect("trusting the shown certificate connects at once");
                assert_eq!(fingerprint, server_fingerprint);
                dialer.terminate().await;
            })
            .await;
    }

    #[tokio::test]
    async fn pinning_the_live_server_keeps_its_session() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("server certificate");
                let client_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("client certificate");
                let authorized = Arc::new(RwLock::new(HashMap::from([(
                    crypto::certificate_fingerprint(&client_cert),
                    "test".to_owned(),
                )])));
                let port = ephemeral_port();
                let mut listener = DeskunionListener::new(
                    port,
                    server_cert,
                    authorized,
                    ClientManager::default(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");
                spawn_local(async move { while listener.next().await.is_some() {} });

                let mut dialer =
                    crate::connect::DeskunionConnection::new(client_cert, test_audio_watch());
                let target = crate::connect::ServerTarget {
                    hostname: None,
                    ips: vec!["127.0.0.1".parse().unwrap()],
                    port,
                    fingerprint: None,
                };
                dialer.set_server(Some(target.clone())).await;
                let fingerprint = tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        if let crate::connect::ConnectionEvent::Connected { fingerprint, .. } =
                            dialer.recv().await
                        {
                            break fingerprint;
                        }
                    }
                })
                .await
                .expect("an unpinned first connection");

                dialer
                    .set_server(Some(crate::connect::ServerTarget {
                        fingerprint: Some(fingerprint),
                        ..target
                    }))
                    .await;
                let dropped = tokio::time::timeout(Duration::from_millis(1500), async {
                    loop {
                        match dialer.recv().await {
                            crate::connect::ConnectionEvent::Disconnected { .. }
                            | crate::connect::ConnectionEvent::Connected { .. } => break,
                            _ => {}
                        }
                    }
                })
                .await;
                assert!(dropped.is_err(), "pinning redialed the live session");
                dialer.terminate().await;
            })
            .await;
    }

    #[tokio::test]
    async fn dialer_repeats_computer_name_for_parked_pair_without_audio() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("server certificate");
                let client_cert = Certificate::generate_self_signed(["ignored".to_owned()])
                    .expect("client certificate");
                let fingerprint = crypto::certificate_fingerprint(&client_cert);
                let authorized = Arc::new(RwLock::new(HashMap::from([(
                    fingerprint.clone(),
                    "test".to_owned(),
                )])));
                let manager = ClientManager::default();
                let port = ephemeral_port();
                let mut listener = DeskunionListener::new(
                    port,
                    server_cert,
                    authorized,
                    manager.clone(),
                    test_audio_watch(),
                )
                .await
                .expect("listener");
                let mut dialer =
                    crate::connect::DeskunionConnection::new(client_cert, test_audio_watch());
                dialer
                    .set_server(Some(crate::connect::ServerTarget {
                        hostname: None,
                        ips: vec!["127.0.0.1".parse().unwrap()],
                        port,
                        fingerprint: None,
                    }))
                    .await;

                let mut accepted_addr = None;
                let mut handle = None;
                tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        match listener.next().await.expect("listener event") {
                            ListenEvent::Accept {
                                addr,
                                fingerprint: accepted,
                            } => {
                                assert_eq!(accepted, fingerprint);
                                manager.park(accepted, addr);
                                accepted_addr = Some(addr);
                            }
                            ListenEvent::ComputerName { addr, name } => {
                                assert_eq!(Some(addr), accepted_addr);
                                assert!(deskunion_proto::valid_computer_name(&name));
                                if let Some(handle) = handle {
                                    assert_eq!(
                                        manager.set_announced_name(addr, &name),
                                        Some(handle)
                                    );
                                    assert_eq!(manager.get_hostname(handle), Some(name));
                                    assert_eq!(manager.active_addr(handle), Some(addr));
                                    break;
                                }
                                assert_eq!(manager.set_announced_name(addr, &name), None);
                                let paired = manager.add_client();
                                manager.set_config(
                                    paired,
                                    deskunion_ipc::ClientConfig {
                                        fingerprint: Some(fingerprint.clone()),
                                        ..Default::default()
                                    },
                                );
                                manager.set_active_addr(paired, manager.unpark(&fingerprint));
                                handle = Some(paired);
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("initial and repeated computer name without audio");
                dialer.terminate().await;
                listener.terminate().await;
            })
            .await;
    }
}
