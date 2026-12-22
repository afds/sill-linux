//! The door and the sessions behind it.
//!
//! The door is Sill's home door in one of three forms (`Door`): TLS with pairing required (TXT
//! `p=1`, what the App Store build pairs with), TLS open to any device (`p=0`), or plain TCP (no
//! `p`: a Debug build of the app only). Connections run on a tokio runtime of their own (a reader
//! task and a writer task each); the ticker is a thread, and the capture side calls
//! `broadcast_access_unit` from its own. One lock guards the shared state; nothing waits under it.
//!
//! Rules carried over from Sill's `StreamServer` (the home branch of `broadcast`):
//! - a client that joins waits for a keyframe, and gets the parameter sets just before it;
//! - a client with more than two frames unsent loses the next delta and waits for a keyframe
//!   (latency beats quality), and the encoder is asked for one;
//! - an empty tick every 30 ms while streaming keeps the device's Wi-Fi out of power save;
//! - a client that drains no frame for 4 s is closed (not in its first 8 s).

use crate::door::{PairingDoor, Admission};
use crate::input::InputEvent;
use crate::protocol::{self, kind, ClientStats, Hello, StreamSource, Viewport, WindowList};
use crate::settings::{self, HostSettingsChange, RunningStream, Settings};
use std::path::PathBuf;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

const TICK_INTERVAL: Duration = Duration::from_millis(30);
const EVICT_AFTER: Duration = Duration::from_secs(4);
/// A device pings several times a second; one heard from for this long is gone (out of Wi-Fi
/// range, say, with no close the host would see for a quarter of an hour). Sill for Mac: 4 to 8 s.
const SILENCE: Duration = Duration::from_secs(10);
const EVICT_GRACE: Duration = Duration::from_secs(8);
const MAX_FRAMES_IN_FLIGHT: usize = 2;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Sill's `Door`: connections not yet admitted, in all and from one address.
const MAX_PENDING: usize = 8;
const MAX_PENDING_PER_SOURCE: usize = 2;

/// A connection not yet admitted, counted against the caps until dropped.
struct Pending {
    _permit: tokio::sync::OwnedSemaphorePermit,
    ip: std::net::IpAddr,
    sources: Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut m = self.sources.lock().unwrap();
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

/// Seconds on a monotonic clock, for the pointer's rules.
fn clock() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Kind 4: bundleID length (u16 BE), the id, the PNG.
fn icon_message(app: &str, png: &[u8]) -> Vec<u8> {
    let mut p = (app.len() as u16).to_be_bytes().to_vec();
    p.extend_from_slice(app.as_bytes());
    p.extend_from_slice(png);
    protocol::message(kind::APP_ICON, protocol::now(), false, &p)
}

/// Kind 5: `[AppInfo]`, `{"name", "bundleID"}`.
fn apps_message(apps: &[(String, String)]) -> Vec<u8> {
    let list: Vec<serde_json::Value> = apps.iter().map(|(id, name)| serde_json::json!({"name": name, "bundleID": id})).collect();
    protocol::message(kind::APP_LIST, protocol::now(), false, &serde_json::to_vec(&list).unwrap())
}

/// What the server asks of the capture side.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// Start encoding this source (a device picked it): the Desktop, or a window by Mutter's id.
    Start(Source),
    /// Nobody watches any more: stop encoding.
    Stop,
    /// A client needs a keyframe (it joined, or it lost a delta).
    Keyframe,
    /// What the encoder should run at now.
    Apply(Apply),
    /// A window's light from the device's bar: "close", "minimize" or "fullScreen".
    WindowCommand(u64, String),
    /// Start an installed app (its .desktop id) from the device's All Apps; its window is picked.
    Launch(String),
    /// A trackpad gesture (one of Sill's six names) for GNOME to act on.
    Gesture(String),
    /// Aa: size the streamed window's frame to this many logical pixels (the device's panel over
    /// its text scale).
    Fit(u64, i32, i32),
    /// Aa's Off: the window Aa sized goes back.
    Unfit,
    /// Record this source anew though it streams already: the Virtual Desktop or a staged window
    /// at a new size, or a window staged or unstaged.
    Remake(Source),
}

/// `Server::sound_of`.
#[derive(Debug, Clone, PartialEq)]
pub enum SoundOf {
    Everything,
    /// The window's process and its app id (a Flatpak's is its sandbox's).
    Process(u32, String),
    Unknown,
}

/// Why sharing ended on this machine (`Server::sharing_ended`).
pub enum Ended {
    /// GNOME's sharing indicator's stop.
    Stopped,
    /// The screen locked (GNOME ends and refuses sessions until it is unlocked).
    Locked,
    /// A session could not be made.
    Failed(String),
}

/// Why a window cannot be staged (Virtual Display), as the device's panel shows it.
const STAGE_NOTE: &str = "Needs GNOME's own screen-cast API and the sill-linux GNOME Shell extension.";

/// The Virtual Desktop's id among the Desktop's stops: a display's (the top bit), never a monitor's
/// (their ids keep bit 62 clear).
pub const VIRTUAL_DESKTOP: u64 = 1 << 63 | 1 << 62;

/// The Virtual Desktop's size in its pixels (twice its points) and refresh rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualSize {
    pub width: i32,
    pub height: i32,
    pub hz: i32,
}

impl VirtualSize {
    /// Sill's `VirtualDesktopSize`: the device's panel in whole points, grown until its shorter side
    /// is 800 or shrunk until its longer is 4096 (keeping its shape, then each side held to
    /// 800…4096), at 2×; its rate the device's, 24 to `max_fps`. No viewport: 1920 × 1080 at 60.
    pub fn of(viewport: Option<&Viewport>, max_fps: i64) -> VirtualSize {
        let (w, h) = viewport.map(|v| (v.width, v.height)).unwrap_or((1920.0, 1080.0));
        let (w, h) = (w.round().max(1.0), h.round().max(1.0));
        let k = if w.min(h) < 800.0 { 800.0 / w.min(h) } else if w.max(h) > 4096.0 { 4096.0 / w.max(h) } else { 1.0 };
        let side = |x: f64| (x * k).round().clamp(800.0, 4096.0) as i32;
        let hz = viewport.and_then(|v| v.fps).unwrap_or(60).clamp(24, max_fps.max(24)) as i32;
        VirtualSize { width: side(w) * 2, height: side(h) * 2, hz }
    }

    /// A staged window's monitor (Virtual Display): the window's Aa size, the panel over the Aa
    /// scale (Off: 1), each side 200 to 4096 points, grown (its shape kept) to the 800×480 points
    /// of area Mutter needs to offer scale 2, at 2×; the rate as `of`.
    pub fn window(viewport: &Viewport, max_fps: i64) -> VirtualSize {
        const MIN_AREA: f64 = 800.0 * 480.0;
        let k = viewport.scale.filter(|s| *s > 0.0).unwrap_or(1.0);
        let (w, h) = ((viewport.width / k).round().clamp(200.0, 4096.0), (viewport.height / k).round().clamp(200.0, 4096.0));
        let grow = (MIN_AREA / (w * h)).sqrt().max(1.0);
        let side = |x: f64| if grow > 1.0 { (x * grow).ceil().min(4096.0) as i32 } else { x as i32 };
        let hz = Self::of(Some(viewport), max_fps).hz;
        VirtualSize { width: side(w) * 2, height: side(h) * 2, hz }
    }
}

/// What is streamed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Desktop,
    /// Mutter's window id.
    Window(u64),
}

/// A window this host can stream, from the window list (the GNOME Shell extension).
#[derive(Debug, Clone, PartialEq)]
pub struct HostWindow {
    pub mutter_id: u64,
    pub title: String,
    pub app_name: String,
    pub app_id: String,
    pub width: i64,
    pub height: i64,
}

/// The encoder's settings, from the saved settings and the devices' rates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Apply {
    pub bitrate: i64,
    pub fps: i64,
    pub retina: bool,
}

impl Apply {
    pub fn kbps(&self) -> u32 {
        (self.bitrate / 1000) as u32
    }
}

/// What the server hands the input side: one device's event, or that it left (its keys and
/// buttons go up).
#[derive(Debug)]
pub enum InputCmd {
    Event(u64, InputEvent),
    Left(u64),
}

/// How the door speaks.
#[derive(Clone)]
pub enum Door {
    /// Plain TCP, no `p` in the TXT record: only a Debug build of the app dials it.
    Plain,
    /// TLS 1.3 with pinned keys; pairing required or open (`PairingDoor::require_pairing`).
    Tls(Arc<PairingDoor>),
}

struct Client {
    label: String,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    close: watch::Sender<bool>,
    frames_in_flight: Arc<AtomicUsize>,
    last_drain: Arc<Mutex<Instant>>,
    connected_at: Instant,
    needs_keyframe: bool,
    /// The rate its viewport asks for (nil: 60).
    fps: Option<i64>,
    /// Kind 8 messages read from it (kind 26's `seen`), and the last kind 26 sent to it.
    inputs_read: u64,
    last_pointer: Option<Vec<u8>>,
    /// Sent kind 32: this machine's copies go to it. With the times of its last second's asks.
    clip_subscribed: bool,
    clip_arrivals: Vec<f64>,
    gesture_arrivals: Vec<f64>,
    /// Its hello lists AAC-ELD: this machine's sound goes to it (kind 43), with the format of the
    /// epoch it was last sent.
    audio: bool,
    audio_epoch: Option<u16>,
    /// Told sharing ended here (`sharing_ended`): nothing it sends until it goes starts it again.
    told_ended: bool,
    /// Its key is paired (kind 16's `sessionPaired`): only such a session sets the Virtual Desktop.
    paired: bool,
}

struct State {
    /// Frames sent and withheld since the last stats line, summed over clients.
    sent: u64,
    dropped: u64,
    clients: HashMap<u64, Client>,
    next_id: u64,
    active: StreamSource,
    settings: Settings,
    settings_path: Option<PathBuf>,
    software_encoder: bool,
    /// This host sends sound (`Server::set_sound`).
    sound: bool,
    /// A window's process (its sound alone streams with it), when the extension says: (Mutter id, pid).
    sound_pid: Option<(u64, Option<u32>)>,
    /// The encoded picture's size, for the panel's readout.
    encoded: Option<(i64, i64)>,
    /// The windows the device's bar lists, with the 32-bit ids the app uses for them.
    windows: Vec<protocol::WindowInfo>,
    wire_ids: HashMap<u64, u32>,
    mutter_ids: HashMap<u32, u64>,
    next_wire_id: u32,
    /// Installed apps (.desktop id, name) and their icons, sent to every device as it connects.
    apps: Vec<(String, String)>,
    icons: Vec<(String, Vec<u8>)>,
    /// The pointer's current image (kind 14's payload), for devices as they connect.
    cursor: Option<Vec<u8>>,
    /// Counts the times the last device left: a wait to stop the stream ends only its own time.
    left_at: u64,
    /// The Desktop's stops (kind 47): None the main monitor, else a display's id; with its name.
    /// The monitors' (`monitor_stops`), then the Virtual Desktop's while it is on.
    stops: Vec<(Option<u64>, String)>,
    monitor_stops: Vec<(Option<u64>, String)>,
    /// GNOME's own screen-cast API is in use: the Virtual Desktop can be made.
    virtual_available: bool,
    /// The size the Virtual Desktop was last made (or asked) at.
    desktop_made: Option<VirtualSize>,
    /// The staged window's monitor as last asked for (Virtual Display).
    stage_made: Option<VirtualSize>,
    /// The extension runs with GNOME's own API: a streamed window can be staged (Virtual Display).
    stage_available: bool,
    /// A window (Mutter's id) the capture side could not stage: it streams plain until picked anew.
    stage_failed: Option<u64>,
    /// A staged window that took a bigger size than its monitor (an app's minimum), in points: its
    /// monitor is made at least that big from then on, until another source is picked.
    stage_min: Option<(u64, (i32, i32))>,
    /// The stop the Desktop shows, or comes back to while a window streams.
    stop: usize,
    /// Who moves this machine's pointer (kind 26).
    pointer: crate::pointer::PointerControl,
    /// The last viewport any device sent (one stream: the last to report wins, as Sill for Mac).
    viewport: Option<Viewport>,
}

#[derive(Clone)]
pub struct Server {
    state: Arc<Mutex<State>>,
    control: Sender<Control>,
    host_name: Arc<String>,
    launch_id: Arc<String>,
    door: Door,
    /// The input side once the portal allows it; None: input is ignored (view only).
    input: Arc<Mutex<Option<mpsc::UnboundedSender<InputCmd>>>>,
    /// Where a device's text goes to become this machine's clipboard; None: not shared.
    clipboard: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    /// Trackpad gestures are taken (GNOME, with the extension).
    gestures: Arc<std::sync::atomic::AtomicBool>,
    /// How long the stream outlives the last device (`--keep-streaming`).
    keep_streaming: Duration,
    /// Lock the session this long after the last device leaves (`--lock-when-left`), with this.
    lock_after: Option<(Duration, Arc<dyn Fn() + Send + Sync>)>,
}

impl Server {
    /// `settings_path`: where devices' changes are saved (None: kept until this host quits).
    pub fn new(host_name: String, control: Sender<Control>, door: Door, settings_path: Option<PathBuf>) -> Server {
        let settings = settings_path.as_deref().map(Settings::load).unwrap_or_default();
        Server {
            state: Arc::new(Mutex::new(State {
                sent: 0,
                dropped: 0,
                clients: HashMap::new(),
                next_id: 1,
                active: StreamSource::None,
                settings,
                settings_path,
                software_encoder: false,
                sound: false,
                sound_pid: None,
                encoded: None,
                windows: Vec::new(),
                wire_ids: HashMap::new(),
                mutter_ids: HashMap::new(),
                next_wire_id: 1,
                apps: Vec::new(),
                icons: Vec::new(),
                viewport: None,
                pointer: Default::default(),
                cursor: None,
                left_at: 0,
                stops: Vec::new(),
                monitor_stops: Vec::new(),
                virtual_available: false,
                desktop_made: None,
                stage_made: None,
                stage_available: false,
                stage_failed: None,
                stage_min: None,
                stop: 0,
            })),
            control,
            host_name: Arc::new(host_name),
            launch_id: Arc::new(uuid::Uuid::new_v4().to_string()),
            door,
            input: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            gestures: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            keep_streaming: Duration::ZERO,
            lock_after: None,
        }
    }

    /// `lock` runs `wait` after the last device leaves, unless one comes back first.
    pub fn lock_after(mut self, wait: Duration, lock: impl Fn() + Send + Sync + 'static) -> Server {
        self.lock_after = Some((wait, Arc::new(lock)));
        self
    }

    /// The stream outlives the last device by this long: the app closes its connection when it
    /// goes to the background, and back, it stays on what streams; on nothing it starts the Desktop.
    pub fn keep_streaming(mut self, d: Duration) -> Server {
        self.keep_streaming = d;
        self
    }

    /// What the encoder should run at, from the settings and the connected devices.
    pub fn current_apply(&self) -> Apply {
        Self::apply_of(&self.state.lock().unwrap())
    }

    fn apply_of(st: &State) -> Apply {
        let fastest = st.clients.values().filter_map(|c| c.fps).max();
        let fps = st.settings.fps(fastest.or(if st.clients.is_empty() { None } else { Some(60) }));
        Apply { bitrate: st.settings.bitrate_at(fps), fps, retina: st.settings.retina() }
    }

    pub fn set_software_encoder(&self, software: bool) {
        self.state.lock().unwrap().software_encoder = software;
    }

    /// From the capture side with each frame: a new size is told to the devices (the panel's
    /// readout).
    pub fn set_encoded_size(&self, width: i64, height: i64) {
        let mut st = self.state.lock().unwrap();
        if st.encoded != Some((width, height)) {
            st.encoded = Some((width, height));
            self.broadcast_settings(&st, None);
        }
    }

    fn settings_message(&self, st: &State, answering: Option<i64>, paired: bool) -> Vec<u8> {
        let apply = Self::apply_of(st);
        let stream = match (st.active, st.encoded) {
            (StreamSource::None, _) | (_, None) => None,
            (_, Some((w, h))) => Some(RunningStream {
                width: w,
                height: h,
                fps: apply.fps,
                mbps: (apply.bitrate as f64 / 1e6).round() as i64,
                on_virtual_display: Self::staged(st),
            }),
        };
        let virtual_desktop = st.virtual_available.then(|| {
            let shown = Self::virtual_shown(st);
            let size = if shown { st.desktop_made } else { None }.unwrap_or_else(|| VirtualSize::of(st.viewport.as_ref(), st.settings.max_fps));
            settings::VirtualDesktopState {
                available: true,
                shown,
                size: Some(format!("{}x{}@2", size.width / 2, size.height / 2)),
                hz: Some(size.hz as i64),
            }
        });
        let stage = if st.stage_available { Ok(()) } else { Err(STAGE_NOTE.to_string()) };
        let mut state = settings::state(&st.settings, st.software_encoder, st.sound, stream, answering, virtual_desktop, stage);
        state.session_paired = Some(paired);
        protocol::message(kind::HOST_SETTINGS, protocol::now(), false, &serde_json::to_vec(&state).unwrap())
    }

    /// Kind 16 to every device; with `answering`, that device's token goes to it alone.
    fn broadcast_settings(&self, st: &State, answering: Option<(u64, i64)>) {
        for (id, c) in &st.clients {
            let token = answering.filter(|(aid, _)| aid == id).map(|(_, t)| t);
            let _ = c.tx.send(self.settings_message(st, token, c.paired));
        }
    }

    /// Re-derives the encoder's settings after the devices or the settings changed.
    fn reapply(&self, st: &State) {
        let _ = self.control.send(Control::Apply(Self::apply_of(st)));
    }

    fn change_settings(&self, id: u64, change: HostSettingsChange) {
        let mut st = self.state.lock().unwrap();
        let label = st.clients.get(&id).map(|c| c.label.clone()).unwrap_or_default();
        let was_staged = Self::staged(&st);
        let (mut next, mut refused) = settings::accept(st.settings, &change);
        if change.virtual_desktop.is_some() && !st.clients.get(&id).is_some_and(|c| c.paired) {
            next.virtual_desktop = st.settings.virtual_desktop;
            refused.push("the Virtual Desktop (only from a paired device)".into());
        }
        if next.virtual_display && !st.stage_available {
            next.virtual_display = st.settings.virtual_display;
            refused.push(format!("the Virtual Display ({STAGE_NOTE})"));
        }
        if next.virtual_desktop && !st.virtual_available {
            next.virtual_desktop = st.settings.virtual_desktop;
            refused.push("the Virtual Desktop (needs GNOME's own screen-cast API, not --portal)".into());
        }
        if next != st.settings {
            println!(
                "Settings from {label}: {}",
                describe_change(&st.settings, &next)
            );
            st.settings = next;
            if let Some(path) = st.settings_path.clone()
                && let Err(e) = next.save(&path) {
                    eprintln!("Settings: could not save {}: {e}", path.display());
                }
            self.reapply(&st);
            // Another rate (Max FPS): the virtual monitor showing is made again at it.
            if Self::virtual_shown(&st) {
                let size = VirtualSize::of(st.viewport.as_ref(), st.settings.max_fps);
                if st.desktop_made.is_some_and(|m| m != size) {
                    st.desktop_made = Some(size);
                    let _ = self.control.send(Control::Remake(Source::Window(VIRTUAL_DESKTOP)));
                }
            }
            if was_staged && Self::staged(&st)
                && let (Some(v), Some(m)) = (st.viewport.clone(), Self::active_mutter_id(&st)) {
                let size = Self::stage_size_of(&st, &v);
                if st.stage_made.is_some_and(|made| made != size) {
                    st.stage_made = Some(size);
                    let _ = self.control.send(Control::Remake(Source::Window(m)));
                }
            }
            // The streamed window moves onto its own monitor, or back.
            if Self::staged(&st) != was_staged
                && let Some(m) = Self::active_mutter_id(&st) {
                let _ = self.control.send(Control::Remake(Source::Window(m)));
                if let Some(fit) = Self::fit_control(&st) {
                    let _ = self.control.send(fit);
                }
            }
            if next.virtual_desktop != st.stops.iter().any(|s| s.0 == Some(VIRTUAL_DESKTOP)) {
                self.restop(&mut st);
            }
        }
        if !refused.is_empty() {
            println!("Settings from {label} refused: {}", refused.join(", "));
        }
        self.broadcast_settings(&st, change.token.map(|t| (id, t)));
    }

    /// This host is quitting: every device is told (kind 22 "quit": the app says "‹name› quit
    /// Sill." and reconnects once this host is back) and its held keys and buttons go up.
    pub fn quit(&self) {
        let goodbye = protocol::message(kind::GOODBYE, protocol::now(), false, br#"{"reason":"quit"}"#);
        let st = self.state.lock().unwrap();
        let input = self.input.lock().unwrap().clone();
        for (id, c) in &st.clients {
            let _ = c.tx.send(goodbye.clone());
            if let Some(tx) = &input {
                let _ = tx.send(InputCmd::Left(*id));
            }
        }
        if !st.clients.is_empty() {
            println!("Quitting: told {} device{}.", st.clients.len(), if st.clients.len() == 1 { "" } else { "s" });
        }
        // A window Aa sized goes back.
        let _ = self.control.send(Control::Stop);
    }

    /// Where devices' input goes from now on.
    pub fn set_input(&self, tx: mpsc::UnboundedSender<InputCmd>) {
        *self.input.lock().unwrap() = Some(tx);
    }

    /// Binds and serves on threads of its own; returns the bound address.
    pub fn listen(&self, addr: SocketAddr) -> std::io::Result<SocketAddr> {
        let std_listener = std::net::TcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let local = std_listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("net").enable_all().build()?;
        let server = self.clone();
        thread::Builder::new().name("accept".into()).spawn(move || {
            runtime.block_on(async move {
                let listener = match TcpListener::from_std(std_listener) {
                    Ok(l) => l,
                    Err(e) => return eprintln!("Listener failed: {e}"),
                };
                let permits = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING));
                let sources = Arc::new(Mutex::new(HashMap::new()));
                let mut last_refusal: Option<Instant> = None;
                loop {
                    match listener.accept().await {
                        Ok((stream, peer)) => {
                            let ip = peer.ip().to_canonical();
                            if !crate::door::origin_allowed(ip, &crate::door::local_subnets()) {
                                if last_refusal.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                                    println!("Refused a connection from {ip}: not this machine's networks (at most one such line a minute).");
                                    last_refusal = Some(Instant::now());
                                }
                                continue;
                            }
                            let Ok(permit) = permits.clone().try_acquire_owned() else { continue };
                            {
                                let mut m = sources.lock().unwrap();
                                let n = m.entry(ip).or_insert(0);
                                if *n >= MAX_PENDING_PER_SOURCE {
                                    continue;
                                }
                                *n += 1;
                            }
                            let pending = Pending { _permit: permit, ip, sources: sources.clone() };
                            let s = server.clone();
                            tokio::spawn(async move { s.handle(stream, peer, pending).await });
                        }
                        Err(e) => {
                            // Out of file descriptors, say: never spin.
                            eprintln!("Accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            })
        })?;
        let ticker = self.clone();
        thread::Builder::new().name("ticker".into()).spawn(move || ticker.tick_loop())?;
        if matches!(self.door, Door::Tls(_)) {
            let watcher = self.clone();
            thread::Builder::new().name("addresses".into()).spawn(move || watcher.watch_addresses())?;
        }
        Ok(local)
    }

    async fn handle(self, stream: TcpStream, peer: SocketAddr, pending: Pending) {
        let _ = stream.set_nodelay(true);
        let peer_text = peer.to_string();
        let door = match &self.door {
            Door::Plain => {
                drop(pending);
                return self.session(stream, peer_text, false).await;
            }
            Door::Tls(d) => d.clone(),
        };
        let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, door.acceptor().accept(stream)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return println!("TLS handshake with {peer_text} failed: {e}"),
            Err(_) => return println!("TLS handshake with {peer_text} timed out"),
        };
        let (alpn, fingerprint) = {
            let (_, conn) = tls.get_ref();
            let fp = conn.peer_certificates().and_then(|c| c.first()).and_then(|c| crate::tls::spki_fingerprint(c));
            (conn.alpn_protocol().map(|a| a.to_vec()), fp)
        };
        let Some(fingerprint) = fingerprint else { return println!("TLS from {peer_text} without a P-256 key: closed") };
        match door.admit(alpn.as_deref(), &fingerprint) {
            Admission::Pairing => door.serve_pairing(tls, fingerprint, peer_text).await,
            Admission::Session(label, paired) => {
                drop(pending);
                self.session(tls, format!("{label} at {peer_text}"), paired).await
            }
            Admission::Refuse(goodbye) => {
                let mut tls = tls;
                if let Some(g) = goodbye {
                    let _ = tls.write_all(&protocol::message(kind::GOODBYE, protocol::now(), false, g.as_bytes())).await;
                }
                let _ = tls.shutdown().await;
            }
        }
    }

    fn window_list(&self, st: &State) -> Vec<u8> {
        let active = st.active;
        let list = WindowList {
            mac_name: (*self.host_name).clone(),
            windows: st.windows.clone(),
            active,
            launch_id: Some((*self.launch_id).clone()),
            host_version: None,
            protocol: Some(protocol::PROTOCOL),
            gestures: self.gestures.load(Ordering::Relaxed).then_some(1),
            clipboard: self.clipboard.lock().unwrap().is_some().then_some(crate::clipboard::GENERATION),
            key_repeat: Some(1),
            desktop_displays: (st.stops.len() >= 2).then_some(st.stops.len() as i64),
            desktop_display: (st.stops.len() >= 2).then_some(st.stop as i64 + 1),
            desktop_display_names: (st.stops.len() >= 2).then(|| st.stops.iter().map(|(_, n)| n.clone()).collect()),
            desktop_virtual: st.stops.iter().position(|s| s.0 == Some(VIRTUAL_DESKTOP)).filter(|_| st.stops.len() >= 2).map(|i| i as i64 + 1),
            recordings: Some(1),
        };
        protocol::message(kind::WINDOW_LIST, protocol::now(), false, &serde_json::to_vec(&list).unwrap())
    }

    /// One session, on any byte stream (plain TCP or TLS): the window list, then frames,
    /// ticks and pongs out; the device's messages in.
    async fn session<S: AsyncRead + AsyncWrite + Send + 'static>(&self, stream: S, peer: String, paired: bool) {
        let (mut rd, mut wr) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (close_tx, mut close_rx) = watch::channel(false);
        let mut close_rx_writer = close_tx.subscribe();
        let frames_in_flight = Arc::new(AtomicUsize::new(0));
        let last_drain = Arc::new(Mutex::new(Instant::now()));
        // shortcut: only pongs are bounded for a device that stops reading; window lists and cursor
        // shapes it never takes still queue (at the host's own pace) until it leaves or is evicted.
        let pongs_queued = Arc::new(AtomicUsize::new(0));
        let pongs_written = pongs_queued.clone();

        let id = {
            let mut st = self.state.lock().unwrap();
            let id = st.next_id;
            st.next_id += 1;
            let _ = tx.send(self.window_list(&st));
            let _ = tx.send(self.settings_message(&st, None, paired));
            // After the window list and the settings, as Sill for Mac: where to find this machine
            // from away (only over TLS, where the device can check the signature).
            if let Some(m) = self.mac_info_message(&crate::remote::addresses()) {
                let _ = tx.send(m);
            }
            for (app, png) in &st.icons {
                let _ = tx.send(icon_message(app, png));
            }
            let _ = tx.send(apps_message(&st.apps));
            if let Some(c) = &st.cursor {
                let _ = tx.send(protocol::message(kind::CURSOR_SHAPE, protocol::now(), false, c));
            }
            st.clients.insert(
                id,
                Client {
                    label: peer.clone(),
                    tx,
                    close: close_tx,
                    frames_in_flight: frames_in_flight.clone(),
                    last_drain: last_drain.clone(),
                    connected_at: Instant::now(),
                    needs_keyframe: true,
                    fps: None,
                    inputs_read: 0,
                    last_pointer: None,
                    clip_subscribed: false,
                    clip_arrivals: Vec::new(),
                    gesture_arrivals: Vec::new(),
                    audio: false,
                    audio_epoch: None,
                    told_ended: false,
                    paired,
                },
            );
            if st.active != StreamSource::None {
                let _ = self.control.send(Control::Keyframe);
            }
            id
        };
        println!("Client connected: {peer}");

        let writer = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    m = rx.recv() => {
                        let Some(data) = m else { break };
                        let is_frame = data[0] == kind::FRAME;
                        if data[0] == kind::PONG {
                            pongs_written.fetch_sub(1, Ordering::SeqCst);
                        }
                        if wr.write_all(&data).await.is_err() {
                            break;
                        }
                        if is_frame {
                            frames_in_flight.fetch_sub(1, Ordering::SeqCst);
                            *last_drain.lock().unwrap() = Instant::now();
                        }
                    }
                    _ = close_rx_writer.changed() => break,
                }
            }
            let _ = wr.shutdown().await;
            writer.remove(id, "write failed");
        });

        let mut stats_seen = 0u64;
        // What its last kind 12 said of recording, and the notification saying so (Sill's RecordingNotice).
        let mut recording = false;
        let recording_note = crate::notify::Note::default();
        let mut input_noted = false;
        let mut last_keyframe_ask: Option<Instant> = None;
        let reason = loop {
            let msg = tokio::select! {
                m = tokio::time::timeout(SILENCE, read_message(&mut rd)) => match m {
                    Ok(m) => m,
                    Err(_) => break "silent for 10 s",
                },
                _ = close_rx.changed() => break "closed by the host",
            };
            let (h, payload) = match msg {
                Ok(m) => m,
                Err(e) => break if e.kind() == std::io::ErrorKind::InvalidData { "message too large" } else { "closed" },
            };
            if self.state.lock().unwrap().clients.get(&id).is_some_and(|c| c.told_ended) {
                continue;
            }
            match h.kind {
                // The app's ping carries 8 or 16 bytes; at most 32 pongs wait for a device that stops reading.
                kind::PING if payload.len() <= 64 && pongs_queued.load(Ordering::SeqCst) < 32 => {
                    pongs_queued.fetch_add(1, Ordering::SeqCst);
                    self.send_to(id, protocol::message(kind::PONG, protocol::now(), false, &payload))
                }
                kind::PING => {}
                kind::SELECT_SOURCE => match serde_json::from_slice::<StreamSource>(&payload) {
                    Ok(source) => self.select(id, source),
                    Err(e) => eprintln!("Bad source from client {id}: {e}"),
                },
                kind::HELLO => {
                    if let Ok(hello) = serde_json::from_slice::<Hello>(&payload) {
                        let plays = hello.audio.as_ref().is_some_and(|a| a.iter().any(|c| c == "aac-eld"));
                        if let Some(c) = self.state.lock().unwrap().clients.get_mut(&id) {
                            c.audio = plays;
                        }
                        let label = crate::door::clean(hello.device.as_deref().unwrap_or(""), "a device");
                        println!(
                            "Client hello: {label}, Sill {} ({}), protocol {}{}",
                            crate::door::clean(hello.app_version.as_deref().unwrap_or(""), "?"),
                            crate::door::clean(hello.build.as_deref().unwrap_or(""), "?"),
                            hello.protocol.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
                            if plays { ", plays this machine's sound" } else { "" }
                        );
                    }
                }
                // A device's picture was interrupted (PiP, the app away): a still window sends no keyframe by itself.
                kind::KEYFRAME_REQUEST if last_keyframe_ask.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) => {
                    last_keyframe_ask = Some(Instant::now());
                    if self.state.lock().unwrap().active != StreamSource::None {
                        let _ = self.control.send(Control::Keyframe);
                    }
                }
                kind::NEXT_DISPLAY => self.next_display(id),
                kind::WINDOW_COMMAND => self.window_command(id, &payload),
                kind::LAUNCH_APP => self.launch(id, &payload),
                kind::CLIPBOARD => self.clipboard_from(id, &payload),
                kind::GESTURE => self.gesture(id, &payload),
                kind::CHANGE_SETTINGS => match serde_json::from_slice::<HostSettingsChange>(&payload) {
                    Ok(change) => self.change_settings(id, change),
                    Err(e) => eprintln!("Bad settings change from client {id}: {e}"),
                },
                kind::VIEWPORT => {
                    if let Ok(v) = serde_json::from_slice::<Viewport>(&payload) {
                        if let Some(why) = v.refusal() {
                            println!("Refused a viewport from client {id}: {why}; it keeps the one before.");
                            continue;
                        }
                        let mut st = self.state.lock().unwrap();
                        let changed = st.clients.get_mut(&id).map(|c| {
                            let was = c.fps;
                            c.fps = v.fps;
                            was != v.fps
                        });
                        if changed == Some(true) {
                            self.reapply(&st);
                        }
                        // Aa set to Off (a scale, then none): the window goes back, as when it stops streaming.
                        let off = st.viewport.as_ref().is_some_and(|was| was.scale.is_some()) && v.scale.is_none();
                        let was_staged = Self::staged(&st);
                        st.viewport = Some(v.clone());
                        // The Virtual Desktop follows the device: made again at its new size.
                        let size = VirtualSize::of(Some(&v), st.settings.max_fps);
                        if Self::virtual_shown(&st) && st.desktop_made.is_some_and(|m| m != size) {
                            println!("Virtual Desktop: {}×{} pt at {} Hz now, for client {id}.", size.width / 2, size.height / 2, size.hz);
                            st.desktop_made = Some(size);
                            let _ = self.control.send(Control::Remake(Source::Window(VIRTUAL_DESKTOP)));
                        }
                        // A staged window follows Aa and the device's turns the same way.
                        if Self::staged(&st)
                            && let Some(m) = Self::active_mutter_id(&st) {
                            let size = Self::stage_size_of(&st, &v);
                            if !was_staged || st.stage_made.is_some_and(|made| made != size) {
                                println!("Virtual Display: {}×{} pt now, for client {id}.", size.width / 2, size.height / 2);
                                st.stage_made = Some(size);
                                let _ = self.control.send(Control::Remake(Source::Window(m)));
                            }
                        }
                        if let Some(fit) = Self::fit_control(&st) {
                            let _ = self.control.send(fit);
                        } else if off && matches!(st.active, StreamSource::Window(_)) && !Self::staged(&st) {
                            let _ = self.control.send(Control::Unfit);
                        }
                        drop(st);
                        println!(
                            "Viewport from client {id}: {}×{} pt, scale {}, {} fps",
                            v.width,
                            v.height,
                            v.scale.map(|s| s.to_string()).unwrap_or_else(|| "none".into()),
                            v.fps.unwrap_or(60)
                        );
                    }
                }
                kind::CLIENT_STATS => {
                    stats_seen += 1;
                    let stats = serde_json::from_slice::<ClientStats>(&payload).ok();
                    // shortcut: no 10 s spacing as Sill's log has; a device flipping it gets a line a second and one replaced notification.
                    if let Some(s) = &stats
                        && s.recording.unwrap_or(false) != recording {
                        recording = !recording;
                        let device = crate::door::clean(&s.device, "a device");
                        println!("Recording: {device} {} recording the stream.", if recording { "started" } else { "stopped" });
                        if recording {
                            recording_note.show(&format!("{device} is recording"), "It saves what this machine shows in the stream.");
                        } else {
                            recording_note.close();
                        }
                    }
                    if stats_seen.is_multiple_of(2)
                        && let Some(s) = stats {
                            let sound = match (s.audio_behind_ms, s.audio_late) {
                                (Some(b), late) => format!(", sound {b} ms behind, {} late", late.unwrap_or(0)),
                                (None, _) => String::new(),
                            };
                            println!(
                                "client {}: {} fps, frame age {}, rtt {}{sound}",
                                crate::door::clean(&s.device, "a device"),
                                s.fps,
                                median_and_worst(s.frame_age_ms, s.frame_age_max_ms),
                                median_and_worst(s.rtt_ms, s.rtt_max_ms)
                            );
                        }
                }
                kind::INPUT => {
                    let input = self.input.lock().unwrap().clone();
                    let event = InputEvent::parse(&payload);
                    {
                        let mut st = self.state.lock().unwrap();
                        if let Some(c) = st.clients.get_mut(&id) {
                            c.inputs_read += 1;
                            c.last_pointer = None; // it drives: the host's next move reaches it again
                        }
                        let moves = event.as_ref().is_some_and(crate::pointer::moves_pointer);
                        st.pointer.input_arrived(id, moves, clock());
                    }
                    match (input, event) {
                        (Some(tx), Some(event)) => {
                            let _ = tx.send(InputCmd::Event(id, event));
                        }
                        (None, _) if !input_noted => {
                            input_noted = true;
                            println!("Input from client {id} is ignored (view only).");
                        }
                        _ => {}
                    }
                }
                _ => {} // kinds this host does not serve yet are skipped, as Sill's readers skip unknown kinds
            }
        };
        if recording {
            println!("Recording: client {id} left while recording the stream.");
            recording_note.close();
        }
        self.remove(id, reason);
    }

    fn send_to(&self, id: u64, data: Vec<u8>) {
        if let Some(c) = self.state.lock().unwrap().clients.get(&id) {
            let _ = c.tx.send(data);
        }
    }

    fn select(&self, id: u64, source: StreamSource) {
        let mut st = self.state.lock().unwrap();
        let chosen = match source {
            StreamSource::Window(w) if !st.mutter_ids.contains_key(&w) => {
                println!("Client {id} picked window {w}, which this host does not list; it keeps what it streams.");
                if let Some(c) = st.clients.get(&id) {
                    let _ = c.tx.send(self.window_list(&st));
                }
                return;
            }
            other => other,
        };
        if chosen == st.active {
            // A window whose staging failed, picked again: it is tried again (out of full screen now, say).
            if let Some(m) = Self::active_mutter_id(&st)
                && st.stage_failed == Some(m) {
                st.stage_failed = None;
                if Self::staged(&st) {
                    println!("Virtual Display: window {m} picked again, onto its own monitor.");
                    let _ = self.control.send(Control::Remake(Source::Window(m)));
                }
            }
            if let Some(c) = st.clients.get(&id) {
                let _ = c.tx.send(self.window_list(&st));
            }
            return;
        }
        st.active = chosen;
        st.stage_failed = None;
        st.stage_min = None;
        let control = match chosen {
            StreamSource::None => {
                println!("Streaming: nothing");
                Control::Stop
            }
            StreamSource::Desktop => {
                println!("Streaming: the Desktop");
                Self::desktop_start(&st)
            }
            StreamSource::Window(w) => {
                let m = st.mutter_ids[&w];
                let title = st.windows.iter().find(|x| x.id == w).map(|x| format!("{} — {}", x.app_name, x.title)).unwrap_or_default();
                println!("Streaming: window {title}");
                // Staged: recorded anew even if the capture side still holds this window from
                // before a stop (its monitor and place went with the stop).
                if Self::staged(&st) { Control::Remake(Source::Window(m)) } else { Control::Start(Source::Window(m)) }
            }
        };
        let list = self.window_list(&st);
        for c in st.clients.values_mut() {
            c.needs_keyframe = true;
            let _ = c.tx.send(list.clone());
        }
        let _ = self.control.send(control);
        if let Some(fit) = Self::fit_control(&st) {
            let _ = self.control.send(fit);
        }
    }

    /// Aa while a window streams: its frame sized to the panel over the text scale (nothing
    /// before the device first sets Aa, as Sill for Mac).
    fn fit_control(st: &State) -> Option<Control> {
        if Self::staged(st) {
            return None; // its monitor is its size
        }
        let StreamSource::Window(w) = st.active else { return None };
        let v = st.viewport.as_ref()?;
        let scale = v.scale.filter(|s| *s > 0.0)?;
        (v.width > 0.0 && v.height > 0.0).then_some(())?;
        Some(Control::Fit(*st.mutter_ids.get(&w)?, (v.width / scale).round() as i32, (v.height / scale).round() as i32))
    }

    /// Picks a window for every device, as a device's pick does (an app launched from a device).
    pub fn pick_window(&self, mutter_id: u64) {
        let wire = self.state.lock().unwrap().wire_ids.get(&mutter_id).copied();
        if let Some(w) = wire {
            self.select(0, StreamSource::Window(w));
        }
    }

    /// The installed apps, for the device's All Apps.
    pub fn set_apps(&self, apps: Vec<(String, String)>) {
        let mut st = self.state.lock().unwrap();
        if st.apps == apps {
            return;
        }
        st.apps = apps;
        let msg = apps_message(&st.apps);
        for c in st.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// An app's icon (PNG), kept for devices that connect later.
    pub fn add_icon(&self, app: &str, png: Vec<u8>) {
        let mut st = self.state.lock().unwrap();
        let msg = icon_message(app, &png);
        match st.icons.iter_mut().find(|(a, _)| a == app) {
            Some(e) => e.1 = png,
            None => st.icons.push((app.to_string(), png)),
        }
        for c in st.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    fn launch(&self, id: u64, payload: &[u8]) {
        #[derive(serde::Deserialize)]
        struct LaunchApp {
            #[serde(rename = "bundleID")]
            bundle_id: String,
        }
        let Ok(req) = serde_json::from_slice::<LaunchApp>(payload) else { return };
        let st = self.state.lock().unwrap();
        let Some((app, name)) = st.apps.iter().find(|(a, _)| *a == req.bundle_id).cloned() else {
            println!("Client {id} asked to launch {:?}, which this host does not list.", req.bundle_id);
            return;
        };
        println!("Launching {name} for client {id}");
        let _ = self.control.send(Control::Launch(app));
    }

    /// The window list (from the GNOME Shell extension): sent to the devices when it changed. A
    /// streamed window that is gone stops the stream (the app asks for the Desktop then).
    pub fn set_windows(&self, list: Vec<HostWindow>) {
        let mut st = self.state.lock().unwrap();
        let mut windows = Vec::with_capacity(list.len());
        for w in &list {
            let wire = match st.wire_ids.get(&w.mutter_id) {
                Some(&id) => id,
                None => {
                    let id = st.next_wire_id;
                    st.next_wire_id += 1;
                    st.wire_ids.insert(w.mutter_id, id);
                    st.mutter_ids.insert(id, w.mutter_id);
                    id
                }
            };
            windows.push(protocol::WindowInfo {
                id: wire,
                title: w.title.clone(),
                app_name: w.app_name.clone(),
                bundle_id: w.app_id.clone(),
                width: w.width,
                height: w.height,
            });
        }
        if windows == st.windows {
            return;
        }
        st.windows = windows;
        if let StreamSource::Window(w) = st.active
            && !st.windows.iter().any(|x| x.id == w) {
                println!("Streaming: nothing (the window closed)");
                st.active = StreamSource::None;
                let _ = self.control.send(Control::Stop);
            }
        let msg = self.window_list(&st);
        for c in st.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// A window's thumbnail (any image the app's UIImage reads; PNG here) to every device.
    pub fn broadcast_thumbnail(&self, mutter_id: u64, image: &[u8]) {
        let st = self.state.lock().unwrap();
        let Some(&wire) = st.wire_ids.get(&mutter_id) else { return };
        let mut payload = wire.to_be_bytes().to_vec();
        payload.extend_from_slice(image);
        let msg = protocol::message(kind::THUMBNAIL, protocol::now(), false, &payload);
        for c in st.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// The capture side went back to the Desktop by itself (a window could not be streamed, or its
    /// stream ended): the devices are told.
    /// What the Desktop records: the main monitor, or the stop a device stepped to (a display).
    fn desktop_start(st: &State) -> Control {
        match st.stops.get(st.stop) {
            Some((Some(display), _)) => Control::Start(Source::Window(*display)),
            _ => Control::Start(Source::Desktop),
        }
    }

    /// The Desktop's stops: the main monitor first, then each other display (`mutter::desktop_stops`).
    pub fn set_desktop_stops(&self, stops: Vec<(Option<u64>, String)>) {
        let mut st = self.state.lock().unwrap();
        st.monitor_stops = stops;
        self.restop(&mut st);
    }

    /// GNOME's own screen-cast API is in use, so the Virtual Desktop can be made.
    pub fn set_virtual_available(&self) {
        let mut st = self.state.lock().unwrap();
        st.virtual_available = true;
        self.restop(&mut st);
        self.broadcast_settings(&st, None);
    }

    /// The size to make the Virtual Desktop at now (the capture side asks as it makes it).
    pub fn virtual_size(&self) -> VirtualSize {
        let mut st = self.state.lock().unwrap();
        let size = VirtualSize::of(st.viewport.as_ref(), st.settings.max_fps);
        st.desktop_made = Some(size);
        size
    }

    /// The extension runs (it moves windows) with GNOME's own API: a window can be staged.
    pub fn set_stage_available(&self, on: bool) {
        let mut st = self.state.lock().unwrap();
        if st.stage_available != on {
            st.stage_available = on;
            self.broadcast_settings(&st, None);
        }
    }

    /// A window streams from a monitor of its own (Virtual Display).
    fn staged(st: &State) -> bool {
        let StreamSource::Window(w) = st.active else { return false };
        st.settings.virtual_display
            && st.stage_available
            && st.viewport.is_some()
            && st.mutter_ids.get(&w).is_some_and(|m| Some(*m) != st.stage_failed)
    }

    /// Where the virtual monitor's place is kept: beside the settings (None: not kept).
    pub fn virtual_place_path(&self) -> Option<PathBuf> {
        self.state.lock().unwrap().settings_path.as_ref().map(|p| p.with_file_name("virtual-monitor.json"))
    }

    /// The monitor to stage the streamed window on now, if it is staged (the capture side asks as
    /// it records it); None before any viewport.
    /// `mutter_id`: the window being recorded; None unless it is the one picked (a Record for one
    /// picked before can come after another was).
    pub fn stage_size(&self, mutter_id: u64) -> Option<VirtualSize> {
        let mut st = self.state.lock().unwrap();
        if !Self::staged(&st) || Self::active_mutter_id(&st) != Some(mutter_id) {
            return None;
        }
        let size = Self::stage_size_of(&st, st.viewport.as_ref()?);
        st.stage_made = Some(size);
        Some(size)
    }

    /// The capture side could not stage this window: it is recorded again as a plain window.
    /// The staged window's monitor: its Aa size, grown to the window's minimum once it showed one.
    fn stage_size_of(st: &State, v: &Viewport) -> VirtualSize {
        let mut size = VirtualSize::window(v, st.settings.max_fps);
        if let Some((id, (w, h))) = st.stage_min
            && Self::active_mutter_id(st) == Some(id) {
            size.width = size.width.max(w.min(4096) * 2);
            size.height = size.height.max(h.min(4096) * 2);
        }
        size
    }

    /// The staged window `mutter_id` took `size` (points), bigger than its monitor (Sill for Mac
    /// grows its display once the same way): made again at least that big, so all of it shows.
    pub fn stage_grew(&self, mutter_id: u64, size: (i32, i32)) {
        let mut st = self.state.lock().unwrap();
        // Once (as Sill): an app that takes more than it is given every time is not chased.
        if Self::active_mutter_id(&st) != Some(mutter_id) || !Self::staged(&st) || st.stage_min.is_some_and(|(id, _)| id == mutter_id) {
            return;
        }
        st.stage_min = Some((mutter_id, size));
        let Some(v) = st.viewport.clone() else { return };
        let grown = Self::stage_size_of(&st, &v);
        if st.stage_made != Some(grown) {
            println!("Virtual Display: window {mutter_id} keeps {}×{} pt at least; its monitor made {}×{} pt.", size.0, size.1, grown.width / 2, grown.height / 2);
            st.stage_made = Some(grown);
            let _ = self.control.send(Control::Remake(Source::Window(mutter_id)));
        }
    }

    /// `remake`: it streams from a virtual monitor (recorded again as itself); false when it was
    /// refused before (a full-screen window), recorded as itself already.
    pub fn stage_failed(&self, mutter_id: u64, remake: bool) {
        let mut st = self.state.lock().unwrap();
        if Self::active_mutter_id(&st) != Some(mutter_id) {
            return; // picked away from meanwhile
        }
        st.stage_failed = Some(mutter_id);
        if remake {
            let _ = self.control.send(Control::Remake(Source::Window(mutter_id)));
        }
        if let Some(fit) = Self::fit_control(&st) {
            let _ = self.control.send(fit);
        }
        self.broadcast_settings(&st, None);
    }

    /// The streamed window's Mutter id.
    fn active_mutter_id(st: &State) -> Option<u64> {
        let StreamSource::Window(w) = st.active else { return None };
        st.mutter_ids.get(&w).copied()
    }

    fn virtual_shown(st: &State) -> bool {
        st.active == StreamSource::Desktop && st.stops.get(st.stop).is_some_and(|s| s.0 == Some(VIRTUAL_DESKTOP))
    }

    /// The stops again: the monitors', then the Virtual Desktop while it is on. The stop shown is
    /// kept while it is still there; gone, the Desktop goes back to the main one.
    fn restop(&self, st: &mut State) {
        let mut stops = st.monitor_stops.clone();
        if st.virtual_available && st.settings.virtual_desktop {
            stops.push((Some(VIRTUAL_DESKTOP), "Virtual".into()));
        }
        if st.stops == stops {
            return;
        }
        let shown = st.stops.get(st.stop).map(|s| s.0);
        let at = stops.iter().position(|s| Some(s.0) == shown);
        st.stops = stops;
        st.stop = at.unwrap_or(0);
        if at.is_none() && shown.flatten().is_some() && st.active == StreamSource::Desktop {
            println!("Desktop: its display went; back to the main one.");
            let _ = self.control.send(Control::Start(Source::Desktop));
        }
        let list = self.window_list(st);
        for c in st.clients.values() {
            let _ = c.tx.send(list.clone());
        }
    }

    /// Kind 47, the Desktop button tapped while the Desktop streams: the next stop, wrapping round.
    fn next_display(&self, id: u64) {
        let mut st = self.state.lock().unwrap();
        if st.active != StreamSource::Desktop || st.stops.len() < 2 {
            return;
        }
        st.stop = (st.stop + 1) % st.stops.len();
        println!("Desktop: {} ({} of {}), for client {id}.", st.stops[st.stop].1, st.stop + 1, st.stops.len());
        let _ = self.control.send(Self::desktop_start(&st));
        let list = self.window_list(&st);
        for c in st.clients.values_mut() {
            c.needs_keyframe = true;
            let _ = c.tx.send(list.clone());
        }
    }

    pub fn showing_desktop(&self) {
        let mut st = self.state.lock().unwrap();
        // The capture fell back to the main monitor, a stop that did not stream included.
        let stepped_back = std::mem::take(&mut st.stop) != 0;
        if st.active == StreamSource::None || (st.active == StreamSource::Desktop && !stepped_back) {
            return;
        }
        st.active = StreamSource::Desktop;
        println!("Streaming: the Desktop");
        let list = self.window_list(&st);
        for c in st.clients.values_mut() {
            c.needs_keyframe = true;
            let _ = c.tx.send(list.clone());
        }
    }

    /// One read of this machine's pointer (global logical pixels) against the streamed source's
    /// rectangle (None: nothing to judge it against, so off the stream). Every device but the one
    /// driving gets kind 26 when its payload changed. Whether the pointer is moving.
    pub fn pointer_sample(&self, p: (f64, f64), rect: Option<(f64, f64, f64, f64)>) -> bool {
        let mut st = self.state.lock().unwrap();
        let now = clock();
        st.pointer.read(p, now);
        let at = rect.map(|r| crate::pointer::fraction(p, r)).filter(|f| f.2).map(|f| (f.0, f.1));
        let driver = st.pointer.controller;
        for (id, c) in st.clients.iter_mut() {
            if driver == crate::pointer::Controller::Client(*id) {
                continue;
            }
            let payload = crate::pointer::payload(at, c.inputs_read);
            if c.last_pointer.as_deref() != Some(&payload[..]) {
                let _ = c.tx.send(protocol::message(kind::MAC_POINTER, protocol::now(), false, &payload));
                c.last_pointer = Some(payload);
            }
        }
        st.pointer.is_moving(now)
    }

    /// Shares the clipboard from now on: a device's text goes to `tx` to be written here.
    pub fn set_clipboard(&self, tx: mpsc::UnboundedSender<String>) {
        *self.clipboard.lock().unwrap() = Some(tx);
    }

    /// How many devices take this machine's copies.
    pub fn clipboard_subscribers(&self) -> usize {
        self.state.lock().unwrap().clients.values().filter(|c| c.clip_subscribed).count()
    }

    /// A copy made here, to every subscriber.
    pub fn broadcast_clipboard(&self, text: &str) {
        let Some(p) = crate::clipboard::payload(text) else { return };
        let msg = protocol::message(kind::CLIPBOARD, protocol::now(), false, &p);
        let st = self.state.lock().unwrap();
        for c in st.clients.values().filter(|c| c.clip_subscribed) {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// A device's kind 32: subscribe, stop, or its text becomes this machine's clipboard (and goes to
    /// the other subscribers). One line per subscription or stop, none per text, never contents.
    fn clipboard_from(&self, id: u64, payload: &[u8]) {
        use crate::clipboard::FromDevice;
        let Some(writer) = self.clipboard.lock().unwrap().clone() else { return };
        let mut st = self.state.lock().unwrap();
        let Some(c) = st.clients.get_mut(&id) else { return };
        let ask = crate::clipboard::host_receives(payload, &mut c.clip_arrivals, clock());
        let label = c.label.clone();
        match ask {
            FromDevice::Subscribe | FromDevice::Set(_) if !c.clip_subscribed => {
                c.clip_subscribed = true;
                println!("Clipboard: {label} shares the clipboard.");
            }
            FromDevice::Stop if c.clip_subscribed => {
                c.clip_subscribed = false;
                println!("Clipboard: {label} stopped sharing the clipboard.");
            }
            FromDevice::Refuse(why) => println!("Clipboard: refused a message from {label} ({why})."),
            _ => {}
        }
        if let FromDevice::Set(text) = ask {
            if let Some(p) = crate::clipboard::payload(&text) {
                let msg = protocol::message(kind::CLIPBOARD, protocol::now(), false, &p);
                for (other, c) in st.clients.iter().filter(|(o, c)| **o != id && c.clip_subscribed) {
                    let _ = other;
                    let _ = c.tx.send(msg.clone());
                }
            }
            let _ = writer.send(text);
        }
    }

    /// Takes trackpad gestures from now on (the window list says so).
    pub fn set_gestures(&self) {
        self.gestures.store(true, Ordering::Relaxed);
    }

    /// A device's three- or four-finger gesture (kind 28): one of Sill's six names, at most four a
    /// second per connection, as Sill for Mac.
    fn gesture(&self, id: u64, payload: &[u8]) {
        #[derive(serde::Deserialize)]
        struct TrackpadGesture {
            gesture: String,
        }
        const NAMES: [&str; 6] = ["swipeUp", "swipeDown", "swipeLeft", "swipeRight", "pinch", "spread"];
        if !self.gestures.load(Ordering::Relaxed) {
            return;
        }
        let Ok(g) = serde_json::from_slice::<TrackpadGesture>(payload) else { return };
        if !NAMES.contains(&g.gesture.as_str()) {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let Some(c) = st.clients.get_mut(&id) else { return };
        let now = clock();
        c.gesture_arrivals.retain(|t| now - t < 1.0);
        if c.gesture_arrivals.len() >= 4 {
            return;
        }
        c.gesture_arrivals.push(now);
        let label = c.label.clone();
        drop(st);
        println!("Gesture from {label}: {}", g.gesture);
        let _ = self.control.send(Control::Gesture(g.gesture));
    }

    /// The pointer's image changed: hotspot and size in points, and a PNG. Sent to every device
    /// when it differs from the last.
    pub fn set_cursor_shape(&self, (hx, hy, w, h): (f64, f64, f64, f64), png: &[u8]) {
        let mut p = Vec::with_capacity(16 + png.len());
        for v in [hx, hy, w, h] {
            p.extend_from_slice(&(v as f32).to_be_bytes());
        }
        p.extend_from_slice(png);
        let mut st = self.state.lock().unwrap();
        if st.cursor.as_ref() == Some(&p) {
            return;
        }
        let msg = protocol::message(kind::CURSOR_SHAPE, protocol::now(), false, &p);
        st.cursor = Some(p);
        for c in st.clients.values() {
            let _ = c.tx.send(msg.clone());
        }
    }

    /// Whether a source streams (the pointer is watched only then).
    pub fn streaming(&self) -> bool {
        self.state.lock().unwrap().active != StreamSource::None
    }

    /// Something streams to a device that plays this machine's sound.
    pub fn wants_audio(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.sound && st.settings.send_audio && st.active != StreamSource::None && st.clients.values().any(|c| c.audio)
    }

    /// What the sound is of: the streamed window's process, or this machine's whole sound (the
    /// Desktop, a monitor, a window whose process the extension does not say), or nothing yet (a
    /// window just picked, whose process is still being asked: never another app's meanwhile).
    pub fn sound_of(&self) -> SoundOf {
        let st = self.state.lock().unwrap();
        let window = match st.active {
            StreamSource::Window(w) => st.mutter_ids.get(&w).copied().filter(|m| m & (1 << 63) == 0).map(|m| (w, m)),
            _ => None,
        };
        match (window, st.sound_pid) {
            (None, _) => SoundOf::Everything,
            (Some((wire, w)), Some((id, Some(pid)))) if id == w => {
                SoundOf::Process(pid, st.windows.iter().find(|x| x.id == wire).map(|x| x.bundle_id.clone()).unwrap_or_default())
            }
            (Some((_, w)), Some((id, None))) if id == w => SoundOf::Everything,
            _ => SoundOf::Unknown,
        }
    }

    pub fn set_sound_pid(&self, window: Option<u64>, pid: Option<u32>) {
        self.state.lock().unwrap().sound_pid = window.map(|w| (w, pid));
    }

    /// This host sends sound from now on (its encoder opened): the devices' Send Audio switch shows.
    pub fn set_sound(&self) {
        let mut st = self.state.lock().unwrap();
        st.sound = true;
        self.broadcast_settings(&st, None);
    }

    /// One packet of sound (kind 43) to every device that plays it, the epoch's format first to
    /// one that has not had it. `at`: the wall clock of its first sample.
    pub fn broadcast_audio(&self, epoch: u16, format: &[u8], packets: &[u8], at: f64) {
        let mut st = self.state.lock().unwrap();
        let msg = protocol::message(kind::AUDIO, at, false, packets);
        for c in st.clients.values_mut().filter(|c| c.audio) {
            if c.audio_epoch != Some(epoch) {
                c.audio_epoch = Some(epoch);
                let _ = c.tx.send(protocol::message(kind::AUDIO, at, false, format));
            }
            let _ = c.tx.send(msg.clone());
        }
    }

    /// The streamed window's Mutter id, if a window streams, or the display's the Desktop shows on
    /// a stop other than the main monitor.
    pub fn active_window(&self) -> Option<u64> {
        let st = self.state.lock().unwrap();
        match st.active {
            StreamSource::Window(w) => st.mutter_ids.get(&w).copied(),
            StreamSource::Desktop => st.stops.get(st.stop).and_then(|s| s.0),
            StreamSource::None => None,
        }
    }

    /// How many devices are connected (thumbnails are made only then, and all again for a new one).
    pub fn client_count(&self) -> usize {
        self.state.lock().unwrap().clients.len()
    }

    fn window_command(&self, id: u64, payload: &[u8]) {
        #[derive(serde::Deserialize)]
        struct WindowCommand {
            id: u32,
            action: String,
        }
        let Ok(cmd) = serde_json::from_slice::<WindowCommand>(payload) else { return };
        let st = self.state.lock().unwrap();
        let Some(&m) = st.mutter_ids.get(&cmd.id) else { return };
        println!("Window command from client {id}: {:?} window {}", cmd.action, cmd.id);
        let _ = self.control.send(Control::WindowCommand(m, cmd.action));
    }

    fn remove(&self, id: u64, reason: &str) {
        let mut st = self.state.lock().unwrap();
        let Some(c) = st.clients.remove(&id) else { return };
        st.pointer.client_left(id);
        let _ = c.close.send(true);
        if let Some(tx) = self.input.lock().unwrap().as_ref() {
            let _ = tx.send(InputCmd::Left(id));
        }
        println!("Client left: {} ({reason})", c.label);
        if st.clients.is_empty() {
            // Any device since then (and maybe gone again, with its own wait) cancels a wait below.
            st.left_at += 1;
        }
        if let Some((wait, lock)) = self.lock_after.clone().filter(|_| st.clients.is_empty()) {
            println!("Locking: in {} s unless a device comes back.", wait.as_secs());
            let (state, left_at) = (self.state.clone(), st.left_at);
            thread::spawn(move || {
                thread::sleep(wait);
                let st = state.lock().unwrap();
                if st.clients.is_empty() && st.left_at == left_at {
                    drop(st);
                    println!("Locking: no device came back.");
                    lock();
                }
            });
        }
        if st.clients.is_empty() && st.active != StreamSource::None {
            if self.keep_streaming.is_zero() {
                Self::stop_unwatched(&mut st, &self.control);
            } else {
                // A window Aa sized goes back now, not when the wait ends: a device that comes back
                // sends its viewport on connecting, and the window is sized again. A staged one
                // stays on its monitor, which still streams.
                if matches!(st.active, StreamSource::Window(_)) && !Self::staged(&st) {
                    let _ = self.control.send(Control::Unfit);
                }
                let left_at = st.left_at;
                println!("Streaming: kept for {} s for a device to come back.", self.keep_streaming.as_secs());
                let (state, control, wait) = (self.state.clone(), self.control.clone(), self.keep_streaming);
                thread::spawn(move || {
                    thread::sleep(wait);
                    let mut st = state.lock().unwrap();
                    if st.clients.is_empty() && st.left_at == left_at && st.active != StreamSource::None {
                        Self::stop_unwatched(&mut st, &control);
                    }
                });
            }
        }
        self.reapply(&st);
    }

    fn stop_unwatched(st: &mut State, control: &Sender<Control>) {
        st.active = StreamSource::None;
        st.stop = 0; // a later session starts on the main monitor
        println!("Streaming: nothing (no devices)");
        let _ = control.send(Control::Stop);
    }

    /// The pairing door, when this host has one (TLS).
    pub fn pairing_door(&self) -> Option<Arc<PairingDoor>> {
        match &self.door {
            Door::Tls(d) => Some(d.clone()),
            Door::Plain => None,
        }
    }

    fn mac_info_message(&self, addresses: &[crate::remote::Address]) -> Option<Vec<u8>> {
        match &self.door {
            Door::Tls(d) => d.mac_info_message(addresses),
            Door::Plain => None,
        }
    }

    /// Away from home: says which addresses devices are told, and tells every device again when
    /// they change (a VPN up or down, another network). Looked at every 30 s.
    fn watch_addresses(&self) {
        let mut last = None;
        loop {
            let now = crate::remote::addresses();
            if last.as_ref() != Some(&now) {
                if !crate::remote::enabled() {
                    println!("Away from home: off (--no-remote); devices are not told this machine's addresses.");
                } else if now.is_empty() {
                    println!("Away from home: no address to give devices yet.");
                } else {
                    let list: Vec<String> = now.iter().map(|a| format!("{} ({})", a.host, a.via)).collect();
                    println!("Away from home: paired devices are told {} (--no-remote: never).", list.join(", "));
                }
                if last.is_some()
                    && let Some(m) = self.mac_info_message(&now) {
                        for c in self.state.lock().unwrap().clients.values() {
                            let _ = c.tx.send(m.clone());
                        }
                    }
                last = Some(now);
            }
            thread::sleep(Duration::from_secs(30));
        }
    }

    /// Sharing ended on this machine: every device is told why, in words the app shows as they are,
    /// and does not reconnect by itself (kind 22 with a reason it does not know, `reconnect` false);
    /// a tap on its row connects again. One that has not closed in 2 s is closed.
    pub fn sharing_ended(&self, why: Ended) {
        let name = &self.host_name;
        let (reason, message, line) = match why {
            Ended::Stopped => ("stopped", format!("Sharing was stopped on {name}. Tap it to connect again."),
                "Sharing was stopped here (GNOME's indicator): devices told; the next connection starts it again.".to_string()),
            Ended::Locked => ("locked", format!("{name} locked its screen. Unlock it, then tap it to connect again."),
                "The screen is locked: GNOME allows no screen sharing until it is unlocked; devices told.".to_string()),
            Ended::Failed(e) => ("unavailable", format!("{name} could not share its screen. Tap it to try again."),
                format!("Could not share the screen ({e}); devices told.")),
        };
        println!("{line}");
        let goodbye = serde_json::json!({ "reason": reason, "message": message, "reconnect": false });
        let msg = protocol::message(kind::GOODBYE, protocol::now(), false, goodbye.to_string().as_bytes());
        let ids: Vec<u64> = {
            let mut st = self.state.lock().unwrap();
            st.active = StreamSource::None;
            for c in st.clients.values_mut() {
                c.told_ended = true;
                let _ = c.tx.send(msg.clone());
            }
            st.clients.keys().copied().collect()
        };
        let server = self.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(2));
            for id in ids {
                server.remove(id, "sharing ended here");
            }
        });
    }

    /// Called from the capture thread with each encoded access unit.
    pub fn broadcast_access_unit(&self, au: &protocol::AccessUnit) {
        if au.frame.is_empty() {
            return;
        }
        let ts = protocol::now();
        let frame = protocol::message(kind::FRAME, ts, au.keyframe, &au.frame);
        let params = (au.keyframe && !au.parameter_sets.is_empty()).then(|| {
            protocol::message(kind::PARAMETER_SETS, ts, true, &protocol::encode_parameter_sets(&au.parameter_sets))
        });
        let mut want_keyframe = false;
        let (mut sent, mut dropped) = (0u64, 0u64);
        let mut st = self.state.lock().unwrap();
        if st.active == StreamSource::None {
            return;
        }
        for c in st.clients.values_mut() {
            if c.needs_keyframe {
                let Some(params) = params.as_ref() else { continue };
                let _ = c.tx.send(params.clone());
                c.needs_keyframe = false;
            } else if !au.keyframe && c.frames_in_flight.load(Ordering::SeqCst) > MAX_FRAMES_IN_FLIGHT {
                dropped += 1;
                c.needs_keyframe = true;
                want_keyframe = true;
                continue;
            } else if let Some(params) = params.as_ref() {
                let _ = c.tx.send(params.clone());
            }
            c.frames_in_flight.fetch_add(1, Ordering::SeqCst);
            let _ = c.tx.send(frame.clone());
            sent += 1;
        }
        st.sent += sent;
        st.dropped += dropped;
        if want_keyframe {
            let _ = self.control.send(Control::Keyframe);
        }
    }

    /// "net.sent N net.dropped M" since the last call, for the capture side's stats line.
    pub fn take_stats(&self) -> String {
        let mut st = self.state.lock().unwrap();
        let s = format!("net.sent {} net.dropped {}", st.sent, st.dropped);
        st.sent = 0;
        st.dropped = 0;
        s
    }

    fn tick_loop(&self) {
        loop {
            thread::sleep(TICK_INTERVAL);
            let tick = protocol::message(kind::TICK, protocol::now(), false, &[]);
            let mut evict = Vec::new();
            {
                let st = self.state.lock().unwrap();
                let streaming = st.active != StreamSource::None;
                for (id, c) in &st.clients {
                    if streaming {
                        let _ = c.tx.send(tick.clone());
                    }
                    let stuck = c.frames_in_flight.load(Ordering::SeqCst) > 0
                        && c.last_drain.lock().unwrap().elapsed() > EVICT_AFTER
                        && c.connected_at.elapsed() > EVICT_GRACE;
                    if stuck {
                        evict.push(*id);
                    }
                }
            }
            for id in evict {
                self.remove(id, "no frame drained for 4 s");
            }
        }
    }
}

/// "bitrate 15 → 40 Mbps per 60 fps, resolution Standard → Retina".
fn describe_change(a: &Settings, b: &Settings) -> String {
    let mut parts = Vec::new();
    if a.bitrate != b.bitrate {
        parts.push(format!("bitrate {} → {} Mbps per 60 fps", a.bitrate / 1_000_000, b.bitrate / 1_000_000));
    }
    if a.capture_scale != b.capture_scale {
        let name = |s: &Settings| if s.retina() { "Retina" } else { "Standard" };
        parts.push(format!("resolution {} → {}", name(a), name(b)));
    }
    if a.max_fps != b.max_fps {
        parts.push(format!("frame rate limit {} → {}", a.max_fps, b.max_fps));
    }
    if a.send_audio != b.send_audio {
        parts.push(format!("Send Audio {}", if b.send_audio { "on" } else { "off" }));
    }
    if a.virtual_display != b.virtual_display {
        parts.push(format!("Virtual Display {}", if b.virtual_display { "on" } else { "off" }));
    }
    if a.virtual_desktop != b.virtual_desktop {
        parts.push(format!("Virtual Desktop {}", if b.virtual_desktop { "on" } else { "off" }));
    }
    parts.join(", ")
}

/// One message: the header, then its payload (refused past Sill's cap for client messages).
pub async fn read_message<R: AsyncRead + Unpin>(rd: &mut R) -> std::io::Result<(protocol::Header, Vec<u8>)> {
    let mut header = [0u8; protocol::HEADER_LEN];
    rd.read_exact(&mut header).await?;
    let h = protocol::Header::parse(&header);
    if h.len > protocol::MAX_CLIENT_PAYLOAD {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "message too large"));
    }
    let mut payload = vec![0u8; h.len];
    rd.read_exact(&mut payload).await?;
    Ok((h, payload))
}

/// Sill's client stats format: "7/80 ms", "–" for a second without a sample.
fn median_and_worst(median: i64, worst: Option<i64>) -> String {
    match worst {
        None => format!("{median} ms"),
        Some(w) if median < 0 => if w < 0 { "–".into() } else { format!("–/{w} ms") },
        Some(w) => format!("{median}/{} ms", w.max(median)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddrV4, TcpStream as StdStream};
    use std::sync::mpsc::{self as smpsc, Receiver};

    fn read_message(s: &mut StdStream) -> (protocol::Header, Vec<u8>) {
        let mut h = [0u8; protocol::HEADER_LEN];
        s.read_exact(&mut h).unwrap();
        let h = protocol::Header::parse(&h);
        let mut p = vec![0u8; h.len];
        s.read_exact(&mut p).unwrap();
        (h, p)
    }

    /// Reads until a message of `want` arrives, skipping ticks and others.
    fn read_until(s: &mut StdStream, want: u8) -> (protocol::Header, Vec<u8>) {
        loop {
            let m = read_message(s);
            if m.0.kind == want {
                return m;
            }
        }
    }

    fn start() -> (Server, Receiver<Control>, SocketAddr) {
        let (ctx, crx) = smpsc::channel();
        let server = Server::new("test host".into(), ctx, Door::Plain, None);
        let addr = server.listen(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        (server, crx, addr)
    }

    fn select_desktop(s: &mut StdStream) {
        let m = protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"desktop":{}}"#);
        s.write_all(&m).unwrap();
    }

    fn au(keyframe: bool) -> protocol::AccessUnit {
        protocol::AccessUnit {
            parameter_sets: if keyframe { vec![vec![0x40, 1], vec![0x42, 1], vec![0x44, 1]] } else { vec![] },
            frame: vec![0, 0, 0, 2, if keyframe { 0x26 } else { 0x02 }, 1],
            keyframe,
        }
    }

    #[test]
    fn session_like_the_app() {
        let (server, crx, addr) = start();
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        // First message: the window list, nothing streaming.
        let (h, p) = read_message(&mut s);
        assert_eq!(h.kind, kind::WINDOW_LIST);
        let list: WindowList = serde_json::from_slice(&p).unwrap();
        assert_eq!(list.active, StreamSource::None);
        assert_eq!(list.mac_name, "test host");

        // Ping is echoed as pong with the same payload.
        s.write_all(&protocol::message(kind::PING, 0.0, false, &1.5f64.to_be_bytes())).unwrap();
        let (_, p) = read_until(&mut s, kind::PONG);
        assert_eq!(p, 1.5f64.to_be_bytes());

        // The device asks for the Desktop: the capture side is told to start, the list says so.
        select_desktop(&mut s);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop));
        let (_, p) = read_until(&mut s, kind::WINDOW_LIST);
        assert_eq!(serde_json::from_slice::<WindowList>(&p).unwrap().active, StreamSource::Desktop);

        // A delta before any keyframe is withheld; the keyframe comes with its parameter sets.
        server.broadcast_access_unit(&au(false));
        server.broadcast_access_unit(&au(true));
        let (h, p) = read_until(&mut s, kind::PARAMETER_SETS);
        assert!(h.keyframe);
        assert_eq!(p, protocol::encode_parameter_sets(&au(true).parameter_sets));
        let (h, p) = read_until(&mut s, kind::FRAME);
        assert!(h.keyframe);
        assert_eq!(p, au(true).frame);
        server.broadcast_access_unit(&au(false));
        let (h, _) = read_until(&mut s, kind::FRAME);
        assert!(!h.keyframe);

        // Ticks flow while streaming.
        read_until(&mut s, kind::TICK);

        // The last client leaving stops the capture.
        drop(s);
        let mut got_stop = false;
        while let Ok(c) = crx.recv_timeout(Duration::from_secs(2)) {
            if c == Control::Stop {
                got_stop = true;
                break;
            }
        }
        assert!(got_stop);
    }

    #[test]
    fn the_stream_waits_for_a_device_to_come_back() {
        let (ctx, crx) = smpsc::channel();
        let server = Server::new("test host".into(), ctx, Door::Plain, None).keep_streaming(Duration::from_millis(600));
        let addr = server.listen(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_until(&mut s, kind::WINDOW_LIST);
        select_desktop(&mut s);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop));
        let stops = |within: Duration| {
            let end = Instant::now() + within;
            std::iter::from_fn(|| crx.recv_timeout(end.saturating_duration_since(Instant::now())).ok()).any(|c| c == Control::Stop)
        };

        // Gone, and back within the wait: the list says the Desktop still streams, and nothing stops.
        drop(s);
        thread::sleep(Duration::from_millis(300));
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (_, p) = read_until(&mut s, kind::WINDOW_LIST);
        assert_eq!(serde_json::from_slice::<WindowList>(&p).unwrap().active, StreamSource::Desktop);
        assert!(!stops(Duration::from_millis(700)), "the first wait ended a stream a device came back to");

        // Gone for good: it stops once the wait is over, not before.
        drop(s);
        assert!(!stops(Duration::from_millis(300)));
        assert!(stops(Duration::from_secs(2)));
    }

    #[test]
    fn the_session_locks_unless_a_device_comes_back() {
        let (ctx, _crx) = smpsc::channel();
        let (ltx, lrx) = smpsc::channel();
        let ltx = Mutex::new(ltx);
        let server = Server::new("test host".into(), ctx, Door::Plain, None)
            .lock_after(Duration::from_millis(600), move || ltx.lock().unwrap().send(()).unwrap());
        let addr = server.listen(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        let connect = || {
            let mut s = StdStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            read_until(&mut s, kind::WINDOW_LIST);
            s
        };
        // Back within the wait: no lock.
        drop(connect());
        thread::sleep(Duration::from_millis(300));
        let s = connect();
        assert!(lrx.recv_timeout(Duration::from_millis(700)).is_err(), "locked while a device was back");
        // Gone for good: one lock, once the wait is over.
        drop(s);
        assert!(lrx.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(lrx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(lrx.recv_timeout(Duration::from_millis(800)).is_err());
    }

    #[test]
    fn a_window_goes_back_as_the_last_device_leaves() {
        let (ctx, crx) = smpsc::channel();
        let server = Server::new("test host".into(), ctx, Door::Plain, None).keep_streaming(Duration::from_secs(60));
        {
            let mut st = server.state.lock().unwrap();
            st.wire_ids.insert(77, 1);
            st.mutter_ids.insert(1, 77);
        }
        let addr = server.listen(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_until(&mut s, kind::WINDOW_LIST);
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Window(77)));
        drop(s);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Unfit, "not after the 60 s wait");
    }

    /// A display's id, as the capture side makes them (its top bit set).
    const DISPLAY: u64 = 1 << 63 | 7;

    #[test]
    fn the_desktop_button_steps_through_the_monitors() {
        let (server, crx, addr) = start();
        server.set_desktop_stops(vec![(None, "Main".into()), (Some(DISPLAY), "LG".into())]);
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let list = |s: &mut StdStream| serde_json::from_slice::<WindowList>(&read_until(s, kind::WINDOW_LIST).1).unwrap();
        let first = list(&mut s);
        assert_eq!((first.desktop_displays, first.desktop_display), (Some(2), Some(1)));
        assert_eq!(first.desktop_display_names.unwrap(), ["Main", "LG"]);
        // A step while nothing streams does nothing.
        s.write_all(&protocol::message(kind::NEXT_DISPLAY, 0.0, false, &[])).unwrap();
        select_desktop(&mut s);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop));
        assert_eq!(list(&mut s).desktop_display, Some(1));
        s.write_all(&protocol::message(kind::NEXT_DISPLAY, 0.0, false, &[])).unwrap();
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Window(DISPLAY)));
        let l = list(&mut s);
        assert_eq!((l.active, l.desktop_display), (StreamSource::Desktop, Some(2)));
        s.write_all(&protocol::message(kind::NEXT_DISPLAY, 0.0, false, &[])).unwrap();
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop), "round to the main one");
        assert_eq!(list(&mut s).desktop_display, Some(1));
    }

    #[test]
    fn the_virtual_desktop_is_the_last_stop_and_follows_the_device() {
        let (server, crx, addr) = start();
        server.set_desktop_stops(vec![(None, "Main".into())]);
        server.set_virtual_available();
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let list = |s: &mut StdStream| serde_json::from_slice::<WindowList>(&read_until(s, kind::WINDOW_LIST).1).unwrap();
        // The encoder's settings come and go with the viewports' rates.
        let next = || loop {
            match crx.recv_timeout(Duration::from_secs(2)) {
                Ok(Control::Apply(_)) => continue,
                other => break other.ok(),
            }
        };
        let settings = |s: &mut StdStream| serde_json::from_slice::<serde_json::Value>(&read_until(s, kind::HOST_SETTINGS).1).unwrap();
        assert_eq!(list(&mut s).desktop_virtual, None, "off by default");
        let first = settings(&mut s);
        assert_eq!((&first["settings"]["virtualDesktop"], &first["sessionPaired"]), (&false.into(), &false.into()));
        // An unpaired session (the plain door's) may not turn it on.
        s.write_all(&protocol::message(kind::CHANGE_SETTINGS, 0.0, false, br#"{"token":1,"virtualDesktop":true}"#)).unwrap();
        assert_eq!(settings(&mut s)["settings"]["virtualDesktop"], false);
        server.state.lock().unwrap().clients.values_mut().for_each(|c| c.paired = true);
        s.write_all(&protocol::message(kind::CHANGE_SETTINGS, 0.0, false, br#"{"token":1,"virtualDesktop":true}"#)).unwrap();
        let l = list(&mut s);
        assert_eq!((l.desktop_displays, l.desktop_virtual), (Some(2), Some(2)));
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744,"fps":120}"#)).unwrap();
        select_desktop(&mut s);
        assert_eq!(next().unwrap(), Control::Start(Source::Desktop));
        s.write_all(&protocol::message(kind::NEXT_DISPLAY, 0.0, false, &[])).unwrap();
        assert_eq!(next().unwrap(), Control::Start(Source::Window(VIRTUAL_DESKTOP)));
        // The capture side asks its size as it makes it: the panel's, grown to 800 points.
        assert_eq!(server.virtual_size(), VirtualSize { width: 2436, height: 1600, hz: 120 });
        // Turned: made again; the same size again: left as it is.
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":744,"height":1133,"fps":120}"#)).unwrap();
        assert_eq!(next().unwrap(), Control::Remake(Source::Window(VIRTUAL_DESKTOP)));
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":744,"height":1133,"fps":120}"#)).unwrap();
        assert_eq!(next(), None);
        // Max FPS 60: made again at the new rate, and the settings say so.
        s.write_all(&protocol::message(kind::CHANGE_SETTINGS, 0.0, false, br#"{"token":3,"maxFPS":60}"#)).unwrap();
        assert_eq!(next().unwrap(), Control::Remake(Source::Window(VIRTUAL_DESKTOP)));
        assert_eq!(server.virtual_size().hz, 60);
        let mut hz = settings(&mut s);
        while hz["virtualDesktopState"]["hz"] != 60 { hz = settings(&mut s); }
        // Turned off while it shows: back to the main monitor.
        s.write_all(&protocol::message(kind::CHANGE_SETTINGS, 0.0, false, br#"{"token":2,"virtualDesktop":false}"#)).unwrap();
        assert_eq!(next().unwrap(), Control::Start(Source::Desktop));
        while list(&mut s).desktop_virtual.is_some() {} // the lists sent before it
    }

    #[test]
    fn window_stage_sizes() {
        let v = |width, height, scale| Viewport { width, height, scale, fps: Some(120), room: None };
        let pts = |v: &Viewport| { let s = VirtualSize::window(v, 120); (s.width / 2, s.height / 2, s.hz) };
        assert_eq!(pts(&v(1133.0, 744.0, Some(0.75))), (1511, 992, 120));
        assert_eq!(pts(&v(1133.0, 744.0, None)), (1133, 744, 120), "Aa Off: 1:1");
        assert_eq!(pts(&v(100.0, 5000.0, Some(1.0))), (200, 4096, 120));
        // Mutter offers scale 2 only from 800×480 points of area: grown to it, its shape kept.
        assert_eq!(pts(&v(1133.0, 744.0, Some(1.5))), (765, 503, 120));
        assert_eq!(pts(&v(200.0, 200.0, Some(1.0))), (620, 620, 120));
        let s = VirtualSize::window(&v(1133.0, 744.0, None), 120);
        assert_eq!((s.width, s.height), (2266, 1488));
    }

    /// A server with window 1 (Mutter's 77) listed, the Virtual Display on and available, and a
    /// device connected that sent a viewport at Aa 0.75.
    fn staging() -> (Server, Receiver<Control>, StdStream) {
        let (ctx, crx) = smpsc::channel();
        // The stream outlives the last device, as by default.
        let server = Server::new("test host".into(), ctx, Door::Plain, None).keep_streaming(Duration::from_secs(60));
        let addr = server.listen(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        {
            let mut st = server.state.lock().unwrap();
            st.wire_ids.insert(77, 1);
            st.mutter_ids.insert(1, 77);
            st.settings.virtual_display = true;
        }
        server.set_stage_available(true);
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_until(&mut s, kind::WINDOW_LIST);
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744,"scale":0.75}"#)).unwrap();
        thread::sleep(Duration::from_millis(100));
        (server, crx, s)
    }

    /// The next control that is not the encoder's settings.
    fn next_control(crx: &Receiver<Control>, within: Duration) -> Option<Control> {
        loop {
            match crx.recv_timeout(within) {
                Ok(Control::Apply(_)) => continue,
                other => return other.ok(),
            }
        }
    }

    #[test]
    fn a_staged_window_follows_aa() {
        let (server, crx, mut s) = staging();
        let pick = |s: &mut StdStream, src: &[u8]| s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, src)).unwrap();
        pick(&mut s, br#"{"window":{"_0":1}}"#);
        // Remake, not Start: after a stop the capture side still holds this window as its source.
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None, "no Fit: the stage sizes it");
        assert_eq!(server.stage_size(77).map(|v| (v.width / 2, v.height / 2)), Some((1511, 992)));
        assert_eq!(server.stage_size(88), None, "a Record for another window than the one picked");
        // Another Aa: made again; the same one: left as it is.
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744,"scale":1.0}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744,"scale":1.0}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None);
        // Refused before recording (full screen): plain already, so no Remake; Aa fits it.
        server.stage_failed(77, false);
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Fit(77, 1133, 744)));
        server.state.lock().unwrap().stage_failed = None;
        // Staging failed: recorded again as a plain window, until it is picked anew.
        server.stage_failed(77, true);
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Fit(77, 1133, 744)), "plain: Aa fits it");
        assert_eq!(server.stage_size(77), None);
        // Picked again (out of full screen, say): staged again.
        pick(&mut s, br#"{"window":{"_0":1}}"#);
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert!(server.stage_size(77).is_some());
        server.stage_failed(77, true);
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        pick(&mut s, br#"{"desktop":{}}"#);
        pick(&mut s, br#"{"window":{"_0":1}}"#);
        thread::sleep(Duration::from_millis(200));
        assert!(server.stage_size(77).is_some());
    }

    #[test]
    fn a_window_bigger_than_its_stage_gets_a_monitor_it_fits() {
        let (server, crx, mut s) = staging();
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(server.stage_size(77).map(|v| (v.width / 2, v.height / 2)), Some((1511, 992)));
        // Calibre keeps 1600 pt wide at least: made again at that width, the height as it was.
        server.stage_grew(77, (1600, 900));
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(server.stage_size(77).map(|v| (v.width / 2, v.height / 2)), Some((1600, 992)));
        server.stage_grew(77, (1700, 900));
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None, "grown once only");
        // The same viewport again: no remake (the minimum is kept).
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744,"scale":0.75}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None);
        // Another window picked: its minimum is forgotten.
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"desktop":{}}"#)).unwrap();
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(server.stage_size(77).map(|v| (v.width / 2, v.height / 2)), Some((1511, 992)));
    }

    #[test]
    fn staging_needs_the_switch() {
        let (server, crx, mut s) = staging();
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        // Turned off while it streams: a plain window again, and Aa fits it.
        s.write_all(&protocol::message(kind::CHANGE_SETTINGS, 0.0, false, br#"{"token":1,"virtualDisplay":false}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Fit(77, 1511, 992)));
        assert_eq!(server.stage_size(77), None);
    }

    #[test]
    fn a_staged_window_is_not_sent_home_while_it_streams() {
        let (server, crx, mut s) = staging();
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        server.stage_size(77);
        // Aa Off: made again at the panel's size, and no Unfit (it would send the window home).
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None);
        // The last device leaves (the stream kept 60 s): no Unfit either.
        drop(s);
        assert_eq!(next_control(&crx, Duration::from_millis(500)), None);
    }

    #[test]
    fn a_late_stage_failure_for_another_window_is_ignored() {
        let (server, crx, mut s) = staging();
        server.state.lock().unwrap().wire_ids.insert(88, 2);
        server.state.lock().unwrap().mutter_ids.insert(2, 88);
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":2}}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(88))));
        server.stage_failed(77, true);
        assert_eq!(next_control(&crx, Duration::from_millis(300)), None, "window 77 no longer streams");
        assert!(server.stage_size(88).is_some(), "88 is still staged");
    }

    #[test]
    fn a_window_picked_before_any_viewport_is_staged_when_one_comes() {
        let (server, crx, addr) = start();
        {
            let mut st = server.state.lock().unwrap();
            st.wire_ids.insert(77, 1);
            st.mutter_ids.insert(1, 77);
            st.settings.virtual_display = true;
        }
        server.set_stage_available(true);
        let mut s = StdStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_until(&mut s, kind::WINDOW_LIST);
        s.write_all(&protocol::message(kind::SELECT_SOURCE, 0.0, false, br#"{"window":{"_0":1}}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Start(Source::Window(77))), "no size yet: plain");
        assert_eq!(server.stage_size(77), None);
        s.write_all(&protocol::message(kind::VIEWPORT, 0.0, false, br#"{"width":1133,"height":744}"#)).unwrap();
        assert_eq!(next_control(&crx, Duration::from_secs(2)), Some(Control::Remake(Source::Window(77))));
        assert!(server.stage_size(77).is_some());
    }

    #[test]
    fn virtual_desktop_sizes() {
        let v = |width, height, fps| Viewport { width, height, scale: None, fps, room: None };
        let of = |v: Option<&Viewport>| { let s = VirtualSize::of(v, 120); (s.width / 2, s.height / 2, s.hz) };
        assert_eq!(of(Some(&v(1366.0, 1024.0, Some(120)))), (1366, 1024, 120));
        assert_eq!(of(Some(&v(1133.4, 744.0, None))), (1218, 800, 60), "an iPad mini: grown to 800");
        assert_eq!(of(Some(&v(8000.0, 4500.0, Some(240)))), (4096, 2304, 120), "shrunk to 4096; the rate held to the limit");
        assert_eq!(of(Some(&v(5000.0, 100.0, Some(10)))), (4096, 800, 24), "no device's shape: each side held");
        assert_eq!(of(None), (1920, 1080, 60));
        assert_eq!(VirtualSize::of(Some(&v(1000.0, 1000.0, Some(120))), 60).hz, 60);
    }

    #[test]
    fn joining_client_asks_for_keyframe() {
        let (_server, crx, addr) = start();
        let mut a = StdStream::connect(addr).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_message(&mut a);
        select_desktop(&mut a);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop));
        let mut b = StdStream::connect(addr).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (_, p) = read_message(&mut b);
        assert_eq!(serde_json::from_slice::<WindowList>(&p).unwrap().active, StreamSource::Desktop);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Keyframe);
    }

    #[test]
    fn a_device_told_sharing_ended_starts_nothing() {
        let (server, crx, addr) = start();
        let mut a = StdStream::connect(addr).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_message(&mut a);
        select_desktop(&mut a);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop));
        server.sharing_ended(Ended::Stopped);
        // Seen 2026-11-15: the app picked the Desktop again in the 2 s before it was let go.
        select_desktop(&mut a);
        assert!(crx.recv_timeout(Duration::from_millis(500)).is_err(), "GNOME's stop is kept");
        let mut b = StdStream::connect(addr).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        read_message(&mut b);
        select_desktop(&mut b);
        assert_eq!(crx.recv_timeout(Duration::from_secs(2)).unwrap(), Control::Start(Source::Desktop), "a new connection starts it");
    }

    #[test]
    fn stats_format() {
        assert_eq!(median_and_worst(7, Some(80)), "7/80 ms");
        assert_eq!(median_and_worst(-1, Some(-1)), "–");
        assert_eq!(median_and_worst(-1, Some(9)), "–/9 ms");
        assert_eq!(median_and_worst(7, None), "7 ms");
    }

    #[test]
    fn apps_icons_and_aa() {
        let icon = icon_message("org.gnome.Calculator.desktop", b"PNG");
        assert_eq!(icon[0], kind::APP_ICON);
        assert_eq!(&icon[14..16], &28u16.to_be_bytes());
        assert_eq!(&icon[16..44], b"org.gnome.Calculator.desktop");
        assert_eq!(&icon[44..], b"PNG");
        let apps = apps_message(&[("org.gnome.Calculator.desktop".into(), "Calculator".into())]);
        let v: serde_json::Value = serde_json::from_slice(&apps[14..]).unwrap();
        assert_eq!(v, serde_json::json!([{"name": "Calculator", "bundleID": "org.gnome.Calculator.desktop"}]));

        let (tx, _rx) = std::sync::mpsc::channel();
        let server = Server::new("test".into(), tx, Door::Plain, None);
        let mut st = server.state.lock().unwrap();
        st.wire_ids.insert(77, 1);
        st.mutter_ids.insert(1, 77);
        st.viewport = Some(Viewport { width: 1180.0, height: 760.0, scale: Some(1.5), fps: None, room: None });
        assert_eq!(Server::fit_control(&st), None, "the Desktop is never resized");
        st.active = StreamSource::Window(1);
        assert_eq!(Server::fit_control(&st), Some(Control::Fit(77, 787, 507)));
        st.viewport.as_mut().unwrap().scale = None;
        assert_eq!(Server::fit_control(&st), None, "no Aa yet: the window is left alone");
    }
}