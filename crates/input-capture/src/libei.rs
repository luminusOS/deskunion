use ashpd::{
    desktop::{
        PersistMode, Session,
        clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions},
        input_capture::{
            Activated, ActivatedBarrier, Barrier, BarrierID, Capabilities, CreateSession2Options,
            CreateSessionOptions, InputCapture, Region, ReleaseOptions, StartOptions, Zones,
        },
    },
    enumflags2::BitFlags,
};
use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use reis::{
    ei::{self, handshake::ContextType},
    event::{Connection, DeviceCapability, EiEvent},
    tokio::EiConvertEventStream,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    num::NonZeroU32,
    os::unix::net::UnixStream,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{
        Notify, Semaphore,
        mpsc::{self, Receiver, Sender},
    },
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use futures_core::Stream;

use input_event::Event;

use crate::CaptureEvent;

const MAX_CLIPBOARD_TEXT_BYTES: usize = 64 * 1024;

use super::{
    Capture as DeskunionInputCapture, Position,
    error::{CaptureError, LibeiCaptureCreationError},
};

/* there is a bug in xdg-remote-desktop-portal-gnome / mutter that
 * prevents receiving further events after a session has been disabled once.
 * Therefore the session needs to be recreated when the barriers are updated */

/* mutter stops delivering events after a device change, so only there the
 * session is recreated. Elsewhere each restart is a CreateSession +
 * ConnectToEIS round trip, and compositors that keep per-session state (such
 * as Hyprland's keymap fd) can be driven out of file descriptors by the churn.
 * DESKUNION_RESTART_SESSION_ON_DEVICE_CHANGE=1/0 overrides the default. */
fn restart_session_on_device_change() -> bool {
    static RESTART: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        restart_policy(
            std::env::var("DESKUNION_RESTART_SESSION_ON_DEVICE_CHANGE")
                .ok()
                .as_deref(),
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        )
    });
    *RESTART
}

fn restart_policy(override_value: Option<&str>, desktop: Option<&str>) -> bool {
    match override_value {
        Some("1") => true,
        Some("0") => false,
        _ => desktop.is_some_and(|desktops| {
            desktops
                .to_uppercase()
                .split(':')
                .any(|desktop| desktop == "GNOME")
        }),
    }
}

/// events that necessitate restarting the capture session
#[derive(Clone, Copy, Debug)]
enum LibeiNotifyEvent {
    Create(Position),
    Destroy(Position),
}

struct CaptureSessionSetup {
    session: Session<InputCapture>,
    clipboard_enabled: bool,
}

#[allow(dead_code)]
pub struct LibeiInputCapture {
    input_capture: Pin<Box<InputCapture>>,
    capture_task: JoinHandle<Result<(), CaptureError>>,
    event_rx: Receiver<(Position, CaptureEvent)>,
    clipboard_event_rx: Option<Receiver<(Position, String)>>,
    notify_capture: Sender<LibeiNotifyEvent>,
    notify_release: Arc<Notify>,
    clipboard_tx: Sender<ClipboardCommand>,
    cancellation_token: CancellationToken,
    terminated: bool,
}

enum ClipboardCommand {
    SetText(String),
}

struct ClipboardCapture {
    commands: Receiver<ClipboardCommand>,
    events: Sender<(Position, String)>,
    requested: bool,
    enabled: bool,
}

struct CaptureSessionEvents<'a> {
    input: &'a Sender<(Position, CaptureEvent)>,
    clipboard: &'a mut ClipboardCapture,
}

/// A zone as (x, y, width, height)
type Rect = (i32, i32, i32, i32);

fn zone_rect(r: &Region) -> Rect {
    (
        r.x_offset(),
        r.y_offset(),
        r.width() as i32,
        r.height() as i32,
    )
}

/// Returns inclusive (x1, y1, x2, y2) barrier lines for the parts of `zone`'s
/// edge at `pos` that lie on the outside of the zone set.
///
/// Portals reject a barrier if any segment touches another zone, so each edge
/// is clipped against adjacent zones behind it.
fn outer_edge_barriers(zone: Rect, others: &[Rect], pos: Position) -> Vec<(i32, i32, i32, i32)> {
    let (x, y, w, h) = zone;
    let (vertical, line, behind, start, end) = match pos {
        Position::Left => (true, x, x - 1, y, y + h),
        Position::Right => (true, x + w, x + w, y, y + h),
        Position::Top => (false, y, y - 1, x, x + w),
        Position::Bottom => (false, y + h, y + h, x, x + w),
    };

    let mut segments = vec![(start, end)];
    for &(ox, oy, ow, oh) in others {
        let (across, along) = if vertical {
            ((ox, ox + ow), (oy, oy + oh))
        } else {
            ((oy, oy + oh), (ox, ox + ow))
        };
        if behind < across.0 || behind >= across.1 {
            continue;
        }
        segments = segments
            .into_iter()
            .flat_map(|(s, e)| [(s, e.min(along.0)), (s.max(along.1), e)])
            .filter(|(s, e)| s < e)
            .collect();
    }

    segments
        .into_iter()
        .filter(|(s, e)| e - s > 1)
        .map(|(s, e)| {
            if vertical {
                (line, s, line, e - 1)
            } else {
                (s, line, e - 1, line)
            }
        })
        .collect()
}

/// Ashpd does not expose fields
#[derive(Clone, Copy, Debug)]
struct ICBarrier {
    barrier_id: BarrierID,
    position: (i32, i32, i32, i32),
}

impl ICBarrier {
    fn new(barrier_id: BarrierID, position: (i32, i32, i32, i32)) -> Self {
        Self {
            barrier_id,
            position,
        }
    }
}

impl From<ICBarrier> for Barrier {
    fn from(barrier: ICBarrier) -> Self {
        Barrier::new(barrier.barrier_id, barrier.position)
    }
}

fn select_barriers(
    zones: &Zones,
    clients: &[Position],
    next_barrier_id: &mut NonZeroU32,
) -> (Vec<ICBarrier>, HashMap<BarrierID, Position>) {
    let mut pos_for_barrier = HashMap::new();
    let mut barriers: Vec<ICBarrier> = vec![];

    let rects: Vec<Rect> = zones.regions().iter().map(zone_rect).collect();
    for pos in clients {
        let len = barriers.len();
        for (i, &zone) in rects.iter().enumerate() {
            let others: Vec<Rect> = rects
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != i)
                .map(|(_, &r)| r)
                .collect();
            for position in outer_edge_barriers(zone, &others, *pos) {
                let id = *next_barrier_id;
                *next_barrier_id = next_barrier_id
                    .checked_add(1)
                    .expect("barrier id out of range");
                pos_for_barrier.insert(id, *pos);
                barriers.push(ICBarrier::new(id, position));
            }
        }
        if barriers.len() == len {
            log::warn!("no outer screen edge for client at {pos:?}, it cannot be entered");
        }
    }
    (barriers, pos_for_barrier)
}

async fn update_barriers(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
    active_clients: &[Position],
    next_barrier_id: &mut NonZeroU32,
) -> Result<(Vec<ICBarrier>, HashMap<BarrierID, Position>), ashpd::Error> {
    let zones = input_capture
        .zones(session, Default::default())
        .await?
        .response()?;
    log::debug!("zones: {zones:?}");

    let (barriers, id_map) = select_barriers(&zones, active_clients, next_barrier_id);
    log::debug!("barriers: {barriers:?}");
    log::debug!("client for barrier id: {id_map:?}");

    let ashpd_barriers: Vec<Barrier> = barriers.iter().copied().map(|b| b.into()).collect();
    let response = input_capture
        .set_pointer_barriers(
            session,
            &ashpd_barriers,
            zones.zone_set(),
            Default::default(),
        )
        .await?;
    let response = response.response()?;
    log::debug!("{response:?}");
    if !response.failed_barriers().is_empty() {
        log::warn!(
            "the compositor rejected barriers {:?}",
            response.failed_barriers()
        );
    }
    Ok((barriers, id_map))
}

async fn create_session(
    input_capture: &InputCapture,
    clipboard_requested: bool,
) -> std::result::Result<CaptureSessionSetup, ashpd::Error> {
    log::debug!("creating input capture session");
    if !supports_create_session2(input_capture.version()) {
        return create_legacy_session(input_capture, clipboard_requested).await;
    }
    match input_capture
        .create_session2(CreateSession2Options::default())
        .await
    {
        Ok(session) => {
            // Portal v2 requires clipboard authorization before Start.
            let clipboard_requested = if clipboard_requested {
                request_clipboard(&session).await
            } else {
                false
            };
            // Persist the grant so the portal can offer "remember" and skip
            // the prompt on later launches (the token is single-use).
            let start_options = StartOptions::default()
                .set_capabilities(requested_capabilities())
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(read_token());
            let response = input_capture
                .start(&session, None, start_options)
                .await?
                .response()?;
            if let Some(token) = response.restore_token()
                && let Err(error) = write_token(token)
            {
                log::warn!("failed to save InputCapture token: {error}");
            }
            let clipboard_enabled =
                clipboard_available(clipboard_requested, response.is_clipboard_enabled());
            if clipboard_requested && !clipboard_enabled {
                log::info!("input capture portal did not grant clipboard access");
            }
            Ok(CaptureSessionSetup {
                session,
                clipboard_enabled,
            })
        }
        Err(ashpd::Error::RequiresVersion(_, _)) => {
            create_legacy_session(input_capture, clipboard_requested).await
        }
        Err(error) => Err(error),
    }
}

fn token_path() -> std::path::PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    cache.join("deskunion").join("input-capture.token")
}

fn read_token() -> Option<String> {
    let token = std::fs::read_to_string(token_path()).ok()?;
    Some(token.trim().to_string()).filter(|token| !token.is_empty())
}

fn write_token(token: &str) -> io::Result<()> {
    let path = token_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, token)
}

fn supports_create_session2(version: u32) -> bool {
    version >= 2
}

fn clipboard_available(requested: bool, granted: bool) -> bool {
    requested && granted
}

async fn create_legacy_session(
    input_capture: &InputCapture,
    clipboard_requested: bool,
) -> std::result::Result<CaptureSessionSetup, ashpd::Error> {
    if clipboard_requested {
        log::info!("input capture portal v1 does not support clipboard; disabling clipboard sync");
    }
    let options = CreateSessionOptions::default().set_capabilities(requested_capabilities());
    let (session, _capabilities) = input_capture.create_session(None, options).await?;
    Ok(CaptureSessionSetup {
        session,
        clipboard_enabled: false,
    })
}

fn requested_capabilities() -> BitFlags<Capabilities> {
    Capabilities::Keyboard | Capabilities::Pointer | Capabilities::Touchscreen
}

async fn request_clipboard(session: &Session<InputCapture>) -> bool {
    let clipboard = match Clipboard::new().await {
        Ok(clipboard) => clipboard,
        Err(error) => {
            log::warn!("portal clipboard is unavailable: {error}");
            return false;
        }
    };
    match clipboard
        .request(session, RequestClipboardOptions::default())
        .await
    {
        Ok(()) => true,
        Err(error) => {
            log::warn!("clipboard access request failed; continuing input capture: {error}");
            false
        }
    }
}

async fn connect_to_eis(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
) -> Result<(ei::Context, Connection, EiConvertEventStream), CaptureError> {
    log::debug!("connect_to_eis");
    let fd = input_capture
        .connect_to_eis(session, Default::default())
        .await?;

    // create unix stream from fd
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;

    // create ei context
    let context = ei::Context::new(stream)?;
    let (conn, event_stream) = context
        .handshake_tokio("org.luminusos.DeskUnion", ContextType::Receiver)
        .await?;

    Ok((context, conn, event_stream))
}

async fn libei_event_handler(
    mut ei_event_stream: EiConvertEventStream,
    context: ei::Context,
    event_tx: Sender<(Position, CaptureEvent)>,
    release_session: Arc<Notify>,
    current_pos: Rc<Cell<Option<Position>>>,
) -> Result<(), CaptureError> {
    loop {
        let ei_event = ei_event_stream
            .next()
            .await
            .ok_or(CaptureError::EndOfStream)??;
        log::trace!("from ei: {ei_event:?}");
        let client = current_pos.get();
        handle_ei_event(ei_event, client, &context, &event_tx, &release_session).await?;
    }
}

impl LibeiInputCapture {
    pub async fn new(
        clipboard_enabled: bool,
    ) -> std::result::Result<Self, LibeiCaptureCreationError> {
        let input_capture = Box::pin(InputCapture::new().await?);
        let input_capture_ptr = input_capture.as_ref().get_ref() as *const InputCapture;
        // SAFETY: the pointer targets the pinned box held in `input_capture`, which is
        // alive and not moved for the duration of this call.
        let first_session =
            Some(create_session(unsafe { &*input_capture_ptr }, clipboard_enabled).await?);

        let (event_tx, event_rx) = mpsc::channel(1);
        let (clipboard_event_tx, clipboard_event_rx) = mpsc::channel(1);
        let (notify_capture, notify_rx) = mpsc::channel(1);
        let (clipboard_tx, clipboard_rx) = mpsc::channel(4);
        let notify_release = Arc::new(Notify::new());

        let cancellation_token = CancellationToken::new();

        let capture = do_capture(
            input_capture_ptr,
            notify_rx,
            notify_release.clone(),
            first_session,
            event_tx,
            ClipboardCapture {
                commands: clipboard_rx,
                events: clipboard_event_tx,
                requested: clipboard_enabled,
                enabled: clipboard_enabled,
            },
            cancellation_token.clone(),
        );
        let capture_task = tokio::task::spawn_local(capture);

        let producer = Self {
            input_capture,
            event_rx,
            clipboard_event_rx: Some(clipboard_event_rx),
            capture_task,
            notify_capture,
            notify_release,
            clipboard_tx,
            cancellation_token,
            terminated: false,
        };

        Ok(producer)
    }
}

async fn do_capture(
    input_capture: *const InputCapture,
    mut capture_event: Receiver<LibeiNotifyEvent>,
    notify_release: Arc<Notify>,
    mut session: Option<CaptureSessionSetup>,
    event_tx: Sender<(Position, CaptureEvent)>,
    mut clipboard: ClipboardCapture,
    cancellation_token: CancellationToken,
) -> Result<(), CaptureError> {
    // SAFETY: the pointer targets the pinned box in `LibeiInputCapture::input_capture`.
    // This task is awaited in `terminate` or aborted in `Drop` before that box is freed.
    let input_capture = unsafe { &*input_capture };
    let mut active_clients: Vec<Position> = vec![];
    let mut next_barrier_id = NonZeroU32::new(1).expect("id must be non-zero");

    let mut zones_changed = input_capture.receive_zones_changed().await?;

    loop {
        // do capture session
        let cancel_session = CancellationToken::new();
        let cancel_update = CancellationToken::new();

        let mut capture_event_occured: Option<LibeiNotifyEvent> = None;
        let mut zones_have_changed = false;

        // kill session if clients need to be updated
        let handle_session_update_request = async {
            tokio::select! {
                _ = cancellation_token.cancelled() => {
                    log::debug!("cancelled")
                }, /* exit requested */
                _ = cancel_update.cancelled() => {
                    log::debug!("update task cancelled");
                }, /* session exited */
                _ = zones_changed.next() => {
                    log::debug!("zones changed!");
                    zones_have_changed = true
                }, /* zones have changed */
                e = capture_event.recv() => if let Some(e) = e { /* clients changed */
                    log::debug!("capture event: {e:?}");
                    capture_event_occured.replace(e);
                },
            }
            // kill session (might already be dead!)
            log::debug!("=> cancelling session");
            cancel_session.cancel();
        };

        if !active_clients.is_empty() {
            // create session
            let setup = match session.take() {
                Some(setup) => setup,
                None => create_session(input_capture, clipboard.requested).await?,
            };
            clipboard.enabled = setup.clipboard_enabled;
            let mut session = setup.session;

            let mut events = CaptureSessionEvents {
                input: &event_tx,
                clipboard: &mut clipboard,
            };
            let capture_session = do_capture_session(
                input_capture,
                &mut session,
                &mut events,
                &active_clients,
                &mut next_barrier_id,
                &notify_release,
                (cancel_session.clone(), cancel_update.clone()),
            );

            let (capture_result, ()) = tokio::join!(capture_session, handle_session_update_request);
            log::debug!("capture session + session_update task done!");

            // disable capture
            log::debug!("disabling input capture");
            if let Err(e) = input_capture.disable(&session, Default::default()).await {
                log::warn!("input_capture.disable(&session) {e}");
            }
            if let Err(e) = session.close().await {
                log::warn!("session.close(): {e}");
            }

            // propagate error from capture session
            capture_result?;
        } else {
            handle_session_update_request.await;
        }

        // update clients if requested
        if let Some(event) = capture_event_occured.take() {
            match event {
                LibeiNotifyEvent::Create(p) => active_clients.push(p),
                LibeiNotifyEvent::Destroy(p) => active_clients.retain(|&pos| pos != p),
            }
        }

        // break
        if cancellation_token.is_cancelled() {
            break Ok(());
        }
    }
}

async fn do_capture_session(
    input_capture: &InputCapture,
    session: &mut Session<InputCapture>,
    events: &mut CaptureSessionEvents<'_>,
    active_clients: &[Position],
    next_barrier_id: &mut NonZeroU32,
    notify_release: &Notify,
    cancel: (CancellationToken, CancellationToken),
) -> Result<(), CaptureError> {
    let (cancel_session, cancel_update) = cancel;
    let event_tx = events.input;
    let clipboard_enabled = events.clipboard.enabled;
    let clipboard_rx = &mut events.clipboard.commands;
    // current client
    let current_pos = Rc::new(Cell::new(None));

    // connect to eis server
    let (context, _conn, ei_event_stream) = connect_to_eis(input_capture, session).await?;

    // set barriers
    let (barriers, pos_for_barrier_id) =
        update_barriers(input_capture, session, active_clients, next_barrier_id).await?;

    log::debug!("enabling session");
    input_capture.enable(session, Default::default()).await?;

    let clipboard = if clipboard_enabled {
        match Clipboard::new().await {
            Ok(clipboard) => Some(Arc::new(clipboard)),
            Err(error) => {
                log::warn!("portal clipboard is unavailable; continuing input capture: {error}");
                None
            }
        }
    } else {
        None
    };

    // cancellation token to release session
    let release_session = Arc::new(Notify::new());
    let clipboard_cancellation = CancellationToken::new();

    // async event task
    let cancel_ei_handler = CancellationToken::new();
    let event_chan = (*event_tx).clone();
    let pos = current_pos.clone();
    let cancel_session_clone = cancel_session.clone();
    let release_session_clone = release_session.clone();
    let cancel_ei_handler_clone = cancel_ei_handler.clone();
    let ei_task = async move {
        tokio::select! {
            r = libei_event_handler(
                ei_event_stream,
                context,
                event_chan,
                release_session_clone,
                pos,
            ) => {
                log::debug!("libei exited: {r:?} cancelling session task");
                cancel_session_clone.cancel();
            }
            _ = cancel_ei_handler_clone.cancelled() => {},
        }
        Ok::<(), CaptureError>(())
    };

    let capture_session_task = async {
        // receiver for activation tokens
        let mut activated = input_capture.receive_activated().await?;
        let mut owner_changed = match clipboard.as_ref() {
            Some(clipboard) => match clipboard
                .receive_selection_owner_changed::<InputCapture>()
                .await
            {
                Ok(stream) => Some(Box::pin(stream)),
                Err(error) => {
                    log::warn!("portal clipboard owner notifications unavailable: {error}");
                    None
                }
            },
            None => None,
        };
        let mut selection_transfer = match clipboard.as_ref() {
            Some(clipboard) => match clipboard.receive_selection_transfer::<InputCapture>().await {
                Ok(stream) => Some(Box::pin(stream)),
                Err(error) => {
                    log::warn!("portal clipboard transfer notifications unavailable: {error}");
                    None
                }
            },
            None => None,
        };
        let mut clipboard_active = owner_changed.is_some() && selection_transfer.is_some();
        log::info!("clipboard: portal sync active={clipboard_active}");
        let remote_text = Rc::new(RefCell::new(None::<String>));
        let local_text = Rc::new(RefCell::new(None::<String>));
        let clipboard_revision = Rc::new(Cell::new(0u64));
        let local_read_pending =
            Rc::new(RefCell::new(None::<(Session<InputCapture>, String, u64)>));
        let local_read_notify = Arc::new(Notify::new());
        let transfer_slots = Arc::new(Semaphore::new(4));
        let rejection_slots = Arc::new(Semaphore::new(4));
        if clipboard_active && let Some(clipboard) = clipboard.clone() {
            let pending = local_read_pending.clone();
            let notify = local_read_notify.clone();
            let local_text = local_text.clone();
            let clipboard_revision = clipboard_revision.clone();
            let current_pos = current_pos.clone();
            let clipboard_event_tx = events.clipboard.events.clone();
            let cancellation = clipboard_cancellation.child_token();
            tokio::task::spawn_local(async move {
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => break,
                        _ = notify.notified() => {},
                    }
                    loop {
                        let request = pending.borrow_mut().take();
                        let Some((owner_session, mime_type, revision)) = request else {
                            break;
                        };
                        let Some(text) =
                            read_portal_text(&clipboard, &owner_session, &mime_type, &cancellation)
                                .await
                        else {
                            continue;
                        };
                        if clipboard_revision.get() != revision {
                            continue;
                        }
                        log::info!("clipboard: read {} bytes from the portal", text.len());
                        *local_text.borrow_mut() = Some(text.clone());
                        if let Some(pos) = current_pos.get() {
                            tokio::select! {
                                _ = cancellation.cancelled() => break,
                                result = clipboard_event_tx.send((pos, text)) => {
                                    if result.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
        let set_selection_worker = async {
            loop {
                let Some(ClipboardCommand::SetText(text)) = clipboard_rx.recv().await else {
                    return;
                };
                if text.len() > MAX_CLIPBOARD_TEXT_BYTES || text.contains('\0') {
                    continue;
                }
                let _ = local_text.borrow_mut().take();
                let _ = local_read_pending.borrow_mut().take();
                clipboard_revision.set(clipboard_revision.get().wrapping_add(1));
                *remote_text.borrow_mut() = Some(text);
                if let Some(clipboard) = clipboard.as_ref() {
                    let options = SetSelectionOptions::default()
                        .set_mime_types(&["text/plain;charset=utf-8", "text/plain"]);
                    let result = tokio::select! {
                        _ = clipboard_cancellation.cancelled() => return,
                        result = clipboard.set_selection(session, options) => result,
                    };
                    if let Err(error) = result {
                        log::warn!("failed to publish remote clipboard text: {error}");
                    }
                }
            }
        };
        tokio::pin!(set_selection_worker);
        let mut ei_devices_changed = false;
        'session: loop {
            tokio::select! {
                changed = async {
                    match owner_changed.as_mut() {
                        Some(stream) => stream.next().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some((owner_session, details)) = changed {
                        let matching_session = format!("{owner_session:?}") == format!("{session:?}");
                        if clipboard_active && matching_session {
                            log::info!(
                                "clipboard: portal owner changed (own={:?}, mime types: {:?})",
                                details.session_is_owner(),
                                details.mime_types()
                            );
                            let revision = clipboard_revision.get().wrapping_add(1);
                            clipboard_revision.set(revision);
                            let _ = local_text.borrow_mut().take();
                            if details.session_is_owner() != Some(true)
                                && let Some(mime_type) = select_text_mime(details.mime_types()) {
                                    *local_read_pending.borrow_mut() = Some((
                                        owner_session,
                                        mime_type.to_owned(),
                                        revision,
                                    ));
                                    local_read_notify.notify_one();
                                }
                        }
                    } else if clipboard_active {
                        log::warn!("clipboard owner stream closed; disabling clipboard sync");
                        clipboard_active = false;
                        owner_changed = None;
                        selection_transfer = None;
                        local_text.borrow_mut().take();
                        let _ = local_read_pending.borrow_mut().take();
                        clipboard_cancellation.cancel();
                    }
                }
                transfer = async {
                    match selection_transfer.as_mut() {
                        Some(stream) => stream.next().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some((transfer_session, mime_type, serial)) = transfer {
                        let matching_session = format!("{transfer_session:?}") == format!("{session:?}");
                        if clipboard_active && matching_session {
                            let Ok(permit) = transfer_slots.clone().try_acquire_owned() else {
                                match (
                                    clipboard.as_ref().cloned(),
                                    rejection_slots.clone().try_acquire_owned(),
                                ) { (Some(clipboard), Ok(permit)) => {
                                    let cancellation = clipboard_cancellation.child_token();
                                    tokio::task::spawn_local(async move {
                                        let _permit = permit;
                                        let result = tokio::select! {
                                            _ = cancellation.cancelled() => return,
                                            result = tokio::time::timeout(
                                                std::time::Duration::from_secs(1),
                                                clipboard.selection_write_done(
                                                    &transfer_session,
                                                    serial,
                                                    false,
                                                ),
                                            ) => result,
                                        };
                                        if let Ok(Err(error)) = result {
                                            log::debug!(
                                                "portal clipboard rejection completion failed: {error}"
                                            );
                                        }
                                    });
                                } _ => {
                                    log::warn!(
                                        "dropping overloaded portal clipboard request without blocking input capture"
                                    );
                                }}
                                continue;
                            };
                            log::info!("clipboard: paste requested as {mime_type}");
                            let supported = matches!(mime_type.as_str(), "text/plain" | "text/plain;charset=utf-8" | "UTF8_STRING");
                            let text = remote_text.borrow().clone().filter(|_| supported);
                            let clipboard = clipboard.as_ref().expect("clipboard active").clone();
                            let cancellation = clipboard_cancellation.child_token();
                            tokio::task::spawn_local(async move {
                                let _permit = permit;
                                if cancellation.is_cancelled() {
                                    return;
                                }
                                let result = if let Some(text) = text {
                                    write_portal_text(
                                        &clipboard,
                                        &transfer_session,
                                        serial,
                                        text.as_bytes(),
                                        &cancellation,
                                    )
                                    .await
                                } else {
                                    false
                                };
                                let completion = tokio::select! {
                                    _ = cancellation.cancelled() => return,
                                    result = clipboard.selection_write_done(&transfer_session, serial, result) => result,
                                };
                                if let Err(error) = completion {
                                    log::warn!("portal clipboard completion failed: {error}");
                                }
                            });
                        }
                    } else if clipboard_active {
                        log::warn!("clipboard transfer stream closed; disabling clipboard sync");
                        clipboard_active = false;
                        owner_changed = None;
                        selection_transfer = None;
                        local_text.borrow_mut().take();
                        let _ = local_read_pending.borrow_mut().take();
                        clipboard_cancellation.cancel();
                    }
                }
                _ = &mut set_selection_worker, if clipboard_active => {
                    clipboard_active = false;
                    log::warn!("clipboard selection worker ended; disabling clipboard sync");
                }
                activated = activated.next() => {
                    let activated = activated.ok_or(CaptureError::ActivationClosed)?;
                    log::debug!("activated: {activated:?}");

                    // get barrier id from activation
                    let barrier_id = match activated.barrier_id() {
                        Some(ActivatedBarrier::Barrier(id)) => id,
                        // workaround for KDE plasma not reporting barrier ids
                        Some(ActivatedBarrier::UnknownBarrier) | None => find_corresponding_client(&barriers, activated.cursor_position().expect("no cursor position reported by compositor")),
                    };

                    // find client corresponding to barrier
                    let pos = match pos_for_barrier_id.get(&barrier_id) {
                        Some(id) => *id,
                        None => {
                            log::warn!("INVALID BARRIER ID: Id {barrier_id} does not exist!");
                            let id = find_corresponding_client(&barriers, activated.cursor_position().expect("no cursor position reported by compositor"));

                            *pos_for_barrier_id.get(&id).expect("invalid barrier id")
                        },
                    };
                    current_pos.replace(Some(pos));

                    // client entered => send event
                    event_tx.send((pos, CaptureEvent::Begin)).await.expect("no channel");
                    if let Some(text) = local_text.borrow().clone() {
                        let _ = events.clipboard.events.try_send((pos, text));
                    }

                    /* the worker is polled here as well: text copied on the
                     * controlled computer must reach the clipboard while it is
                     * still in control, not only after the cursor came back */
                    loop {
                        tokio::select! {
                            _ = notify_release.notified() => { /* capture release */
                                log::debug!("release session requested");
                                break;
                            },
                            _ = release_session.notified() => { /* release session */
                                log::debug!("ei devices changed");
                                ei_devices_changed = true;
                                break;
                            },
                            _ = cancel_session.cancelled() => { /* kill session notify */
                                log::debug!("session cancel requested");
                                break 'session;
                            },
                            _ = &mut set_selection_worker, if clipboard_active => {
                                clipboard_active = false;
                                log::warn!("clipboard selection worker ended; disabling clipboard sync");
                            },
                        }
                    }

                    release_capture(input_capture, session, activated, pos).await?;

                }
                _ = notify_release.notified() => { /* capture release -> we are not capturing anyway, so ignore */
                    log::debug!("release session requested");
                },
                _ = release_session.notified() => { /* release session */
                    log::debug!("ei devices changed");
                    ei_devices_changed = true;
                },
                _ = cancel_session.cancelled() => { /* kill session notify */
                    log::debug!("session cancel requested");
                    break
                },
            }
            if ei_devices_changed {
                /* for whatever reason, GNOME seems to kill the session
                 * as soon as devices are added or removed, so we need
                 * to cancel */
                break;
            }
        }
        // cancel libei task
        log::debug!("session exited: killing libei task");
        cancel_ei_handler.cancel();
        Ok::<(), CaptureError>(())
    };

    let (a, b) = tokio::join!(ei_task, capture_session_task);

    clipboard_cancellation.cancel();
    cancel_update.cancel();

    log::debug!("both session and ei task finished!");
    a?;
    b?;

    Ok(())
}

async fn release_capture(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
    activated: Activated,
    current_pos: Position,
) -> Result<(), CaptureError> {
    if let Some(activation_id) = activated.activation_id() {
        log::debug!("releasing input capture {activation_id}");
    }
    let (x, y) = activated
        .cursor_position()
        .expect("compositor did not report cursor position!");
    log::debug!("client entered @ ({x}, {y})");
    let (dx, dy) = match current_pos {
        // offset cursor position to not enter again immediately
        Position::Left => (1., 0.),
        Position::Right => (-1., 0.),
        Position::Top => (0., 1.),
        Position::Bottom => (0., -1.),
    };
    // release 1px to the right of the entered zone
    let cursor_position = (x as f64 + dx, y as f64 + dy);
    let release_options = ReleaseOptions::default()
        .set_activation_id(activated.activation_id())
        .set_cursor_position(Some(cursor_position));
    input_capture.release(session, release_options).await?;
    Ok(())
}

fn find_corresponding_client(barriers: &[ICBarrier], pos: (f32, f32)) -> BarrierID {
    barriers
        .iter()
        .copied()
        .min_by_key(|b| {
            let (x1, y1, x2, y2) = b.position;
            let (x1, y1, x2, y2) = (x1 as f32, y1 as f32, x2 as f32, y2 as f32);
            distance_to_line(((x1, y1), (x2, y2)), pos) as i32
        })
        .expect("could not find barrier corresponding to client")
        .barrier_id
}

fn select_text_mime(mime_types: &[String]) -> Option<&'static str> {
    ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
        .into_iter()
        .find(|mime_type| mime_types.iter().any(|advertised| advertised == mime_type))
}

async fn read_portal_text(
    clipboard: &Clipboard,
    session: &Session<InputCapture>,
    mime_type: &str,
    cancellation: &CancellationToken,
) -> Option<String> {
    let fd = tokio::select! {
        _ = cancellation.cancelled() => return None,
        result = clipboard.selection_read(session, mime_type) => match result {
            Ok(fd) => fd,
            Err(error) => {
                log::warn!("portal clipboard read failed: {error}");
                return None;
            }
        },
    };
    read_text_from_fd(std::os::fd::OwnedFd::from(fd), cancellation).await
}

/* mutter hands out the read end of the pipe in non-blocking mode and fills it
 * only after the owning application answered, so a plain blocking read fails
 * with EAGAIN and the text is lost; the pipe has to be driven by the reactor */
async fn read_text_from_fd(
    fd: std::os::fd::OwnedFd,
    cancellation: &CancellationToken,
) -> Option<String> {
    let pipe = match tokio::net::unix::pipe::Receiver::from_owned_fd(fd) {
        Ok(pipe) => pipe,
        Err(error) => {
            log::warn!("portal clipboard stream is not a readable pipe: {error}");
            return None;
        }
    };
    let mut pipe = pipe.take((MAX_CLIPBOARD_TEXT_BYTES + 2) as u64);
    let mut bytes = Vec::new();
    let result = tokio::select! {
        _ = cancellation.cancelled() => return None,
        result = pipe.read_to_end(&mut bytes) => result,
    };
    if let Err(error) = result {
        log::warn!("portal clipboard stream read failed: {error}");
        return None;
    }
    if bytes.len() > MAX_CLIPBOARD_TEXT_BYTES + 1 {
        log::warn!("ignoring oversized portal clipboard text");
        return None;
    }
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.len() > MAX_CLIPBOARD_TEXT_BYTES {
        log::warn!("ignoring oversized portal clipboard text");
        return None;
    }
    if bytes.contains(&0) {
        log::debug!("ignoring portal clipboard text with embedded NUL");
        return None;
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

async fn write_portal_text(
    clipboard: &Clipboard,
    session: &Session<InputCapture>,
    serial: u32,
    text: &[u8],
    cancellation: &CancellationToken,
) -> bool {
    let fd = tokio::select! {
        _ = cancellation.cancelled() => return false,
        result = clipboard.selection_write(session, serial) => match result {
            Ok(fd) => fd,
            Err(error) => {
                log::warn!("portal clipboard write failed: {error}");
                return false;
            }
        },
    };
    write_text_to_fd(std::os::fd::OwnedFd::from(fd), text, cancellation).await
}

/* the pipe is closed before returning so the reader sees EOF before the
 * portal is told the transfer is done */
async fn write_text_to_fd(
    fd: std::os::fd::OwnedFd,
    text: &[u8],
    cancellation: &CancellationToken,
) -> bool {
    let mut pipe = match tokio::net::unix::pipe::Sender::from_owned_fd(fd) {
        Ok(pipe) => pipe,
        Err(error) => {
            log::warn!("portal clipboard stream is not a writable pipe: {error}");
            return false;
        }
    };
    let written = tokio::select! {
        _ = cancellation.cancelled() => return false,
        result = pipe.write_all(text) => result,
    };
    if let Err(error) = &written {
        log::warn!("portal clipboard stream write failed: {error}");
    }
    written.is_ok()
}

fn distance_to_line(line: ((f32, f32), (f32, f32)), p: (f32, f32)) -> f32 {
    let ((x1, y1), (x2, y2)) = line;
    let (x0, y0) = p;
    /*
     * we use the fact that for the triangle spanned by the line and p,
     * the height of the triangle is the desired distance and can be calculated by
     * h = 2A / b with b being the line_length and
     */
    let double_triangle_area = ((y2 - y1) * x0 - (x2 - x1) * y0 + x2 * y1 - y2 * x1).abs();
    let line_length = ((y2 - y1).powf(2.0) + (x2 - x1).powf(2.0)).sqrt();
    let distance = double_triangle_area / line_length;
    log::debug!("distance to line({line:?}, {p:?}) = {distance}");
    distance
}

async fn handle_ei_event(
    ei_event: EiEvent,
    current_client: Option<Position>,
    context: &ei::Context,
    event_tx: &Sender<(Position, CaptureEvent)>,
    release_session: &Notify,
) -> Result<(), CaptureError> {
    let all_capabilities = DeviceCapability::Pointer
        | DeviceCapability::PointerAbsolute
        | DeviceCapability::Keyboard
        | DeviceCapability::Touch
        | DeviceCapability::Scroll
        | DeviceCapability::Button;
    match ei_event {
        EiEvent::SeatAdded(s) => {
            s.seat.bind_capabilities(all_capabilities);
            context.flush().map_err(|e| io::Error::new(e.kind(), e))?;
        }
        EiEvent::SeatRemoved(_) => {
            log::debug!("releasing session: {ei_event:?}");
            release_session.notify_waiters();
        }
        /* EiEvent::DeviceAdded(_) | */
        EiEvent::DeviceRemoved(_) => {
            if restart_session_on_device_change() {
                log::debug!("releasing session: {ei_event:?}");
                release_session.notify_waiters();
            } else {
                log::debug!("ignoring device change: {ei_event:?}");
            }
        }
        EiEvent::DevicePaused(_) | EiEvent::DeviceResumed(_) => {}
        EiEvent::DeviceStartEmulating(_) => log::debug!("START EMULATING"),
        EiEvent::DeviceStopEmulating(_) => log::debug!("STOP EMULATING"),
        EiEvent::Disconnected(d) => {
            return Err(CaptureError::Disconnected(format!("{:?}", d.reason)));
        }
        _ => {
            if let Some(pos) = current_client {
                for event in Event::from_ei_event(ei_event) {
                    event_tx
                        .send((pos, CaptureEvent::Input(event)))
                        .await
                        .expect("no channel");
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
impl DeskunionInputCapture for LibeiInputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        let _ = self
            .notify_capture
            .send(LibeiNotifyEvent::Create(pos))
            .await;
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        let _ = self
            .notify_capture
            .send(LibeiNotifyEvent::Destroy(pos))
            .await;
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        self.notify_release.notify_waiters();
        Ok(())
    }

    fn take_clipboard_events(&mut self) -> Option<Receiver<(Position, String)>> {
        self.clipboard_event_rx.take()
    }

    fn set_clipboard_text(&mut self, text: String) -> Result<(), CaptureError> {
        if text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
            match self.clipboard_tx.try_send(ClipboardCommand::SetText(text)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    log::warn!("dropping clipboard update: portal queue full");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(CaptureError::EndOfStream);
                }
            }
        }
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.cancellation_token.cancel();
        let task = &mut self.capture_task;
        log::debug!("waiting for capture to terminate...");
        let res = if !task.is_finished() {
            task.await.expect("libei task panic")
        } else {
            Ok(())
        };
        self.terminated = true;
        log::debug!("done!");
        res
    }
}

impl Drop for LibeiInputCapture {
    fn drop(&mut self) {
        if !self.terminated {
            // The capture task holds a raw pointer into `input_capture`; abort it
            // before the box is freed. Panicking here would unwind with the task
            // still alive (or abort the process), so only log.
            self.capture_task.abort();
            log::error!("LibeiInputCapture dropped without being terminated!");
        }
    }
}

impl Stream for LibeiInputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        match self.capture_task.poll_unpin(cx) {
            Poll::Ready(r) => match r.expect("failed to join") {
                Ok(()) => Poll::Ready(None),
                Err(e) => Poll::Ready(Some(Err(e))),
            },
            Poll::Pending => self.event_rx.poll_recv(cx).map(|e| e.map(Result::Ok)),
        }
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::{clipboard_available, select_text_mime, supports_create_session2};

    #[test]
    fn selects_only_supported_plain_text_formats() {
        assert_eq!(select_text_mime(&["image/png".into()]), None);
        assert_eq!(
            select_text_mime(&["image/png".into(), "text/plain".into()]),
            Some("text/plain")
        );
    }

    #[test]
    fn create_session2_is_used_only_for_portal_v2_or_newer() {
        assert!(!supports_create_session2(1));
        assert!(supports_create_session2(2));
        assert!(supports_create_session2(3));
    }

    #[test]
    fn clipboard_streams_require_config_opt_in_and_start_grant() {
        assert!(!clipboard_available(false, true));
        assert!(!clipboard_available(true, false));
        assert!(clipboard_available(true, true));
    }
}

#[cfg(test)]
mod session_restart_tests {
    use super::restart_policy;

    #[test]
    fn gnome_restarts_the_session_by_default() {
        assert!(restart_policy(None, Some("GNOME")));
        assert!(restart_policy(None, Some("ubuntu:GNOME")));
        assert!(restart_policy(None, Some("ubuntu:gnome")));
    }

    #[test]
    fn other_desktops_keep_the_session() {
        assert!(!restart_policy(None, Some("KDE")));
        assert!(!restart_policy(None, Some("Hyprland")));
        assert!(!restart_policy(None, Some("GNOME-Classic-Extras")));
        assert!(!restart_policy(None, None));
    }

    #[test]
    fn override_wins_over_the_desktop() {
        assert!(restart_policy(Some("1"), Some("KDE")));
        assert!(!restart_policy(Some("0"), Some("GNOME")));
        assert!(restart_policy(Some("unexpected"), Some("GNOME")));
    }
}

#[cfg(test)]
mod portal_pipe_tests {
    use super::{read_text_from_fd, write_text_to_fd};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn reads_text_written_after_the_read_started() {
        let (mut sender, receiver) = tokio::net::unix::pipe::pipe().expect("pipe");
        let fd = receiver.into_nonblocking_fd().expect("fd");
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            sender
                .write_all("olá, mundo".as_bytes())
                .await
                .expect("write");
        });
        let text = read_text_from_fd(fd, &CancellationToken::new()).await;
        writer.await.expect("writer");
        assert_eq!(text.as_deref(), Some("olá, mundo"));
    }

    #[tokio::test]
    async fn read_strips_one_trailing_nul() {
        let (mut sender, receiver) = tokio::net::unix::pipe::pipe().expect("pipe");
        let fd = receiver.into_nonblocking_fd().expect("fd");
        sender.write_all(b"texto\0").await.expect("write");
        drop(sender);
        let text = read_text_from_fd(fd, &CancellationToken::new()).await;
        assert_eq!(text.as_deref(), Some("texto"));
    }

    #[tokio::test]
    async fn read_rejects_embedded_nul_and_invalid_utf8() {
        for payload in [&b"a\0b"[..], &[0xff, 0xfe][..]] {
            let (mut sender, receiver) = tokio::net::unix::pipe::pipe().expect("pipe");
            let fd = receiver.into_nonblocking_fd().expect("fd");
            sender.write_all(payload).await.expect("write");
            drop(sender);
            assert_eq!(read_text_from_fd(fd, &CancellationToken::new()).await, None);
        }
    }

    #[tokio::test]
    async fn write_delivers_text_and_closes_the_pipe() {
        let (sender, receiver) = tokio::net::unix::pipe::pipe().expect("pipe");
        let fd = sender.into_nonblocking_fd().expect("fd");
        let reader = tokio::spawn(async move {
            let fd = receiver.into_nonblocking_fd().expect("fd");
            read_text_from_fd(fd, &CancellationToken::new()).await
        });
        assert!(write_text_to_fd(fd, "copiado".as_bytes(), &CancellationToken::new()).await);
        assert_eq!(reader.await.expect("reader").as_deref(), Some("copiado"));
    }

    #[tokio::test]
    async fn cancelled_read_returns_nothing() {
        let (_sender, receiver) = tokio::net::unix::pipe::pipe().expect("pipe");
        let fd = receiver.into_nonblocking_fd().expect("fd");
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert_eq!(read_text_from_fd(fd, &cancellation).await, None);
    }

    #[test]
    fn outer_edge_barriers_clip_shared_edges() {
        use super::{Position, Rect, outer_edge_barriers};
        let single: Rect = (0, 0, 1920, 1080);
        assert_eq!(
            outer_edge_barriers(single, &[], Position::Left),
            vec![(0, 0, 0, 1079)]
        );
        assert_eq!(
            outer_edge_barriers(single, &[], Position::Right),
            vec![(1920, 0, 1920, 1079)]
        );

        let left = (0, 0, 1920, 1080);
        let right = (1920, 0, 1920, 1080);
        assert_eq!(outer_edge_barriers(left, &[right], Position::Right), vec![]);
        assert_eq!(outer_edge_barriers(right, &[left], Position::Left), vec![]);

        let edp = (1920, 0, 1920, 1080);
        let hdmi = (-1920, -1408, 3840, 2160);
        assert_eq!(
            outer_edge_barriers(hdmi, &[edp], Position::Right),
            vec![(1920, -1408, 1920, -1)]
        );

        let tall = (0, 0, 1000, 3000);
        let small = (1000, 1000, 500, 500);
        assert_eq!(
            outer_edge_barriers(tall, &[small], Position::Right),
            vec![(1000, 0, 1000, 999), (1000, 1500, 1000, 2999)]
        );
    }
}
