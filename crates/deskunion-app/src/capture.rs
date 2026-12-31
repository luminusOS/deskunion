use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use deskunion_ipc::ClientHandle;
use deskunion_proto::ProtoEvent;
use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
};
use input_event::{Event, KeyboardEvent, scancode};
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::{
    sync::watch,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;
use webrtc_dtls::crypto::Certificate;

use crate::client::ClientManager;
use crate::config::local_commit;
use crate::listen::{DeskunionListener, ListenEvent, ListenerCreationError, SendError};

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    ClientStateChanged(ClientHandle),
    /// A connected pair's previously empty display label was filled.
    ClientNameChanged(ClientHandle),
    /// an authorized device connected in but is not paired to a
    /// client entry yet (parked) — the frontend can offer to assign
    /// it a screen position
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// a parked (unpaired) device disconnected
    DeviceDisconnected {
        addr: SocketAddr,
    },
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt {
        fingerprint: String,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Clone)]
enum CaptureRequest {
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// enable or disable the backend for the selected operation mode
    SetEnabled(bool),
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// create the DTLS listener (entering server mode at runtime; at
    /// startup the listener is created upfront in `Service::new`)
    StartListening {
        port: u16,
        // boxed: a Certificate dwarfs every other variant of this enum
        cert: Box<Certificate>,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        audio: watch::Receiver<crate::config::AudioSettings>,
    },
    /// tear down the DTLS listener (leaving server mode) — in client
    /// mode nothing accepts connections, so no socket stays open
    StopListening,
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        listener: Option<DeskunionListener>,
        client_manager: ClientManager,
        release_bind: Vec<scancode::Linux>,
        enabled: bool,
        clipboard_enabled: bool,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            barriers: Default::default(),
            listener,
            client_manager,
            event_tx,
            enabled,
            clipboard_enabled,
            next_clipboard_transfer_id: 0,
            clipboard_assembler: Default::default(),
            pending_local_clipboard: None,
            early_local_clipboard: None,
            last_sent_clipboard_text: None,
            rejected_connections: Default::default(),
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            released_at: None,
            session_ran: false,
            state: Default::default(),
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.request_tx
            .send(CaptureRequest::SetEnabled(enabled))
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: deskunion_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(CaptureRequest::ChangePort(port))
            .expect("channel closed");
    }

    /// create the DTLS listener (server mode). No-op if already
    /// listening; the result surfaces as `ICaptureEvent::PortChanged`.
    pub(crate) fn start_listening(
        &self,
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        audio: watch::Receiver<crate::config::AudioSettings>,
    ) {
        self.request_tx
            .send(CaptureRequest::StartListening {
                port,
                cert: Box::new(cert),
                authorized_keys,
                audio,
            })
            .expect("channel closed");
    }

    /// tear down the DTLS listener, if any (client mode accepts no
    /// connections, so it must not keep a socket open)
    pub(crate) fn stop_listening(&self) {
        self.request_tx
            .send(CaptureRequest::StopListening)
            .expect("channel closed");
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr_2021, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    /// captures that currently hold a barrier in the backend: a client only
    /// gets one while it is connected (see [`Self::sync_barriers`])
    barriers: HashSet<CaptureHandle>,
    /// the capture side's transport: accepted DTLS connections from
    /// dialed-in emulation devices. `None` outside server mode: a
    /// client-mode device accepts no connections, so it must not keep
    /// a UDP socket open (an always-on listener also triggered a
    /// Windows firewall prompt for no reason). Created lazily via
    /// [`CaptureRequest::StartListening`].
    listener: Option<DeskunionListener>,
    client_manager: ClientManager,
    event_tx: Sender<ICaptureEvent>,
    enabled: bool,
    clipboard_enabled: bool,
    next_clipboard_transfer_id: u32,
    clipboard_assembler: crate::clipboard::ClipboardTextAssembler,
    pending_local_clipboard: Option<String>,
    /// local clipboard that arrived before this position's `Begin` was
    /// processed (the two travel on separate channels)
    early_local_clipboard: Option<(input_capture::Position, String)>,
    last_sent_clipboard_text: Option<String>,
    /// debounce for unauthorized connection attempts
    rejected_connections: HashMap<String, Instant>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    state: State,
    /// when the pointer last came back from a client
    released_at: Option<Instant>,
    /// the last capture session got its barriers set up
    session_ran: bool,
}

/// Delays before a capture session that the desktop closed on its own
/// (screen lock, a monitor change, a portal restart) is started again. While
/// the screen stays locked the portal keeps refusing a new session, so the
/// retries back off and stop at the last delay.
const CAPTURE_RETRY: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// The delay before the next capture session. `recovering` counts the
/// attempts since the desktop closed the last good session: once that
/// happened, a failed re-creation is retried too (the portal refuses while
/// the screen is locked), but never a denied permission. A session that
/// got running (`ran`) ends the recovery: a later unrelated error needs
/// the user again.
fn capture_retry(
    result: &Result<(), InputCaptureError>,
    ran: bool,
    recovering: &mut Option<usize>,
) -> Option<Duration> {
    if ran {
        *recovering = None;
    }
    let retry = match result {
        Err(e) if e.cancelled_by_user() => false,
        Err(e) if e.session_closed() => {
            *recovering = Some(0);
            true
        }
        Err(_) => recovering.is_some(),
        Ok(()) => false,
    };
    if !retry {
        *recovering = None;
        return None;
    }
    let attempt = recovering.get_or_insert(0);
    let delay = CAPTURE_RETRY[(*attempt).min(CAPTURE_RETRY.len() - 1)];
    *attempt += 1;
    Some(delay)
}

async fn sleep_or_pending(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}

/// After a handover the pointer rests on the edge it just crossed, so any
/// jitter would hit the barrier again and bounce control straight back.
const HANDOVER_GRACE: Duration = Duration::from_millis(300);

impl CaptureTask {
    /// connection-bookkeeping events that are handled the same whether
    /// or not a capture session is active: pairing on accept, liveness
    /// (Pong) and version metadata (Hello), audio stream stats and
    /// unauthorized connection attempts.
    async fn handle_listen_event(&mut self, event: ListenEvent) {
        match event {
            ListenEvent::Accept { addr, fingerprint } => {
                match self.client_manager.get_client_by_fingerprint(&fingerprint) {
                    Some(handle) => {
                        log::info!(
                            "paired device {fingerprint} connected from {addr} (client {handle})"
                        );
                        // If this client currently owns pointer capture on an old
                        // session, clear handoff state so the replacement session
                        // receives a fresh Enter/Ack instead of raw Input.
                        if self.active_client == Some(handle) {
                            self.active_client = None;
                            self.state = State::WaitingForAck;
                            self.pending_local_clipboard = None;
                            self.last_sent_clipboard_text = None;
                            self.clipboard_assembler.reset();
                            if let Some(listener) = &self.listener {
                                listener.clear_clipboard_text();
                            }
                        }
                        self.client_manager.set_active_addr(handle, Some(addr));
                        // the first Pong(emulation_active) turns this on
                        self.client_manager.set_alive(handle, false);
                        self.event_tx
                            .send(ICaptureEvent::ClientStateChanged(handle))
                            .expect("channel closed");
                    }
                    None => {
                        log::info!(
                            "authorized device {fingerprint} connected from {addr}, not paired yet"
                        );
                        self.client_manager.park(fingerprint.clone(), addr);
                        self.event_tx
                            .send(ICaptureEvent::DeviceConnected { addr, fingerprint })
                            .expect("channel closed");
                    }
                }
            }
            ListenEvent::Latency { addr, rtt_ms } => {
                if let Some(handle) = self.client_manager.get_client_by_active_addr(addr)
                    && self.client_manager.set_ping(handle, Some(rtt_ms))
                {
                    self.event_tx
                        .send(ICaptureEvent::ClientStateChanged(handle))
                        .expect("channel closed");
                }
            }
            ListenEvent::ComputerName { addr, name } => {
                // Parked devices have no paired active_addr yet. The dialer
                // repeats metadata so assignment later needs no cached name.
                if let Some(handle) = self.client_manager.set_announced_name(addr, &name) {
                    self.event_tx
                        .send(ICaptureEvent::ClientNameChanged(handle))
                        .expect("channel closed");
                }
            }
            ListenEvent::Rejected { fingerprint } => {
                if self
                    .rejected_connections
                    .insert(fingerprint.clone(), Instant::now())
                    .is_none_or(|i| i.elapsed() >= Duration::from_secs(2))
                {
                    self.event_tx
                        .send(ICaptureEvent::ConnectionAttempt { fingerprint })
                        .expect("channel closed");
                }
            }
            ListenEvent::Disconnected { addr } => {
                if let Some(handle) = self.client_manager.get_client_by_active_addr(addr) {
                    log::info!("client {handle} disconnected ({addr})");
                    if self.active_client == Some(handle) {
                        self.active_client = None;
                        self.state = State::WaitingForAck;
                        self.pending_local_clipboard = None;
                        self.last_sent_clipboard_text = None;
                        self.clipboard_assembler.reset();
                        if let Some(listener) = &self.listener {
                            listener.clear_clipboard_text();
                        }
                    }
                    self.client_manager.set_active_addr(handle, None);
                    self.client_manager.set_alive(handle, false);
                    self.client_manager.set_peer_commit(handle, None);
                    self.client_manager.set_ping(handle, None);
                    self.event_tx
                        .send(ICaptureEvent::ClientStateChanged(handle))
                        .expect("channel closed");
                } else if self.client_manager.unpark_addr(addr).is_some() {
                    self.event_tx
                        .send(ICaptureEvent::DeviceDisconnected { addr })
                        .expect("channel closed");
                }
            }
            ListenEvent::Msg { event, addr } => match event {
                ProtoEvent::Pong(emulation_active) => {
                    if let Some(handle) = self.client_manager.get_client_by_active_addr(addr) {
                        let changed = self.client_manager.alive(handle) != emulation_active;
                        self.client_manager.set_alive(handle, emulation_active);
                        if changed {
                            self.event_tx
                                .send(ICaptureEvent::ClientStateChanged(handle))
                                .expect("channel closed");
                        }
                    }
                }
                ProtoEvent::Hello { commit } => {
                    // echo our own commit back so the dialed emulation
                    // side can display its server's version
                    if let Some(listener) = &self.listener {
                        listener
                            .reply(
                                addr,
                                ProtoEvent::Hello {
                                    commit: local_commit(),
                                },
                            )
                            .await;
                    }
                    if let Some(handle) = self.client_manager.get_client_by_active_addr(addr) {
                        self.client_manager.set_peer_commit(handle, Some(commit));
                        self.event_tx
                            .send(ICaptureEvent::ClientStateChanged(handle))
                            .expect("channel closed");
                    }
                }
                // `Ack`/`Leave` are consumed by the capture session;
                // `Enter`/`Input`/`Ping` flow in the other direction
                // and are never expected on the listener
                event => log::trace!("ignoring unexpected {event} from {addr}"),
            },
            ListenEvent::ClipboardText { addr, .. } => {
                log::trace!("received clipboard text fragment from {addr}");
            }
            ListenEvent::ClipboardAck { addr, transfer_id } => {
                if let Some(listener) = &self.listener {
                    listener.acknowledge_clipboard_text(addr, transfer_id);
                }
            }
            ListenEvent::AudioStream {
                addr,
                active,
                latency_ms,
                packets_lost,
                level,
            } => self
                .event_tx
                .send(ICaptureEvent::AudioStream {
                    addr,
                    active,
                    latency_ms,
                    packets_lost,
                    level,
                })
                .expect("channel closed"),
            #[cfg(feature = "audio")]
            ListenEvent::AudioError { addr, error } => {
                let _ = self
                    .event_tx
                    .send(ICaptureEvent::AudioError { addr, error });
            }
        }
    }

    async fn request_port_change(&mut self, port: u16) {
        let result = match &mut self.listener {
            Some(listener) => {
                listener.request_port_change(port);
                listener.port_changed().await
            }
            // not listening (client mode): nothing to rebind — the new
            // port applies when the listener is (re)created
            None => Ok(port),
        };
        self.event_tx
            .send(ICaptureEvent::PortChanged(result))
            .expect("channel closed");
    }

    async fn start_listening(
        &mut self,
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        audio: watch::Receiver<crate::config::AudioSettings>,
    ) {
        if self.listener.is_some() {
            return;
        }
        let result = DeskunionListener::new(
            port,
            cert,
            authorized_keys,
            self.client_manager.clone(),
            audio,
        )
        .await;
        match result {
            Ok(listener) => {
                log::info!("listening for devices on port {port}");
                self.listener = Some(listener);
                self.event_tx
                    .send(ICaptureEvent::PortChanged(Ok(port)))
                    .expect("channel closed");
            }
            Err(e) => {
                log::warn!("failed to start listening on port {port}: {e}");
                self.event_tx
                    .send(ICaptureEvent::PortChanged(Err(e)))
                    .expect("channel closed");
            }
        }
    }

    async fn stop_listening(&mut self) {
        if let Some(mut listener) = self.listener.take() {
            log::debug!("closing the device listener");
            let addrs = listener.connected_addrs().await;
            listener.terminate().await;
            // `terminate` closes the event channel, so the read loops'
            // own `Disconnected`/audio-stopped events are lost: replay them
            // here so paired clients and the frontend see the teardown.
            for addr in addrs {
                self.handle_listen_event(ListenEvent::AudioStream {
                    addr,
                    active: false,
                    latency_ms: 0,
                    packets_lost: 0,
                    level: 0.0,
                })
                .await;
                self.handle_listen_event(ListenEvent::Disconnected { addr })
                    .await;
            }
        }
    }

    /// send an event to a connected client; without a listener (client
    /// mode) no device can be connected, so this always fails
    async fn send_to_client(
        &self,
        event: ProtoEvent,
        handle: CaptureHandle,
    ) -> Result<(), SendError> {
        match &self.listener {
            Some(listener) => listener.send(event, handle).await,
            None => Err(SendError::NotConnected(handle)),
        }
    }

    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    /// A barrier at a screen edge makes the backend grab the pointer when it
    /// touches it (on Linux the portal captures it and the compositor shows
    /// it), so a computer that cannot receive the input gets none.
    fn wants_barrier(&self, handle: CaptureHandle, capture_type: CaptureType) -> bool {
        capture_type == CaptureType::EnterOnly || self.client_manager.active_addr(handle).is_some()
    }

    /// Makes the backend's barriers match the captures that want one. `active`
    /// is the client that held the pointer before the change that led here: if
    /// it loses its barrier the pointer is released instead of left grabbed.
    async fn sync_barriers(
        &mut self,
        capture: &mut InputCapture,
        active: Option<CaptureHandle>,
    ) -> Result<(), CaptureError> {
        let wanted: Vec<(CaptureHandle, Position)> = self
            .captures
            .iter()
            .filter(|&&(handle, _, kind)| self.wants_barrier(handle, kind))
            .map(|&(handle, pos, _)| (handle, pos))
            .collect();
        let stale: Vec<CaptureHandle> = self
            .barriers
            .iter()
            .copied()
            .filter(|handle| !wanted.iter().any(|(wanted, _)| wanted == handle))
            .collect();
        if active.is_some_and(|handle| stale.contains(&handle)) {
            capture.release().await?;
        }
        for handle in stale {
            self.barriers.remove(&handle);
            log::debug!("removing the barrier of capture {handle}");
            capture.destroy(handle).await?;
        }
        for (handle, pos) in wanted {
            if self.barriers.insert(handle) {
                log::debug!("adding the barrier of capture {handle} @ {pos}");
                capture.create(handle, pos).await?;
            }
        }
        Ok(())
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> Position {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    fn get_type(&self, handle: CaptureHandle) -> CaptureType {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .2
    }

    async fn run(mut self) {
        self.run_loop().await;
        log::debug!("terminating listener");
        self.stop_listening().await;
    }

    async fn run_loop(&mut self) {
        let mut recovering = None;
        loop {
            let mut retry_in = None;
            if self.enabled {
                self.session_ran = false;
                let result = self.do_capture().await;
                if let Err(e) = &result {
                    log::warn!("input capture exited: {e}");
                }
                // `do_capture` clears `enabled` when the user turned it off
                if self.enabled {
                    retry_in = capture_retry(&result, self.session_ran, &mut recovering);
                } else {
                    recovering = None;
                }
                if let Some(delay) = retry_in {
                    log::info!("input capture session closed; starting it again in {delay:?}");
                }
                self.enabled = false;
                if self.cancellation_token.is_cancelled() {
                    return;
                }
            }
            let retry = sleep_or_pending(retry_in);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    _ = &mut retry => {
                        self.enabled = true;
                        break;
                    }
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Reenable | CaptureRequest::SetEnabled(true) => {
                            recovering = None;
                            self.enabled = true;
                            break;
                        }
                        CaptureRequest::SetEnabled(false) => {
                            // also cancels a pending session retry
                            recovering = None;
                            retry.set(sleep_or_pending(None));
                        },
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release => { /* nothing to do */ }
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::ChangePort(port) => {
                            self.request_port_change(port).await;
                        }
                        CaptureRequest::StartListening { port, cert, authorized_keys, audio } => {
                            self.start_listening(port, *cert, authorized_keys, audio).await;
                        }
                        CaptureRequest::StopListening => self.stop_listening().await,
                    },
                    event = next_listen_event(&mut self.listener) => match event {
                        Some(event) => self.handle_listen_event(event).await,
                        /* listener terminated */
                        None => return,
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new_with_clipboard(self.backend, self.clipboard_enabled) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };
        let mut clipboard_events = capture.take_clipboard_events();

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }
        self.session_ran = true;

        let r = self
            .do_capture_session(&mut capture, &mut clipboard_events)
            .await;
        if r.is_err() {
            // the session is gone: the client must stop expecting input
            // and drop the keys it still holds
            if let Err(e) = self.release_capture(&mut capture).await {
                log::warn!("failed to release capture after the session ended: {e}");
            }
        }

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        self.barriers.clear();
        let cancelled = self.cancellation_token.clone();
        tokio::select! {
            r = self.sync_barriers(capture, None) => r,
            _ = cancelled.cancelled() => Ok(()),
        }
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
        clipboard_events: &mut Option<tokio::sync::mpsc::Receiver<(Position, String)>>,
    ) -> Result<(), InputCaptureError> {
        loop {
            tokio::select! {
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                clipboard = next_clipboard_event(clipboard_events), if self.clipboard_enabled => {
                    match clipboard {
                        Some((pos, text)) => {
                            log::info!("clipboard: local text ready ({} bytes) for {pos:?}", text.len());
                            match self.active_client {
                                Some(handle) if self.get_pos(handle) == pos => {
                                    if self.state == State::Sending {
                                        self.send_clipboard_text(handle, text);
                                    } else {
                                        self.pending_local_clipboard = Some(text);
                                    }
                                }
                                _ => self.early_local_clipboard = Some((pos, text)),
                            }
                        }
                        None => {
                            self.clipboard_enabled = false;
                            *clipboard_events = None;
                            log::warn!("clipboard stream closed; disabling clipboard sync");
                        }
                    }
                },
                listen_event = next_listen_event(&mut self.listener) => {
                    let Some(listen_event) = listen_event else {
                        /* listener terminated */
                        return Ok(());
                    };
                    let active_before = self.active_client;
                    match listen_event {
                        // connection acknowlegded => set state to Sending
                        ListenEvent::Msg { event: ProtoEvent::Ack(_), addr } => {
                            if self.active_client.is_some_and(|active| {
                                self.client_manager.get_client_by_active_addr(addr) == Some(active)
                            }) {
                                log::info!("client @ {addr} acknowledged the connection!");
                                self.state = State::Sending;
                                if let Some(handle) = self.active_client
                                    && let Some(text) = self.pending_local_clipboard.take() {
                                        self.send_clipboard_text(handle, text);
                                    }
                            }
                        }
                        // client left its device region
                        ListenEvent::Msg { event: ProtoEvent::Leave(_), addr } => {
                            if self.active_client.is_some_and(|active| {
                                self.client_manager.get_client_by_active_addr(addr) == Some(active)
                            }) {
                                log::info!("releasing capture: left remote client device region");
                                self.release_capture(capture).await?;
                            }
                        }
                        ListenEvent::ClipboardText { addr, fragment, payload } => {
                            let active_addr = self.active_client
                                .and_then(|handle| self.client_manager.active_addr(handle));
                            if !(self.clipboard_enabled && active_addr == Some(addr)) {
                                log::info!(
                                    "clipboard: ignoring text from {addr}: enabled={}, active={active_addr:?}",
                                    self.clipboard_enabled
                                );
                            }
                            if self.clipboard_enabled && active_addr == Some(addr) {
                                let transfer_id = fragment.transfer_id;
                                let is_last_fragment = fragment.index + 1 == fragment.count;
                                if let Some(text) = self.clipboard_assembler.push(&fragment, &payload) {
                                    log::info!("clipboard: applying text from {addr} ({} bytes)", text.len());
                                    capture.set_clipboard_text(text)?;
                                }
                                if is_last_fragment
                                    && self.clipboard_assembler.is_completed(transfer_id)
                                    && let Some(listener) = &self.listener {
                                        listener.send_clipboard_ack(addr, transfer_id);
                                    }
                            }
                        }
                        event => {
                            self.handle_listen_event(event).await;
                            // If a reconnect cleared `active_client` while the
                            // pointer was captured, release the backend grab too.
                            if active_before.is_some() && self.active_client.is_none() {
                                capture.take_pressed_keys();
                                capture.release().await?;
                            }
                        }
                    }
                    self.sync_barriers(capture, active_before).await?;
                },
                e = self.request_rx.recv() => {
                    let active_before = self.active_client;
                    match e.expect("channel closed") {
                        CaptureRequest::Reenable => { /* already active */ },
                        CaptureRequest::SetEnabled(true) => { /* already active */ },
                        CaptureRequest::SetEnabled(false) => {
                            self.enabled = false;
                            self.release_capture(capture).await?;
                            return Ok(());
                        },
                        CaptureRequest::Release => self.release_capture(capture).await?,
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::ChangePort(port) => {
                            self.request_port_change(port).await;
                        }
                        CaptureRequest::StartListening { port, cert, authorized_keys, audio } => {
                            self.start_listening(port, *cert, authorized_keys, audio).await;
                        }
                        CaptureRequest::StopListening => self.stop_listening().await,
                    }
                    self.sync_barriers(capture, active_before).await?;
                },
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        if Some(handle) != self.active_client
            && self
                .released_at
                .is_some_and(|at| at.elapsed() < HANDOVER_GRACE)
        {
            log::debug!("releasing capture: within the handover grace period");
            return capture.release().await;
        }

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            if let Some(listener) = &self.listener {
                listener.clear_clipboard_text();
            }
            self.pending_local_clipboard = None;
            self.last_sent_clipboard_text = None;
            self.clipboard_assembler.reset();
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
            if let Some((pos, text)) = self.early_local_clipboard.take()
                && pos == self.get_pos(handle)
            {
                self.pending_local_clipboard = Some(text);
            }
            self.event_tx
                .send(ICaptureEvent::ClientEntered(handle))
                .expect("channel closed");
        }

        let opposite_pos = to_proto_pos(self.get_pos(handle).opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter(opposite_pos),
                State::Sending => ProtoEvent::Input(e),
            },
        };

        if let Err(e) = self.send_to_client(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // End the handoff, not just the grab: a stale `active_client`
            // made the next crossing skip the Enter/Ack handshake. The
            // peer is unreachable, so key-ups and Leave would fail too.
            self.release_capture_with(capture, false).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        self.release_capture_with(capture, true).await
    }

    async fn release_capture_with(
        &mut self,
        capture: &mut InputCapture,
        notify_peer: bool,
    ) -> Result<(), CaptureError> {
        self.released_at = Some(Instant::now());
        self.state = State::WaitingForAck;
        self.early_local_clipboard = None;
        self.pending_local_clipboard = None;
        self.last_sent_clipboard_text = None;
        self.clipboard_assembler.reset();
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            if let Some(listener) = &self.listener {
                listener.clear_clipboard_text();
            }
            if !notify_peer {
                capture.take_pressed_keys();
                return capture.release().await;
            }
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in capture.take_pressed_keys() {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.send_to_client(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.send_to_client(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.send_to_client(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        capture.release().await
    }

    fn send_clipboard_text(&mut self, handle: CaptureHandle, text: String) {
        if self.last_sent_clipboard_text.as_deref() == Some(text.as_str()) {
            return;
        }
        let Some(addr) = self.client_manager.active_addr(handle) else {
            return;
        };
        self.last_sent_clipboard_text = Some(text.clone());
        log::info!("clipboard: sending text to {addr} ({} bytes)", text.len());
        let transfer_id = self.next_clipboard_transfer_id;
        self.next_clipboard_transfer_id = self.next_clipboard_transfer_id.wrapping_add(1);
        if let Some(listener) = &self.listener {
            listener.send_clipboard_text(addr, transfer_id, &text);
        }
    }
}

async fn next_clipboard_event(
    receiver: &mut Option<tokio::sync::mpsc::Receiver<(Position, String)>>,
) -> Option<(Position, String)> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// next listener event; pends forever when there is no listener
/// (client mode), keeping the capture task's `select!` arms a single
/// unconditional shape
async fn next_listen_event(listener: &mut Option<DeskunionListener>) -> Option<ListenEvent> {
    match listener {
        Some(listener) => listener.next().await,
        None => std::future::pending().await,
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: deskunion_ipc::Position) -> input_capture::Position {
    match pos {
        deskunion_ipc::Position::Left => input_capture::Position::Left,
        deskunion_ipc::Position::Right => input_capture::Position::Right,
        deskunion_ipc::Position::Top => input_capture::Position::Top,
        deskunion_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> deskunion_proto::Position {
    match pos {
        input_capture::Position::Left => deskunion_proto::Position::Left,
        input_capture::Position::Right => deskunion_proto::Position::Right,
        input_capture::Position::Top => deskunion_proto::Position::Top,
        input_capture::Position::Bottom => deskunion_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(client_manager: ClientManager) -> CaptureTask {
        let (_request_tx, request_rx) = channel();
        let (event_tx, _event_rx) = channel();
        CaptureTask {
            active_client: None,
            backend: Some(input_capture::Backend::Dummy),
            cancellation_token: CancellationToken::new(),
            captures: Default::default(),
            barriers: Default::default(),
            listener: None,
            client_manager,
            event_tx,
            enabled: true,
            clipboard_enabled: false,
            next_clipboard_transfer_id: 0,
            clipboard_assembler: Default::default(),
            pending_local_clipboard: None,
            early_local_clipboard: None,
            last_sent_clipboard_text: None,
            rejected_connections: Default::default(),
            request_rx,
            release_bind: Default::default(),
            state: Default::default(),
            released_at: None,
            session_ran: false,
        }
    }

    fn addr() -> SocketAddr {
        "10.0.0.2:4242".parse().expect("addr")
    }

    async fn dummy_capture() -> InputCapture {
        InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture")
    }

    #[tokio::test]
    async fn only_connected_clients_hold_a_barrier() {
        let manager = ClientManager::default();
        let away = manager.add_client();
        let near = manager.add_client();
        let incoming = manager.add_client();
        let mut task = task(manager.clone());
        task.add_capture(away, Position::Left, CaptureType::Default);
        task.add_capture(near, Position::Right, CaptureType::Default);
        task.add_capture(incoming, Position::Top, CaptureType::EnterOnly);
        manager.set_active_addr(near, Some(addr()));
        let mut capture = dummy_capture().await;

        task.sync_barriers(&mut capture, None).await.expect("sync");

        assert_eq!(task.barriers, HashSet::from([near, incoming]));
    }

    #[tokio::test]
    async fn a_barrier_follows_the_connection_of_its_client() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let mut task = task(manager.clone());
        task.add_capture(handle, Position::Left, CaptureType::Default);
        let mut capture = dummy_capture().await;

        task.sync_barriers(&mut capture, None).await.expect("sync");
        assert!(task.barriers.is_empty());

        manager.set_active_addr(handle, Some(addr()));
        task.sync_barriers(&mut capture, None).await.expect("sync");
        assert_eq!(task.barriers, HashSet::from([handle]));

        // a second pass must neither create the barrier again nor drop it
        task.sync_barriers(&mut capture, None).await.expect("sync");
        assert_eq!(task.barriers, HashSet::from([handle]));

        manager.set_active_addr(handle, None);
        task.sync_barriers(&mut capture, Some(handle))
            .await
            .expect("sync");
        assert!(task.barriers.is_empty());

        manager.set_active_addr(handle, Some(addr()));
        task.sync_barriers(&mut capture, None).await.expect("sync");
        assert_eq!(task.barriers, HashSet::from([handle]));
    }

    #[tokio::test]
    async fn a_removed_capture_gives_up_its_barrier_and_a_new_one_gets_its_own() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_active_addr(handle, Some(addr()));
        let mut task = task(manager);
        task.add_capture(handle, Position::Left, CaptureType::Default);
        let mut capture = dummy_capture().await;
        task.sync_barriers(&mut capture, None).await.expect("sync");

        task.remove_capture(handle);
        task.add_capture(handle, Position::Right, CaptureType::Default);
        task.sync_barriers(&mut capture, None).await.expect("sync");

        assert_eq!(task.barriers, HashSet::from([handle]));
        assert_eq!(task.get_pos(handle), Position::Right);
    }

    #[tokio::test]
    async fn a_new_session_starts_without_stale_barriers() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_active_addr(handle, Some(addr()));
        let mut task = task(manager);
        task.add_capture(handle, Position::Left, CaptureType::Default);
        let mut first = dummy_capture().await;
        task.sync_barriers(&mut first, None).await.expect("sync");

        let mut second = dummy_capture().await;
        task.create_captures(&mut second).await.expect("captures");

        assert_eq!(task.barriers, HashSet::from([handle]));
        // `destroy` panics unless the new backend really got the barrier
        second
            .destroy(handle)
            .await
            .expect("barrier in the new session");
    }

    fn task_with_events(client_manager: ClientManager) -> (CaptureTask, Receiver<ICaptureEvent>) {
        let (event_tx, event_rx) = channel();
        let mut task = task(client_manager);
        task.event_tx = event_tx;
        // a test key must be able to press the bind
        *task.release_bind.borrow_mut() = vec![scancode::Linux::KeyLeftCtrl];
        (task, event_rx)
    }

    async fn drain_entered(events: &mut Receiver<ICaptureEvent>) -> usize {
        let mut entered = 0;
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(20), events.recv()).await
        {
            if matches!(event, ICaptureEvent::ClientEntered(_)) {
                entered += 1;
            }
        }
        entered
    }

    #[test]
    fn a_closed_session_is_retried_but_other_failures_are_not() {
        let mut recovering = None;
        let closed = Err(CaptureError::ActivationClosed.into());
        assert_eq!(
            capture_retry(&closed, false, &mut recovering),
            Some(CAPTURE_RETRY[0])
        );
        let ended = Err(CaptureError::EndOfStream.into());
        assert_eq!(
            capture_retry(&ended, false, &mut recovering),
            Some(CAPTURE_RETRY[0])
        );
        let mut recovering = None;
        let io = CaptureError::Io(std::io::ErrorKind::PermissionDenied.into());
        assert_eq!(capture_retry(&Err(io.into()), false, &mut recovering), None);
        assert_eq!(capture_retry(&Ok(()), false, &mut recovering), None);
    }

    /// The portal refuses a new session while the screen is locked: those
    /// failures must keep the recovery going instead of ending it after one
    /// retry, and the delays back off.
    #[test]
    fn a_failed_recreation_keeps_recovering_with_growing_delays() {
        let mut recovering = None;
        let closed = Err(CaptureError::ActivationClosed.into());
        let refused = Err(input_capture::CaptureCreationError::NoAvailableBackend.into());
        let mut delays = vec![capture_retry(&closed, false, &mut recovering).expect("retry")];
        for _ in 0..CAPTURE_RETRY.len() + 2 {
            delays.push(capture_retry(&refused, false, &mut recovering).expect("retry"));
        }
        assert_eq!(delays[..CAPTURE_RETRY.len()], CAPTURE_RETRY);
        assert_eq!(delays.last(), CAPTURE_RETRY.last());
        assert!(delays.windows(2).all(|w| w[0] <= w[1]));
        // a session that ran and closed again starts the backoff over
        assert_eq!(
            capture_retry(&closed, false, &mut recovering),
            Some(CAPTURE_RETRY[0])
        );
    }

    /// Without a preceding closed session a creation failure needs the
    /// user, as before.
    #[test]
    fn a_creation_failure_outside_a_recovery_is_not_retried() {
        let mut recovering = None;
        let refused = Err(input_capture::CaptureCreationError::NoAvailableBackend.into());
        assert_eq!(capture_retry(&refused, false, &mut recovering), None);
    }

    /// while the screen stays locked the portal refuses a new session: a
    /// failed re-creation must be retried too, backing off, or capture stays
    /// off after the first retry
    #[test]
    fn a_closed_session_keeps_retrying_with_backoff_until_it_works() {
        let mut recovering = None;
        let closed: Result<(), InputCaptureError> = Err(CaptureError::EndOfStream.into());
        let refused: Result<(), InputCaptureError> =
            Err(input_capture::CaptureCreationError::NoAvailableBackend.into());

        assert_eq!(
            capture_retry(&closed, false, &mut recovering),
            Some(CAPTURE_RETRY[0])
        );
        let delays: Vec<_> = (0..CAPTURE_RETRY.len() + 2)
            .map(|_| capture_retry(&refused, false, &mut recovering))
            .collect();
        assert_eq!(
            delays[..CAPTURE_RETRY.len() - 1],
            CAPTURE_RETRY.map(Some)[1..]
        );
        assert!(delays.iter().all(|d| *d <= CAPTURE_RETRY.last().copied()));
        assert!(delays.windows(2).all(|w| w[0] <= w[1]));

        // a clean end stops the recovery; a later refusal is not retried
        assert_eq!(capture_retry(&Ok(()), false, &mut recovering), None);
        assert_eq!(capture_retry(&refused, false, &mut recovering), None);
    }

    /// A session that recovered and ran must end the recovery: an
    /// unrelated error later on waits for the user instead of being retried
    /// every minute forever.
    #[test]
    fn a_session_that_ran_ends_the_recovery() {
        let mut recovering = None;
        let closed = Err(CaptureError::ActivationClosed.into());
        assert!(capture_retry(&closed, false, &mut recovering).is_some());
        let io = Err(CaptureError::Io(std::io::ErrorKind::Other.into()).into());
        assert_eq!(capture_retry(&io, true, &mut recovering), None);
        assert_eq!(recovering, None);
        // closed again after running: the backoff starts over
        assert_eq!(
            capture_retry(&closed, true, &mut recovering),
            Some(CAPTURE_RETRY[0])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_retry_waits_its_delay_and_none_waits_forever() {
        let started = tokio::time::Instant::now();
        sleep_or_pending(Some(CAPTURE_RETRY[0])).await;
        assert_eq!(started.elapsed(), CAPTURE_RETRY[0]);
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), sleep_or_pending(None))
                .await
                .is_err()
        );
    }

    /// A send that fails (the peer dropped, or its emulation is off) must
    /// end the handoff, not only release the pointer: otherwise the next
    /// crossing into the same client is not seen as a new entry and skips
    /// the `Enter`/`Ack` handshake and the per-entry state reset.
    #[tokio::test]
    async fn a_failed_send_ends_the_handoff() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let (mut task, mut events) = task_with_events(manager);
        task.add_capture(handle, Position::Left, CaptureType::Default);
        let mut capture = dummy_capture().await;

        task.handle_capture_event(&mut capture, (handle, CaptureEvent::Begin))
            .await
            .expect("event");

        assert_eq!(task.active_client, None);
        assert_eq!(task.state, State::WaitingForAck);
        assert_eq!(drain_entered(&mut events).await, 1);
    }

    /// Right after the pointer comes back, it rests on the edge it just
    /// crossed: a barrier hit within the grace period must not hand it
    /// straight back to the client.
    #[tokio::test]
    async fn a_barrier_hit_right_after_a_release_is_ignored() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let (mut task, mut events) = task_with_events(manager);
        task.add_capture(handle, Position::Left, CaptureType::Default);
        let mut capture = dummy_capture().await;

        task.release_capture(&mut capture).await.expect("release");
        task.handle_capture_event(&mut capture, (handle, CaptureEvent::Begin))
            .await
            .expect("event");
        assert_eq!(drain_entered(&mut events).await, 0);

        task.released_at = Some(Instant::now() - HANDOVER_GRACE);
        task.handle_capture_event(&mut capture, (handle, CaptureEvent::Begin))
            .await
            .expect("event");
        assert_eq!(drain_entered(&mut events).await, 1);
    }
}
