//! GNOME's own screen-cast and remote-desktop D-Bus API (`org.gnome.Mutter.ScreenCast`,
//! `org.gnome.Mutter.RemoteDesktop`), as gnome-remote-desktop uses it: one remote-desktop session
//! with a screen-cast session linked to it. `RecordMonitor` gives the Desktop and `RecordWindow`
//! one window (captured itself, even when covered); input goes to the same session, with absolute
//! positions in a stream's own coordinates.
//!
//! Over the portal: no consent dialog (GNOME's sharing indicator still shows), single windows, and
//! no 1920×1080 box on absolute positions at scale 2. GNOME only; the portal is the fallback
//! (`--portal`). The sessions live as long as this process's D-Bus connection.

use anyhow::{anyhow, bail, Context, Result};
use ashpd::zbus::{self, zvariant::{OwnedObjectPath, OwnedValue, Value}};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::Duration;

const RD: &str = "org.gnome.Mutter.RemoteDesktop";
const SC: &str = "org.gnome.Mutter.ScreenCast";
const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";

/// Mutter's axis flags.
pub const AXIS_FINISH: u32 = 1 << 0;
pub const AXIS_SOURCE_FINGER: u32 = 1 << 2;

/// Whether Mutter's API is here (a GNOME session).
pub async fn available(conn: &zbus::Connection) -> bool {
    let dbus = zbus::fdo::DBusProxy::new(conn).await;
    match dbus {
        Ok(p) => {
            let name = |n: &'static str| zbus::names::BusName::try_from(n).unwrap();
            p.name_has_owner(name(SC)).await.unwrap_or(false)
                && p.name_has_owner(name(RD)).await.unwrap_or(false)
        }
        Err(_) => false,
    }
}

/// The connector of the monitor to record: `wanted` if given, else the primary one.
pub async fn monitor_connector(conn: &zbus::Connection, wanted: Option<&str>) -> Result<String> {
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type Monitor = ((String, String, String, String), Vec<Mode>, HashMap<String, OwnedValue>);
    type Logical = (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>);
    let reply = conn
        .call_method(Some("org.gnome.Mutter.DisplayConfig"), "/org/gnome/Mutter/DisplayConfig", Some("org.gnome.Mutter.DisplayConfig"), "GetCurrentState", &())
        .await
        .context("DisplayConfig.GetCurrentState")?;
    let (_serial, monitors, logical, _props): (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>) =
        reply.body().deserialize().context("reading the monitor layout")?;
    let connectors: Vec<String> = monitors.iter().map(|m| m.0 .0.clone()).collect();
    if let Some(w) = wanted {
        return connectors.iter().find(|c| *c == w).cloned().ok_or_else(|| anyhow!("no monitor {w} (there are: {})", connectors.join(", ")));
    }
    logical
        .iter()
        .find(|l| l.4)
        .and_then(|l| l.5.first().map(|m| m.0.clone()))
        .or_else(|| connectors.first().cloned())
        .ok_or_else(|| anyhow!("no monitor"))
}

/// A monitor in the logical layout: its connector, the name GNOME's Displays settings show, and
/// where it sits (x, y, width, height, logical pixels).
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub connector: String,
    pub name: String,
    pub rect: (i32, i32, i32, i32),
}

/// Every monitor in use, in the layout's order.
pub async fn monitors(conn: &zbus::Connection) -> Result<Vec<Monitor>> {
    let reply = conn
        .call_method(Some("org.gnome.Mutter.DisplayConfig"), "/org/gnome/Mutter/DisplayConfig", Some("org.gnome.Mutter.DisplayConfig"), "GetCurrentState", &())
        .await
        .context("DisplayConfig.GetCurrentState")?;
    let (_serial, monitors, logical, props): (u32, Vec<MonitorInfo>, Vec<Logical>, HashMap<String, OwnedValue>) =
        reply.body().deserialize().context("reading the monitor layout")?;
    // 1: logical (sizes are the mode over the scale), 2: physical.
    let layout_logical = props.get("layout-mode").and_then(|v| u32::try_from(v.clone()).ok()).unwrap_or(1) == 1;
    Ok(monitors_of(&monitors, &logical, layout_logical))
}

// DisplayConfig.GetCurrentState's parts.
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type MonitorInfo = ((String, String, String, String), Vec<Mode>, HashMap<String, OwnedValue>);
type Logical = (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>);

fn monitors_of(monitors: &[MonitorInfo], logical: &[Logical], layout_logical: bool) -> Vec<Monitor> {
    let mut out = Vec::new();
    for l in logical {
        for spec in &l.5 {
            let Some(m) = monitors.iter().find(|m| m.0 .0 == spec.0) else { continue };
            let current = m.1.iter().find(|mode| mode.6.get("is-current").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false));
            let Some(mode) = current else { continue };
            let (mut w, mut h) = (mode.1 as f64, mode.2 as f64);
            if layout_logical && l.2 > 0.0 {
                (w, h) = (w / l.2, h / l.2);
            }
            // Turned a quarter: transforms 1, 3, 5 and 7.
            if l.3 % 2 == 1 {
                (w, h) = (h, w);
            }
            let name = m.2.get("display-name").and_then(|v| String::try_from(v.clone()).ok()).unwrap_or_else(|| spec.0.clone());
            out.push(Monitor { connector: spec.0.clone(), name, rect: (l.0, l.1, w.round() as i32, h.round() as i32) });
        }
    }
    out
}

/// Where the virtual monitor sits: on one side of a real monitor, `along` that side from its
/// corner. Mutter gives the virtual monitor a new serial each time, so GNOME never remembers where
/// it was put; this host does, and puts it back there at whatever size it now has.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    pub anchor: String,
    pub side: Side,
    pub along: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

/// Where `v` (a rect) touches one of `real`.
pub fn place_of(v: (i32, i32, i32, i32), real: &[Monitor]) -> Option<Place> {
    let (x, y, w, h) = v;
    real.iter().find_map(|a| {
        let (ax, ay, aw, ah) = a.rect;
        let rows = y < ay + ah && ay < y + h;
        let cols = x < ax + aw && ax < x + w;
        let (side, along) = match () {
            _ if rows && x + w == ax => (Side::Left, y - ay),
            _ if rows && x == ax + aw => (Side::Right, y - ay),
            _ if cols && y + h == ay => (Side::Above, x - ax),
            _ if cols && y == ay + ah => (Side::Below, x - ax),
            _ => return None,
        };
        Some(Place { anchor: a.connector.clone(), side, along })
    })
}

/// The top left corner for a monitor `size` at `place`, still touching its anchor; None when the
/// anchor is gone or that spot covers another monitor (`others`: every other one, virtual ones
/// too, as the one being replaced).
pub fn spot(place: &Place, size: (i32, i32), others: &[Monitor]) -> Option<(i32, i32)> {
    let (w, h) = size;
    let (ax, ay, aw, ah) = others.iter().find(|m| m.connector == place.anchor)?.rect;
    let (x, y) = match place.side {
        Side::Left => (ax - w, ay + place.along.clamp(1 - h, ah - 1)),
        Side::Right => (ax + aw, ay + place.along.clamp(1 - h, ah - 1)),
        Side::Above => (ax + place.along.clamp(1 - w, aw - 1), ay - h),
        Side::Below => (ax + place.along.clamp(1 - w, aw - 1), ay + ah),
    };
    let covers = others.iter().any(|m| {
        let (mx, my, mw, mh) = m.rect;
        x < mx + mw && mx < x + w && y < my + mh && my < y + h
    });
    (!covers).then_some((x, y))
}

/// A monitor's own settings as GetCurrentState gives them, in ApplyMonitorsConfig's words: left
/// out, they would go back to Mutter's defaults (HDR off, say) while the virtual monitor is there.
fn kept_properties(props: Option<&HashMap<String, OwnedValue>>) -> HashMap<String, Value<'static>> {
    let mut out = HashMap::new();
    let Some(p) = props else { return out };
    let flag = |k: &str| p.get(k).and_then(|v| bool::try_from(v.clone()).ok());
    let number = |k: &str| p.get(k).and_then(|v| u32::try_from(v.clone()).ok());
    if flag("supports-underscanning") == Some(true)
        && let Some(on) = flag("is-underscanning") {
        out.insert("underscanning".to_string(), Value::from(on));
    }
    for key in ["color-mode", "rgb-range"] {
        if let Some(n) = number(key) {
            out.insert(key.to_string(), Value::from(n));
        }
    }
    out
}

/// Right of the rightmost real monitor, level with its top.
pub fn default_place(real: &[Monitor]) -> Option<Place> {
    let a = real.iter().max_by_key(|m| (m.rect.0 + m.rect.2, -m.rect.1))?;
    Some(Place { anchor: a.connector.clone(), side: Side::Right, along: 0 })
}

/// Puts the virtual monitor `connector` at `scale` and at `place` (else right of the real ones),
/// the real monitors kept where they are relative to each other, for this session only (Mutter's
/// temporary method: nothing saved to monitors.xml). Where it is now (x, y, width, height) and
/// the scale it got: 1 when Mutter does not offer `scale` for its size (under 800×480 points of
/// area) or the layout is physical (every monitor's scale the same there).
pub async fn place_virtual(conn: &zbus::Connection, connector: &str, scale: f64, place: Option<&Place>) -> Result<((i32, i32, i32, i32), f64)> {
    const DC: &str = "org.gnome.Mutter.DisplayConfig";
    let reply = conn.call_method(Some(DC), "/org/gnome/Mutter/DisplayConfig", Some(DC), "GetCurrentState", &()).await?;
    let (serial, monitors, logical, props): (u32, Vec<MonitorInfo>, Vec<Logical>, HashMap<String, OwnedValue>) = reply.body().deserialize()?;
    let layout_logical = props.get("layout-mode").and_then(|v| u32::try_from(v.clone()).ok()).unwrap_or(1) == 1;
    let current_mode = |c: &str| {
        let m = monitors.iter().find(|m| m.0 .0 == c)?;
        m.1.iter().find(|mode| mode.6.get("is-current").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false))
    };
    let others: Vec<Monitor> = monitors_of(&monitors, &logical, layout_logical).into_iter().filter(|m| m.connector != connector).collect();
    let real: Vec<Monitor> = others.iter().filter(|m| !m.connector.starts_with("Meta-")).cloned().collect();
    let mode = current_mode(connector).ok_or_else(|| anyhow!("{connector} has no current mode"))?;
    let offered = mode.5.iter().any(|s| (s - scale).abs() < 1e-3);
    let scale = match logical.iter().find(|l| !l.5.iter().any(|spec| spec.0 == connector)) {
        Some(other) if !layout_logical => other.2,
        _ if offered => scale,
        _ => 1.0,
    };
    let size = if layout_logical { ((mode.1 as f64 / scale).round() as i32, (mode.2 as f64 / scale).round() as i32) } else { (mode.1, mode.2) };
    let at = place
        .and_then(|p| spot(p, size, &others))
        .or_else(|| spot(&default_place(&real)?, size, &others))
        // Right of everything, another virtual monitor included (one being replaced, there still).
        .or_else(|| spot(&default_place(&others)?, size, &others))
        .ok_or_else(|| anyhow!("no real monitor to put {connector} beside"))?;
    let mut config = Vec::new();
    for l in &logical {
        let mut specs = Vec::new();
        for spec in &l.5 {
            let mode = current_mode(&spec.0).ok_or_else(|| anyhow!("{} has no current mode", spec.0))?;
            specs.push((spec.0.clone(), mode.0.clone(), kept_properties(monitors.iter().find(|m| m.0 .0 == spec.0).map(|m| &m.2))));
        }
        let ours = l.5.iter().any(|spec| spec.0 == connector);
        let (x, y) = if ours { at } else { (l.0, l.1) };
        config.push((x, y, if ours { scale } else { l.2 }, l.3, l.4, specs));
    }
    // Mutter wants the layout's top left at 0,0.
    let (min_x, min_y) = config.iter().fold((i32::MAX, i32::MAX), |(a, b), c| (a.min(c.0), b.min(c.1)));
    for c in &mut config {
        (c.0, c.1) = (c.0 - min_x, c.1 - min_y);
    }
    // 1: temporary.
    conn.call_method(Some(DC), "/org/gnome/Mutter/DisplayConfig", Some(DC), "ApplyMonitorsConfig", &(serial, 1u32, config, HashMap::<String, Value>::new()))
        .await
        .context("DisplayConfig.ApplyMonitorsConfig")?;
    Ok(((at.0 - min_x, at.1 - min_y, size.0, size.1), scale))
}

/// The Desktop's stops, in the button's order (Sill's `DesktopDisplays.candidates`): left to
/// right, then top to bottom, turned to start at `main`; mirrored monitors (one place) once.
pub fn desktop_stops(monitors: &[Monitor], main: &str) -> Vec<Monitor> {
    let mut stops: Vec<Monitor> = Vec::new();
    for m in monitors {
        if !stops.iter().any(|s| s.rect == m.rect) || m.connector == main {
            stops.retain(|s| s.rect != m.rect);
            stops.push(m.clone());
        }
    }
    stops.sort_by_key(|m| (m.rect.0, m.rect.1, m.connector.clone()));
    if let Some(i) = stops.iter().position(|m| m.connector == main) {
        stops.rotate_left(i);
    }
    stops
}

/// Whether the screen is locked (GNOME Shell's `org.gnome.ScreenSaver`). GNOME blocks every screen
/// cast and remote-desktop session while it is: running ones end, new ones are refused ("Session
/// creation inhibited").
pub async fn screen_locked(conn: &zbus::Connection) -> bool {
    match conn.call_method(Some("org.gnome.ScreenSaver"), "/org/gnome/ScreenSaver", Some("org.gnome.ScreenSaver"), "GetActive", &()).await {
        Ok(r) => r.body().deserialize::<bool>().unwrap_or(false),
        Err(_) => false,
    }
}

/// Locks the session: GNOME Shell's `org.gnome.ScreenSaver.Lock`, else logind's. Blocking.
pub fn lock_screen() {
    let gnome = std::process::Command::new("gdbus")
        .args(["call", "--session", "--dest", "org.gnome.ScreenSaver", "--object-path", "/org/gnome/ScreenSaver", "--method", "org.gnome.ScreenSaver.Lock"])
        .output();
    if !gnome.is_ok_and(|o| o.status.success()) {
        match std::process::Command::new("loginctl").arg("lock-session").status() {
            Ok(s) if s.success() => {}
            _ => eprintln!("Locking: could not lock the session (neither GNOME Shell nor loginctl)."),
        }
    }
}

/// One linked remote-desktop and screen-cast session.
pub struct Session {
    pub conn: zbus::Connection,
    pub rd: OwnedObjectPath,
    pub sc: OwnedObjectPath,
    started: std::sync::atomic::AtomicBool,
}

/// A recorded source: its stream object (absolute motion names it), PipeWire node and size in
/// compositor (logical) coordinates.
#[derive(Debug, Clone)]
pub struct Stream {
    pub path: OwnedObjectPath,
    pub node: u32,
    pub size: Option<(i32, i32)>,
    /// A virtual monitor's size in pixels, as asked (its frames have it).
    pub pixels: Option<(i32, i32)>,
    /// A virtual monitor's: Mutter takes absolute positions on it in its points (a monitor's in its
    /// pixels), as `meta_screen_cast_virtual_stream_transform_position` adds no scale.
    pub in_points: bool,
}

impl Session {
    pub async fn new(conn: zbus::Connection) -> Result<Session> {
        let rd: OwnedObjectPath = conn
            .call_method(Some(RD), "/org/gnome/Mutter/RemoteDesktop", Some(RD), "CreateSession", &())
            .await
            .context("RemoteDesktop.CreateSession")?
            .body()
            .deserialize()?;
        let rd_proxy = zbus::Proxy::new(&conn, RD, rd.clone(), RD_SESSION).await?;
        let id: String = rd_proxy.get_property("SessionId").await.context("RemoteDesktop SessionId")?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("remote-desktop-session-id", Value::from(id));
        let sc: OwnedObjectPath = conn
            .call_method(Some(SC), "/org/gnome/Mutter/ScreenCast", Some(SC), "CreateSession", &(props,))
            .await
            .context("ScreenCast.CreateSession")?
            .body()
            .deserialize()?;
        Ok(Session { conn, rd, sc, started: std::sync::atomic::AtomicBool::new(false) })
    }

    /// Records the monitor or a window and waits for its PipeWire node. The first one starts the
    /// session.
    pub async fn record(&self, source: Source<'_>, cursor: u32) -> Result<Stream> {
        // Listened for before the call: on a session already started, Mutter announces the new
        // stream's node while it answers the call, before its object could be named.
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(SC_STREAM)?
            .member("PipeWireStreamAdded")?
            .build();
        let mut added = zbus::MessageStream::for_match_rule(rule, &self.conn, Some(16)).await?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("cursor-mode", Value::from(cursor));
        let in_points = matches!(source, Source::Virtual);
        let reply = match source {
            Source::Monitor(connector) => {
                self.conn.call_method(Some(SC), self.sc.as_ref(), Some(SC_SESSION), "RecordMonitor", &(connector, props)).await
            }
            Source::Window(id) => {
                props.insert("window-id", Value::from(id));
                self.conn.call_method(Some(SC), self.sc.as_ref(), Some(SC_SESSION), "RecordWindow", &(props,)).await
            }
            // A monitor of its own, at the size the consumer's caps fix.
            Source::Virtual => self.conn.call_method(Some(SC), self.sc.as_ref(), Some(SC_SESSION), "RecordVirtual", &(props,)).await,
        }
        .context("ScreenCast record")?;
        let path: OwnedObjectPath = reply.body().deserialize()?;
        if !self.started.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.conn
                .call_method(Some(RD), self.rd.as_ref(), Some(RD_SESSION), "Start", &())
                .await
                .context("RemoteDesktop.Start")?;
        }
        let node = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = added.next().await {
                let msg = msg?;
                if msg.header().path().map(|p| p.as_str() == path.as_str()).unwrap_or(false) {
                    let (node,): (u32,) = msg.body().deserialize()?;
                    return Ok::<u32, anyhow::Error>(node);
                }
            }
            bail!("the stream ended")
        })
        .await
        .map_err(|_| anyhow!("no PipeWire stream within 5 s"))??;
        let stream = zbus::Proxy::new(&self.conn, SC, path.clone(), SC_STREAM).await?;
        let params: HashMap<String, OwnedValue> = stream.get_property("Parameters").await.unwrap_or_default();
        let size = params.get("size").and_then(|v| <(i32, i32)>::try_from(v.clone()).ok());
        Ok(Stream { path, node, size, pixels: None, in_points })
    }

    /// Stops one recorded stream (a window that is no longer streamed).
    pub async fn stop_stream(&self, stream: &Stream) {
        let _ = self.conn.call_method(Some(SC), stream.path.as_ref(), Some(SC_STREAM), "Stop", &()).await;
    }

    async fn rd_call<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, method: &str, body: &B) -> Result<()> {
        self.conn.call_method(Some(RD), self.rd.as_ref(), Some(RD_SESSION), method, body).await?;
        Ok(())
    }

    pub async fn motion_absolute(&self, stream: &Stream, x: f64, y: f64) -> Result<()> {
        self.rd_call("NotifyPointerMotionAbsolute", &(stream.path.as_str(), x, y)).await
    }
    pub async fn motion_relative(&self, dx: f64, dy: f64) -> Result<()> {
        self.rd_call("NotifyPointerMotionRelative", &(dx, dy)).await
    }
    pub async fn button(&self, button: i32, pressed: bool) -> Result<()> {
        self.rd_call("NotifyPointerButton", &(button, pressed)).await
    }
    pub async fn axis(&self, dx: f64, dy: f64, flags: u32) -> Result<()> {
        self.rd_call("NotifyPointerAxis", &(dx, dy, flags)).await
    }
    pub async fn keycode(&self, code: u32, pressed: bool) -> Result<()> {
        self.rd_call("NotifyKeyboardKeycode", &(code, pressed)).await
    }
    pub async fn keysym(&self, sym: u32, pressed: bool) -> Result<()> {
        self.rd_call("NotifyKeyboardKeysym", &(sym, pressed)).await
    }

    /// Whether GNOME still has this session (closed by its sharing indicator's stop, it is gone).
    pub async fn alive(&self) -> bool {
        self.conn
            .call_method(Some(RD), self.rd.as_ref(), Some("org.freedesktop.DBus.Properties"), "Get", &(RD_SESSION, "SessionId"))
            .await
            .is_ok()
    }

    pub async fn stop(&self) {
        let _ = self.rd_call("Stop", &()).await;
    }
}

pub enum Source<'a> {
    Monitor(&'a str),
    Window(u64),
    /// A virtual monitor (Mutter makes it, and removes it with the stream).
    Virtual,
}

/// For `bail!` users that want a plain error.
pub fn unavailable() -> Result<()> {
    bail!("GNOME's screen-cast API (org.gnome.Mutter.ScreenCast) is not here")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_button_goes_left_to_right_from_the_main_monitor() {
        let m = |c: &str, x, y| Monitor { connector: c.into(), name: c.into(), rect: (x, y, 1920, 1080) };
        let names = |v: Vec<Monitor>| v.into_iter().map(|m| m.connector).collect::<Vec<_>>();
        // Main in the middle: it, then the one on its right, then round to the leftmost.
        let three = [m("DP-1", 1920, 0), m("HDMI-1", 0, 0), m("DP-2", 3840, 0)];
        assert_eq!(names(desktop_stops(&three, "DP-1")), ["DP-1", "DP-2", "HDMI-1"]);
        // A monitor mirroring the main one is no stop of its own.
        let mirrored = [m("DP-3", 0, 0), m("HDMI-1", 0, 0), m("DP-1", 1920, 0)];
        assert_eq!(names(desktop_stops(&mirrored, "HDMI-1")), ["HDMI-1", "DP-1"]);
        // Stacked: top before bottom at the same x.
        let stacked = [m("B", 0, 1080), m("A", 0, 0)];
        assert_eq!(names(desktop_stops(&stacked, "B")), ["B", "A"]);
        assert_eq!(names(desktop_stops(&[m("DP-3", 0, 0)], "DP-3")), ["DP-3"]);
    }
}

#[cfg(test)]
mod place_tests {
    use super::*;

    fn mon(c: &str, rect: (i32, i32, i32, i32)) -> Monitor {
        Monitor { connector: c.into(), name: c.into(), rect }
    }

    #[test]
    fn the_virtual_monitor_goes_back_where_it_was_at_any_size() {
        // The two LG screens side by side, 1920×1080 pt each.
        let real = [mon("DP-3", (0, 0, 1920, 1080)), mon("DP-1", (1920, 0, 1920, 1080))];
        // Put left of DP-3, 100 pt down; then remade taller and narrower.
        let p = place_of((-744, 100, 744, 1133), &real).unwrap();
        assert_eq!(p, Place { anchor: "DP-3".into(), side: Side::Left, along: 100 });
        assert_eq!(spot(&p, (600, 800), &real), Some((-600, 100)));
        // Below DP-1.
        let p = place_of((2000, 1080, 800, 600), &real).unwrap();
        assert_eq!((p.anchor.as_str(), p.side, p.along), ("DP-1", Side::Below, 80));
        assert_eq!(spot(&p, (1000, 700), &real), Some((2000, 1080)));
        // Still touching when far along: kept to the anchor's edge.
        let p = Place { anchor: "DP-1".into(), side: Side::Right, along: 5000 };
        assert_eq!(spot(&p, (744, 1133), &real), Some((3840, 1079)));
        // A spot on another monitor, or a gone anchor: none.
        let p = Place { anchor: "DP-3".into(), side: Side::Right, along: 0 };
        assert_eq!(spot(&p, (744, 1133), &real), None);
        assert_eq!(spot(&Place { anchor: "HDMI-1".into(), ..p }, (744, 1133), &real), None);
        // Not touching any: no place.
        assert_eq!(place_of((5000, 0, 100, 100), &real), None);
    }

    #[test]
    fn it_is_not_put_on_the_virtual_monitor_it_replaces() {
        let real = [mon("DP-3", (0, 0, 1920, 1080)), mon("DP-1", (1920, 0, 1920, 1080))];
        let mut others = real.to_vec();
        others.push(mon("Meta-0", (3840, 0, 744, 1133)));
        let p = default_place(&real).unwrap();
        assert_eq!(spot(&p, (1133, 744), &real), Some((3840, 0)));
        assert_eq!(spot(&p, (1133, 744), &others), None, "the old one is there");
        assert_eq!(spot(&default_place(&others).unwrap(), (1133, 744), &others), Some((4584, 0)));
    }

    #[test]
    fn a_monitors_own_settings_are_kept() {
        let mut p = HashMap::new();
        p.insert("color-mode".to_string(), OwnedValue::from(2u32));
        p.insert("rgb-range".to_string(), OwnedValue::from(1u32));
        p.insert("supports-underscanning".to_string(), OwnedValue::from(false));
        p.insert("is-underscanning".to_string(), OwnedValue::from(false));
        p.insert("display-name".to_string(), OwnedValue::try_from(Value::from("LG")).unwrap());
        let kept = kept_properties(Some(&p));
        assert_eq!(kept.len(), 2);
        assert_eq!(kept.get("color-mode"), Some(&Value::from(2u32)), "HDR stays on");
        assert_eq!(kept.get("rgb-range"), Some(&Value::from(1u32)));
    }

    #[test]
    fn first_time_it_goes_right_of_the_rightmost() {
        let real = [mon("DP-3", (0, 0, 1920, 1080)), mon("DP-1", (1920, 200, 1920, 1080))];
        let p = default_place(&real).unwrap();
        assert_eq!(spot(&p, (744, 1133), &real), Some((3840, 200)));
    }
}
