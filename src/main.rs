//! sill-linux: streams this Linux desktop to the Sill app.

use sill_linux::door::PairingDoor;
use sill_linux::identity::{self, Identity};
use sill_linux::input::CommandKey;
use sill_linux::server::{Control, Door, Server};
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::mpsc;

const USAGE: &str = "usage: sill-linux [--port N] [--name NAME] [--open | --plain] [--no-advertise]
                  [--view-only | --command-key ctrl|super] [--show-cursor] [--keep-all-taps]
                  [--choose-screen] [--no-notifications] [--portal] [--monitor CONNECTOR] [--no-clipboard]
                  [--no-remote] [--keep-streaming SECONDS] [--no-audio] [--lock-when-left 5|30]
       sill-linux --install-service [options above]   run in the background, from login on
       sill-linux --uninstall-service
       sill-linux --install-extension                 GNOME: list single windows in the app's bar
       sill-linux --forget-devices

  --port N          TCP port of the door (default 47460)
  --name NAME       the name the app shows (default: this machine's hostname)
  --open            TLS, but any device connects without pairing (TXT p=0)
  --plain           plain TCP, no pairing: only a Debug build of the app connects
  --no-advertise    do not register _sill._tcp with Avahi (connect by address instead)
  --view-only       stream only; ask for no remote control (taps and keys from devices are ignored)
  --command-key K   what the device's Command key is here: ctrl (default: ⌘C copies) or super
  --show-cursor     draw this machine's pointer into the picture (off: the app draws its own)
  --keep-all-taps   click on every tap the app sends, also one that ends a slow pointer move
  --choose-screen   ask which screen to share again (with several monitors), and keep the answer
  --no-notifications  the pairing code only on this terminal, not as a desktop notification
  --portal          capture through the desktop portal even on GNOME (default there: GNOME's own
                    screen-cast API, which needs no dialog and streams single windows)
  --monitor C       with GNOME's API, the monitor to stream as the Desktop (a connector, e.g. DP-3)
  --no-clipboard    share nothing of the clipboard with devices (GNOME, with the extension: on)
  --no-audio        send this machine's sound to no device (on: while the app's Send Audio is on)
  --keep-streaming S  keep streaming S seconds after the last device leaves (default 60; 0: stop
                    at once), so the app back from the background is on the same window again
  --lock-when-left S  lock this session S seconds (5 or 30) after the last device leaves, unless
                    one comes back first (default: never)
  --forget-devices  remove every paired device, then exit

By default the door speaks TLS and a device pairs once with a code this terminal shows (TXT p=1),
as the App Store build of the Sill app expects. Quality, resolution and frame rate are set from the
app's Settings panel and kept in ~/.local/state/sill-linux/settings.json.";

#[derive(PartialEq)]
enum Mode {
    Paired,
    Open,
    Plain,
}

struct Args {
    port: u16,
    name: String,
    advertise: bool,
    mode: Mode,
    forget: bool,
    input: Option<CommandKey>,
    show_cursor: bool,
    keep_all_taps: bool,
    choose_screen: bool,
    notifications: bool,
    portal: bool,
    monitor: Option<String>,
    service: Option<bool>,
    extension: bool,
    clipboard: bool,
    keep_streaming: u64,
    lock_when_left: Option<u64>,
    audio: bool,
    /// The arguments to keep in the service's command line.
    pass: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args { port: 47460, name: hostname(), advertise: true, mode: Mode::Paired, forget: false, input: Some(CommandKey::Ctrl), show_cursor: false, keep_all_taps: false, choose_screen: false, notifications: true, portal: false, monitor: None, service: None, extension: false, clipboard: true, keep_streaming: 60, lock_when_left: None, audio: true, pass: Vec::new() };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut taken = None;
        let mut value = |name: &str| {
            let v = it.next().ok_or_else(|| format!("{name} needs a value"));
            if let Ok(v) = &v {
                taken = Some(v.clone());
            }
            v
        };
        match arg.as_str() {
            "--port" => {
                a.port = value("--port")?.parse().map_err(|_| "bad --port")?;
                if a.port == 0 {
                    return Err("--port must be 1 to 65535".into());
                }
            }
            "--name" => a.name = value("--name")?,
            "--open" => a.mode = Mode::Open,
            "--plain" => a.mode = Mode::Plain,
            "--no-advertise" => a.advertise = false,
            "--forget-devices" => a.forget = true,
            "--view-only" => a.input = None,
            "--show-cursor" => a.show_cursor = true,
            "--keep-all-taps" => a.keep_all_taps = true,
            "--choose-screen" => a.choose_screen = true,
            "--portal" => a.portal = true,
            "--monitor" => a.monitor = Some(value("--monitor")?),
            "--no-notifications" => a.notifications = false,
            "--no-clipboard" => a.clipboard = false,
            "--no-audio" => a.audio = false,
            "--keep-streaming" => {
                a.keep_streaming = value("--keep-streaming")?.parse().map_err(|_| "--keep-streaming is a number of seconds")?;
                if a.keep_streaming > 3600 {
                    return Err("--keep-streaming is at most 3600 seconds".into());
                }
            }
            "--lock-when-left" => {
                a.lock_when_left = Some(match value("--lock-when-left")?.as_str() {
                    "5" => 5,
                    "30" => 30,
                    _ => return Err("--lock-when-left is 5 or 30 seconds".into()),
                })
            }
            "--no-remote" => sill_linux::remote::set_enabled(false),
            "--install-service" => {
                a.service = Some(true);
                continue;
            }
            "--uninstall-service" => {
                a.service = Some(false);
                continue;
            }
            "--install-extension" => {
                a.extension = true;
                continue;
            }
            "--command-key" => {
                a.input = Some(match value("--command-key")?.as_str() {
                    "ctrl" => CommandKey::Ctrl,
                    "super" => CommandKey::Super,
                    _ => return Err("--command-key is ctrl or super".into()),
                })
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument {other}")),
        }
        // Kept for the service's command line (not the one-off ones).
        if !matches!(arg.as_str(), "--choose-screen" | "--forget-devices") {
            a.pass.push(arg.clone());
            if let Some(v) = taken {
                a.pass.push(v);
            }
        }
    }
    Ok(a)
}

static CHOOSE_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "Linux".into())
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };

    if args.extension {
        if let Err(e) = sill_linux::service::install_extension() {
            eprintln!("Could not install the extension: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    match args.service {
        Some(true) => {
            if let Err(e) = sill_linux::service::install(&args.pass) {
                eprintln!("Could not install the service: {e:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(false) => {
            if let Err(e) = sill_linux::service::uninstall() {
                eprintln!("Could not remove the service: {e:#}");
                std::process::exit(1);
            }
            return;
        }
        None => {}
    }
    sill_linux::notify::set_enabled(args.notifications);

    let state = identity::state_dir();
    if args.forget {
        match std::fs::remove_file(state.join("paired.json")) {
            Ok(()) => println!("Forgot every paired device ({}).", state.join("paired.json").display()),
            Err(_) => println!("No paired devices."),
        }
        // A running host keeps its list, and its sessions, until it starts again (Sill's finding 10).
        match sill_linux::service::restart_if_running() {
            Ok(()) => println!("The service, if it was running, started again without them."),
            Err(e) => println!("Could not restart the service ({e:#}); a sill-linux started by hand keeps them until it starts again."),
        }
        return;
    }

    let (door, txt) = match args.mode {
        Mode::Plain => (Door::Plain, vec![]),
        Mode::Paired | Mode::Open => {
            let identity = Identity::load_or_create(&state).unwrap_or_else(|e| {
                eprintln!("Cannot load or make this host's identity in {}: {e:#}", state.display());
                std::process::exit(1)
            });
            let require = args.mode == Mode::Paired;
            let txt = vec![format!("p={}", if require { 1 } else { 0 }), format!("r={}", identity.recognition_tag())];
            let door = PairingDoor::new(identity, require, args.name.clone(), args.port).unwrap_or_else(|e| {
                eprintln!("Cannot set up TLS: {e:#}");
                std::process::exit(1)
            });
            (Door::Tls(door), txt)
        }
    };

    let (control_tx, control_rx) = mpsc::channel::<Control>();
    let mut server = Server::new(args.name.clone(), control_tx, door.clone(), Some(state.join("settings.json")))
        .keep_streaming(std::time::Duration::from_secs(args.keep_streaming));
    if let Some(s) = args.lock_when_left {
        server = server.lock_after(std::time::Duration::from_secs(s), sill_linux::mutter::lock_screen);
    }
    let addr = match server.listen(SocketAddr::from((Ipv6Addr::UNSPECIFIED, args.port))) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Cannot listen on port {}: {e}", args.port);
            std::process::exit(1);
        }
    };
    match &door {
        Door::Plain => println!("Listening on port {} as \"{}\": plain TCP, only a Debug build of the Sill app connects.", addr.port(), args.name),
        Door::Tls(d) if d.require_pairing => println!(
            "Listening on port {} as \"{}\": TLS, pairing required ({} paired; Mac ID {}).",
            addr.port(),
            args.name,
            d.paired_count(),
            d.identity.mac_id
        ),
        Door::Tls(d) => println!(
            "Listening on port {} as \"{}\": TLS, open to any device without pairing (Mac ID {}).",
            addr.port(),
            args.name,
            d.identity.mac_id
        ),
    }
    let _advert = if args.advertise { sill_linux::advertise::publish(&args.name, addr.port(), &txt) } else { None };
    quit_on_signal(server.clone());

    CHOOSE_SCREEN.store(args.choose_screen, std::sync::atomic::Ordering::Relaxed);
    #[cfg(feature = "capture")]
    {
        sill_linux::capture::set_force_portal(args.portal);
        sill_linux::capture::set_monitor(args.monitor.clone());
        sill_linux::capture::set_share_clipboard(args.clipboard);
    }
    run_capture(&server, control_rx, args.input, args.show_cursor, args.keep_all_taps, args.audio);
}

/// Ctrl-C, a service stop (SIGTERM) or a hangup: devices get the goodbye and their held keys go
/// up, then this process ends. A second signal ends it at once.
fn quit_on_signal(server: Server) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        rt.block_on(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut int), Ok(mut term), Ok(mut hup)) =
                (signal(SignalKind::interrupt()), signal(SignalKind::terminate()), signal(SignalKind::hangup()))
            else {
                return;
            };
            tokio::select! { _ = int.recv() => {}, _ = term.recv() => {}, _ = hup.recv() => {} }
            server.quit();
            // The goodbyes and the key ups go out; a second signal does not wait.
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(300)) => {}
                _ = int.recv() => {}, _ = term.recv() => {}
            }
            // `_exit`, not `exit`: the libraries' exit handlers (GL, CUDA, GStreamer) hung with
            // their threads still running (2026-10-17). Nothing is left to save: settings and
            // pairings are written as they change.
            use std::io::Write;
            let _ = std::io::stdout().flush();
            unsafe { libc::_exit(0) };
        });
    });
}

#[cfg(feature = "capture")]
fn run_capture(server: &Server, control: mpsc::Receiver<Control>, input: Option<CommandKey>, show_cursor: bool, keep_all_taps: bool, audio: bool) {
    sill_linux::capture::set_show_cursor(show_cursor);
    sill_linux::capture::set_choose_screen(CHOOSE_SCREEN.load(std::sync::atomic::Ordering::Relaxed));
    sill_linux::capture::set_keep_all_taps(keep_all_taps);
    if audio {
        let sound = server.clone();
        std::thread::Builder::new().name("audio".into()).spawn(move || sill_linux::audio::run(sound)).expect("a thread");
    }
    if let Err(e) = sill_linux::capture::run(server, control, input) {
        eprintln!("Capture failed: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(not(feature = "capture"))]
fn run_capture(_server: &Server, control: mpsc::Receiver<Control>, _input: Option<CommandKey>, _show_cursor: bool, _keep_all_taps: bool, _audio: bool) {
    eprintln!("Built without the capture feature: serving the door with no picture.");
    for c in control {
        println!("Control: {c:?}");
    }
}
