# Virtual Display: a streamed window on a monitor of its own

2026-12-22. Sill's Virtual Display switch (kind 16's `virtualDisplay`), which sill-linux has always
reported as unavailable.

## Why

Aa sizes the streamed window on the user's real monitor. Two problems the user has hit:

1. The window jumps around and changes size on the desk while it streams.
2. GNOME keeps a window inside its monitor, so a size taller than the monitor (an iPad held
   upright, 1133 points against a 1080-pixel LG) is cut short and the window doesn't fill the iPad.

Sill's own reason for the feature (macOS stops repainting covered windows) does not apply:
GNOME's `RecordWindow` captures a covered window.

## Goals and non-goals

- Goal: with the switch on, a picked window leaves the user's screens while it streams, fills the
  device at its Aa size whatever the real monitors' sizes, and comes back where it was.
- Non-goal: Sill's envelope (a larger display reused across sizes so a turn doesn't blink), and its
  full-screen band.
- Anti-goal: losing the window. If anything fails, it streams as it does today.

## Approaches

- **A, picked:** stream a virtual monitor exactly the window's size, with the window filling it.
  Reuses the Virtual Desktop's monitor, input in points and Aa's restore; the app's menus and
  pop-ups show too. A size change makes the monitor again, a short blink.
- B: keep streaming the window with `RecordWindow` and park it on a virtual monitor kept alive by
  a second, hidden pipeline (Mutter removes a virtual monitor nobody reads). No blink, but twice the
  pipelines and the pop-ups lost.

## Design (A)

- **Switch:** `virtualDisplay` in the saved settings, off by default. A device turns it on or off
  from its Settings panel. Available (`virtualDisplayAvailable` true, no note) with GNOME's own
  screen-cast API and the extension running (it moves windows); otherwise unavailable with a note
  saying why. `RunningStream.onVirtualDisplay` is true while a window streams this way.
- **Size:** the window's Aa size: the device's panel ÷ its Aa scale, with Aa Off taken as 1.0 (the
  window is off the desk, so 1:1 points is right). Each side held to 200…4096 points. The monitor is
  made at twice that in pixels and set to scale 2, at the device's rate, as the Virtual Desktop.
- **Pick:** the host makes the monitor; once it appears and is scaled, the window's frame is
  recorded for restoring (unmaximized first if it was), and it is moved to the monitor's corner and
  sized to fill it. The stream is that monitor.
- **Size change** (Aa, a turn): the monitor is made again at the new size and the window moved
  onto it again.
- **Leaving** (another window, the Desktop, nothing, the last device gone after the keep-streaming
  wait): the window goes back through Aa's existing restore, before its monitor is removed.
- **Failure** (no monitor within 5 s, the move refused, the window gone): the window streams with
  `RecordWindow` as today, and the log says why.

## Left to the builder

How the capture side tells a staged window from a plain one, and how a size change reaches it
(the Virtual Desktop sends Start again for its stop); tests for the size rule and the switch's
availability; the README.
