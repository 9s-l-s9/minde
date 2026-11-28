// SPDX-License-Identifier: GPL-3.0-or-later

//! Native `mindectl` control client: std and libc only, no libguile, no
//! Wayland. Byte-compatible with `scheme/minde/control-client.scm` and
//! `scheme/minde/control-json.scm` for the common commands; everything else,
//! and every datum outside the fast reader's subset, goes to the Guile client
//! without replaying a request that was already sent.

#[path = "../mindectl_ipc/a11y.rs"]
mod a11y;
#[path = "../mindectl_ipc/batch.rs"]
mod batch;
#[allow(dead_code)]
#[path = "../mindectl_ipc/browser/mod.rs"]
mod browser;
#[path = "../mindectl_ipc/cli.rs"]
mod cli;
#[path = "../mindectl_ipc/fallback.rs"]
mod fallback;
#[path = "../mindectl_ipc/json.rs"]
mod json;
#[path = "../mindectl_ipc/output.rs"]
mod output;
#[path = "../mindectl_ipc/paths.rs"]
mod paths;
#[path = "../mindectl_ipc/sexp.rs"]
mod sexp;
#[path = "../mindectl_ipc/transport.rs"]
mod transport;

fn main() {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut out = output::Output::direct();
    let code = if ["MINDE_NO_NATIVE_CTL", "MINDE_GUILE"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        fallback::delegate(&arguments, &mut out)
    } else {
        cli::run(&arguments, &mut out)
    };
    if let Err(error) = out.flush() {
        std::process::exit(output::write_error(error));
    }
    std::process::exit(code);
}
