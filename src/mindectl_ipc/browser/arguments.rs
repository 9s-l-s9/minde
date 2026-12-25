// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Json, OPS, Output, broker, obj};
use crate::paths;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
pub(super) struct Config {
    pub item: Json,
    pub window: Option<String>,
    pub socket: PathBuf,
}
const HELP: &str = include_str!("help.txt");
const BROKER_HELP: &str = include_str!("broker-help.txt");
const SURFACES_HELP: &str = include_str!("surfaces-help.txt");

pub(crate) fn takes_value(name: &str) -> bool {
    matches!(
        name,
        "--window" | "--ipc-socket" | "--selector" | "--expression" | "--value" | "--file"
    )
}

/// Only arguments before -- belong to the helper's help scanner.
pub(crate) fn help(raw: &[OsString]) -> Option<&'static str> {
    let broker = raw.first().is_some_and(|v| v == "broker");
    let mut operation = None;
    let mut args = raw[usize::from(broker)..].iter();
    while let Some(arg) = args.next() {
        let (key, inline) = option(arg);
        match key.to_str()? {
            "-h" | "--help" if inline.is_none() => {
                return Some(if broker {
                    BROKER_HELP
                } else if operation == Some("surfaces") {
                    SURFACES_HELP
                } else {
                    HELP
                });
            }
            "--" if inline.is_none() => break,
            "--chromium" if broker => {}
            "--user-data-dir" if broker => {
                if inline.is_none() {
                    args.next()?;
                }
            }
            _ if broker => {}
            name if takes_value(name) => {
                if inline.is_none() {
                    args.next()?;
                }
            }
            // Only the operation selects the page. A positional eval
            // expression can itself be "surfaces". Accept ID OP as well.
            word if !word.starts_with('-') && !word.bytes().all(|b| b.is_ascii_digit()) => {
                operation.get_or_insert(word);
            }
            _ => {}
        }
    }
    None
}

fn usage(out: &mut Output, msg: &str, broker: bool) -> i32 {
    let help = if broker { BROKER_HELP } else { HELP };
    let usage = help.split_once("\n\n").unwrap().0;
    let _ = writeln!(out.stderr, "{usage}\nminde-browser: error: {msg}");
    2
}
fn option(arg: &OsStr) -> (&OsStr, Option<&OsStr>) {
    let b = arg.as_bytes();
    if let Some(i) = b.iter().position(|v| *v == b'=') {
        (
            OsStr::from_bytes(&b[..i]),
            Some(OsStr::from_bytes(&b[i + 1..])),
        )
    } else {
        (arg, None)
    }
}
fn negative(v: &OsStr) -> bool {
    v.as_bytes()
        .strip_prefix(b"-")
        .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
}
fn value<'a>(
    name: &str,
    inline: Option<&'a OsStr>,
    args: &mut std::slice::Iter<'a, OsString>,
    out: &mut Output,
    broker: bool,
) -> Result<&'a OsStr, i32> {
    inline
        .or_else(|| args.next().map(OsString::as_os_str))
        .ok_or_else(|| {
            usage(
                out,
                &format!("argument {name}: expected one argument"),
                broker,
            )
        })
}
fn broker_args(raw: &[OsString], out: &mut Output) -> i32 {
    let mut chromium = false;
    let mut profile = None;
    let mut args = raw.iter();
    while let Some(arg) = args.next() {
        let (name, inline) = option(arg);
        match name.to_str() {
            Some("--") if inline.is_none() => break,
            Some("--chromium") if inline.is_none() => chromium = true,
            Some("--user-data-dir") => match value("--user-data-dir", inline, &mut args, out, true)
            {
                Ok(v) => profile = Some(PathBuf::from(v)),
                Err(n) => return n,
            },
            _ if !arg.as_bytes().starts_with(b"-") => {
                let i = raw.len() - args.len() - 1;
                args = raw[i..].iter();
                break;
            }
            _ => {
                return usage(
                    out,
                    &format!("unrecognized arguments: {}", arg.to_string_lossy()),
                    true,
                );
            }
        }
    }
    if !chromium {
        return usage(
            out,
            "the following arguments are required: --chromium",
            true,
        );
    }
    match broker::run(profile, args.as_slice()) {
        Ok(n) => n,
        Err(e) => super::output(Err(e), out),
    }
}
fn numeric(v: &OsStr, label: &str, out: &mut Output) -> Result<String, i32> {
    let v = v.to_string_lossy();
    let t = v.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(usage(
            out,
            &format!("argument {label}: invalid int value: '{v}'"),
            false,
        ));
    }
    let d = digits.trim_start_matches('0');
    Ok(if d.is_empty() {
        "0".into()
    } else if t.starts_with('-') {
        format!("-{d}")
    } else {
        d.into()
    })
}
pub(super) fn parse(raw: &[OsString], out: &mut Output, standalone: bool) -> Result<Config, i32> {
    if let Some(text) = help(raw) {
        out.stdout.extend_from_slice(text.as_bytes());
        return Err(0);
    }
    if raw.first().is_some_and(|v| v == "broker") {
        return Err(broker_args(&raw[1..], out));
    }
    let mut window = None;
    let mut socket = (!standalone).then(paths::ipc_socket);
    let mut position = Vec::new();
    let mut item = obj!();
    let mut args = raw.iter();
    while let Some(arg) = args.next() {
        let (key, inline) = option(arg);
        let name = key.to_str().unwrap_or("");
        if !arg.as_bytes().starts_with(b"-") || negative(arg) || arg == "-" {
            position.push(arg);
            continue;
        }
        match name {
            "--" if inline.is_none() => {
                position.extend(args);
                break;
            }
            "--json" | "--all" if inline.is_some() => {
                return Err(usage(out, &format!("{name} takes no value"), false));
            }
            "--json" => {}
            "--all" => {
                item.set("all", Json::Bool(true)).unwrap();
            }
            name if takes_value(name) => {
                let v = value(name, inline, &mut args, out, false)?;
                match name {
                    "--window" if window.is_none() => window = Some(numeric(v, name, out)?),
                    "--ipc-socket" if socket.is_none() => socket = Some(PathBuf::from(v)),
                    "--window" | "--ipc-socket" => {
                        return Err(usage(out, &format!("provide {name} only once"), false));
                    }
                    _ => {
                        item.set(&name[2..], Json::from(v)).unwrap();
                    }
                }
            }
            _ => {
                return Err(usage(
                    out,
                    &format!("unrecognized arguments: {}", arg.to_string_lossy()),
                    false,
                ));
            }
        }
    }
    if !standalone
        && position.len() >= 2
        && position[0].as_bytes().iter().all(u8::is_ascii_digit)
        && OPS.contains(&position[1].to_string_lossy().as_ref())
    {
        position.swap(0, 1);
    }
    let Some(op) = position.first() else {
        return Err(usage(
            out,
            "the following arguments are required: op",
            false,
        ));
    };
    let op = op.to_string_lossy();
    if !OPS.contains(&op.as_ref()) {
        return Err(usage(
            out,
            &format!(
                "argument op: invalid choice: '{op}' (choose from {})",
                OPS.iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            false,
        ));
    }
    if !standalone && op != "surfaces" && window.is_some() {
        out.stderr.extend(b"mindectl: provide --window only once\n");
        return Err(2);
    }
    if op == "eval"
        && ((window.is_some() && position.len() == 2) || (window.is_none() && position.len() == 3))
    {
        if item.get("expression").is_some() {
            return Err(usage(out, "provide the eval expression only once", false));
        }
        item.set(
            "expression",
            Json::from(position.pop().unwrap().as_os_str()),
        )
        .unwrap();
    }
    if position.len() > 2 {
        return Err(usage(
            out,
            &format!(
                "unrecognized arguments: {}",
                position[2..]
                    .iter()
                    .map(|s| s.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            false,
        ));
    }
    if let Some(wid) = position.get(1) {
        if window.is_some() {
            return Err(usage(out, "provide the window ID only once", false));
        }
        if !standalone && (wid.is_empty() || !wid.as_bytes().iter().all(u8::is_ascii_digit)) {
            out.stderr
                .extend(b"mindectl: expected a numeric window ID\n");
            return Err(2);
        }
        window = Some(numeric(wid, "WINDOW-ID", out)?)
    }
    if op == "surfaces" {
        if matches!(&item,Json::Object(fields) if !fields.is_empty()) {
            return Err(usage(
                out,
                "--selector, --expression, --value, --file and --all do not apply to surfaces",
                false,
            ));
        }
    } else if window.is_none() {
        return Err(usage(out, "a window ID is required", false));
    }
    if op != "find" && item.get("all").is_some() {
        return Err(usage(out, "--all applies only to find", false));
    }
    item.set("op", op.into_owned().into()).unwrap();
    let socket = std::path::absolute(socket.unwrap_or_else(paths::ipc_socket))
        .map_err(|e| super::output(Err(e.into()), out))?;
    Ok(Config {
        window,
        item,
        socket,
    })
}
