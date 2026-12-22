# The streamed app's menus on the device: findings and a proposal

Written 2026-12-22. Nothing here is built; skipped for now. Read against Sill `43765e50` (0.7.1),
GNOME Shell 50.1 and Mutter 50.1 (Ubuntu), from a throwaway test that read running apps' menus over
AT-SPI (the script stayed in a scratch directory, not in this repository).

## What Sill for Mac does

Sill's menu mirror (its docs/menu-bar-plan.md; `Sources/StreamProtocol/MacMenu.swift`;
`Sources/SillHost/Menu*.swift`, about 1,700 lines with its self-test):

- The streamed app's menus (File, Edit, View…, with submenus) show in the iPad's own menu bar
  (iPadOS 26) and behind a Menus button in Sill's bar everywhere; with the Desktop streaming, the
  frontmost app's. Choosing an item does it on the Mac.
- Wire: kind 24 (`MacMenu`, host → device: the top level, one menu's items, or a press's answer),
  kind 25 (a press) and kind 27 (`FetchMenu`: the top level once per connection, then one menu when
  the device opens it). A device that never sends kind 27 costs the host nothing.
- Rules: one version per tree (it moves when the app or its top level changes; ids are good only
  within it), titles checked before a press, at most 500 items a menu, `stale` when the app does
  not answer within 1 s, shortcuts shown as text and never taken over.
- The Mac reads the app's `AXMenuBar` over Accessibility, one menu at a time, and presses items
  with `AXPress`.

## The Linux counterpart: AT-SPI

The accessibility bus (`org.a11y.Bus`) runs on every GNOME session. An app's tree has its menu bar
(role "menu bar") with menus and menu items: name, the SENSITIVE state (enabled), CHECKED, and
`Action.GetKeyBinding` ("mnemonic;path;accelerator"), and `Action.DoAction` presses an item. The
window's app is found by its process (the extension's `WindowPid`, on the bus's connection).

## What the test found

| App | Toolkit | Result |
|---|---|---|
| LibreOffice Writer | VCL (GTK3) | Whole menu bar; enabled states, submenus, accelerators (`<Control>s`). ~1 s. |
| Inkscape 1.4 | GTK3 | Whole menu bar with accelerators (`<Primary>n`). Deep in the tree: found by a breadth walk in 19 s, so a reader must use `Collection.GetMatches` (one call). |
| GIMP 3 | GTK3 | Whole menu bar and enabled states; mnemonics only, no accelerators. |
| Chrome | Views | No menu bar. The ⋮ menu (a button named "Chrome") is readable once opened by `DoAction`: items, disabled ones, shortcuts in the names ("New tab Ctrl+T"); its submenus fill in only when hovered. It opens on the screen while read. |
| gedit, Ghostty | GTK4 / libadwaita | No menu bar (a ☰ popover only): nothing to show. Most current GNOME apps are like this. |
| VS Code | Electron | Nothing inside its window, even with `--force-renderer-accessibility`; probably needs accessibility on system-wide. Not settled. |
| Firefox | Gecko | Not on the bus with accessibility off; not tried with it on. |

Chrome, Firefox, Electron and Qt apps join the bus only while accessibility is on system-wide
(`org.gnome.desktop.interface toolkit-accessibility`, off on this machine), which can slow some apps
a little. GTK3 and LibreOffice join it regardless.

## Proposal (if it is picked up)

1. The wire, ported as it is: kinds 24, 25, 27 and the rules above (`MenuPolicy`, `MenuFormat`),
   pure and tested like `pointer.rs`. About 1 day.
2. A reader over AT-SPI with zbus (already a dependency): the streamed window's app by its process,
   its menu bar by `Collection.GetMatches`, one menu read when the device opens it (cached for 1 s),
   SENSITIVE and CHECKED, the accelerator part of the key binding as the shortcut text, a press by
   `DoAction`, the title checked first. With the Desktop streaming, the focused window's app.
   About 1–2 days; the risky part.
3. Tests, a live check on the iPad and a review. About 1 day.

So 3–4 days for apps with a menu bar. Chrome's ⋮ menu would be a second reader (open it, read,
close it, visibly) at about 1 more day; VS Code needs another test with accessibility on first.
Whether accessibility is turned on for the user (a flag) or left to them is a decision to make
then.

Worth it for someone who streams LibreOffice, Inkscape, GIMP or KDE apps; little gain for Chrome,
VS Code and current GNOME apps, where the device's Menus button would mostly say there are none.
