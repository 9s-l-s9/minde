// SPDX-License-Identifier: GPL-3.0-or-later

//! Native `mindectl` control client: std and libc only, no libguile, no
//! Wayland. Byte-compatible with `scheme/minde/control-client.scm` and
//! `scheme/minde/control-json.scm` for the common commands; everything else,
//! and every datum outside the fast reader's subset, goes to the Guile client
//! without replaying a request that was already sent.

#[path = "../mindectl_ipc/a11y/mod.rs"]
mod a11y;
#[path = "../mindectl_ipc/batch.rs"]
mod batch;
#[path = "../mindectl_ipc/browser/mod.rs"]
mod browser;
#[path = "../mindectl_ipc/cli.rs"]
mod cli;
#[path = "../mindectl_ipc/fallback.rs"]
mod fallback;
#[path = "../mindectl_ipc/json.rs"]
mod json;
#[path = "../mindectl_ipc/mcp.rs"]
mod mcp;
#[path = "../mindectl_ipc/output.rs"]
mod output;
#[path = "../mindectl_ipc/paths.rs"]
mod paths;
#[path = "../mindectl_ipc/sexp.rs"]
mod sexp;
#[path = "../mindectl_ipc/trace.rs"]
mod trace;
#[path = "../mindectl_ipc/transport.rs"]
mod transport;

fn main() {
    let mut argv = std::env::args_os();
    let program = argv.next().unwrap_or_default();
    let arguments: Vec<_> = argv.collect();
    let entrypoint = std::env::var_os("MINDE_ENTRYPOINT");
    let standalone = std::path::Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| matches!(*name, "minde-a11y" | "minde-browser"))
        .or_else(|| entrypoint.as_deref().and_then(|name| name.to_str()));
    let tool = standalone.and_then(|name| name.strip_prefix("minde-"));
    let mut out = output::Output::direct();
    if let Some(text) = cli::local_info(tool, &arguments) {
        out.stdout.extend_from_slice(text.as_bytes());
        if let Err(error) = out.flush() {
            std::process::exit(output::write_error(error));
        }
        return;
    }
    let is_mcp = standalone.is_none() && arguments.first().is_some_and(|a| a == "mcp");
    if !is_mcp {
        trace::begin(
            tool.filter(|name| matches!(*name, "a11y" | "browser")),
            &arguments,
        );
    }
    let code = match standalone {
        Some("minde-a11y") => a11y::run_standalone(&arguments, &mut out),
        Some("minde-browser") => browser::run_standalone(&arguments, &mut out),
        _ if ["MINDE_NO_NATIVE_CTL", "MINDE_GUILE"]
            .iter()
            .any(|name| std::env::var_os(name).is_some()) =>
        {
            fallback::delegate(&arguments, &mut out)
        }
        _ => cli::run(&arguments, &mut out),
    };
    if !is_mcp {
        trace::end(Some(code), &out);
    }
    if let Err(error) = out.flush() {
        std::process::exit(output::write_error(error));
    }
    std::process::exit(code);
}
