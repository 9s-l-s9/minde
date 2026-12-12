// SPDX-License-Identifier: GPL-3.0-or-later

/// The bus may have been started by Shepherd before this compositor existed.
/// Update its activation environment before even the first user startup hook.
/// A nested compositor must never redirect the host portal to its own socket.
pub(crate) fn publish(socket: &std::ffi::OsStr) -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        tracing::warn!("no session bus address, screen sharing may be unavailable");
        return false;
    }
    let desktop = std::env::var_os("XDG_CURRENT_DESKTOP")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "minde:wlroots".into());
    // Allow a user bus launched concurrently with the compositor to bind.
    // Bound the delay even if the daemon accepts but never replies.
    let mut command = std::process::Command::new("timeout");
    command
        .args([
            "2",
            "dbus-update-activation-environment",
            "WAYLAND_DISPLAY",
            "XDG_CURRENT_DESKTOP",
        ])
        .env("WAYLAND_DISPLAY", socket)
        .env("XDG_CURRENT_DESKTOP", desktop);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let result = command.status();
        if matches!(&result, Ok(status) if status.success()) {
            return true;
        }
        if matches!(&result, Ok(status) if status.code()==Some(1))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        tracing::warn!(
            ?result,
            "could not publish Wayland display to D-Bus, check mindectl doctor screencast"
        );
        return false;
    }
}
