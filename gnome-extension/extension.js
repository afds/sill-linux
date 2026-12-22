// The window list for the sill-linux host, on the session bus.
//
// org.sill_linux.Shell at /org/sill_linux/Shell. A thin layer: it reads GNOME's state and does
// plain actions; sill-linux decides (GNOME on Wayland loads an extension's code once per login, so
// a change here costs a log-out, while sill-linux restarts in a second).
// Only the owner of org.sill_linux.Host (the sill-linux host) is answered: GNOME lets few programs
// take screenshots or read the clipboard, and this would let any of the user's programs do both.
//   Version() -> u                this interface's version (10)
//   ListWindows() -> a(tsssiibb)  every window: Mutter's window id (what
//                                 org.gnome.Mutter.ScreenCast RecordWindow takes), title, app name,
//                                 app id (.desktop id, or WM class), frame width and height (logical
//                                 pixels), minimized, and listed (normal, not skipping the taskbar);
//                                 in stacking order, bottom first
//   WindowsChanged                a window came, went, was retitled, resized, minimized or
//                                 unminimized (coalesced, 250 ms)
//   Geometry(t id) -> (iiiiii)    where the frame sits in the window's buffer (what a window's
//                                 screen cast shows): left, top, right and bottom insets (the
//                                 shadow), and the buffer's width and height, logical pixels;
//                                 all 0 for no such window
//   FrameState(t id) -> (iiiibbb) the frame (x, y, w, h), maximized, full screen, and whether the
//                                 window exists
//   WindowPid(t id) -> u          the window's process (0: none known), whose sound streams with it
//   MoveResize(t id, i x, i y, i w, i h) -> b   kept inside the work area of its own monitor; onto
//                                 or off a virtual monitor (from 10), the one at x, y, moved there
//                                 first
//   SetMaximized(t id, b on) -> b
//   Thumbnail(t id, u maxSize) -> s   a PNG of the window's frame, at most maxSize on its longer
//                                 side, in $XDG_RUNTIME_DIR/sill-linux/ (0700); "" when it has none
//   MonitorThumbnail(s connector, u maxSize) -> s   a PNG of a whole monitor (its windows as
//                                 shown, no pointer), at most maxSize on its longer side, there too
//   Activate(t id) -> b           unminimize, raise and focus
//   Close(t id) -> b, Minimize(t id) -> b, ToggleFullscreen(t id) -> b
//   ListApps() -> a(ss)           installed apps shown in the app grid: .desktop id, name
//   AppIcon(s app, u size) -> s   a PNG of the app's icon, size×size; "" when it has none
//   AppRunning(s app) -> b, ActivateApp(s app) -> b, LaunchApp(s app) -> b
//   PointerOver(t id) -> (iiiiiib) the pointer (x, y, logical pixels) and that window's frame
//                                 (x, y, w, h), and whether the window is on screen (false for id
//                                 0, a minimized window or none)
//   CursorShape() -> (iiiisi)     the pointer's image: hotspot x, y and size w, h in the sprite's
//                                 pixels, a PNG of it (path; "" when there is none), and the cursor
//                                 size set in GNOME (cursor-size)
//   CursorChanged                 the pointer's image changed
//   ClipboardTypes() -> as        the clipboard's MIME types (read without its contents)
//   ClipboardText() -> s          its text ("" for none)
//   SetClipboard(s text) -> b     the clipboard's text
//   ClipboardChanged              the clipboard has new contents
//   OverviewState() -> s          "hidden", "windows" (Activities) or "apps" (the app grid)
//   SetOverview(s state) -> b     one of those three
//   SwitchWorkspace(i delta) -> i the workspace that many to the right (negative: left), its index;
//                                 -1 when there is none
//   MinimizeWorkspace() -> at     minimizes the active workspace's listed windows; their ids
//   Unminimize(at ids) -> b
//   ShowPairing(s title, s code, s modules, u width, u seconds) -> b   a pairing window in the
//                                 middle of the primary monitor, above windows and without taking
//                                 the keyboard: the title, a QR code (modules: width×width of '1'
//                                 dark and '0' light, row by row), the code, the time left, Cancel
//   ClosePairing()                closes it
//   PairingCancelled              its Cancel was clicked (it closes too)
//
// Mutter's own screen-cast API already lets any unsandboxed process of this user record a window;
// this adds titles and a window list, which GNOME keeps from ordinary apps. Sandboxed (Flatpak)
// apps cannot reach this name unless allowed to.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Mtk from 'gi://Mtk';
import Shell from 'gi://Shell';
import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GdkPixbuf from 'gi://GdkPixbuf';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const BUS_NAME = 'org.sill_linux.Shell';
const PATH = '/org/sill_linux/Shell';
const XML = `
<node>
  <interface name="org.sill_linux.Shell">
    <method name="Version"><arg type="u" direction="out" name="version"/></method>
    <method name="ListWindows"><arg type="a(tsssiibb)" direction="out" name="windows"/></method>
    <method name="Thumbnail">
      <arg type="t" direction="in" name="id"/><arg type="u" direction="in" name="maxSize"/>
      <arg type="s" direction="out" name="path"/>
    </method>
    <method name="Geometry">
      <arg type="t" direction="in" name="id"/><arg type="(iiiiii)" direction="out" name="geometry"/>
    </method>
    <method name="WindowPid">
      <arg type="t" direction="in" name="id"/><arg type="u" direction="out" name="pid"/>
    </method>
    <method name="FrameState">
      <arg type="t" direction="in" name="id"/><arg type="(iiiibbb)" direction="out" name="frame"/>
    </method>
    <method name="MoveResize">
      <arg type="t" direction="in" name="id"/><arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/><arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/><arg type="b" direction="out" name="ok"/>
    </method>
    <method name="SetMaximized">
      <arg type="t" direction="in" name="id"/><arg type="b" direction="in" name="on"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="ListApps"><arg type="a(ss)" direction="out" name="apps"/></method>
    <method name="AppIcon">
      <arg type="s" direction="in" name="app"/><arg type="u" direction="in" name="size"/>
      <arg type="s" direction="out" name="path"/>
    </method>
    <method name="AppRunning"><arg type="s" direction="in" name="app"/><arg type="b" direction="out" name="ok"/></method>
    <method name="ActivateApp"><arg type="s" direction="in" name="app"/><arg type="b" direction="out" name="ok"/></method>
    <method name="LaunchApp"><arg type="s" direction="in" name="app"/><arg type="b" direction="out" name="ok"/></method>
    <method name="PointerOver">
      <arg type="t" direction="in" name="id"/><arg type="(iiiiiib)" direction="out" name="pointer"/>
    </method>
    <method name="Activate"><arg type="t" direction="in" name="id"/><arg type="b" direction="out" name="ok"/></method>
    <method name="Close"><arg type="t" direction="in" name="id"/><arg type="b" direction="out" name="ok"/></method>
    <method name="Minimize"><arg type="t" direction="in" name="id"/><arg type="b" direction="out" name="ok"/></method>
    <method name="ToggleFullscreen"><arg type="t" direction="in" name="id"/><arg type="b" direction="out" name="ok"/></method>
    <method name="ClipboardTypes"><arg type="as" direction="out" name="types"/></method>
    <method name="ClipboardText"><arg type="s" direction="out" name="text"/></method>
    <method name="SetClipboard"><arg type="s" direction="in" name="text"/><arg type="b" direction="out" name="ok"/></method>
    <method name="CursorShape"><arg type="(iiiisi)" direction="out" name="shape"/></method>
    <method name="OverviewState"><arg type="s" direction="out" name="state"/></method>
    <method name="SetOverview"><arg type="s" direction="in" name="state"/><arg type="b" direction="out" name="ok"/></method>
    <method name="SwitchWorkspace"><arg type="i" direction="in" name="delta"/><arg type="i" direction="out" name="index"/></method>
    <method name="MinimizeWorkspace"><arg type="at" direction="out" name="ids"/></method>
    <method name="Unminimize"><arg type="at" direction="in" name="ids"/><arg type="b" direction="out" name="ok"/></method>
    <method name="MonitorThumbnail"><arg type="s" direction="in" name="connector"/><arg type="u" direction="in" name="maxSize"/><arg type="s" direction="out" name="path"/></method>
    <method name="ShowPairing"><arg type="s" direction="in" name="title"/><arg type="s" direction="in" name="code"/><arg type="s" direction="in" name="modules"/><arg type="u" direction="in" name="width"/><arg type="u" direction="in" name="seconds"/><arg type="b" direction="out" name="ok"/></method>
    <method name="ClosePairing"/>
    <signal name="PairingCancelled"/>
    <signal name="CursorChanged"/>
    <signal name="ClipboardChanged"/>
    <signal name="WindowsChanged"/>
  </interface>
</node>`;

const VERSION = 10;
const HOST_NAME = 'org.sill_linux.Host';

// Whether every surface of a window actor has a texture. Mutter 50's get_image crashes GNOME Shell
// on a surface without one (a window still being made, or the single-pixel buffer a video player
// or a browser puts behind its video), so such a window gets no new thumbnail.
function allTextured(actor) {
    const content = actor.get_content();
    if (content instanceof Meta.ShapedTexture && !content.get_texture())
        return false;
    return actor.get_children().every(allTextured);
}

// Desktop Icons (ding) draws the desktop in a window per monitor, marked customJS_ding: not one to stream.
function listed(w) {
    return w.get_window_type() === Meta.WindowType.NORMAL && !w.is_skip_taskbar() && !w.customJS_ding;
}

function windows() {
    return global.display.sort_windows_by_stacking(global.display.list_all_windows());
}

function byId(id) {
    return global.display.list_all_windows().find(w => w.get_id() === id) ?? null;
}

// Whether a monitor is one Mutter made for a screen cast (a Virtual Desktop or a Virtual Display).
function virtualMonitor(index) {
    const manager = global.backend.get_monitor_manager();
    for (let i = 0; i < 8; i++) {
        if (manager.get_monitor_for_connector(`Meta-${i}`) === index)
            return true;
    }
    return false;
}

// Ubuntu Dock and Dash to Dock, with "show on all monitors", put a dock on the virtual monitor too,
// where it takes room from the streamed window. Drop that one dock once it has been built.
// Those waiting (removed on disable, as a main-loop source must be).
const dockIdles = new Set();

function dropVirtualDock(actor) {
    if (actor.name !== 'dashtodockContainer')
        return;
    const idle = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
        dockIdles.delete(idle);
        try {
            if (!actor.isMain && actor.get_parent() && virtualMonitor(actor.monitorIndex))
                actor.destroy();
        } catch (_e) {
            // The dock was rebuilt (and this one disposed) before the idle ran.
        }
        return GLib.SOURCE_REMOVE;
    });
    dockIdles.add(idle);
}

class Service {
    constructor() {
        this._tracker = Shell.WindowTracker.get_default();
        this._dir = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'sill-linux']);
        GLib.mkdir_with_parents(this._dir, 0o700);
        this._pending = 0;
        this._signals = [];
        this._windowSignals = new Map();
    }

    Version() {
        return VERSION;
    }

    ListWindows() {
        return windows().map(w => {
            const app = this._tracker.get_window_app(w);
            const r = w.get_frame_rect();
            return [
                w.get_id(),
                w.get_title() ?? '',
                app?.get_name() ?? w.get_wm_class() ?? '',
                app?.get_id() ?? w.get_wm_class() ?? '',
                r.width,
                r.height,
                w.minimized,
                listed(w),
            ];
        });
    }

    WindowPid(id) {
        return Math.max(0, byId(id)?.get_pid() ?? 0);
    }

    FrameState(id) {
        const w = byId(id);
        if (!w)
            return [0, 0, 0, 0, false, false, false];
        const f = w.get_frame_rect();
        return [f.x, f.y, f.width, f.height, w.is_maximized(), w.is_fullscreen(), true];
    }

    MoveResize(id, x, y, width, height) {
        const w = byId(id);
        if (!w || width < 1 || height < 1)
            return false;
        // Inside the work area of the monitor it is moved to (one that does not fit there, taller
        // than the space under the top bar, say, is moved by GNOME to a monitor where it does); onto
        // that monitor first, as a size is held to the monitor a window is on.
        // The monitor that holds x, y; none (a corner off screen, or between monitors): its own
        // (get_monitor_index_for_rect would answer the primary one then).
        // Only onto or off a virtual monitor (Virtual Display's staging and its way back): an Aa fit
        // whose corner pokes onto the next monitor stays on its own.
        let monitor = w.get_monitor();
        for (let i = 0; i < global.display.get_n_monitors(); i++) {
            const g = global.display.get_monitor_geometry(i);
            if (x >= g.x && x < g.x + g.width && y >= g.y && y < g.y + g.height) {
                if (virtualMonitor(i) || virtualMonitor(monitor))
                    monitor = i;
                break;
            }
        }
        if (monitor !== w.get_monitor())
            w.move_to_monitor(monitor);
        // A virtual monitor (ours) whole: a dock may sit there a moment until dropVirtualDock runs.
        const a = virtualMonitor(monitor) ? global.display.get_monitor_geometry(monitor) : w.get_work_area_for_monitor(monitor);
        width = Math.min(width, a.width);
        height = Math.min(height, a.height);
        x = Math.max(a.x, Math.min(x, a.x + a.width - width));
        y = Math.max(a.y, Math.min(y, a.y + a.height - height));
        w.move_resize_frame(false, x, y, width, height);
        return true;
    }

    SetMaximized(id, on) {
        const w = byId(id);
        if (!w)
            return false;
        if (on)
            w.maximize();
        else
            w.unmaximize();
        return true;
    }

    Geometry(id) {
        const w = byId(id);
        if (!w)
            return [0, 0, 0, 0, 0, 0];
        const f = w.get_frame_rect(), b = w.get_buffer_rect();
        return [f.x - b.x, f.y - b.y, b.x + b.width - (f.x + f.width), b.y + b.height - (f.y + f.height), b.width, b.height];
    }

    Thumbnail(id, maxSize) {
        const w = byId(id);
        const actor = w?.get_compositor_private();
        if (!actor || !allTextured(actor))
            return '';
        try {
            // The frame alone, without the shadow around it.
            const f = w.get_frame_rect(), b = w.get_buffer_rect();
            const clip = new Mtk.Rectangle({x: f.x - b.x, y: f.y - b.y, width: f.width, height: f.height});
            const src = actor.get_image(clip) ?? actor.get_image(null);
            if (!src)
                return '';
            const sw = src.getWidth(), sh = src.getHeight();
            const s = Math.min(1, maxSize / Math.max(sw, sh, 1));
            const dw = Math.max(1, Math.round(sw * s)), dh = Math.max(1, Math.round(sh * s));
            const dst = new Cairo.ImageSurface(Cairo.Format.ARGB32, dw, dh);
            const cr = new Cairo.Context(dst);
            cr.scale(dw / sw, dh / sh);
            cr.setSourceSurface(src, 0, 0);
            cr.paint();
            cr.$dispose();
            const path = GLib.build_filenamev([this._dir, `thumb-${id}.png`]);
            dst.writeToPNG(path);
            return path;
        } catch (e) {
            logError(e, 'sill-linux: thumbnail');
            return '';
        }
    }

    MonitorThumbnailAsync([connector, maxSize], invocation) {
        const reply = path => invocation.return_value(new GLib.Variant('(s)', [path]));
        const index = global.backend.get_monitor_manager().get_monitor_for_connector(connector);
        const m = index >= 0 ? Main.layoutManager.monitors[index] : null;
        if (!m || maxSize < 1)
            return reply('');
        // Never larger than the monitor, nor than a thumbnail needs.
        const box = Math.min(maxSize, 1024, Math.max(m.width, m.height));
        const full = Gio.File.new_for_path(GLib.build_filenamev([this._dir, `monitor-${index}-full.png`]));
        const path = GLib.build_filenamev([this._dir, `monitor-${index}.png`]);
        const fail = e => {
            logError(e, 'sill-linux: monitor thumbnail');
            try {
                full.delete(null);
            } catch (_) {}
            reply('');
        };
        let stream;
        try {
            stream = full.replace(null, false, Gio.FileCreateFlags.PRIVATE, null);
            new Shell.Screenshot().screenshot_area(m.x, m.y, m.width, m.height, stream, (shot, res) => {
                let input;
                try {
                    try {
                        shot.screenshot_area_finish(res);
                    } finally {
                        stream.close(null);
                    }
                    // Decoded off the main thread; the screenshot itself still costs it ~120 ms at 4K.
                    input = full.read(null);
                    GdkPixbuf.Pixbuf.new_from_stream_at_scale_async(input, box, box, true, null, (_, res2) => {
                        try {
                            GdkPixbuf.Pixbuf.new_from_stream_finish(res2).savev(path, 'png', [], []);
                            input.close(null);
                            full.delete(null);
                            reply(path);
                        } catch (e) {
                            input.close(null);
                            fail(e);
                        }
                    });
                } catch (e) {
                    input?.close(null);
                    fail(e);
                }
            });
        } catch (e) {
            stream?.close(null);
            fail(e);
        }
    }

    ListApps() {
        return Shell.AppSystem.get_default().get_installed()
            .filter(a => a.should_show())
            .map(a => [a.get_id() ?? '', a.get_name() ?? ''])
            .filter(([id, name]) => id && name)
            .sort((a, b) => a[1].localeCompare(b[1]));
    }

    AppIcon(appId, size) {
        try {
            const app = Shell.AppSystem.get_default().lookup_app(appId);
            const icon = app?.get_app_info()?.get_icon();
            if (!icon)
                return '';
            // One theme for every icon: a new St.IconTheme reads the themes again, 30 ms an icon on
            // the Shell's main thread (seconds of lag at a host's start), 5 ms with this one.
            this._iconTheme ??= new St.IconTheme();
            const info = this._iconTheme.lookup_by_gicon(icon, size, St.IconLookupFlags.FORCE_SIZE);
            const file = info?.get_filename();
            if (!file)
                return '';
            const pixbuf = GdkPixbuf.Pixbuf.new_from_file_at_size(file, size, size);
            const path = GLib.build_filenamev([this._dir, `icon-${GLib.compute_checksum_for_string(GLib.ChecksumType.MD5, appId, -1)}.png`]);
            pixbuf.savev(path, 'png', [], []);
            return path;
        } catch (e) {
            logError(e, 'sill-linux: app icon');
            return '';
        }
    }

    AppRunning(appId) {
        return (Shell.AppSystem.get_default().lookup_app(appId)?.get_n_windows() ?? 0) > 0;
    }

    ActivateApp(appId) {
        const app = Shell.AppSystem.get_default().lookup_app(appId);
        app?.activate();
        return !!app;
    }

    LaunchApp(appId) {
        const app = Shell.AppSystem.get_default().lookup_app(appId);
        app?.launch(0, -1, Shell.AppLaunchGpu.APP_PREF);
        return !!app;
    }

    PointerOver(id) {
        const [x, y] = global.get_pointer();
        const w = id ? byId(id) : null;
        if (!w || w.minimized)
            return [x, y, 0, 0, 0, 0, false];
        const f = w.get_frame_rect();
        return [x, y, f.x, f.y, f.width, f.height, true];
    }

    OverviewState() {
        const overview = Main.overview;
        if (!overview.visible)
            return 'hidden';
        return overview.dash?.showAppsButton?.checked ? 'apps' : 'windows';
    }

    SetOverview(state) {
        const overview = Main.overview;
        switch (state) {
        case 'hidden':
            overview.hide();
            return true;
        case 'windows':
            if (overview.visible)
                overview.dash.showAppsButton.checked = false;
            else
                overview.show();
            return true;
        case 'apps':
            // showApps() does not leave the window picker once Activities is open (GNOME 50);
            // the Show Apps button, which the overview follows, does.
            if (overview.visible)
                overview.dash.showAppsButton.checked = true;
            else
                overview.showApps();
            return true;
        }
        return false;
    }

    SwitchWorkspace(delta) {
        const manager = global.workspace_manager;
        const index = manager.get_active_workspace_index() + delta;
        if (delta === 0 || index < 0 || index >= manager.get_n_workspaces())
            return -1;
        manager.get_workspace_by_index(index).activate(global.get_current_time());
        return index;
    }

    MinimizeWorkspace() {
        const active = global.workspace_manager.get_active_workspace();
        const shown = windows().filter(w => listed(w) && !w.minimized && w.located_on_workspace(active) && w.can_minimize());
        for (const w of shown)
            w.minimize();
        return shown.map(w => w.get_id());
    }

    Unminimize(ids) {
        for (const id of ids)
            byId(id)?.unminimize();
        return true;
    }

    CursorShapeAsync(_params, invocation) {
        const nominal = new Gio.Settings({schema_id: 'org.gnome.desktop.interface'}).get_int('cursor-size');
        const reply = (hx, hy, w, h, path) => invocation.return_value(new GLib.Variant('((iiiisi))', [[hx, hy, w, h, path, nominal]]));
        try {
            const tracker = global.backend.get_cursor_tracker();
            const sprite = tracker.get_sprite();
            if (!sprite)
                return reply(0, 0, 0, 0, '');
            const w = sprite.get_width(), h = sprite.get_height();
            const [hx, hy] = tracker.get_hot();
            const path = GLib.build_filenamev([this._dir, 'cursor.png']);
            const stream = Gio.File.new_for_path(path).replace(null, false, Gio.FileCreateFlags.NONE, null);
            // The sprite's pixels as GNOME's screenshots write them (Cogl's get_data gives JS nothing).
            Shell.Screenshot.composite_to_stream(sprite, 0, 0, w, h, 1, null, 0, 0, 1, stream, (_o, res) => {
                try {
                    Shell.Screenshot.composite_to_stream_finish(res);
                    stream.close(null);
                    reply(hx, hy, w, h, path);
                } catch (e) {
                    logError(e, 'sill-linux: cursor shape');
                    reply(0, 0, 0, 0, '');
                }
            });
        } catch (e) {
            logError(e, 'sill-linux: cursor shape');
            reply(0, 0, 0, 0, '');
        }
    }

    ClipboardTypes() {
        return St.Clipboard.get_default().get_mimetypes(St.ClipboardType.CLIPBOARD);
    }

    ClipboardTextAsync(_params, invocation) {
        St.Clipboard.get_default().get_text(St.ClipboardType.CLIPBOARD, (_c, text) => {
            invocation.return_value(new GLib.Variant('(s)', [text ?? '']));
        });
    }

    SetClipboard(text) {
        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, text);
        return true;
    }

    Activate(id) {
        const w = byId(id);
        if (!w)
            return false;
        if (w.minimized)
            w.unminimize();
        w.activate(global.get_current_time());
        return true;
    }

    Close(id) {
        const w = byId(id);
        if (!w)
            return false;
        w.delete(global.get_current_time());
        return true;
    }

    Minimize(id) {
        const w = byId(id);
        if (!w || !w.can_minimize())
            return false;
        w.minimize();
        return true;
    }

    ToggleFullscreen(id) {
        const w = byId(id);
        if (!w)
            return false;
        if (w.is_fullscreen())
            w.unmake_fullscreen();
        else
            w.make_fullscreen();
        return true;
    }

    ShowPairing(title, code, modules, width, seconds) {
        this.ClosePairing();
        // A QR code is 21 to 177 modules wide.
        if (width < 21 || width > 177 || modules.length !== width * width || title.length > 200 || code.length > 64)
            return false;
        const box = new St.BoxLayout({
            style_class: 'modal-dialog',
            orientation: Clutter.Orientation.VERTICAL,
            reactive: true,
            style: 'padding: 24px 32px; spacing: 14px;',
        });
        const label = (text, style) => new St.Label({text, style, x_align: Clutter.ActorAlign.CENTER});
        box.add_child(label(title, 'font-weight: bold; font-size: 14pt;'));
        const qr = new St.DrawingArea({style: 'width: 264px; height: 264px;', x_align: Clutter.ActorAlign.CENTER});
        qr.connect('repaint', area => {
            const cr = area.get_context();
            const [w, h] = area.get_surface_size();
            const side = Math.min(w, h);
            const n = width + 8; // a quiet zone of 4 modules each side
            const m = Math.floor(side / n);
            const off = Math.floor((side - m * n) / 2);
            cr.setSourceRGB(1, 1, 1);
            cr.paint();
            cr.setSourceRGB(0, 0, 0);
            for (let y = 0; y < width; y++) {
                for (let x = 0; x < width; x++) {
                    if (modules[y * width + x] === '1')
                        cr.rectangle(off + (x + 4) * m, off + (y + 4) * m, m, m);
                }
            }
            cr.fill();
            cr.$dispose();
        });
        box.add_child(qr);
        box.add_child(label('Scan this with the Sill app, or enter this code:', ''));
        box.add_child(label(code, 'font-family: monospace; font-size: 20pt; font-weight: bold;'));
        const left = label('', 'font-size: 9pt;');
        box.add_child(left);
        let remaining = seconds;
        const tick = () => {
            left.text = `${Math.floor(remaining / 60)}:${String(remaining % 60).padStart(2, '0')} left`;
        };
        tick();
        const cancel = new St.Button({label: 'Cancel', style_class: 'button', can_focus: true, x_align: Clutter.ActorAlign.CENTER});
        cancel.connect('clicked', () => {
            this.ClosePairing();
            this._dbus?.emit_signal('PairingCancelled', null);
        });
        box.add_child(cancel);
        Main.layoutManager.addTopChrome(box);
        const center = () => {
            const mon = Main.layoutManager.primaryMonitor;
            if (mon)
                box.set_position(Math.round(mon.x + (mon.width - box.width) / 2), Math.round(mon.y + (mon.height - box.height) / 2));
        };
        box.connect('notify::width', center);
        box.connect('notify::height', center);
        center();
        this._pairing = box;
        this._pairingTimer = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 1, () => {
            remaining = Math.max(0, remaining - 1);
            tick();
            if (remaining > 0)
                return GLib.SOURCE_CONTINUE;
            // The code has expired (and nobody may be left to close it: sill-linux restarted).
            this._pairingTimer = 0;
            this.ClosePairing();
            return GLib.SOURCE_REMOVE;
        });
        return true;
    }

    ClosePairing() {
        if (this._pairingTimer) {
            GLib.source_remove(this._pairingTimer);
            this._pairingTimer = 0;
        }
        if (this._pairing) {
            Main.layoutManager.removeChrome(this._pairing);
            this._pairing.destroy();
            this._pairing = null;
        }
    }

    // WindowsChanged, at most every 250 ms.
    changed() {
        if (this._pending)
            return;
        this._pending = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 250, () => {
            this._pending = 0;
            this._dbus?.emit_signal('WindowsChanged', null);
            return GLib.SOURCE_REMOVE;
        });
    }

    _watch(w) {
        if (this._windowSignals.has(w))
            return;
        this._windowSignals.set(w, [
            w.connect('notify::title', () => this.changed()),
            w.connect('size-changed', () => this.changed()),
            w.connect('notify::minimized', () => this.changed()),
            w.connect('unmanaged', () => {
                this._unwatch(w);
                this.changed();
            }),
        ]);
    }

    _unwatch(w) {
        const ids = this._windowSignals.get(w);
        if (ids) {
            for (const i of ids)
                w.disconnect(i);
            this._windowSignals.delete(w);
        }
    }

    // The host's unique name, asked again when another caller comes (the host restarted, say).
    _fromHost(sender) {
        if (sender && sender === this._host)
            return true;
        try {
            const [owner] = Gio.DBus.session.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus',
                'org.freedesktop.DBus', 'GetNameOwner', new GLib.Variant('(s)', [HOST_NAME]),
                new GLib.VariantType('(s)'), Gio.DBusCallFlags.NONE, 500, null).deep_unpack();
            this._host = owner;
        } catch (_e) {
            this._host = null; // no host has the name
        }
        return sender === this._host;
    }

    // This object as GJS's D-Bus dispatch sees it: every method only by its Async name, which looks
    // at the caller first. (GDBus's g-authorize-method is emitted off the main thread, where no
    // JavaScript runs.) A sync method's reply is packed as GJS packs it.
    _guarded() {
        return new Proxy(this, {
            get: (target, prop, receiver) => {
                if (typeof prop !== 'string' || !/^[A-Z]/.test(prop))
                    return Reflect.get(target, prop, receiver);
                if (!prop.endsWith('Async'))
                    return undefined; // then GJS asks for `${prop}Async`
                const async = target[prop], sync = target[prop.slice(0, -'Async'.length)];
                if (!async && !sync)
                    return undefined;
                return (params, invocation) => {
                    if (!this._fromHost(invocation.get_sender())) {
                        invocation.return_dbus_error('org.freedesktop.DBus.Error.AccessDenied', `only ${HOST_NAME} is answered`);
                        return undefined;
                    }
                    if (async)
                        return async.call(target, params, invocation);
                    const ret = sync.apply(target, params);
                    const out = invocation.get_method_info().out_args;
                    const signature = `(${out.map(a => a.signature).join('')})`;
                    invocation.return_value(new GLib.Variant(signature, out.length === 1 ? [ret] : ret ?? []));
                    return undefined;
                };
            },
        });
    }

    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(XML, this._guarded());
        this._dbus.export(Gio.DBus.session, PATH);
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, BUS_NAME, Gio.BusNameOwnerFlags.NONE, null, null);
        for (const w of global.display.list_all_windows())
            this._watch(w);
        this._cursorTracker = global.backend.get_cursor_tracker();
        this._cursorSignal = this._cursorTracker.connect('cursor-changed', () => this._dbus?.emit_signal('CursorChanged', null));
        this._iconThemeSignal = St.Settings.get().connect('notify::gtk-icon-theme', () => (this._iconTheme = null));
        const selection = global.display.get_selection();
        this._selection = selection;
        this._selectionSignal = selection.connect('owner-changed', (_s, type) => {
            if (type === Meta.SelectionType.SELECTION_CLIPBOARD)
                this._dbus?.emit_signal('ClipboardChanged', null);
        });
        this._uiAddedSignal = Main.layoutManager.uiGroup.connect('child-added', (_g, actor) => dropVirtualDock(actor));
        this._signals.push(global.display.connect('window-created', (_d, w) => {
            this._watch(w);
            this.changed();
        }));
    }

    disable() {
        this.ClosePairing();
        for (const id of this._signals)
            global.display.disconnect(id);
        if (this._cursorSignal) {
            this._cursorTracker.disconnect(this._cursorSignal);
            this._cursorSignal = 0;
        }
        if (this._iconThemeSignal) {
            St.Settings.get().disconnect(this._iconThemeSignal);
            this._iconThemeSignal = 0;
        }
        if (this._selectionSignal) {
            this._selection.disconnect(this._selectionSignal);
            this._selectionSignal = 0;
        }
        this._signals = [];
        if (this._uiAddedSignal) {
            Main.layoutManager.uiGroup.disconnect(this._uiAddedSignal);
            this._uiAddedSignal = 0;
        }
        for (const idle of dockIdles)
            GLib.source_remove(idle);
        dockIdles.clear();
        for (const w of [...this._windowSignals.keys()])
            this._unwatch(w);
        if (this._pending) {
            GLib.source_remove(this._pending);
            this._pending = 0;
        }
        if (this._name) {
            Gio.bus_unown_name(this._name);
            this._name = 0;
        }
        this._dbus?.unexport();
        this._dbus = null;
    }
}

export default class SillLinuxExtension extends Extension {
    enable() {
        this._service = new Service();
        this._service.enable();
    }

    disable() {
        this._service?.disable();
        this._service = null;
    }
}
