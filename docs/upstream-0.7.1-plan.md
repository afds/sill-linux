# Catching up with Sill 0.7.1

Written 2026-12-19. Sill moved from the pinned `bf69067f` (0.6.2, 2026-11-12) to `43765e50` (main
after 0.7.1, 2026-12-15; about 790 commits, about 30 of them in `Sources/StreamProtocol`). The wire
is still `sill/1`; every addition is an optional field, a new kind or a new input case that a device
sends only to a host that says it takes it (Sill's docs/COMPATIBILITY.md), so a 0.7.1 device works
with sill-linux 0.1.11 as it is. Nothing here is required.

## Where it stands (2026-12-22, sill-linux 0.1.12)

Steps 1 and 2 are done and released in 0.1.12, with the Virtual Display (Sill's per-window stage)
added on top of step 2. Steps 3 to 5 are not started; files (step 3) is the next one.

- Step 1: the recording notice, and `--lock-when-left 5|30` (a flag, not a saved setting).
- Step 2: the Virtual Desktop, as planned, except that apps opened from the Apps list do not open on
  it (`virtualDesktopApps` is refused). Its lifetime is the keep-streaming wait.
- Virtual Display (not in the plan; design and plan in `docs/superpowers/`): with the switch on, a
  streamed window moves onto a virtual monitor of its own at its Aa size, follows Aa and turns, and
  goes back where it was. Needs the GNOME Shell extension at version 10.
- Monitors left the window list: the Desktop button steps through them (Sill 0.7's stops).
- Around both kinds of virtual monitor:
  - Mutter makes it at scale 1; the host sets 2 where Mutter offers it, and grows a small stage to
    the 800×480 points Mutter needs for that.
  - Input on it is in points (Mutter 50's virtual streams), scaled from the picture's pixels.
  - Mutter names it "MetaVendor" with a new serial each time, so GNOME never remembers it. The host
    keeps where it was last left (`~/.local/state/sill-linux/virtual-monitor.json`) and lays it out
    there, else right of the real monitors. It keeps their own settings (HDR, RGB range).
  - The extension drops Ubuntu Dock from it, and Desktop Icons' windows leave the window list.
  - The host's pointer shows on the Virtual Desktop, judged against the monitor as it is now.
  - A stream that fails to start (a virtual monitor going meanwhile) is made again, not the end
    of the host.
- A whole-branch review's 14 findings are fixed, one commit each (994b439 to 22f3d46).

Still open (known, small):

- A virtual monitor kept left of the real ones shifts them by its width each time it is made or
  remade (GNOME wants the layout to start at 0,0).
- If the scale 2 is refused anyway, the picture's Standard size stays at half (input is right).
- Staging and its cancel have no automated test (they need GNOME); checked live only in part.
- The pin is still `bf69067f` (step 5).

## Nothing to do here

- Device only: Touch Mode, Follow the Pointer, Hold, Then Drag, Hold to Lock Modifiers, the iPhone's
  arrow keys, Larger Picture, the tour and What's New.
- Mac only: Update Now and automatic updates, nightlies, the Removable Volumes permission, the
  support page, tip links.
- Already here: CR and CRLF typed as Return (`src/input.rs`, Sill's #436); both ISO keys in the
  HID table (0x32 → `KEY_BACKSLASH`, 0x64 → `KEY_102ND`).

## Left out on purpose

- ISO keys' `keyRepeat` 2 (`ISOKeys.swift`): a device then sends ⌥ with an ISO key as a key, which
  reaches GNOME as Alt with it. On a Spanish layout the backslash is AltGr with that key, so it would
  stop typing. At 1 the device leaves ⌥ with them to iPadOS's text system, which types the character
  as text; that works here. Stay at 1.
- Pinch and rotate to the app (`InputEvent.magnify`, `.rotate`, `WindowList.pinch`): neither Mutter's
  RemoteDesktop nor libei injects touchpad gestures (not checked against libei's latest release).
  Without `pinch` the device zooms the picture.
- The Pencil as a pen (kind 45, `Pen.swift`, `WindowList.pencil`): no Mutter or portal API to
  inject a tablet tool that we know of. Without `pencil` the Pencil stays kind 8, the mouse.
- Cursor kind (kind 50, a standard cursor or an app's own): only decides whether a hovering
  Pencil's pointer shows; a device without it takes every cursor as standard.
- Darken this Mac's screen: an overlay on GNOME's stage would be recorded too.
- The streamed app's menus on the device (kinds 24, 25, 27; older than 0.7, never built here):
  tried over AT-SPI and skipped for now; findings and a proposal in `docs/menus.md`.

## Step 1: small and useful (done, 0.1.12)

1. Recording notice (#284; Sill's docs/recording-plan.md): `recordings: 1` in every window list,
   and a notification (`notify.rs`) while a device's kind 12 says `recording: true`. Display only.
2. Lock when the last device leaves: wait 5 or 30 s (30 by default) after the last device
   disconnects, then `org.gnome.ScreenSaver.Lock` (or `loginctl lock-session`); a device back in
   time cancels it. Off unless turned on (a flag and the saved settings). `server.rs` already counts
   the last device leaving.

## Step 2: the Virtual Desktop (done, 0.1.12)

A monitor of the device's own, after the real ones in the Desktop button's stops. Mutter's ScreenCast
`RecordVirtual` makes one at a given size, which fits better than the Mac's own route; it also
covers a machine with no monitor (Sill's "Make a display when this Mac has no screen").

- Wire: `WindowList.desktopVirtual` (the last stop), `Viewport.room` (the size, `ViewportRoom`, with
  its bounds refused whole), `virtualDesktop` and `virtualDesktopApps` in kinds 16 and 17,
  `VirtualDesktopWords.swift`.
- Behaviour: sized to the device's room at its refresh rate, follows it as it turns, gone 5 s (or
  30) after no device shows it, never the main monitor; an app opened from the Apps list while it
  shows opens there (on by default).
- Read first: Sill's docs/virtual-desktop-plan.md and `StreamCoordinator`'s handling of it.
- The largest step and the most useful.

## Step 3: files from the device (next)

Kinds 34 (`FileChunk`) and 49 (`FileTransfer`), `WindowList.files: 1` (takes files, never gives:
0.7 sends nothing to the device). Port `FilePolicy.swift` (782 lines: offers, acknowledgements,
limits, ledgers); files land in `~/Downloads/Sill`, never while the session is locked, and the
session is kept awake while they arrive. Only for a paired device, never on `--plain`. Read Sill's
docs/files-plan.md first.

## Step 4: clipboard images, if asked for

Generation 2 of kind 32 (`ClipboardImage.swift`, `ClipboardPolicy.swift`): images up to 8 MB (2 MB
away), the 12 MiB payload only for an image subscriber, a device that stalls on an image dropped
(#300). On top of `clipboard.rs`, with the extension's `St.Clipboard` setting and getting bytes by
MIME type, and a `--no-clipboard-images`.

## Step 5: the pin

Move it to `43765e50` (or the release then) with the first of these steps (SILL_REFERENCE.md,
"Moving the pin").
