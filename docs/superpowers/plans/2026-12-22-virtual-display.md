# Virtual Display Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** With the device's Virtual Display switch on, a picked window streams from a virtual monitor of its own, sized to its Aa size, and goes back where it was afterwards. Also: monitors leave the window list, since the Desktop button steps through them.

**Architecture:** The server decides when a window is staged and at what size (`VirtualSize::window`), as it does for the Virtual Desktop. The capture side's recorder makes a `RecordVirtual` stream at that size, moves the window onto the monitor with the extension, and records it with Aa's restore so it goes back. The pipeline treats a staged cast as a monitor stream (`cast.mode.is_some()`).

**Tech Stack:** Rust, zbus (Mutter's ScreenCast, DisplayConfig), GStreamer, the sill-linux GNOME Shell extension.

**Spec:** `docs/superpowers/specs/2026-12-22-virtual-display-design.md`

## Global Constraints

- `virtualDisplay` is saved in settings.json, **off by default**.
- Available only with GNOME's own screen-cast API **and** the extension running; otherwise `virtualDisplayAvailable: false` with a note saying why.
- Window size: the panel ÷ the Aa scale, **Aa Off taken as 1.0**, each side held to **200…4096 points**; the monitor at twice that in pixels, set to scale 2, at the Virtual Desktop's rate rule.
- Any failure streams the window with `RecordWindow` as today, with a log line saying why.
- Run `cargo test` and `cargo clippy --all-targets` after each task: no failures, no new warnings.

## Review Focus

- A window that is full screen when picked: staging refuses it, and it streams as today (the fallback, not a stuck empty monitor).
- The window closed while staged: the stream ends as a closed window does today, and nothing is restored.
- Switching straight from one staged window to another: the first goes back before its monitor goes; the second gets a monitor of its own.
- No viewport yet when a window is picked: not staged (`stage_size` None), streams as today.
- The switch turned off while a window is staged: the window is made again as a plain window stream and goes back.

---

### Task 1: Monitors leave the window list

**Files:**
- Modify: `src/capture.rs` (`watch_windows`, the `hosts` iterator and the `add_icon(&display_app(m), …)` call, about lines 1503–1525)
- Modify: `README.md` ("More than one monitor" bullet)

- [ ] **Step 1:** In `watch_windows`, stop chaining the monitors (`hosts`) into the windows handed to the server, and stop adding their icons. Keep `DISPLAYS`, `display_id`, `display()` and the stops: the Desktop button still records a monitor by its id. Drop `display_app` and `display_icon` if nothing else uses them.
- [ ] **Step 2:** README: the monitors are reached with the Desktop button (the app's 0.6.2 and later), no longer as entries beside the windows.
- [ ] **Step 3:** `cargo test`, `cargo clippy --all-targets`: pass, no new warnings.
- [ ] **Step 4:** Commit: "Monitors leave the window list: the Desktop button steps through them".

### Task 2: The Virtual Display switch

**Files:**
- Modify: `src/settings.rs` (`Settings`, `accept`, `state`, tests)
- Modify: `src/server.rs` (`State`, `settings_message`, `change_settings`, `describe_change`)

**Interfaces:**
- Produces: `Settings.virtual_display: bool` (serde `"virtualDisplay"`, `#[serde(default)]`); `Server::set_stage_available(&self, on: bool)`; `State.stage_available: bool`.
- `settings::state(…, virtual_display: Result<(), String>, …)`: `Ok(())` available, `Err(note)` unavailable with that note. Replaces the fixed "Linux has no virtual display" note.

- [ ] **Step 1: Failing tests** in `settings.rs`:
  - `changes_follow_sills_rules`: `{"virtualDisplay":true}` sets `virtual_display` with nothing refused (replaces today's "refused" case).
  - `state_json_is_sills`: with `Ok(())`, `"virtualDisplay": false, "virtualDisplayAvailable": true` and no `virtualDisplayNote`; with `Err("Needs the sill-linux GNOME Shell extension.")`, available false and that note.
  - `saved_and_loaded`: a file without `virtualDisplay` loads it as false.
- [ ] **Step 2:** Run `cargo test settings`: the new assertions fail.
- [ ] **Step 3:** Implement. Server: `stage_available` false until the capture side says; a change turning it on while unavailable is refused with the note (as the Virtual Desktop's); `describe_change` says "Virtual Display on/off"; `RunningStream.on_virtual_display` true while a staged window streams (Task 3's `staged`). Note while unavailable: "Needs GNOME's own screen-cast API and the sill-linux GNOME Shell extension."
- [ ] **Step 4:** `cargo test`: pass.
- [ ] **Step 5:** Commit: "Virtual Display: the switch, saved, available with the extension".

### Task 3: When and how big a window is staged

**Files:**
- Modify: `src/server.rs`

**Interfaces:**
- Consumes: Task 2's `virtual_display`, `stage_available`; `VirtualSize`, `virtual_made` from the Virtual Desktop.
- Produces:
  - `VirtualSize::window(viewport: &Viewport, max_fps: i64) -> VirtualSize`: panel ÷ (`scale` or 1.0), each side rounded and held to 200…4096, ×2 pixels; rate as `VirtualSize::of`.
  - `Server::stage_size(&self) -> Option<VirtualSize>`: Some while staged (switch on, available, a window streams, a viewport known, the window not marked failed); records `virtual_made`.
  - `Server::stage_failed(&self, mutter_id: u64)`: marks that window failed until the next pick, and sends `Control::Start(Source::Window(mutter_id))` so it is recorded again as a plain window.
  - `fn staged(st: &State) -> bool`.

- [ ] **Step 1: Failing tests:**
  - `window_stage_sizes`: panel 1133×744 at scale 0.75 → 1511×992 points; scale None → 1133×744; panel 100×5000 at 1.0 → 200×4096; pixels are twice the points.
  - `a_staged_window_follows_aa`: switch on and available, a window picked: `stage_size()` is Some, no `Control::Fit` is sent; a viewport at another Aa scale sends `Control::Start(Source::Window(m))` again, the same one does not; after `stage_failed(m)`, `stage_size()` is None and a Start for `m` was sent; a new pick of `m` clears it.
  - `staging_needs_the_switch`: switch off → `stage_size()` None and Aa sends `Fit` as today.
- [ ] **Step 2:** `cargo test server`: they fail.
- [ ] **Step 3:** Implement. `fit_control` returns None while staged. The viewport handler sends Start again when `staged` and `virtual_made` differs from `VirtualSize::window` (as it does for the Virtual Desktop). Turning the switch off while staged sends Start for the window (it is recorded as a plain window and Aa's Fit applies again).
- [ ] **Step 4:** `cargo test`: pass.
- [ ] **Step 5:** Commit: "Virtual Display: the server stages a window at its Aa size".

### Task 4: The capture side stages the window

**Files:**
- Modify: `src/capture.rs` (`run`, `run_pipeline`, `recorder`, `scale_virtual`, `with_extension`)

**Interfaces:**
- Consumes: `Server::stage_size`, `stage_failed`, `set_stage_available`; `crate::restore::fitted`; `shell::Client::{frame_state, set_maximized, move_resize}`.
- Produces: `async fn scale_virtual(conn, m: VirtualSize) -> Option<(i32, i32)>`: the monitor's origin once it is at scale 2 (None after 5 s).

- [ ] **Step 1:** Recorder, `RecReq::Record(Source::Window(id))` for a window (not a display): if `server.stage_size()` is Some, record `Source::Virtual` with that mode and stream size in points, as the Virtual Desktop does, and skip `Activate`/`FRAME_INSETS`. After the reply and the old session's stop: `scale_virtual` → origin; unmaximize if maximized; `move_resize(id, x, y, w/2, h/2)`; insert `restore::fitted(…)` into `fitted` so leaving restores it. Refuse a full-screen window. Any failure: log "Virtual Display: window {id} streams as it is ({why})." and `server.stage_failed(id)`.
- [ ] **Step 2:** Pipeline: a cast with `mode` is a monitor stream: `window` false in `run_pipeline` (no crop, no FRAME_INSETS), and `logical = cast.size` in `run`. The Start guard switches when `s != source || cast.mode.is_some()` (covers both the Virtual Desktop and a staged window; replaces today's `VIRTUAL_DESKTOP` test).
- [ ] **Step 3:** `with_extension` calls `server.set_stage_available(true)` once the extension answers.
- [ ] **Step 4:** `cargo test`, `cargo clippy --all-targets`: pass.
- [ ] **Step 5: Live check** on the user's service (rebuild release, restart): turn Virtual Display on in the app, pick a window: it leaves the desk and fills the iPad held upright; change Aa: it resizes; pick the Desktop: the window is back where it was. Each Review Focus line checked by hand on the iPad, and the host log read for each.
- [ ] **Step 6:** README: the Virtual Display bullet and the "Not supported" line. Commit: "Virtual Display: a streamed window on a monitor of its own".
