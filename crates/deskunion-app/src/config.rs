use crate::capture_test::TestCaptureArgs;
use crate::emulation_test::TestEmulationArgs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env::{self, VarError};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use deskunion_cli::CliArgs;
use deskunion_ipc::{DEFAULT_PORT, OperationMode, Position};

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

#[cfg(feature = "shadow")]
use shadow_rs::shadow;

#[cfg(feature = "shadow")]
shadow!(build);

#[cfg(not(feature = "shadow"))]
pub mod build {
    pub const SHORT_COMMIT: &str = env!("CARGO_PKG_VERSION");
    pub const CLAP_LONG_VERSION: &str = env!("CARGO_PKG_VERSION");
}

/// Local build's 8-byte ASCII short commit hash, suitable for use
/// in [`deskunion_proto::ProtoEvent::Hello`]. Pads with `'?'` if
/// shadow_rs returns an unexpected length so the field is always
/// well-formed on the wire.
pub fn local_commit() -> [u8; 8] {
    let bytes = build::SHORT_COMMIT.as_bytes();
    let mut out = [b'?'; 8];
    let n = bytes.len().min(8);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

const CONFIG_FILE_NAME: &str = "config.toml";
const CERT_FILE_NAME: &str = "deskunion.pem";

fn default_path() -> Result<PathBuf, VarError> {
    #[cfg(all(unix, not(target_os = "android")))]
    let default_path = {
        let xdg_config_home =
            env::var("XDG_CONFIG_HOME").unwrap_or(format!("{}/.config", env::var("HOME")?));
        format!("{xdg_config_home}/deskunion/")
    };

    #[cfg(target_os = "android")]
    let default_path = {
        let base = env::var("XDG_CONFIG_HOME")
            .or_else(|_| env::var("XDG_DATA_HOME"))
            .or_else(|_| env::var("HOME").map(|h| format!("{h}/.config")))
            .or_else(|_| env::var("TMPDIR"))
            .unwrap_or_else(|_| "/data/local/tmp".to_string());
        format!("{base}/deskunion/")
    };

    #[cfg(not(unix))]
    let default_path = {
        let app_data =
            env::var("LOCALAPPDATA").unwrap_or(format!("{}/.config", env::var("USERPROFILE")?));
        format!("{app_data}\\deskunion\\")
    };
    Ok(PathBuf::from(default_path))
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct ConfigToml {
    operation_mode: Option<OperationMode>,
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    cert_path: Option<PathBuf>,
    clients: Option<Vec<TomlClient>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    audio: Option<AudioConfigToml>,
    /// `[clipboard] enabled = false` opts out of bidirectional plain-text sync.
    clipboard: Option<ClipboardConfigToml>,
    /// server this device dials in client mode (emulation side
    /// connects out to the capture side)
    server_hostname: Option<String>,
    server_ips: Option<Vec<IpAddr>>,
    server_port: Option<u16>,
    /// the server's certificate fingerprint, pinned on the first connection
    server_fingerprint: Option<String>,
}

impl ConfigToml {
    fn server_pin(&self) -> Option<String> {
        let pin = self.server_fingerprint.as_deref()?;
        match deskunion_ipc::normalize_fingerprint(pin) {
            Ok(pin) => Some(pin),
            Err(e) => {
                // fail closed: no certificate matches it, so the user is asked
                // instead of the next server that answers being pinned
                log::warn!("the server_fingerprint `{pin}` is invalid ({e}); no server matches it");
                Some(pin.trim().to_owned())
            }
        }
    }

    /// A pin belongs to the endpoint it was learned from: another server
    /// has another certificate, so a new endpoint starts unpinned.
    fn set_server_endpoint(&mut self, endpoint: ServerEndpoint) {
        let hostname = endpoint.hostname;
        let mut ips = endpoint.ips;
        ips.sort();
        ips.dedup();
        let ips = (!ips.is_empty()).then_some(ips);
        let port = (endpoint.port != DEFAULT_PORT).then_some(endpoint.port);
        let same_host = match (&self.server_hostname, &hostname) {
            (Some(old), Some(new)) => old.eq_ignore_ascii_case(new),
            (old, new) => old == new,
        };
        let mut old_ips = self.server_ips.clone().unwrap_or_default();
        old_ips.sort();
        old_ips.dedup();
        let same_ips = old_ips == ips.clone().unwrap_or_default();
        if !(same_host && same_ips && self.server_port == port) {
            self.server_fingerprint = None;
        }
        self.server_hostname = hostname;
        self.server_ips = ips;
        self.server_port = port;
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
struct ClipboardConfigToml {
    /// bidirectional plain-text clipboard sync; disabled unless explicitly opted in
    enabled: Option<bool>,
}

/// `[audio]` section — see `deskunion/DESKUNION_AUDIO_PLAN.md` §5.3.
/// All fields `Option` with defaults, same convention as the rest of
/// `ConfigToml`, so old config files keep loading unchanged.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
struct AudioConfigToml {
    /// send this machine's audio to connected peers (emulation side)
    send: Option<bool>,
    /// play audio received from peers (capture side)
    receive: Option<bool>,
    bitrate: Option<u32>,
    buffer_ms: Option<u32>,
    /// `None` = system default
    capture_device: Option<String>,
    /// `None` = system default
    playback_device: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    /// display label (legacy: dial-out hostname — the server no longer
    /// dials, connections are incoming and paired by `fingerprint`)
    hostname: Option<String>,
    host_name: Option<String>,
    /// legacy dial-out addresses; parsed for compatibility but unused
    ips: Option<Vec<IpAddr>>,
    /// legacy dial-out port; parsed for compatibility but unused
    port: Option<u16>,
    position: Option<Position>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    /// sha256 certificate fingerprint of the paired device
    fingerprint: Option<String>,
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }

    fn clipboard_enabled(&self) -> bool {
        self.clipboard
            .as_ref()
            .and_then(|clipboard| clipboard.enabled)
            .unwrap_or(true)
    }
}

#[derive(Parser, Debug)]
#[command(
    author,
    version = build::CLAP_LONG_VERSION,
    about = "Software KVM Switch / mouse & keyboard sharing software for Local Area Networks",
    long_about = None
)]
struct Args {
    /// the listen port for deskunion
    #[arg(short, long)]
    port: Option<u16>,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// subcommands
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// test input emulation
    TestEmulation(TestEmulationArgs),
    /// test input capture
    TestCapture(TestCaptureArgs),
    /// Deskunion commandline interface
    Cli(CliArgs),
    /// run in daemon mode
    Daemon,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum CaptureBackend {
    #[cfg(libei_capture)]
    #[serde(rename = "input-capture-portal")]
    InputCapturePortal,
    #[cfg(layer_shell_capture)]
    #[serde(rename = "layer-shell")]
    LayerShell,
    #[cfg(x11_capture)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11_capture)]
            CaptureBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            CaptureBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => write!(f, "MacOS"),
            CaptureBackend::Dummy => write!(f, "dummy"),
        }
    }
}

impl From<CaptureBackend> for input_capture::Backend {
    fn from(backend: CaptureBackend) -> Self {
        match backend {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => Self::InputCapturePortal,
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => Self::LayerShell,
            #[cfg(x11_capture)]
            CaptureBackend::X11 => Self::X11,
            #[cfg(windows)]
            CaptureBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => Self::MacOs,
            CaptureBackend::Dummy => Self::Dummy,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum EmulationBackend {
    #[cfg(wlroots_emulation)]
    #[serde(rename = "wlroots")]
    Wlroots,
    #[cfg(libei_emulation)]
    #[serde(rename = "libei")]
    Libei,
    #[cfg(rdp_emulation)]
    #[serde(rename = "xdp")]
    Xdp,
    #[cfg(x11_emulation)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl From<EmulationBackend> for input_emulation::Backend {
    fn from(backend: EmulationBackend) -> Self {
        match backend {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => Self::Wlroots,
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => Self::Libei,
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => Self::Xdp,
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => Self::X11,
            #[cfg(windows)]
            EmulationBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => Self::MacOs,
            EmulationBackend::Dummy => Self::Dummy,
        }
    }
}

impl Display for EmulationBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => write!(f, "libei"),
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            EmulationBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => write!(f, "macos"),
            EmulationBackend::Dummy => write!(f, "dummy"),
        }
    }
}

#[derive(Debug)]
pub struct Config {
    /// command line arguments
    args: Args,
    /// path to the certificate file used
    cert_path: PathBuf,
    /// path to the config file used
    config_path: PathBuf,
    /// path to config directory (parent of above)
    config_dir: PathBuf,
    /// the (optional) toml config and it's path
    config_toml: Option<ConfigToml>,
    // filesystem watcher
    watcher: notify::RecommendedWatcher,
    // channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub fingerprint: Option<String>,
}

/// the capture-side endpoint this device dials in client mode
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerEndpoint {
    pub hostname: Option<String>,
    pub ips: Vec<IpAddr>,
    pub port: u16,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        if toml.ips.as_ref().is_some_and(|ips| !ips.is_empty()) || toml.port.is_some() {
            log::warn!(
                "ignoring deprecated `ips`/`port` in [[clients]]: the server no longer \
                 dials out; devices connect in and are paired by `fingerprint`"
            );
        }
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        let fingerprint = toml.fingerprint;
        Self {
            ips,
            hostname,
            port,
            pos,
            active,
            enter_hook,
            fingerprint,
        }
    }
}

impl From<ConfigClient> for TomlClient {
    fn from(client: ConfigClient) -> Self {
        let hostname = client.hostname;
        let host_name = None;
        let mut ips = client.ips.into_iter().collect::<Vec<_>>();
        ips.sort();
        let ips = Some(ips);
        let port = if client.port == DEFAULT_PORT {
            None
        } else {
            Some(client.port)
        };
        let position = Some(client.pos);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let fingerprint = client.fingerprint;
        Self {
            hostname,
            host_name,
            ips,
            port,
            position,
            activate_on_startup,
            enter_hook,
            fingerprint,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Var(#[from] VarError),
    #[error(transparent)]
    Watcher(#[from] notify::Error),
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

const DEFAULT_AUDIO_BITRATE: u32 = 96_000;
const DEFAULT_AUDIO_BUFFER_MS: u32 = 80;

/// resolved (defaults-applied) audio settings — see
/// `deskunion/DESKUNION_AUDIO_PLAN.md` §5.3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSettings {
    pub send: bool,
    pub receive: bool,
    pub bitrate: u32,
    pub buffer_ms: u32,
    pub capture_device: Option<String>,
    pub playback_device: Option<String>,
}

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        let args = Args::parse();

        // --config <file> overrules default location
        let config_path = args
            .config
            .clone()
            .unwrap_or(default_path()?.join(CONFIG_FILE_NAME));
        let config_dir = config_path
            .parent()
            .expect("config directory")
            .to_path_buf();

        // Ensure the config directory exists and write a default config file
        // if none is present. Runs on every Config::new(), regardless of which
        // entry path (GUI main, spawned daemon, CLI, test commands) we're on,
        // so a fresh Mac never hits "No such file or directory" on config.toml
        // and notify::Watcher (which requires the dir to exist on macOS
        // FSEvents and some Linux backends) has a concrete path to watch.
        fs::create_dir_all(&config_dir)?;
        if !config_path.exists() {
            let default_toml = toml::to_string_pretty(&ConfigToml::default())
                .expect("default ConfigToml serialization cannot fail");
            fs::write(&config_path, default_toml)?;
        }

        let config_toml = match ConfigToml::new(&config_path) {
            Err(e) => {
                log::warn!("{config_path:?}: {e}");
                log::warn!("Continuing without config file ...");
                None
            }
            Ok(c) => Some(c),
        };

        // --cert-path <file> overrules default location
        let cert_path = args
            .cert_path
            .clone()
            .or(config_toml.as_ref().and_then(|c| c.cert_path.clone()))
            .unwrap_or(default_path()?.join(CERT_FILE_NAME));

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        let mut config = Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            watcher,
            watch_rx,
        };
        config.watch()?;
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        self.watcher
            .watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        Ok(())
    }

    fn unwatch(&mut self) -> Result<(), notify::Error> {
        self.watcher.unwatch(&self.config_dir)?;
        Ok(())
    }

    pub async fn changed(&mut self) -> Result<(), notify::Error> {
        loop {
            let event = self.watch_rx.recv().await.expect("channel closed");
            let event = event.expect("filesystem event");
            if event.paths.contains(&self.config_path)
                && matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Modify(ModifyKind::Data(_))
                        | EventKind::Modify(ModifyKind::Name(
                            RenameMode::To | RenameMode::Both | RenameMode::Any,
                        ))
                        | EventKind::Remove(_)
                )
                && self.read_from_disk()?
            {
                return Ok(());
            }
        }
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Selected software-KVM role. Legacy configurations that already have
    /// outgoing clients are inferred as servers; one with a configured
    /// server endpoint is inferred as a client; a fresh install remains
    /// unconfigured so it can present the choice before requesting access.
    pub fn operation_mode(&self) -> OperationMode {
        self.config_toml
            .as_ref()
            .and_then(|config| config.operation_mode)
            .unwrap_or_else(|| {
                if self
                    .config_toml
                    .as_ref()
                    .and_then(|config| config.clients.as_ref())
                    .is_some_and(|clients| !clients.is_empty())
                {
                    OperationMode::Server
                } else if self
                    .config_toml
                    .as_ref()
                    .and_then(|config| config.server_hostname.as_ref())
                    .is_some()
                {
                    OperationMode::Client
                } else {
                    OperationMode::Unconfigured
                }
            })
    }

    /// the capture-side endpoint to dial in client mode
    pub fn server_endpoint(&self) -> ServerEndpoint {
        let toml = self.config_toml.as_ref();
        ServerEndpoint {
            hostname: toml.and_then(|c| c.server_hostname.clone()),
            ips: toml.and_then(|c| c.server_ips.clone()).unwrap_or_default(),
            port: toml.and_then(|c| c.server_port).unwrap_or(DEFAULT_PORT),
        }
    }

    /// set the server endpoint dialed in client mode
    pub fn set_server_endpoint(&mut self, endpoint: ServerEndpoint) {
        self.config_toml
            .get_or_insert_with(Default::default)
            .set_server_endpoint(endpoint);
    }

    /// the certificate fingerprint the server proved on its first
    /// connection (trust on first use)
    pub fn server_fingerprint(&self) -> Option<String> {
        self.config_toml.as_ref()?.server_pin()
    }

    pub fn set_server_fingerprint(&mut self, fingerprint: Option<String>) {
        self.config_toml
            .get_or_insert_with(Default::default)
            .server_fingerprint = fingerprint;
    }

    /// public key fingerprints authorized for connection
    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.as_ref())
            .into_iter()
            .flatten()
            .map(|(fingerprint, desc)| (fingerprint.to_lowercase(), desc.clone()))
            .collect()
    }

    /// path to certificate
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// optional input-capture backend override
    pub fn capture_backend(&self) -> Option<CaptureBackend> {
        self.args
            .capture_backend
            .or(self.config_toml.as_ref().and_then(|c| c.capture_backend))
    }

    /// optional input-emulation backend override
    pub fn emulation_backend(&self) -> Option<EmulationBackend> {
        self.args
            .emulation_backend
            .or(self.config_toml.as_ref().and_then(|c| c.emulation_backend))
    }

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    /// list of configured clients
    pub fn clients(&self) -> Vec<ConfigClient> {
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .collect()
    }

    /// resolved audio settings (defaults applied)
    pub fn audio_settings(&self) -> AudioSettings {
        let toml = self.config_toml.as_ref().and_then(|c| c.audio.clone());
        AudioSettings {
            send: toml.as_ref().and_then(|a| a.send).unwrap_or(true),
            receive: toml.as_ref().and_then(|a| a.receive).unwrap_or(true),
            bitrate: toml
                .as_ref()
                .and_then(|a| a.bitrate)
                .unwrap_or(DEFAULT_AUDIO_BITRATE),
            buffer_ms: toml
                .as_ref()
                .and_then(|a| a.buffer_ms)
                .unwrap_or(DEFAULT_AUDIO_BUFFER_MS),
            capture_device: toml.as_ref().and_then(|a| a.capture_device.clone()),
            playback_device: toml.and_then(|a| a.playback_device),
        }
    }

    /// Clipboard sharing is on by default; the portal still asks for
    /// permission together with input capture, and users can opt out.
    pub fn clipboard_enabled(&self) -> bool {
        self.config_toml
            .as_ref()
            .is_none_or(ConfigToml::clipboard_enabled)
    }

    pub fn set_clipboard_enabled(&mut self, enabled: bool) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").clipboard = Some(ClipboardConfigToml {
            enabled: Some(enabled),
        });
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        if clients.is_empty() {
            return;
        }
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").clients =
            Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    pub fn set_operation_mode(&mut self, mode: OperationMode) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").operation_mode = Some(mode);
    }

    /// update audio settings (send/receive/bitrate/buffer_ms/devices)
    pub fn set_audio_settings(&mut self, settings: AudioSettings) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").audio = Some(AudioConfigToml {
            send: Some(settings.send),
            receive: Some(settings.receive),
            bitrate: Some(settings.bitrate),
            buffer_ms: Some(settings.buffer_ms),
            capture_device: settings.capture_device,
            playback_device: settings.playback_device,
        });
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .authorized_fingerprints = Some(fingerprints);
    }

    pub fn read_from_disk(&mut self) -> Result<bool, io::Error> {
        log::info!("reading config from {:?}", self.config_path);

        let current_config = fs::read_to_string(&self.config_path)?;
        let current_config = match current_config.parse::<DocumentMut>() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("{:?} {e}", self.config_path());
                return Ok(false);
            }
        };
        let mut changed = false;
        match toml_edit::de::from_document::<ConfigToml>(current_config) {
            Ok(current_config) => {
                changed = self
                    .config_toml
                    .as_ref()
                    .is_none_or(|c| c != &current_config);
                self.config_toml.replace(current_config);
            }
            Err(e) => log::warn!("{:?} {e}", self.config_path()),
        };
        if changed {
            log::info!("config changed");
        } else {
            log::info!("config unchanged");
        }
        Ok(changed)
    }

    pub fn write_back(&mut self) -> Result<(), io::Error> {
        log::info!("writing config to {:?}", self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let new_config = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        /*
         * TODO merge with current config file to preserve comments
         * => eventually we might want to split this up into clients configured
         * via the config file and clients managed through the GUI / frontend.
         * The latter should be saved to $XDG_DATA_HOME instead of $XDG_CONFIG_HOME,
         * and clients configured through .config could be made permanent.
         * For now we just override the config file.
         */

        let _ = self.unwatch();
        /* write new config to file */
        if let Some(p) = self.config_path().parent() {
            fs::create_dir_all(p)?;
        }
        {
            let mut f = File::create(self.config_path())?;
            f.write_all(new_config.as_bytes())?;
            f.sync_all()?;
        }

        let _ = self.watch();

        Ok(())
    }
}

#[cfg(test)]
mod clipboard_config_tests {
    use super::ConfigToml;

    #[test]
    fn clipboard_sync_defaults_to_enabled_for_legacy_configs() {
        let config: ConfigToml = toml::from_str("").expect("legacy config");
        assert!(config.clipboard_enabled());
    }

    #[test]
    fn clipboard_sync_opt_out_round_trips_in_toml() {
        let config: ConfigToml = toml::from_str("[clipboard]\nenabled = false").expect("config");
        let serialized = toml::to_string(&config).expect("serialize");
        let restored: ConfigToml = toml::from_str(&serialized).expect("deserialize");
        assert!(!restored.clipboard_enabled());
    }
}

#[cfg(test)]
mod server_pin_tests {
    use super::{ConfigToml, DEFAULT_PORT, ServerEndpoint};

    const PIN: &str = "ab:cd";

    fn endpoint(hostname: &str) -> ServerEndpoint {
        ServerEndpoint {
            hostname: Some(hostname.to_owned()),
            ips: Vec::new(),
            port: DEFAULT_PORT,
        }
    }

    fn pinned(hostname: &str) -> ConfigToml {
        let mut config = ConfigToml::default();
        config.set_server_endpoint(endpoint(hostname));
        config.server_fingerprint = Some(PIN.to_owned());
        config
    }

    #[test]
    fn the_pin_round_trips_in_toml() {
        let config: ConfigToml =
            toml::from_str("server_hostname = \"desk\"\nserver_fingerprint = \"ab:cd\"")
                .expect("config");
        assert_eq!(config.server_fingerprint.as_deref(), Some(PIN));
        let restored: ConfigToml =
            toml::from_str(&toml::to_string(&config).expect("serialize")).expect("deserialize");
        assert_eq!(restored.server_fingerprint.as_deref(), Some(PIN));
    }

    /// saving the same server again (the settings page does that on every
    /// apply) must not throw away the pin
    #[test]
    fn saving_the_same_endpoint_keeps_the_pin() {
        let mut config = pinned("desk");
        config.set_server_endpoint(endpoint("desk"));
        assert_eq!(config.server_fingerprint.as_deref(), Some(PIN));
    }

    /// a mistyped pin must not count as no pin: then the next server that
    /// answers would be trusted silently
    #[test]
    fn a_mistyped_pin_matches_no_server_instead_of_none() {
        let mut config = pinned("desk");
        config.server_fingerprint = Some("AB:CD:typo".to_owned());
        assert_eq!(config.server_pin().as_deref(), Some("AB:CD:typo"));
        config.server_fingerprint = Some(format!(" {} ", "AA:".repeat(31) + "AA"));
        assert_eq!(config.server_pin(), Some("aa:".repeat(31) + "aa"));
    }

    /// writing the same server differently must not drop the pin: the next
    /// connection would trust whoever answers
    #[test]
    fn the_same_server_written_differently_keeps_the_pin() {
        let a: std::net::IpAddr = "10.0.0.2".parse().expect("ip");
        let b: std::net::IpAddr = "10.0.0.3".parse().expect("ip");
        let mut config = ConfigToml::default();
        config.set_server_endpoint(ServerEndpoint {
            ips: vec![a, b],
            ..endpoint("Desk.local")
        });
        config.server_fingerprint = Some(PIN.to_owned());
        config.set_server_endpoint(ServerEndpoint {
            ips: vec![b, a, b],
            ..endpoint("desk.local")
        });
        assert_eq!(config.server_fingerprint.as_deref(), Some(PIN));
    }

    /// another server has another certificate: keeping the old pin would
    /// reject it as an impostor
    #[test]
    fn a_new_endpoint_drops_the_pin() {
        let mut config = pinned("desk");
        config.set_server_endpoint(endpoint("laptop"));
        assert_eq!(config.server_fingerprint, None);

        let mut config = pinned("desk");
        let mut with_ip = endpoint("desk");
        with_ip.ips = vec!["10.0.0.2".parse().expect("ip")];
        config.set_server_endpoint(with_ip);
        assert_eq!(config.server_fingerprint, None);

        let mut config = pinned("desk");
        let mut other_port = endpoint("desk");
        other_port.port = DEFAULT_PORT + 1;
        config.set_server_endpoint(other_port);
        assert_eq!(config.server_fingerprint, None);
    }

    #[test]
    fn authorized_fingerprints_are_lowercased_on_load() {
        use super::*;
        let config_toml: ConfigToml =
            toml::from_str("[authorized_fingerprints]\n\"BC:05:AB:7A\" = \"laptop\"\n").unwrap();
        let (_tx, watch_rx) = tokio::sync::mpsc::channel(1);
        let config = Config {
            args: Args::parse_from(["deskunion"]),
            cert_path: PathBuf::new(),
            config_path: PathBuf::new(),
            config_dir: PathBuf::new(),
            config_toml: Some(config_toml),
            watcher: RecommendedWatcher::new(
                |_: notify::Result<notify::Event>| {},
                notify::Config::default(),
            )
            .unwrap(),
            watch_rx,
        };
        assert_eq!(
            config.authorized_fingerprints(),
            HashMap::from([("bc:05:ab:7a".to_string(), "laptop".to_string())])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn config_is_reloaded_when_replaced_by_rename() {
        use super::*;
        let dir = env::temp_dir().join(format!("deskunion-reload-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join(CONFIG_FILE_NAME);
        let new_path = dir.join("config.toml.new");
        fs::write(&config_path, "port = 4242\n").unwrap();
        fs::write(&new_path, "port = 4243\n").unwrap();

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )
        .unwrap();
        let mut config = Config {
            args: Args::parse_from(["deskunion"]),
            cert_path: PathBuf::new(),
            config_path: config_path.clone(),
            config_dir: dir.clone(),
            config_toml: Some(toml::from_str("port = 4242\n").unwrap()),
            watcher,
            watch_rx,
        };
        config.watch().unwrap();

        fs::rename(&new_path, &config_path).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), config.changed())
            .await
            .expect("config not reloaded")
            .unwrap();

        assert_eq!(config.port(), 4243);
        let _ = fs::remove_dir_all(&dir);
    }
}
