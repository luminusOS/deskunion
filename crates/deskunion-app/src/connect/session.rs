use std::{net::SocketAddr, time::Duration};

use deskunion_proto::{Datagram, DatagramRef, MAX_DATAGRAM_SIZE, ProtoEvent, decode, encode_into};
use local_channel::mpsc::Sender;
use tokio::{sync::watch, task::spawn_local};
use tokio_util::sync::CancellationToken;

use crate::clipboard::ArcConn;
use crate::config::AudioSettings;

use super::ConnectionEvent;

/// Bound best-effort shutdown notifications so a congested or dead DTLS
/// writer never blocks reconnection or teardown.
#[cfg(feature = "audio")]
const STOP_SEND_TIMEOUT: Duration = Duration::from_millis(150);

/// Frames per audio datagram; amortizes DTLS sends without adding wait latency.
#[cfg(any(feature = "audio", test))]
pub(crate) const AUDIO_BATCH_FRAMES: usize = 3;

#[cfg(feature = "audio")]
const AUDIO_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

fn local_computer_name() -> Option<String> {
    let name = hostname::get().ok().filter(|name| !name.is_empty());
    #[cfg(windows)]
    let name = name.or_else(|| std::env::var_os("COMPUTERNAME"));
    let name = name?.into_string().ok()?;
    deskunion_proto::valid_computer_name(&name).then_some(name)
}

async fn send_computer_name(conn: &ArcConn, name: Option<&str>) {
    let Some(name) = name else { return };
    let mut out = [0; 1 + deskunion_proto::MAX_COMPUTER_NAME_SIZE];
    if let Ok(len) = encode_into(DatagramRef::ComputerName(name), &mut out)
        && let Err(error) = conn.send(&out[..len]).await
    {
        log::debug!("computer name send failed: {error}");
    }
}

/// Aborts a spawned `LocalSet` child task automatically if the parent future is
/// cancelled or aborted, preventing leaked audio capture or metadata tasks.
pub(super) struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    pub(super) fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    pub(super) async fn wait(&mut self) {
        if let Some(handle) = self.0.as_mut() {
            let _ = handle.await;
            self.0 = None;
        }
    }

    #[cfg(feature = "audio")]
    pub(super) async fn finish_or_abort(
        mut self,
        timeout: Duration,
        label: &str,
        addr: SocketAddr,
    ) {
        self.finish_or_abort_mut(timeout, label, addr).await;
    }

    pub(super) async fn finish_or_abort_mut(
        &mut self,
        timeout: Duration,
        label: &str,
        addr: SocketAddr,
    ) {
        if let Some(mut handle) = self.0.take()
            && tokio::time::timeout(timeout, &mut handle).await.is_err()
        {
            log::debug!("{label} teardown timed out for {addr}; aborting task");
            handle.abort();
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

#[cfg(feature = "audio")]
async fn send_audio_start_cancelable(conn: &ArcConn, addr: SocketAddr, cancel: &CancellationToken) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = send_audio_start(conn, addr) => {}
    }
}

#[cfg(feature = "audio")]
async fn send_audio_start(conn: &ArcConn, addr: SocketAddr) {
    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    match encode_into(
        DatagramRef::AudioControl(deskunion_proto::AudioControlCmd::Start {
            sample_rate: deskunion_audio::codec::SAMPLE_RATE,
            channels: crate::audio::WIRE_CHANNELS as u8,
        }),
        &mut out,
    ) {
        Ok(len) => {
            let _ = conn.send(&out[..len]).await;
        }
        Err(e) => log::warn!("failed to encode AudioControl::Start for {addr}: {e}"),
    }
}

#[cfg(feature = "audio")]
pub(crate) async fn send_audio_stop_bounded(conn: &ArcConn, addr: SocketAddr) {
    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    match encode_into(
        DatagramRef::AudioControl(deskunion_proto::AudioControlCmd::Stop),
        &mut out,
    ) {
        Ok(len) => {
            let _ = tokio::time::timeout(STOP_SEND_TIMEOUT, conn.send(&out[..len])).await;
        }
        Err(e) => log::warn!("failed to encode AudioControl::Stop for {addr}: {e}"),
    }
}

#[cfg(any(feature = "audio", test))]
pub(crate) async fn recv_audio_frame(
    rx: &mut Option<tokio::sync::mpsc::Receiver<(u32, u32, Vec<u8>)>>,
) -> Option<(u32, u32, Vec<u8>)> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Send one batch of already-queued audio frames without waiting for more so
/// input events and keepalives are never delayed.
#[cfg(any(feature = "audio", test))]
pub(crate) async fn send_audio_batch(
    conn: &ArcConn,
    addr: SocketAddr,
    audio_rx: &mut Option<tokio::sync::mpsc::Receiver<(u32, u32, Vec<u8>)>>,
    first: (u32, u32, Vec<u8>),
    sent_audio_frames: &mut u64,
) {
    let mut batch = vec![first];
    if let Some(rx) = audio_rx {
        while batch.len() < AUDIO_BATCH_FRAMES {
            match rx.try_recv() {
                Ok(frame) => batch.push(frame),
                Err(_) => break,
            }
        }
    }
    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    let refs = batch
        .iter()
        .map(|(seq, ts_ms, payload)| deskunion_proto::AudioFrameRef {
            seq: *seq,
            ts_ms: *ts_ms,
            payload,
        })
        .collect::<Vec<_>>();
    let dg = DatagramRef::AudioBatch(&refs);
    match encode_into(dg, &mut out) {
        Ok(len) => match conn.send(&out[..len]).await {
            Ok(_) => {
                let first = *sent_audio_frames == 0;
                *sent_audio_frames += batch.len() as u64;
                if first {
                    log::info!(
                        "audio stream started sending to {addr} in batches of up to {AUDIO_BATCH_FRAMES} frames"
                    );
                }
            }
            Err(error) => log::warn!("failed to send audio batch to {addr}: {error}"),
        },
        Err(deskunion_proto::ProtocolError::BufferTooSmall { .. }) => {
            log::debug!(
                "audio batch of {} frames too large for {addr}; sending frames individually",
                batch.len()
            );
            for (seq, ts_ms, payload) in &batch {
                let dg = DatagramRef::Audio {
                    seq: *seq,
                    ts_ms: *ts_ms,
                    payload,
                };
                match encode_into(dg, &mut out) {
                    Ok(len) => match conn.send(&out[..len]).await {
                        Ok(_) => *sent_audio_frames += 1,
                        Err(error) => {
                            log::warn!("failed to send audio frame to {addr}: {error}")
                        }
                    },
                    Err(e) => log::warn!("failed to encode audio frame for {addr}: {e}"),
                }
            }
        }
        Err(e) => log::warn!("failed to encode audio batch for {addr}: {e}"),
    }
}

#[cfg(feature = "audio")]
fn sender_settings_changed(prev: &AudioSettings, next: &AudioSettings) -> bool {
    prev.send != next.send
        || prev.bitrate != next.bitrate
        || prev.capture_device != next.capture_device
}

#[cfg(all(test, feature = "audio"))]
pub(crate) async fn forward_audio_frames(
    conn: ArcConn,
    addr: SocketAddr,
    audio_rx: tokio::sync::mpsc::Receiver<(u32, u32, Vec<u8>)>,
) {
    let mut audio_rx = Some(audio_rx);
    let mut sent_audio_frames = 0u64;
    send_audio_start(&conn, addr).await;
    let mut start_retransmit = tokio::time::interval(Duration::from_secs(2));
    start_retransmit.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    start_retransmit.tick().await;
    loop {
        tokio::select! {
            frame = recv_audio_frame(&mut audio_rx) => match frame {
                Some(frame) => {
                    send_audio_batch(&conn, addr, &mut audio_rx, frame, &mut sent_audio_frames).await;
                }
                None => break,
            },
            _ = start_retransmit.tick() => send_audio_start(&conn, addr).await,
        }
    }
}

/// Supervises the client-to-server audio sender for one DTLS session:
/// reacts live to `AudioSettings` changes and restarts with bounded backoff
/// if capture fails transiently or exits unexpectedly.
#[cfg(feature = "audio")]
async fn supervise_audio_sender(
    conn: ArcConn,
    addr: SocketAddr,
    mut audio_watch: watch::Receiver<AudioSettings>,
    tx: Sender<ConnectionEvent>,
    cancel: CancellationToken,
) {
    let mut retry_attempt = 0usize;
    let mut last_error: Option<String> = None;

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let settings = audio_watch.borrow_and_update().clone();
        if !settings.send {
            retry_attempt = 0;
            last_error = None;
            tokio::select! {
                _ = cancel.cancelled() => return,
                changed = audio_watch.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        let (sender, frame_rx) = match crate::audio::start_sender(&settings) {
            Ok(Some(pair)) => {
                last_error = None;
                pair
            }
            Ok(None) => continue,
            Err(error) => {
                let text = error.to_string();
                if last_error.as_deref() != Some(&text) {
                    let _ = tx.send(ConnectionEvent::AudioError {
                        addr,
                        error: text.clone(),
                    });
                    last_error = Some(text);
                }
                let delay = AUDIO_RETRY_DELAYS[retry_attempt.min(AUDIO_RETRY_DELAYS.len() - 1)];
                retry_attempt += 1;
                log::warn!("audio sender start failed for {addr}; retrying in {delay:?}");
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(delay) => {}
                    changed = audio_watch.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        retry_attempt = 0;
                    }
                }
                continue;
            }
        };

        let started_at = std::time::Instant::now();
        let mut audio_rx = Some(frame_rx);
        let mut sent_audio_frames = 0u64;
        send_audio_start_cancelable(&conn, addr, &cancel).await;
        if cancel.is_cancelled() {
            drop(sender);
            send_audio_stop_bounded(&conn, addr).await;
            return;
        }
        let mut start_retransmit = tokio::time::interval(Duration::from_secs(2));
        start_retransmit.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        start_retransmit.tick().await;

        let mut reload_requested = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    drop(sender);
                    send_audio_stop_bounded(&conn, addr).await;
                    return;
                }
                changed = audio_watch.changed() => {
                    if changed.is_err() {
                        drop(sender);
                        send_audio_stop_bounded(&conn, addr).await;
                        return;
                    }
                    let next = audio_watch.borrow_and_update().clone();
                    if sender_settings_changed(&settings, &next) {
                        log::info!("audio sender settings changed; reloading capture for {addr}");
                        reload_requested = true;
                        break;
                    }
                }
                frame = recv_audio_frame(&mut audio_rx) => match frame {
                    Some(frame) => {
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                drop(sender);
                                send_audio_stop_bounded(&conn, addr).await;
                                return;
                            }
                            _ = send_audio_batch(&conn, addr, &mut audio_rx, frame, &mut sent_audio_frames) => {}
                        }
                    }
                    None => {
                        log::warn!(
                            "audio capture for {addr} ended after {sent_audio_frames} frames; restarting"
                        );
                        break;
                    }
                },
                _ = start_retransmit.tick() => send_audio_start_cancelable(&conn, addr, &cancel).await,
            }
        }

        drop(sender);
        send_audio_stop_bounded(&conn, addr).await;

        if reload_requested {
            retry_attempt = 0;
            continue;
        }
        if started_at.elapsed() >= Duration::from_secs(30) {
            retry_attempt = 0;
        }
        let delay = AUDIO_RETRY_DELAYS[retry_attempt.min(AUDIO_RETRY_DELAYS.len() - 1)];
        retry_attempt += 1;
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
            changed = audio_watch.changed() => {
                if changed.is_err() {
                    return;
                }
                retry_attempt = 0;
            }
        }
    }
}

/// Runs one established DTLS session until the connection errors, the peer
/// closes, the event receiver drops, or `cancel` fires.
pub(crate) async fn run_session(
    addr: SocketAddr,
    conn: ArcConn,
    tx: Sender<ConnectionEvent>,
    #[cfg_attr(not(feature = "audio"), allow(unused_variables))] audio_watch: watch::Receiver<
        AudioSettings,
    >,
    cancel: CancellationToken,
) {
    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
    let computer_name = local_computer_name();

    let (metadata_tx, mut metadata_rx) = tokio::sync::mpsc::channel(1);
    let metadata_conn = conn.clone();
    let metadata_name = computer_name.clone();
    let _metadata_task = AbortOnDrop::new(spawn_local(async move {
        while metadata_rx.recv().await.is_some() {
            send_computer_name(&metadata_conn, metadata_name.as_deref()).await;
        }
    }));
    let _ = metadata_tx.try_send(());

    #[cfg(feature = "audio")]
    let audio_cancel = cancel.child_token();
    #[cfg(feature = "audio")]
    let audio_task = AbortOnDrop::new(spawn_local(supervise_audio_sender(
        conn.clone(),
        addr,
        audio_watch,
        tx.clone(),
        audio_cancel.clone(),
    )));

    let mut name_retransmit = tokio::time::interval(Duration::from_secs(2));
    name_retransmit.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    name_retransmit.tick().await;

    loop {
        buf.fill(0);
        tokio::select! {
            _ = cancel.cancelled() => break,
            result = conn.recv(&mut buf) => {
                let Ok(n) = result else { break };
                let send_ok = match decode(&buf[..n]) {
                    Ok(Datagram::Event(ProtoEvent::Hello { commit })) => {
                        log::debug!("server {addr} runs commit {}", String::from_utf8_lossy(&commit));
                        true
                    }
                    Ok(Datagram::Event(event)) => tx
                        .send(ConnectionEvent::Message { addr, event })
                        .is_ok(),
                    Ok(Datagram::ClipboardText(fragment)) => {
                        let payload = buf[fragment.payload_range.clone()].to_vec();
                        tx.send(ConnectionEvent::ClipboardText { addr, fragment, payload })
                            .is_ok()
                    }
                    Ok(Datagram::ClipboardAck(transfer_id)) => {
                        tx.send(ConnectionEvent::ClipboardAck { addr, transfer_id })
                            .is_ok()
                    }
                    Ok(Datagram::ComputerName(_) | Datagram::Audio { .. } | Datagram::AudioBatch(_) | Datagram::AudioControl(_)) => {
                        log::debug!("ignoring unexpected metadata/audio datagram from {addr}");
                        tx.send(ConnectionEvent::PeerAlive { addr }).is_ok()
                    }
                    Err(e) => {
                        log::debug!("ignoring undecodable event from {addr}: {e}");
                        tx.send(ConnectionEvent::PeerAlive { addr }).is_ok()
                    }
                };
                if !send_ok {
                    break;
                }
            }
            _ = name_retransmit.tick() => {
                let _ = metadata_tx.try_send(());
            }
        }
    }

    #[cfg(feature = "audio")]
    {
        audio_cancel.cancel();
        audio_task
            .finish_or_abort(Duration::from_millis(250), "audio supervisor", addr)
            .await;
    }
    drop(_metadata_task);
}
