//! Locking the session when the last device leaves (`--lock-when-left`). Not GNOME's screen-cast
//! API, so built without the `capture` feature too.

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
