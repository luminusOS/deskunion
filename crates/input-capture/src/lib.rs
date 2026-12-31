use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    mem::swap,
    task::{Poll, ready},
};

use async_trait::async_trait;
use futures::StreamExt;
use futures_core::Stream;

use input_event::{Event, KeyboardEvent, scancode};

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};

pub mod error;

#[cfg(any(windows, test))]
mod cursor_geometry;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// input event coming from capture handle
    Input(Event),
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputCapture {
    /// capture backend
    capture: Box<dyn Capture>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from position to ids
    position_map: HashMap<Position, Vec<CaptureHandle>>,
    /// map from id to position
    id_map: HashMap<CaptureHandle, Position>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureEvent)>,
    /// position currently holding capture; `None` after `release()` so queued
    /// stale input from a released capture is ignored without dropping valid
    /// corner crossings
    active: Option<Position>,
    clipboard_events: Option<tokio::sync::mpsc::Receiver<(Position, String)>>,
}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(&mut self, id: CaptureHandle, pos: Position) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));

        self.id_map.insert(id, pos);

        if let Some(v) = self.position_map.get_mut(&pos) {
            v.push(id);
            Ok(())
        } else {
            self.position_map.insert(pos, vec![id]);
            self.capture.create(pos).await
        }
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");
        // a queued Begin for a removed handle would enter a client that is gone
        self.pending.retain(|&(handle, _)| handle != id);

        log::debug!("destroying capture {id} @ {pos}");
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.capture.destroy(pos).await?;
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.active = None;
        self.pressed_keys.clear();
        self.capture.release().await
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(backend: Option<Backend>) -> Result<Self, CaptureCreationError> {
        Self::new_with_clipboard(backend, false).await
    }

    pub async fn new_with_clipboard(
        backend: Option<Backend>,
        clipboard_enabled: bool,
    ) -> Result<Self, CaptureCreationError> {
        let mut capture = create(backend, clipboard_enabled).await?;
        let clipboard_events = capture.take_clipboard_events();
        Ok(Self {
            capture,
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
            clipboard_events,
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
        })
    }

    /// Publish remote text through an active portal capture session.
    pub fn set_clipboard_text(&mut self, text: String) -> Result<(), CaptureError> {
        self.capture.set_clipboard_text(text)
    }

    /// Take the backend's asynchronous plain-text clipboard event stream,
    /// when backend exposes one.
    pub fn take_clipboard_events(
        &mut self,
    ) -> Option<tokio::sync::mpsc::Receiver<(Position, String)>> {
        self.clipboard_events.take()
    }

    /// check whether the given keys are pressed
    /// whether the whole chord is held; an empty chord is no shortcut at all
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        !keys.is_empty() && keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Poll::Ready(Some(Ok(e)));
            }

            let event = ready!(self.capture.poll_next_unpin(cx));

            let event = match event {
                Some(e) => e,
                None => return Poll::Ready(None),
            };

            let (pos, event) = match event {
                Ok(e) => e,
                Err(e) => return Poll::Ready(Some(Err(e))),
            };

            let len = self
                .position_map
                .get(&pos)
                .map(|ids| ids.len())
                .unwrap_or(0);

            if len == 0 {
                // Backend returned Ready, so no waker was registered; keep
                // polling without mutating active/pressed_keys for a removed edge.
                continue;
            }

            match &event {
                CaptureEvent::Begin => self.active = Some(pos),
                // Backends may still have queued events after release; drop them
                // until a fresh Begin activates capture again.
                CaptureEvent::Input(_) if self.active.is_none() => continue,
                CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) => {
                    self.update_pressed_keys(*key, *state);
                }
                _ => {}
            }

            match len {
                1 => {
                    return Poll::Ready(Some(Ok((
                        self.position_map.get(&pos).expect("no id")[0],
                        event,
                    ))));
                }
                _ => {
                    let mut position_map = HashMap::new();
                    swap(&mut self.position_map, &mut position_map);
                    {
                        for &id in position_map.get(&pos).expect("position") {
                            self.pending.push_back((id, event));
                        }
                    }
                    swap(&mut self.position_map, &mut position_map);

                    return Poll::Ready(Some(Ok(self.pending.pop_front().expect("event"))));
                }
            }
        }
    }
}

#[allow(clippy::double_must_use)] // newer clippy flags async_trait's generated fns
#[async_trait]
trait Capture: Stream<Item = Result<(Position, CaptureEvent), CaptureError>> + Unpin {
    /// create a new client with the given id
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    fn set_clipboard_text(&mut self, _text: String) -> Result<(), CaptureError> {
        Ok(())
    }

    fn take_clipboard_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<(Position, String)>> {
        None
    }

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;
}

async fn create_backend(
    backend: Backend,
    #[cfg_attr(not(libei), allow(unused_variables))] clipboard_enabled: bool,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(Box::new(
            libei::LibeiInputCapture::new(clipboard_enabled).await?,
        )),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(Box::new(layer_shell::LayerShellInputCapture::new()?)),
        #[cfg(x11)]
        Backend::X11 => Ok(Box::new(x11::X11InputCapture::new()?)),
        #[cfg(windows)]
        Backend::Windows => Ok(Box::new(windows::WindowsInputCapture::new())),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(Box::new(macos::MacOSInputCapture::new().await?)),
        Backend::Dummy => Ok(Box::new(dummy::DummyInputCapture::new())),
    }
}

async fn create(
    backend: Option<Backend>,
    clipboard_enabled: bool,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    if let Some(backend) = backend {
        let b = create_backend(backend, clipboard_enabled).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
        #[cfg(target_os = "android")]
        Backend::Dummy,
    ] {
        match create_backend(backend, clipboard_enabled).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::Pin, task::Context, time::Duration};
    use tokio::{
        sync::mpsc,
        task::{LocalSet, spawn_local},
        time::timeout,
    };

    struct TestCapture(mpsc::Receiver<(Position, CaptureEvent)>);

    impl Stream for TestCapture {
        type Item = Result<(Position, CaptureEvent), CaptureError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx).map(|e| e.map(Ok))
        }
    }

    #[async_trait]
    impl Capture for TestCapture {
        async fn create(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn destroy(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn terminate(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    fn test_capture() -> (mpsc::Sender<(Position, CaptureEvent)>, InputCapture) {
        let (tx, rx) = mpsc::channel(10);
        let capture = InputCapture {
            capture: Box::new(TestCapture(rx)),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
            clipboard_events: None,
        };
        (tx, capture)
    }

    /// `release_bind = []` in config.toml used to match on every event and
    /// release the pointer right after each crossing
    #[tokio::test]
    async fn an_empty_release_bind_is_never_pressed() {
        let capture = InputCapture::new(Some(Backend::Dummy))
            .await
            .expect("dummy capture");
        assert!(!capture.keys_pressed(&[]));
        assert!(!capture.keys_pressed(&[scancode::Linux::KeyLeftCtrl]));
    }

    #[tokio::test]
    async fn event_without_capture_does_not_stall_the_stream() {
        let (tx, mut capture) = test_capture();
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Right).await.unwrap();
        capture.destroy(1).await.unwrap();

        tx.send((Position::Left, CaptureEvent::Begin))
            .await
            .unwrap();
        let test = async {
            let next = spawn_local(async move { capture.next().await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send((Position::Right, CaptureEvent::Begin))
                .await
                .unwrap();
            let event = timeout(Duration::from_secs(1), next)
                .await
                .expect("stalled")
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event, (2, CaptureEvent::Begin));
        };
        LocalSet::new().run_until(test).await;
    }

    #[tokio::test]
    async fn only_input_after_a_release_is_ignored() {
        let (tx, mut capture) = test_capture();
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Top).await.unwrap();
        let key = |state| {
            CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: scancode::Linux::KeyA as u32,
                state,
            }))
        };

        for event in [
            (Position::Left, CaptureEvent::Begin),
            (Position::Top, CaptureEvent::Begin),
            (Position::Left, key(1)),
        ] {
            tx.send(event).await.unwrap();
        }
        for expected in [
            (1, CaptureEvent::Begin),
            (2, CaptureEvent::Begin),
            (1, key(1)),
        ] {
            let event = timeout(Duration::from_secs(1), capture.next()).await;
            assert_eq!(event.expect("ignored").unwrap().unwrap(), expected);
        }
        assert!(capture.keys_pressed(&[scancode::Linux::KeyA]));

        capture.release().await.unwrap();
        tx.send((Position::Left, key(0))).await.unwrap();
        tx.send((Position::Left, CaptureEvent::Begin))
            .await
            .unwrap();
        let event = timeout(Duration::from_secs(1), capture.next()).await;
        assert_eq!(
            event.expect("stalled").unwrap().unwrap(),
            (1, CaptureEvent::Begin)
        );
    }
}
