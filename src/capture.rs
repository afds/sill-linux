//! The Desktop: the screen-cast portal hands over a PipeWire stream of one monitor, and a
//! GStreamer pipeline turns it into HEVC access units for the server.
//!
//! pipewiresrc (DMA-BUF for NVENC, else shared memory) → valve (closed while nobody watches) → scaler and `size` filter (Retina or
//! Standard, on the GPU for NVENC) → HEVC encoder (NVENC, else VA-API, else x265; Main profile, no
//! B-frames, low latency) → h265parse (parameter sets before every IDR, one access unit per
//! buffer, Annex-B) → appsink → `protocol::convert_annex_b` → `Server::broadcast_access_unit`.
//!
//! The portal asks once; its restore token (persist mode 2) is kept in
//! `$XDG_STATE_HOME/sill-linux/restore-token`, so later runs start without the dialog.

use crate::protocol;
use crate::input::{Action, CommandKey, Translator};
use crate::server::{Apply, Control, Ended, HostWindow, InputCmd, Server, Source, VirtualSize, VIRTUAL_DESKTOP};
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, NotifyPointerAxisOptions, RemoteDesktop, SelectDevicesOptions, StartOptions};
use ashpd::desktop::Session;
use std::collections::HashMap;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, StartCastOptions};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use ashpd::enumflags2::BitFlags;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A keyframe asked for less than this after the last one is folded into it.
const KEYFRAME_SPACING: Duration = Duration::from_millis(250);
/// Nothing streaming this long closes GNOME's session (its sharing indicator goes), so the app's
/// quick reconnects (another network path, back from another app) keep it.
const IDLE_GRACE: Duration = Duration::from_secs(3);

struct PortalCast {
    /// The portal's PipeWire remote; None: this process's own PipeWire connection (Mutter's API).
    fd: Option<OwnedFd>,
    node: u32,
    size: Option<(i32, i32)>,
    /// The Virtual Desktop's pixels and rate: its stream takes the size the pipeline's caps fix.
    mode: Option<VirtualSize>,
}

/// The size `pipewiresrc` hands over (the stream's own pixels), width << 32 | height: what the
/// portal's absolute motion is given in. 0 before the first frame.
static CAPTURED_SIZE: AtomicU64 = AtomicU64::new(0);

/// The region a window stream's buffers show (Mutter draws a window into a buffer the size of the
/// stream and says where, as each buffer's crop): x, y, width, height, 16 bits each; 0 for none.
static CROP: AtomicU64 = AtomicU64::new(0);

fn pack_crop((x, y, w, h): (u32, u32, u32, u32)) -> u64 {
    ((x as u64 & 0xffff) << 48) | ((y as u64 & 0xffff) << 32) | ((w as u64 & 0xffff) << 16) | (h as u64 & 0xffff)
}

fn unpack_crop(v: u64) -> Option<(u32, u32, u32, u32)> {
    (v != 0).then_some(((v >> 48) as u32 & 0xffff, (v >> 32) as u32 & 0xffff, (v >> 16) as u32 & 0xffff, v as u32 & 0xffff))
}

/// The part of the buffers the devices see (a window's crop): positions from a device are
/// fractions of it. None: the whole buffer.
static INPUT_REGION: std::sync::Mutex<Option<(f64, f64, f64, f64)>> = std::sync::Mutex::new(None);

fn input_region() -> Option<(f64, f64, f64, f64)> {
    *INPUT_REGION.lock().unwrap()
}

/// The streamed window's frame inside its buffer (from the extension, kept current by
/// `watch_windows`), so the picture leaves out the window's shadow.
static FRAME_INSETS: std::sync::Mutex<Option<(u64, crate::shell::Insets)>> = std::sync::Mutex::new(None);

/// A window's crop waits this long without changing before the encoder follows it (a resize
/// changes it with every frame).
const CROP_SETTLE: Duration = Duration::from_millis(200);
/// A window stream whose buffers carry no crop streams whole after this.
const CROP_WAIT: Duration = Duration::from_millis(500);

fn captured_size() -> Option<(f64, f64)> {
    let v = CAPTURED_SIZE.load(Ordering::Relaxed);
    (v != 0).then_some(((v >> 32) as f64, (v & 0xffff_ffff) as f64))
}

/// `input`: the Command key's meaning, or None for view only (no remote control asked for).
pub fn run(server: &Server, control: Receiver<Control>, input: Option<CommandKey>) -> Result<()> {
    let (mut cast, input_tx, recorder) = start_capture(server.clone(), input)?;
    if let Some(tx) = input_tx {
        server.set_input(tx);
    }
    // GNOME's API has no stream yet (one opens when a device picks a source).
    if recorder.is_none() {
        match cast.size {
            Some((w, h)) => println!("Screen cast: PipeWire node {}, {w}×{h}.", cast.node),
            None => println!("Screen cast: PipeWire node {}.", cast.node),
        }
    }

    gst::init().context("GStreamer init")?;
    let mut apply = server.current_apply();
    let (formats, encoder_desc, name) = encoder()?;
    server.set_software_encoder(name.contains("software"));
    let gl = name.starts_with("NVENC");
    // NVENC takes the compositor's DMA-BUF straight into GL (zero copy; also the only way frames
    // keep coming while a fullscreen window is shown by direct scanout, mutter #3074), falling back
    // to shared memory if that does not negotiate. SILL_LINUX_SHM=1 forces shared memory.
    let mut dmabuf = gl && std::env::var_os("SILL_LINUX_SHM").is_none();
    let mut streaming = false;
    let mut source = Source::Desktop;
    let mut announced = None;
    let mut failed_starts = 0;
    // GNOME's session is opened only while a device streams.
    if let Some(rec) = recorder.as_ref() {
        match idle(server, &control, rec, &mut apply)? {
            Some((c, s)) => (cast, source, streaming) = (c, s, true),
            None => return Ok(()),
        }
    }
    loop {
        if announced != Some(dmabuf) {
            println!("Encoder: {name}, {}.", if dmabuf { "DMA-BUF through GL" } else { "shared memory" });
            announced = Some(dmabuf);
        }
        // Standard is the monitor's logical size; a window streams at its own size.
        let logical = if source == Source::Desktop || is_display(source) || cast.mode.is_some() { cast.size } else { None };
        let shape = TailShape { gl, dmabuf, formats, encoder: encoder_desc.clone(), logical, crop: None };
        let outcome = run_pipeline(server, &control, &cast, &shape, &mut apply, &mut streaming, source, recorder.as_ref())?;
        failed_starts = if matches!(outcome, Outcome::StartFailed(_)) { failed_starts + 1 } else { 0 };
        let switch_to = match outcome {
            Outcome::Ended => break,
            Outcome::StartFailed(why) if failed_starts >= 3 => bail!("starting the pipeline: {why}"),
            Outcome::StartFailed(why) => {
                println!("The stream would not start ({why}); a fresh one of the Desktop.");
                server.showing_desktop();
                Source::Desktop
            }
            Outcome::NoDmaBuf(why) if dmabuf && source == Source::Desktop => {
                println!("DMA-BUF did not work here ({why}); using shared memory.");
                dmabuf = false;
                continue;
            }
            Outcome::NoDmaBuf(why) if source == Source::Desktop => bail!(why),
            Outcome::NoDmaBuf(why) | Outcome::SourceEnded(why) => {
                println!("The stream ended ({why}); back to the Desktop.");
                server.showing_desktop();
                Source::Desktop
            }
            Outcome::Switch(s) => s,
            outcome @ (Outcome::Idle | Outcome::StoppedHere) => {
                if matches!(outcome, Outcome::StoppedHere) {
                    // GNOME ends the session itself when the screen locks.
                    let rec = recorder.as_ref().expect("only GNOME's API idles");
                    server.sharing_ended(if screen_locked(rec) { Ended::Locked } else { Ended::Stopped });
                }
                let rec = recorder.as_ref().expect("only GNOME's API idles");
                match idle(server, &control, rec, &mut apply)? {
                    Some((c, s)) => (cast, source, streaming) = (c, s, true),
                    None => break,
                }
                continue;
            }
        };
        let Some(rec) = recorder.as_ref() else {
            println!("Windows stream only through GNOME's own screen-cast API (not with --portal); the Desktop keeps streaming.");
            continue;
        };
        match record(rec, switch_to) {
            Ok(c) => {
                match c.size {
                    Some((w, h)) => println!("Screen cast: PipeWire node {}, {w}×{h}.", c.node),
                    None => println!("Screen cast: PipeWire node {}.", c.node),
                }
                cast = c;
                source = switch_to;
            }
            Err(e) => {
                println!("Could not stream that window: {e:#}; back to the Desktop.");
                // The old stream still runs when the new one failed; a fresh one either way.
                match record(rec, Source::Desktop) {
                    Ok(c) => {
                        cast = c;
                        source = Source::Desktop;
                        server.showing_desktop();
                    }
                    // The screen locked meanwhile, say: the devices are told, as in `idle`.
                    Err(e) => {
                        server.sharing_ended(if screen_locked(rec) { Ended::Locked } else { Ended::Failed(format!("{e:#}")) });
                        match idle(server, &control, rec, &mut apply)? {
                            Some((c, s)) => (cast, source, streaming) = (c, s, true),
                            None => break,
                        }
                    }
                }
            }
        }
    }
    drop(cast);
    Ok(())
}

enum Outcome {
    Ended,
    /// A device picked another source.
    Switch(Source),
    /// A stream ended: a window closed, or a monitor went (the Desktop's too, GNOME's API only).
    SourceEnded(String),
    /// The pipeline failed before its first frame (with DMA-BUF: try shared memory).
    NoDmaBuf(String),
    /// GNOME's stream would not start (it went meanwhile, say).
    StartFailed(String),
    /// Nothing has streamed for `IDLE_GRACE`: GNOME's session closes.
    Idle,
    /// GNOME's session was closed here (its sharing indicator's stop): the devices are told.
    StoppedHere,
}

/// Nothing streams: GNOME's session is closed (its sharing indicator goes) until a device picks a
/// source, then a fresh one records it. None: the host is ending.
fn idle(server: &Server, control: &Receiver<Control>, rec: &Recorder, apply: &mut Apply) -> Result<Option<(PortalCast, Source)>> {
    let _ = rec.send(RecReq::Close);
    loop {
        let req = match control.recv() {
            Err(_) => return Ok(None),
            Ok(Control::Start(source) | Control::Remake(source)) => {
                let tried = record(rec, source).map(|c| (c, source)).or_else(|e| {
                    if source == Source::Desktop {
                        return Err(e);
                    }
                    println!("Could not stream that window: {e:#}; the Desktop instead.");
                    server.showing_desktop();
                    record(rec, Source::Desktop).map(|c| (c, Source::Desktop))
                });
                match tried {
                    Ok(started) => return Ok(Some(started)),
                    // The devices are told and this host waits for the next connection: GNOME
                    // refuses sessions while the screen is locked.
                    Err(e) => {
                        let ended = if screen_locked(rec) { Ended::Locked } else { Ended::Failed(format!("{e:#}")) };
                        server.sharing_ended(ended);
                    }
                }
                continue;
            }
            Ok(Control::Apply(a)) => {
                *apply = a;
                continue;
            }
            Ok(Control::Stop | Control::Keyframe) => continue,
            Ok(Control::WindowCommand(id, action)) => RecReq::Command(id, action),
            Ok(Control::Launch(app)) => RecReq::Launch(app),
            Ok(Control::Gesture(name)) => RecReq::Gesture(name),
            // Its Start failed: nothing streams to fit to.
            Ok(Control::Fit(..) | Control::Unfit) => continue,
        };
        let _ = rec.send(req);
    }
}

/// Whether the screen is locked (asked of the GNOME session's task).
fn screen_locked(rec: &Recorder) -> bool {
    let (tx, rx) = mpsc::channel();
    if rec.send(RecReq::Locked(tx)).is_err() {
        return false;
    }
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
}

/// Whether GNOME's session still runs: a stream that failed with it gone was stopped here.
fn session_alive(rec: &Recorder) -> bool {
    let (tx, rx) = mpsc::channel();
    if rec.send(RecReq::Alive(tx)).is_err() {
        return true;
    }
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or(true)
}

fn run_pipeline(
    server: &Server,
    control: &Receiver<Control>,
    cast: &PortalCast,
    shape: &TailShape,
    apply: &mut Apply,
    streaming: &mut bool,
    source: Source,
    recorder: Option<&Recorder>,
) -> Result<Outcome> {
    let mut shape = shape.clone();
    let shape = &mut shape;
    // A staged window (`mode`) streams as a monitor: its monitor is the window.
    let window = source != Source::Desktop && !is_display(source) && cast.mode.is_none();
    CROP.store(0, Ordering::Relaxed);
    CAPTURED_SIZE.store(0, Ordering::Relaxed);
    *INPUT_REGION.lock().unwrap() = None;
    // The source half stays for the whole run: the PipeWire stream and the valve (closed while
    // nobody watches; it passes caps on, so opening it renegotiates nothing). The fd stays open in
    // `cast` for as long as the pipeline runs (pipewiresrc dups it).
    let memory = if shape.dmabuf { "keepalive-time=500 ! video/x-raw(memory:DMABuf)" } else { "always-copy=true keepalive-time=500 ! video/x-raw" };
    let memory = match cast.mode {
        Some(m) => format!("{memory},width={},height={},max-framerate={}/1", m.width, m.height, m.hz),
        None => memory.to_string(),
    };
    // The upload and colour conversion stay too (a new glupload would not take the running
    // DMA-BUF format): a new tail starts from plain RGBA in GL memory, or raw video.
    let head = if shape.gl {
        // From DMA-BUF, glupload's direct import (an external-oes texture) is the one that gives
        // EGL the buffer's modifier: NVIDIA's buffers are tiled, and the other import read them as
        // linear (garbage, 2026-10-17).
        let upload = if shape.dmabuf { "glupload ! video/x-raw(memory:GLMemory),texture-target=external-oes" } else { "glupload" };
        format!("{upload} ! glcolorconvert ! capsfilter name=head caps=video/x-raw(memory:GLMemory),format=RGBA,texture-target=2D")
    } else {
        let first = shape.formats.split(',').next().unwrap_or("I420");
        format!("videoconvert ! capsfilter name=head caps=video/x-raw,format={first}")
    };
    let description = format!(
        "pipewiresrc {fd} path={node} {memory} ! valve name=gate drop={drop} drop-mode=forward-sticky-events ! {head}",
        fd = cast.fd.as_ref().map(|f| format!("fd={}", f.as_raw_fd())).unwrap_or_default(),
        node = cast.node,
        drop = true,
    );
    let pipeline = gst::parse::launch(&description)
        .context("building the pipeline")?
        .dynamic_cast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let gate = pipeline.by_name("gate").ok_or_else(|| anyhow!("no valve"))?;
    let head = pipeline.by_name("head").ok_or_else(|| anyhow!("no head"))?;
    if let Some(pad) = head.static_pad("src") {
        // A new tail asks upstream to renegotiate as it links: stopped here, the half that stays
        // keeps its caps (a renegotiating pipewiresrc failed or reconnected).
        pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| match info.event() {
            Some(e) if e.type_() == gst::EventType::Reconfigure => gst::PadProbeReturn::Drop,
            _ => gst::PadProbeReturn::Ok,
        });
    }

    // Counters for the once-a-second line (buffers out of pipewiresrc, encoded units), the
    // captured size for input, and the frame-rate limit (frames sooner than it are dropped before
    // the encoder; the compositor sends at most its refresh rate anyway).
    let captured = Arc::new(AtomicU64::new(0));
    let encoded = Arc::new(AtomicU64::new(0));
    let encoded_total = Arc::new(AtomicU64::new(0));
    let min_interval_us = Arc::new(AtomicU64::new(0));
    if let Some(pad) = gate.static_pad("sink") {
        let c = captured.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            c.fetch_add(1, Ordering::Relaxed);
            if let Some(m) = info.buffer().and_then(|b| b.meta::<gst_video::VideoCropMeta>()) {
                let (x, y, w, h) = m.rect();
                CROP.store(pack_crop((x, y, w & !1, h & !1)), Ordering::Relaxed);
            }
            if let Some(s) = pad.current_caps().and_then(|c| c.structure(0).map(|s| s.to_owned()))
                && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height")) {
                    CAPTURED_SIZE.store(((w as u64) << 32) | h as u64, Ordering::Relaxed);
                }
            gst::PadProbeReturn::Ok
        });
    }
    if let Some(pad) = gate.static_pad("src") {
        // A new tail asks upstream to renegotiate as it links; pipewiresrc would then renegotiate
        // its PipeWire stream (and fail, or reconnect): the tail takes the caps as they are.
        pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| match info.event() {
            Some(e) if e.type_() == gst::EventType::Reconfigure => gst::PadProbeReturn::Drop,
            _ => gst::PadProbeReturn::Ok,
        });
        let interval = min_interval_us.clone();
        let last = Arc::new(std::sync::Mutex::new(None::<Instant>));
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let min = Duration::from_micros(interval.load(Ordering::Relaxed));
            let mut last = last.lock().unwrap();
            let now = Instant::now();
            if last.is_some_and(|l| now.duration_since(l) < min) {
                return gst::PadProbeReturn::Drop;
            }
            *last = Some(now);
            gst::PadProbeReturn::Ok
        });
    }
    let set_rate = |a: &Apply| {
        // 90 % of the frame interval: a frame a little early is not dropped.
        min_interval_us.store(900_000 / a.fps.max(1) as u64, Ordering::Relaxed);
    };
    set_rate(apply);
    let counters = (encoded.clone(), encoded_total.clone());
    let mut tail = build_tail(shape, apply, server, &counters)?;
    pipeline.add(&tail.bin)?;
    head.link(&tail.bin).context("linking the encoder")?;
    describe(shape, apply);
    let mut last_stats = Instant::now();

    // The system clock, not the one pipewiresrc offers: PipeWire's stops while the compositor sends
    // nothing (a still screen), and pipewiresrc's keep-alive resend waits on the pipeline clock.
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let _ = pipeline.set_state(gst::State::Null);
        // GNOME's stream can go while it starts (a virtual monitor removed meanwhile): a fresh one.
        if recorder.is_some() {
            return Ok(Outcome::StartFailed(e.to_string()));
        }
        return Err(anyhow::Error::new(e).context("starting the pipeline"));
    }
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    let mut last_keyframe = Instant::now() - KEYFRAME_SPACING;
    let mut keyframe_pending = *streaming;
    // A window streams once its region is known (its first frame would be the whole buffer).
    let mut waiting_crop = window;
    let started = Instant::now();
    let mut seen_crop: (u64, Instant) = (0, Instant::now());
    let mut gate_open = false;
    let mut stopped_at = (!*streaming).then(Instant::now);
    let mut last_alive_look = Instant::now();
    let mut alive_ask: Option<mpsc::Receiver<bool>> = None;
    let result = loop {
        match control.recv_timeout(Duration::from_millis(50)) {
            Ok(Control::Start(s)) if s != source => {
                *streaming = true;
                break Ok(Outcome::Switch(s));
            }
            // Recorded anew though it streams: a new size, or a window staged or unstaged.
            Ok(Control::Remake(s)) => {
                *streaming = true;
                break Ok(Outcome::Switch(s));
            }
            Ok(Control::WindowCommand(id, action)) => {
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Command(id, action));
                }
            }
            Ok(Control::Launch(app)) => {
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Launch(app));
                }
            }
            Ok(Control::Gesture(name)) => {
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Gesture(name));
                }
            }
            Ok(Control::Fit(id, w, h)) => {
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Fit(id, w, h));
                }
            }
            Ok(Control::Unfit) => {
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Release);
                }
            }
            Ok(Control::Start(_)) => {
                *streaming = true;
                stopped_at = None;
                keyframe_pending = true;
            }
            Ok(Control::Stop) => {
                *streaming = false;
                stopped_at = Some(Instant::now());
                if let Some(rec) = recorder {
                    let _ = rec.send(RecReq::Release);
                }
            }
            Ok(Control::Keyframe) => keyframe_pending = true,
            Ok(Control::Apply(a)) if a != *apply => {
                let new_size = a.retina != apply.retina;
                *apply = a;
                set_rate(apply);
                if new_size {
                    // A resolution change replaces the tail: changing the size live failed in
                    // GStreamer (the scaler would not renegotiate mid-stream, then pipewiresrc
                    // renegotiated and the capture ended, Retina → Standard, 2026-10-17).
                    gate_open = false;
                    match replace_tail(&pipeline, &gate, &head, tail, shape, apply, server, &counters) {
                        Ok(t) => tail = t,
                        Err(e) => break Err(e.context("changing the resolution")),
                    }
                } else {
                    set_bitrate(&tail.enc, apply.kbps());
                }
                describe(shape, apply);
                keyframe_pending = true;
            }
            Ok(Control::Apply(_)) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Ok(Outcome::Ended),
        }
        if window {
            let now = Instant::now();
            let observed = CROP.load(Ordering::Relaxed);
            if observed != seen_crop.0 {
                seen_crop = (observed, now);
            }
            let insets = match source {
                Source::Window(id) => FRAME_INSETS.lock().unwrap().filter(|(w, _)| *w == id).map(|(_, i)| i),
                Source::Desktop => None,
            };
            let wanted = unpack_crop(observed)
                .filter(|c| c.2 >= 2 && c.3 >= 2)
                .map(|c| insets.map(|i| i.frame_in(c)).unwrap_or(c));
            let have = shape.crop.map(|c| c.0);
            if let Some((x, y, w, h)) = wanted && wanted != have && now.duration_since(seen_crop.1) >= CROP_SETTLE {
                let buffers = captured_size().map(|(bw, bh)| (bw as u32, bh as u32)).unwrap_or((x + w, y + h));
                // Standard: the window's logical size (the buffers' pixels over the monitor's scale).
                let ratio = match cast.size {
                    Some((lw, _)) if lw > 0 => (buffers.0 as f64 / lw as f64).max(1.0),
                    _ => 1.0,
                };
                let even = |v: f64| ((v.round() as i32) & !1).max(2);
                shape.crop = Some(((x, y, w, h), buffers));
                // A window stream takes positions in the window's logical buffer coordinates (a
                // monitor stream in its own pixels): at scale 2 the frame is half the crop.
                let region = insets.map(|i| i.frame_logical()).unwrap_or((0.0, 0.0, w as f64 / ratio, h as f64 / ratio));
                *INPUT_REGION.lock().unwrap() = Some(region);
                shape.logical = Some((even(region.2), even(region.3)));
                gate_open = false;
                match replace_tail(&pipeline, &gate, &head, tail, shape, apply, server, &counters) {
                    Ok(t) => tail = t,
                    Err(e) => break Err(e.context("cropping to the window")),
                }
                describe(shape, apply);
                waiting_crop = false;
                keyframe_pending = true;
            } else if waiting_crop && wanted.is_none() && captured_size().is_some() && started.elapsed() >= CROP_WAIT {
                waiting_crop = false; // no crop: the buffers are the window
            }
        }
        let open = *streaming && !waiting_crop;
        if open != gate_open {
            gate.set_property("drop", !open);
            gate_open = open;
        }
        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let (cap, enc) = (captured.swap(0, Ordering::Relaxed), encoded.swap(0, Ordering::Relaxed));
            if *streaming {
                let inputs = INPUT_EVENTS.swap(0, Ordering::Relaxed);
                println!("[1s] cap {cap} enc {enc} {} in {inputs}", server.take_stats());
            }
        }
        if keyframe_pending && last_keyframe.elapsed() >= KEYFRAME_SPACING {
            keyframe_pending = false;
            last_keyframe = Instant::now();
            let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
            tail.sink.send_event(event);
        }
        let mut failure = None;
        while let Some(msg) = bus.pop() {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(e) => failure = Some(format!("{} ({:?})", e.error(), e.debug())),
                MessageView::Eos(_) => failure = Some("the screen cast ended (the portal session was closed)".into()),
                _ => {}
            }
        }
        // Once a second too: a stopped session's stream may just go quiet (pipewiresrc keeps
        // resending its last frame).
        // Once a second it is asked and its answer read on a later pass, so a busy GNOME task
        // (an Aa fit) never holds up this loop; a failure waits for the answer.
        if let Some(r) = recorder {
            if failure.is_some() {
                if !session_alive(r) {
                    break Ok(Outcome::StoppedHere);
                }
            } else if let Some(rx) = &alive_ask {
                match rx.try_recv() {
                    Ok(false) => break Ok(Outcome::StoppedHere),
                    Ok(true) | Err(mpsc::TryRecvError::Disconnected) => alive_ask = None,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            } else if last_alive_look.elapsed() >= Duration::from_secs(1) {
                last_alive_look = Instant::now();
                let (tx, rx) = mpsc::channel();
                if r.send(RecReq::Alive(tx)).is_ok() {
                    alive_ask = Some(rx);
                }
            }
        }
        if recorder.is_some() && !*streaming && stopped_at.is_some_and(|t| t.elapsed() >= IDLE_GRACE) {
            break Ok(Outcome::Idle);
        }
        if let Some(why) = failure {
            // A window closed, or a monitor went (the Desktop's too): GNOME's API records anew.
            if source != Source::Desktop || (recorder.is_some() && encoded_total.load(Ordering::Relaxed) > 0) {
                break Ok(Outcome::SourceEnded(why));
            }
            if encoded_total.load(Ordering::Relaxed) == 0 {
                break Ok(Outcome::NoDmaBuf(why));
            }
            break Err(anyhow!(why));
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// What every tail is made of.
#[derive(Clone)]
struct TailShape {
    gl: bool,
    dmabuf: bool,
    formats: &'static str,
    encoder: String,
    /// Standard's size; None: the stream's own.
    logical: Option<(i32, i32)>,
    /// A window's region in the buffers (even sizes) and the buffers' size.
    crop: Option<((u32, u32, u32, u32), (u32, u32))>,
}

/// The crop of a GL texture: the output's texture coordinates mapped into the region.
// highp: mediump (16-bit floats on GLES, what NVIDIA's EGL gives GStreamer) cannot address a
// 1,000+ px texture's pixels, so every sample fell between them and window streams came out soft
// (32.8 dB against a plain crop; highp: identical). Not behind GL_FRAGMENT_PRECISION_HIGH, which
// NVIDIA's GLES leaves undefined.
const CROP_SHADER: &str = "#ifdef GL_ES
precision highp float;
#endif
varying vec2 v_texcoord;
uniform sampler2D tex;
uniform float cx;
uniform float cy;
uniform float cw;
uniform float ch;
void main () {
  gl_FragColor = texture2D (tex, vec2 (cx + v_texcoord.x * cw, cy + v_texcoord.y * ch));
}
";

/// The half after the valve: scaler, size, encoder, parser, appsink. Rebuilt for a resolution
/// change.
struct Tail {
    bin: gst::Bin,
    enc: gst::Element,
    sink: gst_app::AppSink,
}

fn describe(shape: &TailShape, a: &Apply) {
    let res = match (a.retina, shape.logical) {
        (false, Some((w, h))) => format!("Standard ({w}×{h})"),
        (false, None) => "Standard".to_string(),
        (true, _) => "Retina (the stream's own size)".to_string(),
    };
    let res = match shape.crop {
        Some(((_, _, w, h), _)) => format!("{res}, the window's {w}×{h}"),
        None => res,
    };
    println!("Stream settings: {res}, up to {} fps, {} Mbit/s.", a.fps, a.kbps() / 1000);
}

/// The bitrate asked for, at most what the encoder takes (x265enc stops at 102,400 kbit/s, under
/// Extreme's 150 Mbit/s).
fn set_bitrate(enc: &gst::Element, kbps: u32) {
    let max = enc
        .find_property("bitrate")
        .and_then(|p| p.downcast::<gst::glib::ParamSpecUInt>().ok())
        .map_or(u32::MAX, |p| p.maximum());
    enc.set_property("bitrate", kbps.min(max));
}

fn build_tail(shape: &TailShape, a: &Apply, server: &Server, counters: &(Arc<AtomicU64>, Arc<AtomicU64>)) -> Result<Tail> {
    let size = match (a.retina, shape.logical) {
        (false, Some((w, h))) => format!(",width={w},height={h}"),
        _ => String::new(),
    };
    let scale = match (shape.gl, shape.crop) {
        (true, None) => format!("glcolorscale ! video/x-raw(memory:GLMemory),format=RGBA{size}"),
        (true, Some(((_, _, w, h), _))) => format!(
            "glshader name=crop ! video/x-raw(memory:GLMemory),format=RGBA,width={w},height={h} \
             ! glcolorscale ! video/x-raw(memory:GLMemory),format=RGBA{size}"
        ),
        (false, crop) => {
            let first = shape.formats.split(',').next().unwrap_or("I420");
            let cut = match crop {
                Some(((x, y, w, h), (bw, bh))) => {
                    format!("videocrop left={x} top={y} right={} bottom={} ! ", bw.saturating_sub(x + w), bh.saturating_sub(y + h))
                }
                None => String::new(),
            };
            format!("{cut}videoscale ! video/x-raw,format={first}{size}")
        }
    };
    let encoder = shape.encoder.clone();
    let description = format!(
        "{scale} ! {encoder} ! video/x-h265,profile=main ! h265parse config-interval=-1 \
         ! video/x-h265,stream-format=byte-stream,alignment=au ! appsink name=sink sync=false max-buffers=4 drop=false"
    );
    let bin = gst::parse::bin_from_description(&description, true).context("building the encoder")?;
    let enc = bin.by_name("enc").ok_or_else(|| anyhow!("no encoder"))?;
    set_bitrate(&enc, a.kbps());
    if let (Some(shader), Some(((x, y, w, h), (bw, bh)))) = (bin.by_name("crop"), shape.crop) {
        let f = |v: u32, of: u32| v as f32 / of.max(1) as f32;
        shader.set_property("fragment", CROP_SHADER);
        let uniforms = gst::Structure::builder("uniforms")
            .field("cx", f(x, bw))
            .field("cy", f(y, bh))
            .field("cw", f(w, bw))
            .field("ch", f(h, bh))
            .build();
        shader.set_property("uniforms", uniforms);
    }
    let sink = bin
        .by_name("sink")
        .and_then(|e| e.dynamic_cast::<gst_app::AppSink>().ok())
        .ok_or_else(|| anyhow!("no appsink"))?;
    let frames_server = server.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(s) = sample.caps().and_then(|c| c.structure(0))
                    && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height")) {
                        frames_server.set_encoded_size(w as i64, h as i64);
                    }
                if let Some(buffer) = sample.buffer()
                    && let Ok(map) = buffer.map_readable() {
                        frames_server.broadcast_access_unit(&protocol::convert_annex_b(map.as_slice()));
                    }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    if let Some(pad) = sink.static_pad("sink") {
        let (c, total) = (counters.0.clone(), counters.1.clone());
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            c.fetch_add(1, Ordering::Relaxed);
            total.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    }
    Ok(Tail { bin, enc, sink })
}

/// Swaps the tail while the source runs: the valve closed, the old tail stopped and removed, the
/// new one linked and started; the caller opens the valve again if devices watch. The valve's sticky
/// events (caps included) go to the new tail with its first buffer.
#[allow(clippy::too_many_arguments)]
fn replace_tail(
    pipeline: &gst::Pipeline,
    gate: &gst::Element,
    head: &gst::Element,
    old: Tail,
    shape: &TailShape,
    a: &Apply,
    server: &Server,
    counters: &(Arc<AtomicU64>, Arc<AtomicU64>),
) -> Result<Tail> {
    gate.set_property("drop", true);
    // A buffer already past the valve finishes its trip through the old tail first.
    std::thread::sleep(Duration::from_millis(40));
    head.unlink(&old.bin);
    old.bin.set_state(gst::State::Null).context("stopping the old encoder")?;
    pipeline.remove(&old.bin)?;
    let tail = build_tail(shape, a, server, counters)?;
    pipeline.add(&tail.bin)?;
    // Linked without the up-front caps check (a GL element with no context yet cannot vouch for
    // GL caps); the caps are still checked when the first buffer's arrive.
    let (src, sink) = (head.static_pad("src"), tail.bin.static_pad("sink"));
    match (src, sink) {
        (Some(src), Some(sink)) => {
            src.link_full(&sink, gst::PadLinkCheck::empty()).map_err(|e| anyhow!("linking the new encoder: {e:?}"))?;
        }
        _ => bail!("linking the new encoder: no pads"),
    }
    tail.bin.sync_state_with_parent().context("starting the new encoder")?;
    Ok(tail)
}

/// The first HEVC encoder this machine has: the input formats it takes, the element with its
/// settings, and a name for the log.
fn encoder() -> Result<(&'static str, String, &'static str)> {
    // SILL_LINUX_ENCODER=nv|va|x265 picks one (testing); otherwise the first this machine has.
    let only = std::env::var("SILL_LINUX_ENCODER").ok();
    let have = |name: &str| {
        let wanted = match only.as_deref() {
            Some("nv") => name == "nvh265enc",
            Some("va") => name == "vah265enc",
            Some("x265") => name == "x265enc",
            _ => true,
        };
        wanted && gst::ElementFactory::find(name).is_some()
    };
    let gop = 240; // Sill: a keyframe at least every fps × 4 frames
    if have("nvh265enc") {
        return Ok((
            "BGRx,BGRA,RGBx,RGBA,NV12",
            format!(
                "nvh265enc name=enc preset=p1 tune=ultra-low-latency zerolatency=true bframes=0 gop-size={gop} \
                 rc-mode=cbr repeat-sequence-header=true"
            ),
            "NVENC (nvh265enc)",
        ));
    }
    if have("vah265enc") {
        return Ok((
            "NV12",
            format!("vah265enc name=enc b-frames=0 key-int-max={gop} rate-control=cbr target-usage=7"),
            "VA-API (vah265enc)",
        ));
    }
    if have("x265enc") {
        return Ok((
            "I420",
            format!("x265enc name=enc speed-preset=ultrafast tune=zerolatency key-int-max={gop}"),
            "software x265 (x265enc)",
        ));
    }
    bail!("no HEVC encoder in GStreamer (nvh265enc, vah265enc or x265enc)")
}

fn state_file(name: &str) -> PathBuf {
    crate::identity::state_dir().join(name)
}

fn read_token(path: &PathBuf) -> Option<String> {
    if CHOOSE_SCREEN.load(Ordering::Relaxed) {
        return None;
    }
    std::fs::read_to_string(path).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

fn save_token(path: &std::path::Path, token: Option<&str>) {
    if let Some(t) = token
        && let Err(e) = crate::identity::write_private(path, t.as_bytes()) {
            eprintln!("Could not save {}: {e}", path.display());
        }
}

static FORCE_PORTAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static MONITOR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// `--portal`: the portal even where GNOME's own API is here.
pub fn set_force_portal(on: bool) {
    FORCE_PORTAL.store(on, Ordering::Relaxed);
}

/// `--monitor CONNECTOR` (GNOME's API): which monitor is the Desktop; the primary one otherwise.
pub fn set_monitor(connector: Option<String>) {
    *MONITOR.lock().unwrap() = connector;
}

/// Starts the capture on a thread of its own, which then keeps the session (and its D-Bus
/// connection) alive for as long as this process runs; input runs on that thread too. GNOME's own
/// API where it is here (`mutter`), else the portal.
fn start_capture(server: Server, input: Option<CommandKey>) -> Result<(PortalCast, Option<UnboundedSender<InputCmd>>, Option<Recorder>)> {
    let (tx, rx) = mpsc::channel::<Started>();
    std::thread::Builder::new().name("capture".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(Err(e.into()));
                return;
            }
        };
        rt.block_on(async move {
            let use_mutter = !FORCE_PORTAL.load(Ordering::Relaxed)
                && match ashpd::zbus::Connection::session().await {
                    Ok(c) => crate::mutter::available(&c).await,
                    Err(_) => false,
                };
            if use_mutter {
                match mutter_session(server, input).await {
                    Ok((cast, input_tx, recorder, keep)) => {
                        let _ = tx.send(Ok((cast, input_tx, Some(recorder))));
                        let _keep = keep;
                        std::future::pending::<()>().await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.context("GNOME's screen-cast API (--portal uses the portal instead)")));
                    }
                }
                return;
            }
            portal_thread(input, tx).await;
        });
    })?;
    rx.recv().context("the capture thread ended")?
}

/// GNOME's own API: a remote-desktop session with the monitor's screen cast linked to it. No
/// dialog. No session is made until a device picks a source: GNOME's sharing indicator shows only
/// while a device streams (`idle`).
async fn mutter_session(server: Server, input: Option<CommandKey>) -> Result<(PortalCast, Option<UnboundedSender<InputCmd>>, Recorder, impl Send)> {
    let conn = ashpd::zbus::Connection::session().await.context("the session bus")?;
    // The extension (from version 8) answers only this name's owner. DO_NOT_QUEUE (4); 1: ours.
    let named = conn
        .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "RequestName", &(HOST_NAME, 4u32))
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<u32>().ok());
    if named != Some(1) {
        println!("Windows: another sill-linux has {HOST_NAME}; the GNOME Shell extension answers only that one.");
    }
    let connector = desktop_connector(&conn).await?;
    // No session yet: one opens when a device picks a source (a session made now would show GNOME's
    // sharing indicator, and fails while the screen is locked). The monitor's place and size come
    // from the display configuration.
    let cursor = if SHOW_CURSOR.load(Ordering::Relaxed) { 1 } else { 0 };
    let rect = crate::mutter::monitors(&conn).await?.into_iter().find(|m| m.connector == connector).map(|m| m.rect);
    println!("Capture: GNOME's own screen-cast API, monitor {connector}{}.", if input.is_some() { ", with remote control" } else { "" });
    let cast = PortalCast { fd: None, node: 0, size: rect.map(|r| (r.2, r.3)), mode: None };
    let shown: Shown = Arc::new(std::sync::Mutex::new(None));
    let input_tx = input.map(|command| {
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (w, h) = rect.map(|r| (r.2 as f64, r.3 as f64)).unwrap_or((1920.0, 1080.0));
        let sink = InputSink::Mutter { shown: shown.clone() };
        tokio::spawn(run_input(sink, w, h, command, true, input_rx));
        input_tx
    });
    let (rec_tx, rec_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(hold_off_suspend(server.clone(), conn.clone()));
    // The extension is looked for until it runs: at login this service can start before GNOME
    // has loaded it (it then ran without windows until restarted).
    server.set_virtual_available();
    tokio::spawn(with_extension(server.clone(), conn.clone(), connector.clone(), cursor, rect, rec_tx.clone()));
    tokio::spawn(recorder(server, conn, connector, shown.clone(), None, cursor, rec_tx.clone(), rec_rx));
    Ok((cast, input_tx, rec_tx, shown))
}

/// Waits for the sill-linux GNOME Shell extension (looked for every 2 s), then starts what it
/// serves and hands it to the recorder.
async fn with_extension(server: Server, conn: ashpd::zbus::Connection, connector: String, cursor: u32, rect: Option<(i32, i32, i32, i32)>, rec: Recorder) {
    let mut said = false;
    let s = loop {
        if let Some(s) = crate::shell::Client::connect(&conn).await {
            break s;
        }
        if !said {
            println!(
                "Windows: the sill-linux GNOME Shell extension is not running (yet), so only the Desktop streams \
                 (sill-linux --install-extension, then log out and in)."
            );
            said = true;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let _ = rec.send(RecReq::Shell(s.clone()));
    let s = &s;
    println!("Windows: from the sill-linux GNOME Shell extension.");
    let running = s.version().await.unwrap_or(1);
    // Version 10 moves a window onto another monitor (MoveResize): a staged window's.
    server.set_stage_available(running >= 10);
    if running < EXTENSION_VERSION {
        println!(
            "The GNOME Shell extension running is older (version {running}, this host has {EXTENSION_VERSION}): \
             --install-extension, then log out and in. Until then some features stay off."
        );
    }
    server.set_gestures();
    if running >= 3 && let Some(door) = server.pairing_door() {
        tokio::spawn(pairing_window(door, s.clone()));
    }
    // This machine's pointer on the devices (kind 26), unless it is in the picture already.
    if cursor == 0 {
        let desktop = rect.map(|r| (r.0 as f64, r.1 as f64, r.2 as f64, r.3 as f64));
        tokio::spawn(watch_pointer(server.clone(), s.clone(), desktop));
    }
    if SHARE_CLIPBOARD.load(Ordering::Relaxed) {
        tokio::spawn(watch_clipboard(server.clone(), s.clone()));
    }
    tokio::spawn(watch_cursor(server.clone(), s.clone()));
    tokio::spawn(watch_windows(server, s.clone(), conn.clone(), connector.clone()));
}

/// A monitor other than the Desktop's is a Desktop stop with an id that has this bit (Mutter's
/// window ids are 32-bit), and a hash of its connector: stepped to, it streams that whole monitor.
const DISPLAY_ID: u64 = 1 << 63;

/// The monitors other than the Desktop's, with their ids.
static DISPLAYS: std::sync::Mutex<Vec<(u64, crate::mutter::Monitor)>> = std::sync::Mutex::new(Vec::new());
/// Where the Desktop's monitor sits now (x, y, width, height), as `watch_windows` last looked.
static DESKTOP_RECT: std::sync::Mutex<Option<(i32, i32, i32, i32)>> = std::sync::Mutex::new(None);

/// The Desktop's monitor now: `--monitor`'s, else the main one. Monitors come and go (one turned
/// off, unplugged, made the main one) while this host runs, so this is asked each time.
async fn desktop_connector(conn: &ashpd::zbus::Connection) -> Result<String> {
    let wanted = MONITOR.lock().unwrap().clone();
    crate::mutter::monitor_connector(conn, wanted.as_deref()).await
}

fn display_id(connector: &str) -> u64 {
    // FNV-1a: the same id for the same connector across restarts.
    let hash = connector.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    DISPLAY_ID | (hash & 0xffff_ffff)
}

/// The monitor a display id names.
fn display(id: u64) -> Option<crate::mutter::Monitor> {
    if id & DISPLAY_ID == 0 {
        return None;
    }
    DISPLAYS.lock().unwrap().iter().find(|(i, _)| *i == id).map(|(_, m)| m.clone())
}

fn is_display(source: Source) -> bool {
    matches!(source, Source::Window(id) if id & DISPLAY_ID != 0)
}

/// The extension's interface version this host is built with (gnome-extension/extension.js).
const EXTENSION_VERSION: u32 = 10;
/// The bus name the extension answers (its `HOST_NAME`).
const HOST_NAME: &str = "org.sill_linux.Host";

/// Requests to the GNOME session's task: record a source, or a window's light from a device.
type Recorder = UnboundedSender<RecReq>;

enum RecReq {
    Record(Source, mpsc::Sender<Result<PortalCast>>),
    Command(u64, String),
    Launch(String),
    Gesture(String),
    /// Aa: a window's frame to this size (logical pixels).
    Fit(u64, i32, i32),
    /// Nothing streams: every window Aa sized goes back.
    Release,
    /// GNOME's session closes (nothing streams for a while).
    Close,
    /// Whether the session shown still runs.
    Alive(mpsc::Sender<bool>),
    /// Whether the screen is locked.
    Locked(mpsc::Sender<bool>),
    /// The extension runs now.
    Shell(crate::shell::Client),
    /// The staging numbered so has ended (its result is the task's).
    StagingDone(u64),
}

/// What a staging changed (the window's way back, once anything moved) and how it went: Ok with the
/// size the window took when bigger than its monitor (an app's minimum), Err(None) when cancelled.
type Staged = (u64, Option<crate::restore::Record>, std::result::Result<Option<(i32, i32)>, Option<&'static str>>);

/// An app launched from a device, and when: its first window listed within `LAUNCH_WAIT` is picked.
static PENDING_LAUNCH: std::sync::Mutex<Option<(String, Instant)>> = std::sync::Mutex::new(None);
const LAUNCH_WAIT: Duration = Duration::from_secs(20);

/// Asks the GNOME session for a source's PipeWire stream (from the pipeline's thread).
fn record(rec: &Recorder, source: Source) -> Result<PortalCast> {
    let (tx, rx) = mpsc::channel();
    rec.send(RecReq::Record(source, tx)).map_err(|_| anyhow!("the GNOME session ended"))?;
    rx.recv_timeout(Duration::from_secs(8)).map_err(|_| anyhow!("no answer from the GNOME session"))?
}

/// The session and stream shown; input goes to them.
type Shown = Arc<std::sync::Mutex<Option<(Arc<crate::mutter::Session>, crate::mutter::Stream)>>>;

/// Owns what is shown: a fresh session for every switch, the Desktop's too (Mutter starts no
/// stream added to a session already running, and a new consumer of a running stream gets no
/// first frame until something on it changes), the old one stopped once the new one runs.
#[allow(clippy::too_many_arguments)]
async fn recorder(server: Server, conn: ashpd::zbus::Connection, connector: String, shown: Shown, mut shell: Option<crate::shell::Client>, cursor: u32, me: Recorder, mut rx: UnboundedReceiver<RecReq>) {
    let cast = |s: &crate::mutter::Stream, mode| PortalCast { fd: None, node: s.node, size: s.size, mode };
    // Windows Aa sized: each goes back once it no longer streams, by Sill for Mac's rule
    // (`restore.rs`, issue #57).
    let mut fitted: HashMap<u64, crate::restore::Record> = HashMap::new();
    // The windows a spread minimized, which the next pinch or spread brings back.
    let mut shown_desktop: Option<Vec<u64>> = None;
    // The window staged on a monitor of its own (Virtual Display), if one is.
    let mut staged: Option<u64> = None;
    // Whether the Virtual Desktop is what streams (its windows go along when it is made again).
    let mut desktop_virtual_shown = false;
    // Its windows on their way to a new monitor: the next turn (or a close) cancels it and takes
    // over the ones not moved yet.
    let mut carrying: Option<(tokio::task::JoinHandle<Vec<Carried>>, Arc<std::sync::atomic::AtomicBool>)> = None;
    async fn restore(shell: &Option<crate::shell::Client>, fitted: &mut HashMap<u64, crate::restore::Record>, keep: Option<u64>) {
        use crate::restore::Decision;
        let Some(s) = shell else { return };
        let ids: Vec<u64> = fitted.keys().copied().filter(|id| Some(*id) != keep).collect();
        for id in ids {
            let r = fitted.remove(&id).unwrap();
            let (f, whole) = match crate::restore::decide(&r, s.frame_state(id).await) {
                Decision::Gone | Decision::Home => continue,
                Decision::Leave(why) => {
                    println!("Left window {id} as it is: {why}.");
                    continue;
                }
                Decision::Settle(f) => {
                    s.move_resize(id, f.x, f.y, f.width, f.height).await;
                    continue;
                }
                Decision::Restore(f, whole) => (f, whole),
            };
            let restored = s.move_resize(id, f.x, f.y, f.width, f.height).await && (!f.maximized || s.set_maximized(id, true).await);
            if restored {
                let how = if whole { "" } else { ", its own size where it was moved" };
                println!("Restored window {id} to {}×{} at {},{}{}{how}.", f.width, f.height, f.x, f.y, if f.maximized { ", maximized" } else { "" });
            } else {
                println!("Could not restore window {id}.");
            }
        }
    }
    // A staging under way (Virtual Display) runs on its own, so the recorder answers meanwhile; a
    // new pick, a release or the session's close cancels it and first takes what it changed.
    let mut staging: Option<(u64, tokio::task::JoinHandle<Staged>, Arc<std::sync::atomic::AtomicBool>)> = None;
    let mut stagings = 0u64;
    let take_staged = |done: Option<Staged>, fitted: &mut HashMap<u64, crate::restore::Record>, staged: &mut Option<u64>| {
        let Some((id, record, result)) = done else { return };
        if let Some(r) = record {
            fitted.insert(id, r);
        }
        match result {
            Ok(bigger) => {
                *staged = Some(id);
                if let Some(size) = bigger {
                    server.stage_grew(id, size);
                }
            }
            Err(None) => {}
            Err(Some(why)) => {
                println!("Virtual Display: window {id} streams as it is ({why}).");
                server.stage_failed(id, true);
            }
        }
    };
    while let Some(req) = rx.recv().await {
        let ends_staging = match req {
            // An older one's (cancelled, taken already) is not this one's.
            RecReq::StagingDone(n) => staging.as_ref().is_some_and(|(m, ..)| *m == n),
            RecReq::Record(..) | RecReq::Release | RecReq::Close => true,
            _ => false,
        };
        if ends_staging && let Some((_, task, cancel)) = staging.take() {
            cancel.store(true, Ordering::Relaxed);
            take_staged(task.await.ok(), &mut fitted, &mut staged);
        }
        match req {
            RecReq::StagingDone(_) => {}
            RecReq::Launch(app) => {
                let Some(s) = &shell else { continue };
                // A running app is raised (its window then picked), else started.
                let ok = if s.app_running(&app).await { s.activate_app(&app).await } else { s.launch_app(&app).await };
                if ok {
                    *PENDING_LAUNCH.lock().unwrap() = Some((app, Instant::now()));
                } else {
                    println!("Could not launch {app}.");
                }
            }
            RecReq::Gesture(name) => {
                let Some(s) = &shell else { continue };
                let Some(state) = s.overview_state().await.as_deref().and_then(crate::gestures::Overview::parse) else { continue };
                use crate::gestures::Action;
                let did = match crate::gestures::decide(&name, state, shown_desktop.is_some()) {
                    Action::Overview(o) => s.set_overview(o.name()).await.then(|| {
                        use crate::gestures::Overview::*;
                        match o {
                            Hidden => "Activities closed",
                            Windows => "Activities",
                            Apps => "the app grid",
                        }
                        .to_string()
                    }),
                    Action::Workspace(d) => s.switch_workspace(d).await.map(|i| format!("workspace {}", i + 1)),
                    Action::ShowDesktop => {
                        let ids = s.minimize_workspace().await;
                        (!ids.is_empty()).then(|| {
                            shown_desktop = Some(ids);
                            "the desktop".to_string()
                        })
                    }
                    Action::WindowsBack => {
                        let ids = shown_desktop.take().unwrap_or_default();
                        s.unminimize(&ids).await.then(|| "the windows back".to_string())
                    }
                    Action::Nothing => None,
                };
                println!("Gesture {name}: {}.", did.as_deref().unwrap_or("nothing to do"));
            }
            // A display has no frame to size, nor lights.
            RecReq::Fit(id, ..) | RecReq::Command(id, _) if id & DISPLAY_ID != 0 => {}
            RecReq::Fit(id, w, h) => {
                let Some(s) = &shell else { continue };
                // Never a window in full screen; a maximized one is unmaximized first (and maximized
                // again when it goes back).
                // A window launched from the device can be picked before GNOME has laid it out
                // (0×0): it gets a second to show a size.
                let mut state = s.frame_state(id).await;
                for _ in 0..10 {
                    if !matches!(state, Some((f, false)) if f.width <= 0 || f.height <= 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    state = s.frame_state(id).await;
                }
                match state {
                    Some((before, false)) if before.width > 0 && before.height > 0 => {
                        if before.maximized {
                            s.set_maximized(id, false).await;
                        }
                        if s.move_resize(id, before.x, before.y, w, h).await {
                            let after = settled_frame(s, id, before).await;
                            println!("Resized window {id} to {}×{} for the device (Aa), from {}×{}.", after.2, after.3, before.width, before.height);
                            fitted.insert(id, crate::restore::fitted(fitted.get(&id).copied(), before, after, (w, h)));
                        }
                    }
                    Some((_, false)) => println!("Window {id} has no size yet; not resizing."),
                    _ => println!("Window {id} is full screen or gone; not resizing."),
                }
            }
            RecReq::Release => restore(&shell, &mut fitted, None).await,
            RecReq::Close => {
                if let Some((task, cancel)) = carrying.take() {
                    cancel.store(true, Ordering::Relaxed);
                    let _ = task.await;
                }
                restore(&shell, &mut fitted, None).await;
                let old = shown.lock().unwrap().take();
                if let Some((session, stream)) = old {
                    if stream.in_points {
                        remember_place(&conn, server.virtual_place_path()).await;
                    }
                    session.stop().await;
                    if stream.in_points {
                        refresh_rects(&conn).await;
                    }
                }
            }
            RecReq::Shell(s) => shell = Some(s),
            RecReq::Locked(reply) => {
                let _ = reply.send(crate::mutter::screen_locked(&conn).await);
            }
            RecReq::Alive(reply) => {
                let current = shown.lock().unwrap().clone();
                let alive = match current {
                    Some((session, _)) => session.alive().await,
                    None => false,
                };
                let _ = reply.send(alive);
            }
            RecReq::Record(source, reply) => {
                let monitor = match source {
                    Source::Window(id) => display(id),
                    Source::Desktop => None,
                };
                let virtual_desktop = source == Source::Window(VIRTUAL_DESKTOP);
                // A window staged (Virtual Display): where it is now, read before its old monitor
                // can go (Mutter would move it, which restoring takes for the person's move).
                let stage = match (source, &shell, &monitor) {
                    (Source::Window(id), Some(s), None) if !virtual_desktop => match server.stage_size(id) {
                        // Full screen: streamed as itself, with no virtual monitor made first.
                        Some(_) if s.frame_state(id).await.is_some_and(|(_, full)| full) => {
                            println!("Virtual Display: window {id} streams as it is (it is full screen).");
                            server.stage_failed(id, false);
                            None
                        }
                        Some(m) => s.frame_state(id).await.map(|f| (id, m, f)),
                        None => None,
                    },
                    _ => None,
                };
                // A window staged before and plain now goes back first, as one no longer streamed.
                let keep = match source {
                    Source::Window(id) if staged == Some(id) && stage.is_none() => None,
                    Source::Window(id) => Some(id),
                    Source::Desktop => None,
                };
                restore(&shell, &mut fitted, keep).await;
                staged = None;
                let mode = if virtual_desktop { Some(server.virtual_size()) } else { stage.map(|(_, m, _)| m) };
                if let (Source::Window(id), Some(s), None, false) = (source, &shell, &monitor, virtual_desktop) {
                    // Raised and focused, as Sill for Mac raises a picked window: keys go to it.
                    s.command("Activate", id).await;
                    *FRAME_INSETS.lock().unwrap() = s.geometry(id).await.map(|i| (id, i));
                }
                // While only the old virtual monitor is there.
                let was_virtual = shown.lock().unwrap().as_ref().is_some_and(|(_, st)| st.in_points);
                // The Virtual Desktop made again (the device turned): the windows on it now, to be put
                // on the new one (GNOME moves them to a real monitor as the old one goes).
                let virtual_rect = *VIRTUAL_RECT.lock().unwrap();
                let mut carried = match (&shell, virtual_rect) {
                    (Some(s), Some(r)) if virtual_desktop && desktop_virtual_shown && was_virtual => windows_on(s, r).await,
                    _ => Vec::new(),
                };
                // A turn before the last one's windows arrived: those not moved yet come along.
                if let Some((task, cancel)) = carrying.take() {
                    cancel.store(true, Ordering::Relaxed);
                    for w in task.await.unwrap_or_default() {
                        if virtual_desktop && !carried.iter().any(|c| c.id == w.id) {
                            carried.push(w);
                        }
                    }
                }
                if was_virtual {
                    remember_place(&conn, server.virtual_place_path()).await;
                }
                let before_virtual = if mode.is_some() { virtual_monitors(&conn).await } else { Vec::new() };
                let recorded = async {
                    let session = crate::mutter::Session::new(conn.clone()).await?;
                    let stream = match (source, &monitor) {
                        (_, Some(m)) => session.record(crate::mutter::Source::Monitor(&m.connector), cursor).await,
                        (Source::Desktop, None) => {
                            let main = desktop_connector(&conn).await.unwrap_or_else(|_| connector.clone());
                            session.record(crate::mutter::Source::Monitor(&main), cursor).await
                        }
                        (Source::Window(_), None) if mode.is_some() => session.record(crate::mutter::Source::Virtual, cursor).await,
                        (Source::Window(id), None) => session.record(crate::mutter::Source::Window(id), cursor).await,
                    };
                    match stream {
                        Ok(s) => Ok((session, s)),
                        Err(e) => {
                            session.stop().await;
                            Err(e)
                        }
                    }
                }
                .await;
                match recorded {
                    Ok((session, mut stream)) => {
                        if let Some(m) = mode {
                            // Its points: input and Standard go by them.
                            stream.size = Some((m.width / 2, m.height / 2));
                            stream.pixels = Some((m.width, m.height));
                            if virtual_desktop {
                                let (path, conn, before, shell) = (server.virtual_place_path(), conn.clone(), before_virtual.clone(), shell.clone());
                                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                                let stop = cancel.clone();
                                let task = tokio::spawn(async move {
                                    let placed = scale_virtual(conn, m, before, path, &stop).await;
                                    match (placed, shell) {
                                        (Some(to), Some(s)) => carry_windows(&s, carried, to, &stop).await,
                                        _ => carried,
                                    }
                                });
                                carrying = Some((task, cancel));
                            }
                        }
                        // Too late (`record` gave up): kept, it would hold GNOME's indicator up.
                        if reply.send(Ok(cast(&stream, mode))).is_err() {
                            session.stop().await;
                            continue;
                        }
                        desktop_virtual_shown = virtual_desktop;
                        let old = shown.lock().unwrap().replace((Arc::new(session), stream));
                        if let Some((session, old)) = old {
                            session.stop().await;
                            if old.in_points {
                                refresh_rects(&conn).await;
                            }
                        }
                        if let (Some((id, m, before)), Some(s)) = (stage, &shell) {
                            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let (conn, s, prior, path, me, stop) = (conn.clone(), s.clone(), fitted.get(&id).copied(), server.virtual_place_path(), me.clone(), cancel.clone());
                            stagings += 1;
                            let n = stagings;
                            let task = tokio::spawn(async move {
                                let (record, result) = stage_window(&conn, &s, id, m, before, prior, before_virtual, path, &stop).await;
                                let _ = me.send(RecReq::StagingDone(n));
                                (id, record, result)
                            });
                            staging = Some((n, task, cancel));
                        }
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            RecReq::Command(id, action) => {
                let method = match action.as_str() {
                    "close" => "Close",
                    "minimize" => "Minimize",
                    "fullScreen" => "ToggleFullscreen",
                    other => {
                        println!("Window command {other:?} is not one this host knows.");
                        continue;
                    }
                };
                match &shell {
                    Some(s) if s.command(method, id).await => {}
                    _ => println!("Window command {action} did not reach the window."),
                }
            }
        }
    }
}

/// The virtual monitor last made, as it was placed (logical x, y, width, height): the Virtual
/// Desktop's pointer is judged against it, and input on it scaled to its points.
static VIRTUAL_RECT: std::sync::Mutex<Option<(i32, i32, i32, i32)>> = std::sync::Mutex::new(None);
/// Its connector (Meta-N): the other virtual monitors (one being replaced, another program's) are
/// not ours.
static VIRTUAL_CONNECTOR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The virtual monitor just made: at scale 1, so its logical size is the pixels asked for, and not
/// one of `before`.
fn new_virtual(monitors: Vec<crate::mutter::Monitor>, pixels: (i32, i32), before: &[crate::mutter::Monitor]) -> Option<crate::mutter::Monitor> {
    monitors.into_iter().find(|x| x.connector.starts_with("Meta-") && (x.rect.2, x.rect.3) == pixels && !before.contains(x))
}

/// When this host last changed the monitor layout (a virtual monitor placed or stopped): a look at
/// the layout begun before then is out of date.
static LAYOUT_SET: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Whether a look at the layout begun at `read_at` is still the layout.
fn layout_current(read_at: Instant) -> bool {
    LAYOUT_SET.lock().unwrap().is_none_or(|set| read_at >= set)
}

/// The Desktop's and the virtual monitor's rectangles read again, after this host changed the
/// layout (the real monitors move as a virtual one left of them comes or goes).
async fn refresh_rects(conn: &ashpd::zbus::Connection) {
    *LAYOUT_SET.lock().unwrap() = Some(Instant::now());
    let monitors = crate::mutter::monitors(conn).await.unwrap_or_default();
    if let Ok(main) = desktop_connector(conn).await
        && let Some(m) = monitors.iter().find(|m| m.connector == main) {
        *DESKTOP_RECT.lock().unwrap() = Some(m.rect);
    }
    if let Some(ours) = VIRTUAL_CONNECTOR.lock().unwrap().as_deref() {
        *VIRTUAL_RECT.lock().unwrap() = monitors.iter().find(|m| m.connector == ours).map(|m| m.rect);
    }
}

/// The virtual monitors there now (before a new one is made: it is the one not among them).
async fn virtual_monitors(conn: &ashpd::zbus::Connection) -> Vec<crate::mutter::Monitor> {
    crate::mutter::monitors(conn).await.unwrap_or_default().into_iter().filter(|m| m.connector.starts_with("Meta-")).collect()
}

/// Mutter makes a virtual monitor (Meta-0…) once the pipeline takes its stream, at scale 1: it is
/// set to 2, so its points are the device's. Found by its size at scale 1, not among `before`
/// (those there before it was asked for; Mutter may reuse the name of one gone, at another place
/// and size). Where it is (logical x, y, width, height); None after 5 s.
async fn scale_virtual(conn: ashpd::zbus::Connection, m: VirtualSize, before: Vec<crate::mutter::Monitor>, place_path: Option<std::path::PathBuf>, cancel: &std::sync::atomic::AtomicBool) -> Option<(i32, i32, i32, i32)> {
    let place = place_path.and_then(|p| std::fs::read(p).ok()).and_then(|d| serde_json::from_slice::<crate::mutter::Place>(&d).ok());
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let monitors = crate::mutter::monitors(&conn).await.unwrap_or_default();
        let Some(new) = new_virtual(monitors, (m.width, m.height), &before) else { continue };
        *LAYOUT_SET.lock().unwrap() = Some(Instant::now());
        let rect = match crate::mutter::place_virtual(&conn, &new.connector, 2.0, place.as_ref()).await {
            Ok((r, scale)) => {
                println!("Virtual monitor: {}, {}×{} pt at {} Hz, at {},{}{}.", new.connector, r.2, r.3, m.hz, r.0, r.1,
                    if scale == 2.0 { String::new() } else { format!(", at scale {scale} (2 is not offered for its size)") });
                r
            }
            Err(e) => {
                println!("Virtual monitor: {} stays at scale 1 where Mutter put it ({e:#}).", new.connector);
                new.rect
            }
        };
        *VIRTUAL_RECT.lock().unwrap() = Some(rect);
        *VIRTUAL_CONNECTOR.lock().unwrap() = Some(new.connector);
        refresh_rects(&conn).await;
        return Some(rect);
    }
    println!("Virtual monitor: it did not appear within 5 s.");
    None
}

/// Keeps where the virtual monitor is now (the user may have moved it in Settings → Displays), so
/// the next one is put there; before its session stops.
async fn remember_place(conn: &ashpd::zbus::Connection, path: Option<std::path::PathBuf>) {
    // It is about to go: the real monitors take back its room, so its rectangle would lie.
    *VIRTUAL_RECT.lock().unwrap() = None;
    let ours = VIRTUAL_CONNECTOR.lock().unwrap().take();
    let (Some(path), Some(ours)) = (path, ours) else { return };
    let monitors = crate::mutter::monitors(conn).await.unwrap_or_default();
    let (virt, real): (Vec<_>, Vec<_>) = monitors.into_iter().partition(|m| m.connector.starts_with("Meta-"));
    let Some(place) = virt.iter().find(|v| v.connector == ours).and_then(|v| crate::mutter::place_of(v.rect, &real)) else { return };
    if let Err(e) = crate::identity::write_private(&path, &serde_json::to_vec(&place).unwrap_or_default()) {
        eprintln!("Virtual monitor: could not save its place in {}: {e}", path.display());
    }
}

/// A window on the Virtual Desktop as it was.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Carried {
    id: u64,
    /// Its corner's share of the monitor's way across and down.
    at: (f64, f64),
    size: (i32, i32),
    maximized: bool,
    full_screen: bool,
    /// It filled the monitor's left (false) or right (true) half, as snapped there.
    half: Option<bool>,
}

/// Which half of the monitor `r` the frame `f` fills, if it fills one (snapped there, say).
fn half_of(f: (i32, i32, i32, i32), r: (i32, i32, i32, i32)) -> Option<bool> {
    let near = |a: i32, b: i32| (a - b).abs() <= 2;
    if !(near(f.1, r.1) && near(f.3, r.3) && near(f.2, r.2 / 2)) {
        return None;
    }
    if near(f.0, r.0) {
        Some(false)
    } else if near(f.0 + f.2, r.0 + r.2) {
        Some(true)
    } else {
        None
    }
}

/// The windows whose middle is on the monitor `r` (x, y, width, height), minimized ones too (the
/// show-desktop spread minimizes them; GNOME moves them with the rest as the monitor goes).
async fn windows_on(s: &crate::shell::Client, r: (i32, i32, i32, i32)) -> Vec<Carried> {
    let mut out = Vec::new();
    for id in s.ids_with_minimized().await {
        let Some((f, full_screen)) = s.frame_state(id).await else { continue };
        let (cx, cy) = (f.x + f.width / 2, f.y + f.height / 2);
        if !(r.0..r.0 + r.2).contains(&cx) || !(r.1..r.1 + r.3).contains(&cy) {
            continue;
        }
        let at = (((f.x - r.0) as f64 / r.2 as f64), ((f.y - r.1) as f64 / r.3 as f64));
        let half = half_of((f.x, f.y, f.width, f.height), r).filter(|_| !f.maximized && !full_screen);
        out.push(Carried { id, at, size: (f.width, f.height), maximized: f.maximized, full_screen, half });
    }
    out
}

/// Where a window at `at` (its corner's share of the old monitor) and `size` goes on the monitor
/// `to`: the same share of it, shrunk to fit and kept inside; one that filled a half, that half.
fn carried_frame(at: (f64, f64), size: (i32, i32), half: Option<bool>, to: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    if let Some(right) = half {
        let w = to.2 / 2;
        return (if right { to.0 + to.2 - w } else { to.0 }, to.1, w, to.3);
    }
    let (w, h) = (size.0.min(to.2), size.1.min(to.3));
    let x = to.0 + ((at.0 * to.2 as f64).round() as i32).clamp(0, to.2 - w);
    let y = to.1 + ((at.1 * to.3 as f64).round() as i32).clamp(0, to.3 - h);
    (x, y, w, h)
}

/// The Virtual Desktop's windows onto its new monitor `to`, maximized again where they were. Those
/// not moved when `cancel` comes (another turn) are given back.
async fn carry_windows(s: &crate::shell::Client, windows: Vec<Carried>, to: (i32, i32, i32, i32), cancel: &std::sync::atomic::AtomicBool) -> Vec<Carried> {
    let mut moved = 0;
    for (i, Carried { id, at, size, maximized, full_screen, half }) in windows.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return windows[i..].to_vec();
        }
        // Where the monitor is now: the layout moves again as the old one goes (the real monitors
        // take back its room), and the host's rectangle follows it.
        let to = (*VIRTUAL_RECT.lock().unwrap()).unwrap_or(to);
        // GNOME moves a maximized or full-screen window only once it is not (staging found the
        // same): each step once the one before has landed.
        let Some((mut now, full_now)) = s.frame_state(*id).await else { continue }; // closed meanwhile
        if full_now {
            s.command("ToggleFullscreen", *id).await;
            let r = settled_frame(s, *id, now).await;
            now = crate::shell::Frame { x: r.0, y: r.1, width: r.2, height: r.3, maximized: now.maximized };
        }
        if now.maximized {
            s.set_maximized(*id, false).await;
            let r = settled_frame(s, *id, now).await;
            now = crate::shell::Frame { x: r.0, y: r.1, width: r.2, height: r.3, maximized: false };
        }
        // A maximized or full-screen one moves at its own size (what it goes back to when it is
        // unmaximized later), not the old monitor's that it filled.
        let own = if *maximized || *full_screen { (now.width, now.height) } else { *size };
        let (x, y, w, h) = carried_frame(*at, own, *half, to);
        if !s.move_resize(*id, x, y, w, h).await {
            println!("Virtual Desktop: window {id} could not be moved onto its new monitor.");
            continue;
        }
        let landed = settled_frame(s, *id, now).await;
        // An app that keeps a minimum wider than the monitor may be put elsewhere by GNOME: once
        // more at the monitor's corner, where it hangs over the edge, as a staged one does.
        let on = |r: crate::restore::Rect| (to.0..to.0 + to.2).contains(&(r.0 + r.2 / 2)) && (to.1..to.1 + to.3).contains(&(r.1 + r.3 / 2));
        if !on(landed) && !on((to.0, to.1, landed.2, landed.3)) {
            println!("Virtual Desktop: window {id} keeps {}×{} pt, wider than its monitor; it may stay where GNOME put it.", landed.2, landed.3);
        } else {
            if !on(landed) {
                s.move_resize(*id, to.0, to.1, landed.2, landed.3).await;
            }
            moved += 1;
        }
        if *maximized || *full_screen {
            if *full_screen {
                s.command("ToggleFullscreen", *id).await;
            } else {
                s.set_maximized(*id, true).await;
            }
        }
    }
    if !windows.is_empty() {
        println!("Virtual Desktop: {moved} of {} window(s) moved onto its new monitor.", windows.len());
    }
    Vec::new()
}

/// A window's frame once the app (it may keep a minimum size) and GNOME (it may move it to keep it
/// on screen) have taken a move or resize: the frame's first change, then 100 ms; 1 s at most.
async fn settled_frame(s: &crate::shell::Client, id: u64, before: crate::shell::Frame) -> crate::restore::Rect {
    let rect = |f: crate::shell::Frame| (f.x, f.y, f.width, f.height);
    let start = Instant::now();
    let mut after = rect(before);
    while start.elapsed() < Duration::from_secs(1) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        after = s.frame_state(id).await.map(|(f, _)| rect(f)).unwrap_or(after);
        if after != rect(before) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            return s.frame_state(id).await.map(|(f, _)| rect(f)).unwrap_or(after);
        }
    }
    after
}

/// Virtual Display: the window onto its monitor (once there), filling it, unmaximized; recorded as
/// Aa's fits are (from `prior`), so it goes back where it was (`before`) when it stops streaming
/// there. `cancel`: stop between steps (a new pick came).
#[allow(clippy::too_many_arguments)]
async fn stage_window(
    conn: &ashpd::zbus::Connection,
    s: &crate::shell::Client,
    id: u64,
    m: VirtualSize,
    before: (crate::shell::Frame, bool),
    prior: Option<crate::restore::Record>,
    before_virtual: Vec<crate::mutter::Monitor>,
    place_path: Option<std::path::PathBuf>,
    cancel: &std::sync::atomic::AtomicBool,
) -> (Option<crate::restore::Record>, std::result::Result<Option<(i32, i32)>, Option<&'static str>>) {
    let (before, fullscreen) = before;
    if fullscreen {
        return (None, Err(Some("it is full screen")));
    }
    // Its points as it got them (at scale 1 when 2 was refused, its pixels).
    let Some((x, y, w, h)) = scale_virtual(conn.clone(), m, before_virtual, place_path, cancel).await else {
        return (None, Err((!cancel.load(Ordering::Relaxed)).then_some("its monitor did not appear within 5 s")));
    };
    let cancelled = || cancel.load(Ordering::Relaxed);
    // Each step once the one before has landed: an unmaximize lands after a move made at once, and
    // GNOME holds a size to the monitor the window is on, so it moves there first, then is sized.
    // Its way back is kept from the first change on, so a staging cut short still undoes it.
    let rect = |r: crate::restore::Rect| crate::shell::Frame { x: r.0, y: r.1, width: r.2, height: r.3, maximized: false };
    let way_back = |r: crate::restore::Rect| Some(crate::restore::fitted(prior, before, r, (r.2, r.3)));
    let mut record = prior;
    let mut now = before;
    if before.maximized && !cancelled() {
        s.set_maximized(id, false).await;
        let r = settled_frame(s, id, before).await;
        (now, record) = (rect(r), way_back(r));
    }
    if cancelled() {
        return (record, Err(None));
    }
    if !s.move_resize(id, x, y, now.width, now.height).await {
        return (record, Err(Some("the extension did not move it")));
    }
    let r = settled_frame(s, id, now).await;
    (now, record) = (rect(r), way_back(r));
    if cancelled() {
        return (record, Err(None));
    }
    if !s.move_resize(id, x, y, w, h).await {
        return (record, Err(Some("the extension did not size it")));
    }
    let after = settled_frame(s, id, now).await;
    println!("Virtual Display: window {id} on its own monitor, {}×{} pt (asked {w}×{h}).", after.2, after.3);
    let bigger = (after.2 > w + 2 || after.3 > h + 2).then_some((after.2.max(w), after.3.max(h)));
    (Some(crate::restore::fitted(prior, before, after, (w, h))), Ok(bigger))
}

/// While a device is connected, this machine does not suspend by itself when idle (GNOME's
/// session manager, "suspend" inhibitor; one asleep cannot be reached), as Sill for Mac holds off
/// idle sleep. The screen still blanks and locks as usual. Looked at every 2 s.
// shortcut: GNOME only (org.gnome.SessionManager); the portal path on other desktops does not hold
// it off, logind's inhibitor would if that matters.
async fn hold_off_suspend(server: Server, conn: ashpd::zbus::Connection) {
    const SUSPEND: u32 = 4;
    let mut cookie: Option<u32> = None;
    let mut warned = false;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let connected = server.client_count() > 0;
        if connected && cookie.is_none() {
            let reply = conn
                .call_method(Some("org.gnome.SessionManager"), "/org/gnome/SessionManager", Some("org.gnome.SessionManager"), "Inhibit",
                    &("sill-linux", 0u32, "A device is connected to sill-linux", SUSPEND))
                .await;
            match reply.and_then(|r| r.body().deserialize::<u32>()) {
                Ok(c) => {
                    cookie = Some(c);
                    println!("Suspend: held off while a device is connected.");
                }
                Err(e) => {
                    if !warned {
                        println!("Suspend: could not hold it off ({e}); this machine may suspend while a device is connected.");
                        warned = true;
                    }
                }
            }
        } else if !connected && let Some(c) = cookie.take() {
            let _ = conn
                .call_method(Some("org.gnome.SessionManager"), "/org/gnome/SessionManager", Some("org.gnome.SessionManager"), "Uninhibit", &(c,))
                .await;
            println!("Suspend: allowed again (no device connected).");
        }
    }
}

/// The pairing code's window on this screen (the extension draws it), for as long as the extension
/// runs; its Cancel cancels the pairing.
async fn pairing_window(door: Arc<crate::door::PairingDoor>, shell: crate::shell::Client) {
    use crate::door::PairingUi;
    let Ok(mut cancels) = shell.pairing_cancels().await else { return };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    door.set_pairing_ui(tx);
    loop {
        tokio::select! {
            ui = rx.recv() => match ui {
                None => return,
                Some(PairingUi::Show { title, code, modules, width, seconds, note }) => {
                    if !shell.show_pairing(&title, &code, &modules, width, seconds).await {
                        door.note.show(&title, &note);
                    }
                }
                Some(PairingUi::Close) => shell.close_pairing().await,
            },
            c = cancels.changed() => {
                if c.is_err() {
                    return;
                }
                let d = door.clone();
                let _ = tokio::task::spawn_blocking(move || d.cancel_on_screen()).await;
            }
        }
    }
}

static SHARE_CLIPBOARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// `--no-clipboard`: nothing of the clipboard is shared with devices.
pub fn set_share_clipboard(on: bool) {
    SHARE_CLIPBOARD.store(on, Ordering::Relaxed);
}

/// The clipboard both ways, through the extension: each new copy here goes to the devices that
/// share it (a password manager's too, but not this host's own write of a device's text); a
/// device's text becomes the clipboard here. Only copies made while a
/// device shares it are sent, so what was on the clipboard before is not.
async fn watch_clipboard(server: Server, shell: crate::shell::Client) {
    if shell.clipboard_types().await.is_none() {
        return; // an older extension (said at start)
    }
    let Ok(mut changes) = shell.clipboard_changes().await else { return };
    let (tx, mut writes) = tokio::sync::mpsc::unbounded_channel::<String>();
    server.set_clipboard(tx);
    println!("Clipboard: shared with devices that ask (--no-clipboard: never).");
    // The text this host just wrote: the change it makes is not sent back out.
    let mut own: Option<String> = None;
    loop {
        tokio::select! {
            change = changes.changed() => {
                if change.is_err() {
                    return;
                }
                if server.clipboard_subscribers() == 0 {
                    own = None;
                    continue;
                }
                // "" for none, or for a copy without text (an image): nothing to send.
                let Some(text) = shell.clipboard_text().await.filter(|t| !t.is_empty()) else { continue };
                if own.take().is_some_and(|o| o == text) {
                    continue;
                }
                server.broadcast_clipboard(&text);
            }
            write = writes.recv() => {
                let Some(text) = write else { return };
                if shell.set_clipboard(&text).await {
                    own = Some(text);
                }
            }
        }
    }
}

/// The pointer's image (kind 14) to the devices, so the app's arrow takes its shape: read at each
/// change (the last of a burst, 30 ms on) while a device is connected, and once when the first
/// connects.
async fn watch_cursor(server: Server, shell: crate::shell::Client) {
    let Ok(mut changes) = shell.cursor_changes().await else { return };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut had_clients = false;
    loop {
        let changed = tokio::select! {
            c = changes.changed() => {
                if c.is_err() {
                    return;
                }
                true
            }
            _ = tick.tick() => false,
        };
        let clients = server.client_count() > 0;
        let first = clients && !had_clients;
        had_clients = clients;
        if !clients || !(changed || first) {
            continue;
        }
        if changed {
            // A move across a window's edge changes it several times in a row: only the last counts.
            tokio::time::sleep(Duration::from_millis(30)).await;
            changes.borrow_and_update();
        }
        if let Some(Some((geometry, png))) = shell.cursor_shape().await { server.set_cursor_shape(geometry, &png) }
    }
}

fn as_f64(r: (i32, i32, i32, i32)) -> (f64, f64, f64, f64) {
    (r.0 as f64, r.1 as f64, r.2 as f64, r.3 as f64)
}

/// What the pointer is judged against: what the device sees. A monitor stop's rectangle; a window
/// on a virtual monitor of its own (the Virtual Desktop, or one staged): that monitor, never the
/// window's frame, which can reach past it (an app wider than its stage) onto a real monitor; any
/// other window: its frame; the Desktop: its monitor.
fn pointer_rect(
    monitor: Option<(i32, i32, i32, i32)>,
    window: Option<u64>,
    frame: Option<(f64, f64, f64, f64)>,
    virtual_rect: Option<(i32, i32, i32, i32)>,
    desktop: Option<(f64, f64, f64, f64)>,
) -> Option<(f64, f64, f64, f64)> {
    match (monitor, window, virtual_rect) {
        (Some(m), _, _) => Some(as_f64(m)),
        (None, Some(_), Some(v)) => Some(as_f64(v)),
        (None, Some(VIRTUAL_DESKTOP), None) => None,
        (None, Some(_), None) => frame,
        (None, None, _) => desktop,
    }
}

/// Reads this machine's pointer while devices watch a stream: at the stream's rate while it
/// moves, every 30 ms otherwise (Sill for Mac's rule), against the streamed window's frame or the
/// Desktop's monitor.
/// shortcut: the Desktop's rectangle is read once; a monitor layout change needs a restart.
async fn watch_pointer(server: Server, shell: crate::shell::Client, desktop: Option<(f64, f64, f64, f64)>) {
    let mut moving = false;
    loop {
        let wait = if moving { Duration::from_micros(1_000_000 / server.current_apply().fps.max(30) as u64) } else { Duration::from_millis(30) };
        tokio::time::sleep(wait).await;
        if server.client_count() == 0 || !server.streaming() {
            moving = false;
            continue;
        }
        let window = server.active_window();
        let monitor = window.and_then(display);
        let Some((p, frame)) = shell.pointer_over(if monitor.is_some() { 0 } else { window.unwrap_or(0) }).await else { continue };
        let virtual_rect = *VIRTUAL_RECT.lock().unwrap();
        let desktop_rect = *DESKTOP_RECT.lock().unwrap();
        let rect = pointer_rect(monitor.map(|m| m.rect), window, frame, virtual_rect, desktop_rect.map(as_f64).or(desktop));
        moving = server.pointer_sample(p, rect);
    }
}

/// The window list into the server, again on every change, and thumbnails while devices watch:
/// as Sill for Mac, each at most 208×132, every 2 s for a window that changed or streams, else
/// every 6 s, and all again when a device joins.
/// The monitors are the Desktop button's stops, not entries of the list.
async fn watch_windows(server: Server, shell: crate::shell::Client, conn: ashpd::zbus::Connection, mut desktop: String) {
    const BOX: u32 = 208;
    let mut changes = match shell.changes().await {
        Ok(c) => Some(c),
        Err(e) => {
            println!("Windows: no change signal from the extension ({e:#}); the list refreshes every 2 s.");
            None
        }
    };
    let mut list: Vec<crate::shell::ShellWindow> = Vec::new();
    let mut stamps: HashMap<u64, (crate::shell::ShellWindow, Instant)> = HashMap::new();
    let mut last_clients = 0;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut failed = false;
    let mut apps_sent = false;
    let mut displays: Vec<(u64, crate::mutter::Monitor)> = Vec::new();
    let mut sound_of: Option<(u64, Option<u32>)> = None;
    loop {
        let changed = tokio::select! {
            c = async { match changes.as_mut() { Some(s) => s.changed().await, None => std::future::pending().await } } => {
                if c.is_err() {
                    changes = None; // the 2 s look from now on
                }
                c.is_ok()
            }
            _ = tick.tick() => changes.is_none(),
        };
        if changed || list.is_empty() {
            match shell.list().await {
                Ok(l) => {
                    failed = false;
                    list = l;
                }
                Err(e) if !failed => {
                    failed = true;
                    println!("Windows: the extension did not answer ({e:#}).");
                }
                Err(_) => {}
            }
            if let Some(id) = server.active_window()
                && let Some(i) = shell.geometry(id).await {
                    *FRAME_INSETS.lock().unwrap() = Some((id, i));
                }
        }
        // The streamed window's process, whose sound goes with it (audio.rs); asked once a window.
        let streamed = server.active_window().filter(|id| id & DISPLAY_ID == 0);
        if streamed != sound_of.map(|(id, _)| id) {
            let pid = match streamed {
                Some(id) => shell.window_pid(id).await,
                None => None,
            };
            sound_of = streamed.map(|id| (id, pid));
            server.set_sound_pid(streamed, pid);
        }
        // The monitors, looked at on every change and every 2 s (one could be plugged in).
        // The Virtual Desktop's own monitor is a stop of its own, never a display.
        let read_at = Instant::now();
        let mut monitors = crate::mutter::monitors(&conn).await.unwrap_or_default();
        // The virtual monitor moves as the layout around it changes (or is moved in Settings); a
        // look begun before this host changed the layout itself is left out.
        if let Some(ours) = VIRTUAL_CONNECTOR.lock().unwrap().as_deref()
            && layout_current(read_at) {
            *VIRTUAL_RECT.lock().unwrap() = monitors.iter().find(|m| m.connector == ours).map(|m| m.rect);
        }
        monitors.retain(|m| !m.connector.starts_with("Meta-"));
        if let Ok(main) = desktop_connector(&conn).await
            && main != desktop {
                println!("Displays: the Desktop is {main} now (was {desktop}).");
                desktop = main;
            }
        // The layout and the main monitor are two looks, a moment apart: while a monitor comes or
        // goes they can disagree (the main one not in the layout yet), then this round waits.
        if monitors.iter().any(|m| m.connector == desktop) {
            if layout_current(read_at) {
                *DESKTOP_RECT.lock().unwrap() = monitors.iter().find(|m| m.connector == desktop).map(|m| m.rect);
            }
            let stops = crate::mutter::desktop_stops(&monitors, &desktop)
                .into_iter()
                .map(|m| ((m.connector != desktop).then(|| display_id(&m.connector)), m.name))
                .collect();
            let now_displays: Vec<(u64, crate::mutter::Monitor)> = monitors
                .into_iter()
                .filter(|m| m.connector != desktop)
                .map(|m| (display_id(&m.connector), m))
                .collect();
            if now_displays != displays {
                for (_, m) in now_displays.iter().filter(|d| !displays.contains(d)) {
                    println!("Displays: {} ({}, {}×{}) is a stop of the Desktop button.", m.name, m.connector, m.rect.2, m.rect.3);
                }
                displays = now_displays;
                *DISPLAYS.lock().unwrap() = displays.clone();
            }
            // After DISPLAYS: a step records a display by its id there.
            server.set_desktop_stops(stops);
        }
        // The server sends the list only when it changed. The monitors are not in it: the Desktop
        // button steps through them (kind 47).
        let windows = list.iter().map(|w| HostWindow {
            mutter_id: w.id,
            title: w.title.clone(),
            app_name: w.app_name.clone(),
            app_id: w.app_id.clone(),
            width: w.width as i64,
            height: w.height as i64,
        });
        server.set_windows(windows.collect());
        let pending = PENDING_LAUNCH.lock().unwrap().clone();
        if let Some((app, at)) = pending {
            if at.elapsed() > LAUNCH_WAIT {
                *PENDING_LAUNCH.lock().unwrap() = None;
            } else if let Some(w) = list.iter().rev().find(|w| w.app_id == app && w.width > 0 && w.height > 0) {
                // The topmost of the app's windows: a running app's raised one, or its new one once
                // it has a size (its first frame drawn): recording a window before that crashed
                // GNOME Shell 50 (a failed blit, then a null texture), and an Aa fit had no frame to
                // keep.
                *PENDING_LAUNCH.lock().unwrap() = None;
                server.pick_window(w.id);
            }
        }
        if changed {
            continue;
        }
        if !apps_sent {
            // After the window list, once: the installed apps and their icons (64 px, as Sill
            // for Mac). shortcut: apps installed later show after a restart of this host.
            apps_sent = true;
            match shell.apps().await {
                Ok(apps) => {
                    server.set_apps(apps.clone());
                    let mut n = 0;
                    for (app, _) in &apps {
                        if let Some(png) = shell.app_icon(app, 64).await {
                            server.add_icon(app, png);
                            n += 1;
                        }
                        // Each icon is made on GNOME Shell's main thread: frames drawn in between.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    println!("Apps: {} installed, {n} icons.", apps.len());
                }
                Err(e) => println!("Apps: the extension did not list them ({e:#}; an older extension: --install-extension, then log out and in)."),
            }
        }
        let clients = server.client_count();
        if clients == 0 {
            stamps.clear();
            last_clients = 0;
            continue;
        }
        if clients > last_clients {
            stamps.clear();
        }
        last_clients = clients;
        stamps.retain(|id, _| list.iter().any(|w| w.id == *id));
        let active = server.active_window();
        let now = Instant::now();
        for w in &list {
            let due = match stamps.get(&w.id) {
                None => true,
                Some((info, at)) => info != w || active == Some(w.id) || now.duration_since(*at) >= Duration::from_secs(6),
            };
            if !due {
                continue;
            }
            stamps.insert(w.id, (w.clone(), now));
            if let Some(png) = shell.thumbnail(w.id, BOX).await {
                server.broadcast_thumbnail(w.id, &png);
            }
        }
    }
}

/// What the capture thread hands back: the first stream, input's channel, the GNOME session's
/// recorder (None on the portal).
type Started = Result<(PortalCast, Option<UnboundedSender<InputCmd>>, Option<Recorder>)>;

async fn portal_thread(input: Option<CommandKey>, tx: mpsc::Sender<Started>) {
    {
        {
            match input {
                Some(command) => match remote_session(command).await {
                    Ok((cast, input_tx, keep)) => {
                        let _ = tx.send(Ok((cast, Some(input_tx), None)));
                        let _keep = keep;
                        std::future::pending::<()>().await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                },
                None => match screencast_session().await {
                    Ok((cast, keep)) => {
                        let _ = tx.send(Ok((cast, None, None)));
                        let _keep = keep;
                        std::future::pending::<()>().await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                },
            }
        }
    }
}

/// The pointer in the picture only with `--show-cursor`: like Sill for Mac, the app draws its own
/// where it needs one (the trackpad held upright, Pencil hover), and a cursor in the picture makes
/// the compositor send a frame for every move.
static SHOW_CURSOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static KEEP_ALL_TAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--keep-all-taps`: no tap is dropped (see `input::Translator`'s tap filter).
pub fn set_keep_all_taps(keep: bool) {
    KEEP_ALL_TAPS.store(keep, Ordering::Relaxed);
}

fn keep_all_taps() -> bool {
    KEEP_ALL_TAPS.load(Ordering::Relaxed)
}

static CHOOSE_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--choose-screen`: the saved screen choice is not used; the portal asks again (and the new
/// choice is saved).
pub fn set_choose_screen(choose: bool) {
    CHOOSE_SCREEN.store(choose, Ordering::Relaxed);
}

pub fn set_show_cursor(show: bool) {
    SHOW_CURSOR.store(show, Ordering::Relaxed);
}

async fn cursor_mode(proxy: &Screencast) -> CursorMode {
    if !SHOW_CURSOR.load(Ordering::Relaxed) {
        return CursorMode::Hidden;
    }
    match proxy.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::Embedded) => CursorMode::Embedded,
        _ => CursorMode::Hidden,
    }
}

/// View only: the screen-cast portal alone (`--view-only`).
async fn screencast_session() -> Result<(PortalCast, impl Send)> {
    let proxy = Screencast::new().await.context("the screen-cast portal is not available")?;
    let session = proxy.create_session(CreateSessionOptions::default()).await.context("CreateSession")?;
    let cursor = cursor_mode(&proxy).await;
    let token_file = state_file("restore-token");
    let token = read_token(&token_file);
    if token.is_none() {
        println!("Asking to share a screen: pick the monitor in the dialog on this screen.");
    }
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(BitFlags::from(SourceType::Monitor))
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await
        .context("SelectSources")?
        .response()
        .context("SelectSources was refused")?;
    let streams = proxy
        .start(&session, None, StartCastOptions::default())
        .await
        .context("Start")?
        .response()
        .context("screen sharing was not allowed")?;
    save_token(&token_file, streams.restore_token());
    let stream = streams.streams().first().ok_or_else(|| anyhow!("the portal returned no stream"))?;
    let (node, size) = (stream.pipe_wire_node_id(), stream.size());
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.context("OpenPipeWireRemote")?;
    Ok((PortalCast { fd: Some(fd), node, size, mode: None }, (proxy, session)))
}

/// The screen and remote control in one RemoteDesktop session: one dialog, kept with its own
/// restore token (a screen-cast token does not restore a RemoteDesktop session).
async fn remote_session(command: CommandKey) -> Result<(PortalCast, UnboundedSender<InputCmd>, impl Send)> {
    let rd = RemoteDesktop::new().await.context("the remote-desktop portal is not available (use --view-only)")?;
    let sc = Screencast::new().await.context("the screen-cast portal is not available")?;
    let session = rd.create_session(CreateSessionOptions::default()).await.context("CreateSession")?;
    let cursor = cursor_mode(&sc).await;
    let token_file = state_file("remote-desktop-token");
    let token = read_token(&token_file);
    if token.is_none() {
        println!("Asking to share a screen and allow remote control: pick the monitor and allow it in the dialog on this screen.");
    }
    rd.select_devices(
        &session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token.as_deref()),
    )
    .await
    .context("SelectDevices")?
    .response()
    .context("SelectDevices was refused")?;
    sc.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_cursor_mode(cursor)
            .set_sources(BitFlags::from(SourceType::Monitor))
            .set_multiple(false),
    )
    .await
    .context("SelectSources")?
    .response()
    .context("SelectSources was refused")?;
    let selected = rd
        .start(&session, None, StartOptions::default())
        .await
        .context("Start")?
        .response()
        .context("screen sharing and remote control were not allowed")?;
    save_token(&token_file, selected.restore_token());
    let devices = selected.devices();
    println!(
        "Remote control: {}.",
        match (devices.contains(DeviceType::Pointer), devices.contains(DeviceType::Keyboard)) {
            (true, true) => "pointer and keyboard",
            (true, false) => "pointer only",
            (false, true) => "keyboard only",
            (false, false) => "not allowed",
        }
    );
    let stream = selected.streams().first().ok_or_else(|| anyhow!("the portal returned no stream"))?;
    let (node, size) = (stream.pipe_wire_node_id(), stream.size());
    let fd = sc.open_pipe_wire_remote(&session, Default::default()).await.context("OpenPipeWireRemote")?;
    let (w, h) = size.map(|(w, h)| (w as f64, h as f64)).unwrap_or((1920.0, 1080.0));
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(run_input(InputSink::Portal { rd, session, node }, w, h, command, false, input_rx));
    Ok((PortalCast { fd: Some(fd), node, size, mode: None }, input_tx, sc))
}

/// Input events counted for the stats line.
static INPUT_EVENTS: AtomicU64 = AtomicU64::new(0);


/// Where input goes: the portal's RemoteDesktop session, or GNOME's own.
enum InputSink {
    Portal { rd: RemoteDesktop, session: Session<RemoteDesktop>, node: u32 },
    /// The session and stream shown (absolute positions are in its coordinates); they follow a
    /// switch.
    Mutter { shown: Shown },
}

/// Each device's events through its own `Translator`, executed in order. `everywhere`: absolute
/// positions reach the whole stream (GNOME's own API has no box; the portal's does).
async fn run_input(
    sink: InputSink,
    width: f64,
    height: f64,
    command: CommandKey,
    everywhere: bool,
    mut rx: UnboundedReceiver<InputCmd>,
) {
    let mut translators: HashMap<u64, Translator> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut failed = false;
    // TEST: SILL_LINUX_INPUT_LOG=1 prints every event from a device and every action sent to the
    // portal, with milliseconds since the first.
    let log = std::env::var_os("SILL_LINUX_INPUT_LOG").is_some();
    let t0 = Instant::now();
    loop {
        let actions: Vec<Action> = tokio::select! {
            cmd = rx.recv() => match cmd {
                None => break,
                Some(InputCmd::Event(id, event)) => {
                    INPUT_EVENTS.fetch_add(1, Ordering::Relaxed);
                    if log {
                        println!("{:>8} ms  device {id}: {event:?}", t0.elapsed().as_millis());
                    }
                    let t = translators.entry(id).or_insert_with(|| Translator::new(width, height, command).keep_all_taps(keep_all_taps()).absolute_everywhere(everywhere));
                    if let Some((_, _, w, h)) = input_region() {
                        t.set_size(w, h);
                    } else if let Some((w, h)) = captured_size() {
                        t.set_size(w, h);
                    }
                    let dropped = t.dropped_taps;
                    let actions = t.handle(event, Instant::now());
                    if t.dropped_taps > dropped {
                        println!("Input: a tap at the end of a pointer move was not clicked (--keep-all-taps keeps them).");
                    }
                    actions
                }
                Some(InputCmd::Left(id)) => translators.remove(&id).map(|mut t| t.release_all()).unwrap_or_default(),
            },
            _ = tick.tick() => {
                let now = Instant::now();
                translators.values_mut().flat_map(|t| t.tick(now)).collect()
            }
        };
        for action in actions {
            if log {
                println!("{:>8} ms    → portal: {action:?}", t0.elapsed().as_millis());
            }
            if let Err(e) = perform(&sink, &action).await
                && !failed {
                    failed = true;
                    eprintln!("Input: refused {action:?}: {e:#} (further failures not shown)");
                }
        }
    }
}

/// Positions are worked out in the captured picture's pixels; a virtual monitor's stream takes
/// them in its points (its size), so they are scaled down to them.
/// `placed`: the virtual monitor's logical rectangle once it is placed (before, Mutter has it at
/// scale 1: its points are its pixels).
fn points_per_pixel(stream: &crate::mutter::Stream, captured: Option<(f64, f64)>, placed: Option<(i32, i32, i32, i32)>) -> f64 {
    // Before its first frame (a new stream's starts at none), the pixels it was asked for.
    let pixels = captured.filter(|c| c.0 > 0.0).map(|c| c.0).or(stream.pixels.map(|p| p.0 as f64));
    match (stream.in_points, placed, pixels) {
        (true, Some(r), Some(w)) if w > 0.0 => r.2 as f64 / w,
        _ => 1.0,
    }
}

/// A scroll's share of the finger's way, once in points: 1:1 felt quick on the iPad.
const SCROLL_SPEED: f64 = 0.75;

/// Scrolls are worked out in the captured picture's pixels and GNOME takes them in logical pixels
/// (points): a monitor or window at scale 2 would scroll twice the finger's way. `window`: a
/// window stream's buffer width in points now (its size when the stream began is out of date once
/// Aa resizes it).
/// None when it cannot be told yet (no frame of a new stream): the last one then.
fn scroll_scale(stream: &crate::mutter::Stream, captured: Option<(f64, f64)>, placed: Option<(i32, i32, i32, i32)>, window: Option<i32>) -> Option<f64> {
    if stream.in_points {
        return Some(points_per_pixel(stream, captured, placed));
    }
    match (window.or(stream.size.map(|s| s.0)), captured) {
        (Some(w), Some((cw, _))) if w > 0 && cw > 0.0 => Some(w as f64 / cw),
        (None, Some(_)) => Some(1.0),
        _ => None,
    }
}

/// The last scroll factor told (f64 bits): one at a new stream's start, before its first frame.
static LAST_SCROLL_SCALE: AtomicU64 = AtomicU64::new(0x3FF0_0000_0000_0000); // 1.0

async fn perform(sink: &InputSink, action: &Action) -> Result<()> {
    match sink {
        InputSink::Portal { rd, session, node } => {
            let state = |pressed: bool| if pressed { KeyState::Pressed } else { KeyState::Released };
            let stream = *node;
            match *action {
                Action::Motion { x, y } => rd.notify_pointer_motion_absolute(session, stream, x, y, Default::default()).await,
                Action::RelMotion { dx, dy } => rd.notify_pointer_motion(session, dx, dy, Default::default()).await,
                Action::Button { button, pressed } => rd.notify_pointer_button(session, button, state(pressed), Default::default()).await,
                // shortcut: the slowdown only, not GNOME's pixels-to-points step (the portal's stream
                // size in points is not known here); add it if scrolling on other desktops at scale 2
                // is reported too fast.
                Action::Axis { dx, dy } => rd.notify_pointer_axis(session, dx * SCROLL_SPEED, dy * SCROLL_SPEED, NotifyPointerAxisOptions::default()).await,
                Action::AxisStop => rd.notify_pointer_axis(session, 0.0, 0.0, NotifyPointerAxisOptions::default().set_finish(true)).await,
                Action::Key { code, pressed } => rd.notify_keyboard_keycode(session, code, state(pressed), Default::default()).await,
                Action::Keysym { sym, pressed } => rd.notify_keyboard_keysym(session, sym, state(pressed), Default::default()).await,
            }
            .map_err(Into::into)
        }
        InputSink::Mutter { shown } => {
            use crate::mutter::{AXIS_FINISH, AXIS_SOURCE_FINGER};
            // No session while nothing streams: nowhere for input to go.
            let Some((session, stream)) = shown.lock().unwrap().clone() else { return Ok(()) };
            match *action {
                Action::Motion { x, y } => {
                    let (ox, oy) = input_region().map(|r| (r.0, r.1)).unwrap_or((0.0, 0.0));
                    let k = points_per_pixel(&stream, captured_size(), *VIRTUAL_RECT.lock().unwrap());
                    session.motion_absolute(&stream, (x + ox) * k, (y + oy) * k).await
                }
                Action::RelMotion { dx, dy } => session.motion_relative(dx, dy).await,
                Action::Button { button, pressed } => session.button(button, pressed).await,
                Action::Axis { dx, dy } => {
                    let window = stream.window.and_then(|id| FRAME_INSETS.lock().unwrap().filter(|(w, _)| *w == id).map(|(_, i)| i.width));
                    let k = match scroll_scale(&stream, captured_size(), *VIRTUAL_RECT.lock().unwrap(), window) {
                        Some(k) => {
                            LAST_SCROLL_SCALE.store(k.to_bits(), Ordering::Relaxed);
                            k
                        }
                        None => f64::from_bits(LAST_SCROLL_SCALE.load(Ordering::Relaxed)),
                    } * SCROLL_SPEED;
                    session.axis(dx * k, dy * k, AXIS_SOURCE_FINGER).await
                }
                Action::AxisStop => session.axis(0.0, 0.0, AXIS_SOURCE_FINGER | AXIS_FINISH).await,
                Action::Key { code, pressed } => session.keycode(code as u32, pressed).await,
                Action::Keysym { sym, pressed } => session.keysym(sym as u32, pressed).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_staged_window_wider_than_its_monitor_is_judged_by_the_monitor() {
        // Seatrial is at least 972 pt wide; its monitor (the iPad upright) is 744 at 0,134, left
        // of DP-3, which starts at 744. The pointer at 900 is on DP-3, inside the window's frame.
        let frame = Some((0.0, 134.0, 972.0, 1133.0));
        let staged = Some((0, 134, 744, 1133));
        assert_eq!(super::pointer_rect(None, Some(5), frame, staged, None), Some((0.0, 134.0, 744.0, 1133.0)));
        assert_eq!(super::pointer_rect(None, Some(5), frame, None, None), frame, "a plain window: its frame");
        assert_eq!(super::pointer_rect(None, Some(super::VIRTUAL_DESKTOP), None, None, None), None, "not placed yet");
        let desk = Some((744.0, 0.0, 1920.0, 1080.0));
        assert_eq!(super::pointer_rect(None, None, None, staged, desk), desk, "the Desktop: its monitor");
    }

    #[test]
    fn a_look_at_the_layout_from_before_the_host_changed_it_is_left_out() {
        use std::time::{Duration, Instant};
        let early = Instant::now();
        *super::LAYOUT_SET.lock().unwrap() = Some(early + Duration::from_millis(10));
        assert!(!super::layout_current(early), "read before the placement: stale");
        assert!(super::layout_current(early + Duration::from_millis(20)));
    }

    #[test]
    fn the_new_virtual_monitor_is_not_the_one_it_replaces() {
        let mon = |c: &str, rect| crate::mutter::Monitor { connector: c.into(), name: c.into(), rect };
        // Aa 1 to 2: the old one (2266×1488 px at scale 2) is 1133×744 logical, the new one's pixels.
        let old = mon("Meta-0", (3840, 0, 1133, 744));
        let new = mon("Meta-1", (0, 0, 1133, 744));
        assert_eq!(super::new_virtual(vec![old.clone(), new.clone()], (1133, 744), std::slice::from_ref(&old)), Some(new));
        // The old one gone and its name reused: another place.
        let reused = mon("Meta-0", (0, 0, 1133, 744));
        assert_eq!(super::new_virtual(vec![reused.clone()], (1133, 744), std::slice::from_ref(&old)), Some(reused));
        assert_eq!(super::new_virtual(vec![old.clone()], (1133, 744), &[old]), None, "not made yet");
    }

    #[test]
    fn the_virtual_desktops_windows_keep_their_place_when_it_turns() {
        // Landscape 1089×800 to portrait 800×1218 at 0,134: a window a quarter across, 900 wide.
        assert_eq!(super::carried_frame((0.25, 0.1), (900, 600), None, (0, 134, 800, 1218)), (0, 256, 800, 600));
        // A small one keeps its share of the way.
        assert_eq!(super::carried_frame((0.5, 0.5), (200, 100), None, (0, 134, 800, 1218)), (400, 743, 200, 100));
        // Near the far edge: kept inside.
        assert_eq!(super::carried_frame((0.9, 0.9), (300, 300), None, (0, 134, 800, 1218)), (500, 1052, 300, 300));
        // Snapped to the right half of 1089×800 at 0,134: the right half of the new one.
        assert_eq!(super::half_of((545, 134, 544, 800), (0, 134, 1089, 800)), Some(true));
        assert_eq!(super::half_of((0, 134, 544, 800), (0, 134, 1089, 800)), Some(false));
        assert_eq!(super::half_of((100, 134, 544, 800), (0, 134, 1089, 800)), None, "half as wide, not snapped");
        assert_eq!(super::carried_frame((0.5, 0.0), (544, 800), Some(true), (0, 134, 800, 1218)), (400, 134, 400, 1218));
    }

    #[test]
    fn a_scroll_goes_in_points() {
        let stream = |in_points, size, pixels| crate::mutter::Stream {
            path: ashpd::zbus::zvariant::OwnedObjectPath::try_from("/s").unwrap(),
            node: 1,
            size,
            pixels,
            window: None,
            in_points,
        };
        // A monitor at scale 2: 1920×1080 pt, captured at 3840×2160 px: half.
        assert_eq!(super::scroll_scale(&stream(false, Some((1920, 1080)), None), Some((3840.0, 2160.0)), None, None), Some(0.5));
        // The Virtual Desktop placed at scale 2.
        assert_eq!(super::scroll_scale(&stream(true, Some((1089, 800)), Some((2178, 1600))), Some((2178.0, 1600.0)), Some((0, 0, 1089, 800)), None), Some(0.5));
        // A stream that says no size: as it is; no frame yet: not known (the last one is used).
        assert_eq!(super::scroll_scale(&stream(false, None, None), Some((3840.0, 2160.0)), None, None), Some(1.0));
        assert_eq!(super::scroll_scale(&stream(false, Some((1920, 1080)), None), None, None, None), None);
        // A window picked at 1920 pt, then fitted by Aa to 800 pt (1600 px): its width now counts.
        assert_eq!(super::scroll_scale(&stream(false, Some((1920, 1080)), None), Some((1600.0, 1200.0)), None, Some(800)), Some(0.5));
    }

    #[test]
    fn a_virtual_monitor_takes_positions_in_points() {
        let stream = |in_points| crate::mutter::Stream {
            path: ashpd::zbus::zvariant::OwnedObjectPath::try_from("/s").unwrap(),
            node: 1,
            size: Some((1089, 800)),
            pixels: Some((2178, 1600)),
            window: None,
            in_points,
        };
        let placed = Some((0, 0, 1089, 800));
        assert_eq!(super::points_per_pixel(&stream(true), Some((2178.0, 1600.0)), placed), 0.5);
        assert_eq!(super::points_per_pixel(&stream(false), Some((3840.0, 2160.0)), None), 1.0, "a monitor's are its pixels");
        assert_eq!(super::points_per_pixel(&stream(true), Some((2178.0, 1600.0)), Some((0, 0, 2178, 1600))), 1.0, "scale 2 refused: at 1");
        assert_eq!(super::points_per_pixel(&stream(true), Some((2178.0, 1600.0)), None), 1.0, "not placed yet: Mutter's scale 1");
        assert_eq!(super::points_per_pixel(&stream(true), None, placed), 0.5, "no frame yet: the pixels asked for");
    }
}
