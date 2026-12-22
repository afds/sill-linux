//! The host settings a device sees and changes from the Sill app's Settings panel (kinds 16 and
//! 17, Sill's `HostSettings.swift`), with Sill's rules (`DeviceSettings.accepted`): a device sets
//! only the Mac menu's values, and a change is saved, as Sill.app saves it.
//!
//! What they mean here:
//! - Quality (`bitrate`): one of Sill's presets, per 60 fps (doubled at 120).
//! - Resolution (`captureScale`): 2 is Retina, the stream's own pixels (3840×2160 for a 4K
//!   monitor at scale 2); 1 is Standard, the monitor's logical size (1920×1080), scaled on the GPU.
//!   Standard is this host's default (Sill.app's is Retina): the app's panel is far smaller than a
//!   4K picture, so the same bitrate spends more on each pixel.
//! - Frame Rate limit (`maxFPS`): 60 or 120; the stream runs at the lowest of it, the highest rate
//!   a connected device asks for, and what the compositor sends.
//! - Prioritize Speed: this host always runs NVENC at its lowest-latency preset, so it says on and
//!   refuses off (the panel shows "kept its setting").
//! - Virtual Display (`virtualDisplay`): a streamed window on a monitor of its own, at its Aa size
//!   (`server::VirtualSize::window`); off unless turned on. Available with GNOME's own screen-cast
//!   API and the extension (it moves the window); otherwise unavailable, with a note.
//! - Direct Wireless: no row (nil).
//! - Virtual Desktop (`virtualDesktop`): a monitor of the device's own, the Desktop's last stop
//!   (`server::VIRTUAL_DESKTOP`); off unless turned on, for every device. Nil (no row) without
//!   GNOME's own screen-cast API. Open Apps on it (`virtualDesktopApps`): nil, not on this host.
//! - Send Audio (`sendAudio`): this machine's sound to the devices that play it, on unless turned
//!   off, for every device (any device's switch sets it); nil from a host without sound
//!   (`--no-audio`, or no libfdk-aac), which the app shows disabled.

use serde::{Deserialize, Serialize};
use std::path::Path;

pub const PRESETS: [i64; 7] = [4_000_000, 8_000_000, 15_000_000, 25_000_000, 40_000_000, 80_000_000, 150_000_000];
pub const FPS_CHOICES: [i64; 2] = [60, 120];
pub const SCALE_CHOICES: [f64; 2] = [2.0, 1.0];

/// What is saved and applied.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(rename = "maxFPS")]
    pub max_fps: i64,
    pub bitrate: i64,
    #[serde(rename = "captureScale")]
    pub capture_scale: f64,
    /// Saved before there was sound: on.
    #[serde(rename = "sendAudio", default = "on")]
    pub send_audio: bool,
    #[serde(rename = "virtualDesktop", default)]
    pub virtual_desktop: bool,
    #[serde(rename = "virtualDisplay", default)]
    pub virtual_display: bool,
}

fn on() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { max_fps: 120, bitrate: 15_000_000, capture_scale: 1.0, send_audio: true, virtual_desktop: false, virtual_display: false }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        std::fs::read(path)
            .ok()
            .and_then(|d| serde_json::from_slice::<Settings>(&d).ok())
            .filter(|s| PRESETS.contains(&s.bitrate) && FPS_CHOICES.contains(&s.max_fps) && SCALE_CHOICES.contains(&s.capture_scale))
            .unwrap_or_default()
    }

    /// Through a temporary file, so a crash mid-write leaves the old settings, not a broken file.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::identity::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// The stream's rate: the limit, the fastest device (60 when none says), never above 120.
    pub fn fps(&self, fastest_device: Option<i64>) -> i64 {
        self.max_fps.min(fastest_device.unwrap_or(60)).clamp(24, 120)
    }

    /// The encoder's bitrate at `fps`: the preset is per 60 fps.
    pub fn bitrate_at(&self, fps: i64) -> i64 {
        self.bitrate * fps / 60
    }

    pub fn retina(&self) -> bool {
        self.capture_scale >= 1.5
    }
}

/// `StreamSettings`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StreamSettings {
    #[serde(rename = "maxFPS")]
    pub max_fps: i64,
    pub bitrate: i64,
    #[serde(rename = "captureScale")]
    pub capture_scale: f64,
    #[serde(rename = "prioritizeSpeed")]
    pub prioritize_speed: bool,
    #[serde(rename = "virtualDisplay")]
    pub virtual_display: bool,
    /// Send Audio; nil from a host without sound.
    #[serde(rename = "sendAudio", skip_serializing_if = "Option::is_none")]
    pub send_audio: Option<bool>,
    /// The Virtual Desktop; nil from a host that cannot make one.
    #[serde(rename = "virtualDesktop", skip_serializing_if = "Option::is_none")]
    pub virtual_desktop: Option<bool>,
}

/// `VirtualDesktopState`: whether it shows now, and its size ("1376x1032@2") and rate.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct VirtualDesktopState {
    pub available: bool,
    pub shown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hz: Option<i64>,
}

/// `RunningStream`.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunningStream {
    pub width: i64,
    pub height: i64,
    pub fps: i64,
    pub mbps: i64,
    pub on_virtual_display: bool,
}

/// `HostSettingsState` (kind 16); nil fields left out.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostSettingsState {
    pub settings: StreamSettings,
    pub persistent: bool,
    pub virtual_display_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_display_note: Option<String>,
    pub software_encoder: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<RunningStream>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answering: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_desktop_state: Option<VirtualDesktopState>,
    /// This connection's key is paired (the server sets it per connection).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_paired: Option<bool>,
}

/// `HostSettingsChange` (kind 17): only the fields one control changed, and a token.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct HostSettingsChange {
    pub token: Option<i64>,
    #[serde(rename = "maxFPS")]
    pub max_fps: Option<i64>,
    pub bitrate: Option<i64>,
    #[serde(rename = "captureScale")]
    pub capture_scale: Option<f64>,
    #[serde(rename = "prioritizeSpeed")]
    pub prioritize_speed: Option<bool>,
    #[serde(rename = "virtualDisplay")]
    pub virtual_display: Option<bool>,
    #[serde(rename = "directWireless")]
    pub direct_wireless: Option<bool>,
    #[serde(rename = "sendAudio")]
    pub send_audio: Option<bool>,
    #[serde(rename = "virtualDesktop")]
    pub virtual_desktop: Option<bool>,
    #[serde(rename = "virtualDesktopApps")]
    pub virtual_desktop_apps: Option<bool>,
}

/// Applies what a device may set; returns the new settings and what was refused, in words for
/// the log.
pub fn accept(current: Settings, c: &HostSettingsChange) -> (Settings, Vec<String>) {
    let mut s = current;
    let mut refused = Vec::new();
    if let Some(v) = c.max_fps {
        if FPS_CHOICES.contains(&v) { s.max_fps = v } else { refused.push(format!("frame rate limit {v}")) }
    }
    if let Some(v) = c.bitrate {
        if PRESETS.contains(&v) { s.bitrate = v } else { refused.push(format!("bitrate {v}")) }
    }
    if let Some(v) = c.capture_scale {
        if SCALE_CHOICES.contains(&v) { s.capture_scale = v } else { refused.push(format!("capture scale {v}")) }
    }
    if c.prioritize_speed == Some(false) {
        refused.push("prioritize speed off (this host always encodes for the lowest latency)".into());
    }
    // Refused by the server while it cannot stage a window.
    if let Some(v) = c.virtual_display {
        s.virtual_display = v;
    }
    if let Some(v) = c.send_audio {
        s.send_audio = v;
    }
    if c.direct_wireless.is_some() {
        refused.push("direct wireless (not on this host)".into());
    }
    // Only from a paired session: the server refuses it from any other.
    if let Some(v) = c.virtual_desktop {
        s.virtual_desktop = v;
    }
    if c.virtual_desktop_apps.is_some() {
        refused.push("open apps on the Virtual Desktop (not on this host)".into());
    }
    (s, refused)
}

/// The state a device is sent.
/// `sound`: this host sends sound (audio.rs found its encoder).
/// `virtual_desktop`: this host can make the Virtual Desktop, and how it is now; None: it cannot.
/// `virtual_display`: this host can stage a window now, or why not.
pub fn state(s: &Settings, software: bool, sound: bool, stream: Option<RunningStream>, answering: Option<i64>, virtual_desktop: Option<VirtualDesktopState>, virtual_display: Result<(), String>) -> HostSettingsState {
    HostSettingsState {
        settings: StreamSettings {
            max_fps: s.max_fps,
            bitrate: s.bitrate,
            capture_scale: s.capture_scale,
            prioritize_speed: true,
            virtual_display: s.virtual_display,
            send_audio: sound.then_some(s.send_audio),
            virtual_desktop: virtual_desktop.is_some().then_some(s.virtual_desktop),
        },
        persistent: true,
        virtual_display_available: virtual_display.is_ok(),
        virtual_display_note: virtual_display.err(),
        software_encoder: software,
        stream,
        answering,
        virtual_desktop_state: virtual_desktop,
        session_paired: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "Needs GNOME's own screen-cast API and the sill-linux GNOME Shell extension.";

    #[test]
    fn state_json_is_sills() {
        let s = Settings::default();
        let st = state(&s, false, true, Some(RunningStream { width: 1920, height: 1080, fps: 60, mbps: 15, on_virtual_display: false }), Some(3), None, Err(NOTE.into()));
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "settings": {"maxFPS": 120, "bitrate": 15000000, "captureScale": 1.0, "prioritizeSpeed": true, "virtualDisplay": false, "sendAudio": true},
                "persistent": true,
                "virtualDisplayAvailable": false,
                "virtualDisplayNote": NOTE,
                "softwareEncoder": false,
                "stream": {"width": 1920, "height": 1080, "fps": 60, "mbps": 15, "onVirtualDisplay": false},
                "answering": 3
            })
        );
        let bare = serde_json::to_value(state(&s, true, false, None, None, None, Ok(()))).unwrap();
        assert_eq!((&bare["virtualDisplayAvailable"], bare.get("virtualDisplayNote")), (&true.into(), None));
        assert!(bare.get("stream").is_none() && bare.get("answering").is_none());
        assert!(bare["settings"].get("sendAudio").is_none(), "a host without sound says nil");
        assert!(bare["settings"].get("virtualDesktop").is_none() && bare.get("virtualDesktopState").is_none());
        let vd = VirtualDesktopState { available: true, shown: true, size: Some("1376x1032@2".into()), hz: Some(120) };
        let v = serde_json::to_value(state(&s, false, true, None, None, Some(vd), Ok(()))).unwrap();
        assert_eq!(v["settings"]["virtualDesktop"], false);
        assert_eq!(v["virtualDesktopState"], serde_json::json!({"available": true, "shown": true, "size": "1376x1032@2", "hz": 120}));
    }

    #[test]
    fn changes_follow_sills_rules() {
        let c: HostSettingsChange = serde_json::from_str(r#"{"token":7,"bitrate":40000000,"captureScale":2}"#).unwrap();
        let (s, refused) = accept(Settings::default(), &c);
        assert_eq!((s.bitrate, s.capture_scale, refused.len()), (40_000_000, 2.0, 0));
        assert_eq!(c.token, Some(7));

        let c: HostSettingsChange = serde_json::from_str(r#"{"token":8,"bitrate":200000000,"maxFPS":90,"captureScale":1.5}"#).unwrap();
        let (s, refused) = accept(Settings::default(), &c);
        assert_eq!(s, Settings::default());
        assert_eq!(refused.len(), 3);

        let c: HostSettingsChange = serde_json::from_str(r#"{"token":9,"prioritizeSpeed":false,"virtualDisplay":true,"directWireless":true}"#).unwrap();
        let (s, refused) = accept(Settings::default(), &c);
        assert!(s.virtual_display);
        assert_eq!(refused.len(), 2);
        let c: HostSettingsChange = serde_json::from_str(r#"{"token":10,"prioritizeSpeed":true,"virtualDisplay":false}"#).unwrap();
        assert!(accept(Settings::default(), &c).1.is_empty());
        let c: HostSettingsChange = serde_json::from_str(r#"{"token":11,"sendAudio":false}"#).unwrap();
        assert_eq!(accept(Settings::default(), &c), (Settings { send_audio: false, ..Settings::default() }, vec![]));
        let c: HostSettingsChange = serde_json::from_str(r#"{"token":12,"virtualDesktop":true,"virtualDesktopApps":true}"#).unwrap();
        let (s, refused) = accept(Settings::default(), &c);
        assert!(s.virtual_desktop);
        assert_eq!(refused.len(), 1);
    }

    #[test]
    fn rate_and_bitrate() {
        let s = Settings::default();
        assert_eq!(s.fps(None), 60);
        assert_eq!(s.fps(Some(120)), 120);
        assert_eq!(Settings { max_fps: 60, ..s }.fps(Some(120)), 60);
        assert_eq!(s.bitrate_at(120), 30_000_000);
        assert_eq!(s.bitrate_at(60), 15_000_000);
    }

    #[test]
    fn saved_and_loaded() {
        let dir = std::env::temp_dir().join(format!("sill-settings-{}", uuid::Uuid::new_v4()));
        let p = dir.join("settings.json");
        let s = Settings { max_fps: 60, bitrate: 40_000_000, capture_scale: 2.0, send_audio: false, virtual_desktop: true, virtual_display: true };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        std::fs::write(&p, br#"{"maxFPS":60,"bitrate":40000000,"captureScale":2}"#).unwrap();
        assert!(Settings::load(&p).send_audio, "settings saved before sound: on");
        assert!(!Settings::load(&p).virtual_display, "saved before the Virtual Display: off");
        std::fs::write(&p, br#"{"maxFPS":99,"bitrate":1,"captureScale":3}"#).unwrap();
        assert_eq!(Settings::load(&p), Settings::default(), "out-of-range values fall back");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
