// SPDX-License-Identifier: GPL-3.0-or-later
//! Compatibility entry point for the binary's explicit module path.
#[path = "a11y/mod.rs"]
mod client;
pub use client::run;
#[allow(unused_imports, reason = "entry point for the standalone launcher")]
pub use client::run_standalone;

use super::{fallback, output::Output, paths};
use std::ffi::OsString;
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// A helper script: the override variable, next to this executable, or
/// `scripts/` in a checkout.
fn helper_path(variable: &str, name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
        return Some(path.into());
    }
    let exe = std::env::current_exe().ok()?;
    let directory = exe.parent()?;
    let sibling = directory.join(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    let in_target = directory
        .file_name()
        .is_some_and(|name| name == "debug" || name == "release");
    let script = directory.join("../../scripts").join(name);
    (in_target && script.is_file()).then_some(script)
}

/// `mindectl browser OPERATION WINDOW-ID …` when no Guile client can route
/// it: the adjacent `minde-browser` gets the window the way `minde-a11y`
/// does. ARGUMENTS follow the word `browser`. Returns `None` when there is
/// no helper or the arguments do not have that shape.
pub fn run_browser(arguments: &[OsString], out: &mut Output) -> Option<i32> {
    let [operation, window, rest @ ..] = arguments else {
        return None;
    };
    let digits = window.as_bytes();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let helper = helper_path("MINDE_BROWSER_HELPER", "minde-browser")?;
    let mut argv: Vec<OsString> = vec![
        operation.clone(),
        "--window".into(),
        window.clone(),
        "--ipc-socket".into(),
        paths::ipc_socket().into_os_string(),
    ];
    argv.extend_from_slice(rest);
    let mut command = Command::new(&helper);
    command.args(argv);
    if out.is_captured() {
        command.stdin(Stdio::null());
        Some(
            fallback::run_captured(&mut command, out).unwrap_or_else(|error| {
                out.stderr
                    .extend_from_slice(format!("mindectl: minde-browser: {error}\n").as_bytes());
                1
            }),
        )
    } else {
        let _ = out.flush();
        let error = command.exec();
        out.stderr.extend_from_slice(
            format!("mindectl: cannot run {}: {error}\n", helper.display()).as_bytes(),
        );
        Some(1)
    }
}

// The binary still includes the legacy paths module. Keep the old path
// accessor type-checked until its owner removes it; never probe the daemon.
const _: fn() -> Option<PathBuf> = paths::private_a11y_socket;
