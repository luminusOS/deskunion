#[cfg(feature = "audio")]
use std::time::Duration;
use std::{cell::RefCell, net::SocketAddr, rc::Rc};

use deskunion_proto::{Datagram, MAX_DATAGRAM_SIZE, ProtoEvent, decode};
use local_channel::mpsc::Sender;
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
};

use crate::clipboard::ArcConn;
use crate::config::AudioSettings;

use super::liveness::Liveness;
use super::{AcceptedConn, ListenEvent};

#[cfg(feature = "audio")]
use super::audio_rx::AudioRxState;

/// Read loop for one accepted peer connection. Runs on a timer-backed `select!`
/// so playback stall detection, stats, and live `AudioSettings` updates happen
/// even when the peer is temporarily silent.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn read_loop(
    conns: Rc<AsyncMutex<Vec<AcceptedConn>>>,
    addr: SocketAddr,
    conn: ArcConn,
    dtls_tx: Sender<ListenEvent>,
    ping_response: Rc<RefCell<Liveness>>,
    pinger: JoinHandle<()>,
    #[cfg_attr(not(feature = "audio"), allow(unused_variables, unused_mut))]
    mut audio_watch: watch::Receiver<AudioSettings>,
) {
    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
    #[cfg(feature = "audio")]
    let mut audio_watch_open = true;
    #[cfg(feature = "audio")]
    let mut audio_rx = AudioRxState::default();
    #[cfg(feature = "audio")]
    let mut audio_settings = audio_watch.borrow_and_update().clone();
    #[cfg(feature = "audio")]
    let mut stats_interval = tokio::time::interval(Duration::from_secs(1));
    #[cfg(feature = "audio")]
    stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    #[cfg(feature = "audio")]
    stats_interval.tick().await;

    loop {
        buf.fill(0);
        #[cfg(feature = "audio")]
        let recv_result = tokio::select! {
            result = conn.recv(&mut buf) => result,
            changed = audio_watch.changed(), if audio_watch_open => {
                match changed {
                    Ok(()) => {
                        let next = audio_watch.borrow_and_update().clone();
                        audio_rx.on_settings_changed(&audio_settings, &next, &dtls_tx, addr);
                        audio_settings = next;
                    }
                    Err(_) => {
                        // Sender dropped (shutdown/tests): disarm this arm to avoid busy-spinning.
                        audio_watch_open = false;
                    }
                }
                continue;
            }
            _ = stats_interval.tick() => {
                audio_rx.drop_if_failed(&dtls_tx, addr);
                if let Some(receiver) = &audio_rx.receiver {
                    let stats = receiver.stats();
                    if dtls_tx.send(ListenEvent::AudioStream {
                        addr,
                        active: true,
                        latency_ms: stats.latency_ms,
                        packets_lost: stats.packets_lost,
                        level: stats.level,
                    }).is_err() {
                        break;
                    }
                }
                continue;
            }
        };
        #[cfg(not(feature = "audio"))]
        let recv_result = conn.recv(&mut buf).await;

        let Ok(n) = recv_result else { break };

        ping_response.borrow_mut().heard.insert(addr);
        let send_ok = match decode(&buf[..n]) {
            Ok(Datagram::ComputerName(name)) => dtls_tx
                .send(ListenEvent::ComputerName { addr, name })
                .is_ok(),
            Ok(Datagram::Event(event)) => {
                log::trace!("{addr} <=<=<=<=<= {event}");
                let rtt_ms = matches!(event, ProtoEvent::Pong(_))
                    .then(|| ping_response.borrow_mut().answered(addr))
                    .flatten();
                let mut ok = dtls_tx.send(ListenEvent::Msg { event, addr }).is_ok();
                if ok && let Some(rtt_ms) = rtt_ms {
                    ok = dtls_tx.send(ListenEvent::Latency { addr, rtt_ms }).is_ok();
                }
                ok
            }
            Ok(Datagram::ClipboardText(fragment)) => {
                let payload = buf[fragment.payload_range.clone()].to_vec();
                dtls_tx
                    .send(ListenEvent::ClipboardText {
                        fragment,
                        payload,
                        addr,
                    })
                    .is_ok()
            }
            Ok(Datagram::ClipboardAck(transfer_id)) => dtls_tx
                .send(ListenEvent::ClipboardAck { addr, transfer_id })
                .is_ok(),
            #[cfg_attr(not(feature = "audio"), allow(unused_variables))]
            Ok(Datagram::Audio {
                seq,
                ts_ms: _,
                payload_range,
            }) => {
                #[cfg(feature = "audio")]
                audio_rx.on_frames(
                    std::iter::once((seq, payload_range)),
                    &buf,
                    &audio_settings,
                    &dtls_tx,
                    addr,
                );
                true
            }
            #[cfg_attr(not(feature = "audio"), allow(unused_variables))]
            Ok(Datagram::AudioBatch(frames)) => {
                #[cfg(feature = "audio")]
                audio_rx.on_frames(
                    frames
                        .iter()
                        .map(|frame| (frame.seq, frame.payload_range.clone())),
                    &buf,
                    &audio_settings,
                    &dtls_tx,
                    addr,
                );
                true
            }
            #[cfg_attr(not(feature = "audio"), allow(unused_variables))]
            Ok(Datagram::AudioControl(cmd)) => {
                #[cfg(feature = "audio")]
                audio_rx.on_control(cmd, &audio_settings, &dtls_tx, addr);
                true
            }
            Err(e) => {
                log::debug!("ignoring undecodable event from {addr}: {e}");
                true
            }
        };
        if !send_ok {
            break;
        }
    }

    #[cfg(feature = "audio")]
    {
        if audio_rx.receiver.is_some() {
            let _ = dtls_tx.send(ListenEvent::AudioStream {
                addr,
                active: false,
                latency_ms: 0,
                packets_lost: 0,
                level: 0.0,
            });
        }
        log::info!(
            "dtls client disconnected {addr} after {} audio frames",
            audio_rx.received()
        );
    }
    #[cfg(not(feature = "audio"))]
    log::info!("dtls client disconnected {addr}");

    pinger.abort();
    ping_response.borrow_mut().remove(addr);
    let mut conns = conns.lock().await;
    if let Some(index) = conns.iter().position(|entry| entry.addr == addr) {
        conns.remove(index);
    }
    drop(conns);
    let _ = dtls_tx.send(ListenEvent::Disconnected { addr });
}
