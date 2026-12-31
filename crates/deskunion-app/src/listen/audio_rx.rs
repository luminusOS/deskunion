use std::net::SocketAddr;

use local_channel::mpsc::Sender;

use crate::config::AudioSettings;

use super::ListenEvent;

pub(crate) fn announced_or_default_format(last_start_format: Option<(u32, u8)>) -> (u32, u8) {
    last_start_format.unwrap_or((
        deskunion_audio::codec::SAMPLE_RATE,
        crate::audio::WIRE_CHANNELS as u8,
    ))
}

fn receiver_settings_changed(prev: &AudioSettings, next: &AudioSettings) -> bool {
    prev.receive != next.receive
        || prev.playback_device != next.playback_device
        || prev.buffer_ms != next.buffer_ms
}

/// Per-peer audio receive state managed by `read_loop`.
#[derive(Default)]
pub(crate) struct AudioRxState {
    pub(crate) receiver: Option<deskunion_audio::AudioReceiver>,
    last_start_format: Option<(u32, u8)>,
    lazy_failed: bool,
    last_start_error: Option<String>,
    received: u64,
    dropped: u64,
}

impl AudioRxState {
    fn apply_start_result(
        &mut self,
        result: Result<Option<deskunion_audio::AudioReceiver>, deskunion_audio::AudioError>,
        tx: &Sender<ListenEvent>,
        addr: SocketAddr,
    ) {
        match result {
            Ok(receiver) => {
                self.lazy_failed = receiver.is_none();
                self.receiver = receiver;
                self.last_start_error = None;
            }
            Err(error) => {
                self.lazy_failed = true;
                let error = error.to_string();
                if self.last_start_error.as_deref() != Some(&error) {
                    let _ = tx.send(ListenEvent::AudioError {
                        addr,
                        error: error.clone(),
                    });
                    self.last_start_error = Some(error);
                }
            }
        }
    }

    pub(crate) fn on_frames(
        &mut self,
        frames: impl IntoIterator<Item = (u32, std::ops::Range<usize>)>,
        buf: &[u8],
        audio: &AudioSettings,
        tx: &Sender<ListenEvent>,
        addr: SocketAddr,
    ) {
        self.ensure_receiver(audio, tx, addr);
        for (seq, payload_range) in frames {
            if let Some(receiver) = &self.receiver {
                receiver.push_frame(seq, &buf[payload_range]);
                self.received += 1;
                if self.received == 1 {
                    log::info!("audio stream started receiving from {addr}");
                }
            } else {
                self.dropped += 1;
                if self.dropped == 1 || self.dropped.is_multiple_of(1000) {
                    log::debug!(
                        "dropping audio frame from {addr}: no receiver ({} dropped so far)",
                        self.dropped
                    );
                }
            }
        }
    }

    pub(crate) fn on_control(
        &mut self,
        cmd: deskunion_proto::AudioControlCmd,
        audio: &AudioSettings,
        tx: &Sender<ListenEvent>,
        addr: SocketAddr,
    ) {
        match cmd {
            deskunion_proto::AudioControlCmd::Start {
                sample_rate,
                channels,
            } => {
                if self.last_start_format != Some((sample_rate, channels)) {
                    self.last_start_error = None;
                }
                self.last_start_format = Some((sample_rate, channels));
                self.lazy_failed = false;
                if self.receiver.is_none() {
                    self.apply_start_result(
                        crate::audio::start_receiver(audio, sample_rate, channels),
                        tx,
                        addr,
                    );
                    if self.receiver.is_some() {
                        let _ = tx.send(ListenEvent::AudioStream {
                            addr,
                            active: true,
                            latency_ms: 0,
                            packets_lost: 0,
                            level: 0.0,
                        });
                    }
                }
            }
            deskunion_proto::AudioControlCmd::Stop => {
                self.receiver = None;
                self.last_start_format = None;
                self.lazy_failed = false;
                self.last_start_error = None;
                let _ = tx.send(ListenEvent::AudioStream {
                    addr,
                    active: false,
                    latency_ms: 0,
                    packets_lost: 0,
                    level: 0.0,
                });
            }
        }
    }

    /// Apply live `AudioSettings` changes without restarting the daemon or
    /// tearing down the DTLS association.
    pub(crate) fn on_settings_changed(
        &mut self,
        prev: &AudioSettings,
        next: &AudioSettings,
        tx: &Sender<ListenEvent>,
        addr: SocketAddr,
    ) {
        if !receiver_settings_changed(prev, next) {
            return;
        }
        let had_receiver = self.receiver.take().is_some();
        self.lazy_failed = false;
        self.last_start_error = None;
        if had_receiver && !next.receive {
            let _ = tx.send(ListenEvent::AudioStream {
                addr,
                active: false,
                latency_ms: 0,
                packets_lost: 0,
                level: 0.0,
            });
            return;
        }
        if next.receive && (had_receiver || self.last_start_format.is_some()) {
            let (sample_rate, channels) = announced_or_default_format(self.last_start_format);
            self.apply_start_result(
                crate::audio::start_receiver(next, sample_rate, channels),
                tx,
                addr,
            );
            let _ = tx.send(ListenEvent::AudioStream {
                addr,
                active: self.receiver.is_some(),
                latency_ms: 0,
                packets_lost: 0,
                level: 0.0,
            });
        }
    }

    fn ensure_receiver(
        &mut self,
        audio: &AudioSettings,
        tx: &Sender<ListenEvent>,
        addr: SocketAddr,
    ) {
        if self.receiver.is_some() || self.lazy_failed {
            return;
        }
        let (sample_rate, channels) = announced_or_default_format(self.last_start_format);
        log::debug!(
            "audio frames from {addr} arrived without an active receiver; starting one lazily ({sample_rate} Hz, {channels} ch)"
        );
        self.apply_start_result(
            crate::audio::start_receiver(audio, sample_rate, channels),
            tx,
            addr,
        );
        if self.receiver.is_some() {
            let _ = tx.send(ListenEvent::AudioStream {
                addr,
                active: true,
                latency_ms: 0,
                packets_lost: 0,
                level: 0.0,
            });
        } else {
            self.lazy_failed = true;
        }
    }

    /// Tear down a playback stream whose backend reported an error or whose
    /// device callback stopped pulling while frames kept arriving.
    pub(crate) fn drop_if_failed(&mut self, tx: &Sender<ListenEvent>, addr: SocketAddr) {
        let failed = self
            .receiver
            .as_ref()
            .is_some_and(|receiver| !receiver.is_healthy());
        if failed {
            log::error!(
                "audio playback from {addr} failed or stalled; dropping the stream so it can be restarted"
            );
            self.receiver = None;
            self.lazy_failed = false;
            let _ = tx.send(ListenEvent::AudioStream {
                addr,
                active: false,
                latency_ms: 0,
                packets_lost: 0,
                level: 0.0,
            });
        }
    }

    pub(crate) fn received(&self) -> u64 {
        self.received
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;

    #[test]
    fn repeated_receiver_start_failures_are_reported_once_until_recovery() {
        let (tx, mut rx) = local_channel::mpsc::channel();
        let addr = "127.0.0.1:4242".parse().unwrap();
        let mut state = AudioRxState::default();
        for _ in 0..3 {
            state.apply_start_result(Err(deskunion_audio::AudioError::BackendClosed), &tx, addr);
        }
        assert!(
            matches!(rx.recv().now_or_never(), Some(Some(ListenEvent::AudioError { addr: peer, .. })) if peer == addr)
        );
        assert!(rx.recv().now_or_never().is_none());
        assert!(state.lazy_failed);
        state.apply_start_result(Ok(None), &tx, addr);
        state.apply_start_result(Err(deskunion_audio::AudioError::BackendClosed), &tx, addr);
        assert!(matches!(
            rx.recv().now_or_never(),
            Some(Some(ListenEvent::AudioError { .. }))
        ));
    }

    #[test]
    fn lazy_receiver_format_defaults_to_wire_format() {
        assert_eq!(
            announced_or_default_format(None),
            (deskunion_audio::codec::SAMPLE_RATE, 2)
        );
        assert_eq!(announced_or_default_format(Some((44_100, 1))), (44_100, 1));
    }

    #[test]
    fn disabling_receive_tears_down_active_receiver_live() {
        let (tx, mut rx) = local_channel::mpsc::channel();
        let addr = "127.0.0.1:4242".parse().unwrap();
        let mut state = AudioRxState::default();
        let receiver = deskunion_audio::AudioReceiver::start(
            deskunion_audio::playback::Backend::Dummy,
            None,
            deskunion_audio::codec::SAMPLE_RATE,
            2,
            80,
        )
        .expect("dummy receiver");
        state.receiver = Some(receiver);

        let enabled = AudioSettings {
            send: false,
            receive: true,
            bitrate: 96_000,
            buffer_ms: 80,
            capture_device: None,
            playback_device: None,
        };
        let disabled = AudioSettings {
            receive: false,
            ..enabled.clone()
        };
        state.on_settings_changed(&enabled, &disabled, &tx, addr);
        assert!(state.receiver.is_none());
        assert!(matches!(
            rx.recv().now_or_never(),
            Some(Some(ListenEvent::AudioStream { active: false, .. }))
        ));
    }
}
