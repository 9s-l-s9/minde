// SPDX-License-Identifier: GPL-3.0-or-later
//! Request-local AT-SPI client. The compositor authorizes the target, the
//! accessibility bus supplies its tree, and neither connection survives exit.
mod atspi;
mod dbus;
mod ipc;
mod json;
mod mapping;
mod names;
mod selector;
mod snapshot;
mod wire;

use crate::{output::Output, paths};
use json::{Parser, quote};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
const MAX_BODY: usize = 16 << 20;
const STANDALONE: &str = "usage: minde-a11y OPERATION (--window ID [--ipc-socket PATH] | --pid PID --title TITLE) [OPTIONS]\n";
pub(crate) const OPS: &[&str] = &[
    "tree", "find", "locate", "inspect", "focus", "invoke", "click", "set-text", "select", "batch",
];
type Res<T> = Result<T, Failure>;
#[derive(Debug)]
struct Failure {
    code: &'static str,
    reason: Option<&'static str>,
    message: String,
    status: i32,
}
impl Failure {
    fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            reason: None,
            message: msg.into(),
            status: 1,
        }
    }
    fn transport(msg: impl Into<String>) -> Self {
        Self {
            status: 3,
            ..Self::new("transport", msg)
        }
    }
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            status: 2,
            ..Self::new("usage", msg)
        }
    }
    fn missing(label: &str) -> Self {
        Self::new("not-found", format!("No matching {label}"))
    }
    fn missing_with_reason(reason: &'static str, msg: impl Into<String>) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new("not-found", msg)
        }
    }
    fn with_reason(code: &'static str, reason: &'static str, msg: impl Into<String>) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(code, msg)
        }
    }
    fn ambiguous(label: &str) -> Self {
        Self::new("ambiguous", format!("More than one matching {label}"))
    }
    fn ambiguous_matches(label: &str, matches: &[String], truncated: bool) -> Self {
        if matches.is_empty() {
            return Self::ambiguous(label);
        }
        let suffix = if truncated { "; ..." } else { "" };
        Self::new(
            "ambiguous",
            format!(
                "More than one matching {label}. Narrow with --within-name or --within-role; matches: {}{suffix}",
                matches.join("; ")
            ),
        )
    }
    fn too_large() -> Self {
        Self::new("response-too-large", "Response exceeds size limit")
    }
    fn json(&self) -> String {
        if self.code == "response-too-large" {
            format!(
                r#""ok": false, "error": {{"code": "response-too-large", "message": {}}}"#,
                quote(&self.message)
            )
        } else if let Some(reason) = self.reason {
            format!(
                r#""ok": false, "error": {}, "reason": {}, "message": {}"#,
                quote(self.code),
                quote(reason),
                quote(&self.message)
            )
        } else {
            format!(
                r#""ok": false, "error": {}, "message": {}"#,
                quote(self.code),
                quote(&self.message)
            )
        }
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::TimedOut => Self::new("timeout", e.to_string()),
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset => Self::transport(e.to_string()),
            _ => Self::new("atspi-error", e.to_string()),
        }
    }
}
#[derive(Default, Clone)]
struct Options {
    op: String,
    depth: Option<i64>,
    role: Option<String>,
    name: Option<String>,
    within_role: Option<String>,
    within_name: Option<String>,
    value: Option<String>,
    action: Option<String>,
    interactive: bool,
    bounds: bool,
}
impl Options {
    fn read_only(&self) -> bool {
        matches!(self.op.as_str(), "tree" | "find" | "locate" | "inspect")
    }
    fn field(&mut self, key: &str) -> Option<&mut Option<String>> {
        match key {
            "role" => Some(&mut self.role),
            "name" => Some(&mut self.name),
            "within-role" => Some(&mut self.within_role),
            "within-name" => Some(&mut self.within_name),
            "value" => Some(&mut self.value),
            "action" => Some(&mut self.action),
            _ => None,
        }
    }
    fn validate(&self, target: &(u32, String)) -> Res<()> {
        if target.0 == 0 || self.depth.is_some_and(|d| d < 0) {
            return Err(Failure::new(
                "invalid-target",
                "Expected positive PID, window title and nonnegative depth",
            ));
        }
        if target.1.is_empty() {
            return Err(Failure::with_reason(
                "invalid-target",
                "empty-title",
                "Window has an empty title; AT-SPI title matching cannot target it safely. Inspect with mindectl call screenshot '((window . ID))' --wait.",
            ));
        }
        if !matches!(self.op.as_str(), "tree" | "batch")
            && self.name.is_none()
            && self.role.as_deref().unwrap_or("").is_empty()
        {
            return Err(Failure::new("invalid-selector", "Specify --role or --name"));
        }
        if self.op == "invoke" && self.action.as_deref().unwrap_or("").is_empty() {
            return Err(Failure::new(
                "missing-action",
                "Specify --action with the exact advertised name",
            ));
        }
        if matches!(self.op.as_str(), "select" | "set-text") && self.value.is_none() {
            return Err(Failure::new(
                "missing-value",
                "This action requires --value",
            ));
        }
        Ok(())
    }
    fn item(&self, raw: &str) -> Res<Self> {
        let bad = || {
            Failure::new(
                "invalid-operation",
                "Expected an object with an AT-SPI operation in op",
            )
        };
        let mut p = Parser::new(raw);
        if !p.eat('{') {
            return Err(bad());
        }
        let mut fields = vec![];
        while !p.eat('}') {
            let key = p.string().ok_or_else(bad)?;
            p.eat(':');
            let value = p.value(0).ok_or_else(bad)?;
            fields.push((key, value));
            p.eat(',');
        }
        let mut o = self.clone();
        o.op = fields
            .iter()
            .rev()
            .find(|(k, _)| k == "op")
            .and_then(|(_, v)| Parser::new(v).string())
            .filter(|s| s != "batch" && OPS.contains(&s.as_str()))
            .ok_or_else(bad)?;
        for (key, v) in fields {
            let key = key.replace('_', "-");
            if key == "op" {
                continue;
            }
            if key == "depth" {
                o.depth =
                    Some(v.parse().map_err(|_| {
                        Failure::new("invalid-option", "Expected an integer depth")
                    })?);
            } else if key == "interactive" {
                if o.op != "tree" {
                    return Err(Failure::new(
                        "invalid-option",
                        "interactive is only valid for tree",
                    ));
                }
                o.interactive = v.parse().map_err(|_| {
                    Failure::new("invalid-option", "Expected a boolean for interactive")
                })?;
            } else if key == "bounds" {
                if o.op != "tree" {
                    return Err(Failure::new(
                        "invalid-option",
                        "bounds is only valid for tree",
                    ));
                }
                o.bounds = v
                    .parse()
                    .map_err(|_| Failure::new("invalid-option", "Expected a boolean for bounds"))?;
            } else if let Some(field) = o.field(&key) {
                *field = Some(Parser::new(v).string().ok_or_else(|| {
                    Failure::new(
                        "invalid-option",
                        format!("Expected a string for {}", key.replace('-', "_")),
                    )
                })?);
            } else {
                return Err(Failure::new(
                    "invalid-option",
                    format!("Unknown batch option: {}", key.replace('-', "_")),
                ));
            }
        }
        Ok(o)
    }
}
#[derive(Default)]
struct Args {
    options: Options,
    window: Option<String>,
    permit: Option<String>,
    socket: Option<PathBuf>,
    pid: Option<i64>,
    title: Option<String>,
}
impl Args {
    fn parse(args: &[OsString], standalone: bool) -> Res<Self> {
        let mut parsed = Self::default();
        let mut operands_only = false;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let arg = arg
                .to_str()
                .ok_or_else(|| Failure::usage("expected UTF-8 argument"))?;
            if !operands_only && arg == "--" {
                operands_only = true;
                continue;
            }
            let Some(option) = arg.strip_prefix("--").filter(|_| !operands_only) else {
                if !standalone
                    && !parsed.options.op.is_empty()
                    && parsed.window.is_none()
                    && parsed.pid.is_none()
                {
                    if arg.is_empty() || !arg.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(Failure::usage("expected a numeric window ID"));
                    }
                    if parsed.socket.is_some() {
                        return Err(Failure::usage("provide --ipc-socket only once"));
                    }
                    parsed.window = Some(arg.to_string());
                    parsed.socket = Some(paths::ipc_socket());
                    continue;
                }
                if !parsed.options.op.is_empty() || !OPS.contains(&arg) {
                    if parsed.options.op == "set-text" {
                        return Err(Failure::usage(
                            "set-text requires --value TEXT; use --value '' to clear",
                        ));
                    }
                    return Err(Failure::usage(format!("unexpected argument: {arg}")));
                }
                parsed.options.op = arg.into();
                continue;
            };
            let (key, attached) = option
                .split_once('=')
                .map_or((option, None), |(k, v)| (k, Some(v)));
            if key == "interactive" {
                if attached.is_some() {
                    return Err(Failure::usage("--interactive takes no value"));
                }
                parsed.options.interactive = true;
                continue;
            }
            if key == "bounds" {
                if attached.is_some() {
                    return Err(Failure::usage("--bounds takes no value"));
                }
                parsed.options.bounds = true;
                continue;
            }
            if key == "json" {
                if attached.is_some() {
                    return Err(Failure::usage("--json takes no value"));
                }
                continue;
            }
            if (key == "window" && parsed.window.is_some())
                || (key == "permit" && parsed.permit.is_some())
                || (key == "ipc-socket" && parsed.socket.is_some())
            {
                return Err(Failure::usage(format!("provide --{key} only once")));
            }
            if !matches!(
                key,
                "window" | "permit" | "ipc-socket" | "pid" | "title" | "depth"
            ) && parsed.options.field(key).is_none()
            {
                if parsed.options.op == "set-text" {
                    return Err(Failure::usage("unknown option"));
                }
                return Err(Failure::usage(format!("unknown option: --{key}")));
            }
            let value = match attached {
                Some(v) => v,
                None => {
                    let v = it
                        .next()
                        .ok_or_else(|| Failure::usage(format!("--{key} requires a value")))?;
                    if key == "ipc-socket" {
                        parsed.socket = Some(v.into());
                        continue;
                    }
                    v.to_str()
                        .ok_or_else(|| Failure::usage("expected UTF-8 argument"))?
                }
            };
            let integer = || {
                value
                    .parse::<i64>()
                    .map_err(|_| Failure::usage(format!("expected an integer for --{key}")))
            };
            match key {
                "window" => {
                    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
                    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(Failure::usage("expected a numeric window ID"));
                    }
                    parsed.window = Some(
                        if digits.bytes().all(|b| b == b'0') {
                            "0"
                        } else {
                            value.trim_start_matches('+')
                        }
                        .into(),
                    );
                }
                "ipc-socket" => parsed.socket = Some(value.into()),
                "permit" => parsed.permit = Some(value.into()),
                "pid" => parsed.pid = Some(integer()?),
                "title" => parsed.title = Some(value.into()),
                "depth" => parsed.options.depth = Some(integer()?),
                _ => *parsed.options.field(key).unwrap() = Some(value.into()),
            }
        }
        if parsed.options.op.is_empty() || parsed.window.is_some() == parsed.pid.is_some() {
            return Err(Failure::usage(
                "specify an operation and exactly one of --window or --pid",
            ));
        }
        if parsed.pid.is_some() != parsed.title.is_some() {
            return Err(Failure::usage("--title belongs with --pid"));
        }
        let o = &parsed.options;
        if o.interactive && o.op != "tree" {
            return Err(Failure::usage("--interactive is only valid for tree"));
        }
        if o.bounds && o.op != "tree" {
            return Err(Failure::usage("--bounds is only valid for tree"));
        }
        if parsed.permit.is_some()
            && (parsed.window.is_none()
                || !matches!(o.op.as_str(), "click" | "set-text")
                || o.depth.is_some()
                || o.action.is_some()
                || o.within_role.is_some()
                || o.role.is_none()
                || o.name.is_none())
        {
            return Err(Failure::usage("--permit requires one named window action"));
        }
        Ok(parsed)
    }
}

pub(crate) fn takes_value(name: &str) -> bool {
    matches!(
        name,
        "--window"
            | "--permit"
            | "--ipc-socket"
            | "--pid"
            | "--title"
            | "--depth"
            | "--role"
            | "--name"
            | "--within-role"
            | "--within-name"
            | "--value"
            | "--action"
    )
}

/// A value belongs to the preceding option even when it looks like help.
pub fn help(args: &[OsString], standalone: bool) -> Option<&'static str> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.to_str()? {
            "--help" | "-h" => {
                return Some(if standalone {
                    STANDALONE
                } else {
                    include_str!("help.txt")
                });
            }
            "--" => break,
            name if takes_value(name) => {
                rest.next()?;
            }
            _ => {}
        }
    }
    None
}

pub fn run(args: &[OsString], out: &mut Output) -> i32 {
    run_command(args, out, false)
}

fn invalid_batch() -> Failure {
    Failure::new(
        "invalid-batch",
        "Expected a JSON array of operations on stdin",
    )
}
fn batch_input(out: &Output, deadline: Instant) -> Res<String> {
    let mut bytes = vec![];
    if !out.is_captured() {
        let mut input = io::stdin().lock();
        let mut chunk = [0; 8192];
        while bytes.len() <= MAX_BODY {
            let remaining = dbus::remaining(deadline)?;
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, with a timeout bounded by the invocation.
            let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32 + 1) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            if ready == 0 {
                continue;
            }
            let n = input.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
        }
    }
    if bytes.len() > MAX_BODY {
        return Err(Failure::new(
            "invalid-batch",
            "batch input exceeds size limit",
        ));
    }
    // json.loads accepts UTF-8, UTF-16 and UTF-32, with or without a BOM.
    let wide32 = bytes.starts_with(&[0, 0, 0xfe, 0xff])
        || bytes.starts_with(&[0xff, 0xfe, 0, 0])
        || bytes.get(..3) == Some(&[0, 0, 0])
        || bytes.get(1..4) == Some(&[0, 0, 0]);
    if wide32 {
        let le = bytes.first() != Some(&0);
        let mut chunks = bytes.chunks_exact(4);
        let s = chunks
            .by_ref()
            .map(|c| {
                let a = c.try_into().unwrap();
                char::from_u32(if le {
                    u32::from_le_bytes(a)
                } else {
                    u32::from_be_bytes(a)
                })
                .ok_or_else(invalid_batch)
            })
            .collect::<Res<String>>()?;
        return if chunks.remainder().is_empty() {
            Ok(s)
        } else {
            Err(invalid_batch())
        };
    }
    if bytes.starts_with(&[0xff, 0xfe])
        || bytes.starts_with(&[0xfe, 0xff])
        || bytes.first() == Some(&0)
        || bytes.get(1) == Some(&0)
    {
        let le = bytes[0] != 0 && bytes[0] != 0xfe;
        let mut chunks = bytes.chunks_exact(2);
        let s = char::decode_utf16(chunks.by_ref().map(|c| {
            let a = c.try_into().unwrap();
            if le {
                u16::from_le_bytes(a)
            } else {
                u16::from_be_bytes(a)
            }
        }))
        .collect::<Result<String, _>>()
        .map_err(|_| invalid_batch())?;
        return if chunks.remainder().is_empty() {
            Ok(s)
        } else {
            Err(invalid_batch())
        };
    }
    String::from_utf8(bytes).map_err(|_| invalid_batch())
}

#[derive(Default)]
struct BatchProgress {
    completed: String,
    count: usize,
    started: bool,
}
fn execute(args: Args, out: &mut Output, progress: &mut BatchProgress) -> Res<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let o = &args.options;
    let batch = o.op == "batch";
    let input = if batch {
        batch_input(out, deadline)?
    } else {
        String::new()
    };
    let guarded =
        args.window.is_some() || batch || args.socket.is_some() || paths::ipc_socket().exists();
    let socket = args
        .socket
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(paths::ipc_socket);
    let target = if let Some(id) = &args.window {
        if id.starts_with('-') {
            return Err(Failure {
                status: 2,
                ..Failure::new("invalid-target", "expected a numeric window ID")
            });
        }
        ipc::identity(&socket, id, deadline)?
    } else {
        if guarded {
            ipc::lock(&socket, deadline)?;
        }
        (
            args.pid.and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
            args.title.unwrap_or_default(),
        )
    };
    o.validate(&target)?;
    let verify_target = || {
        if let Some(id) = &args.window {
            if ipc::identity(&socket, id, deadline)? != target {
                return Err(Failure::new(
                    "unknown-window",
                    "window identity changed during request",
                ));
            }
        } else if guarded {
            ipc::lock(&socket, deadline)?;
        }
        Ok(())
    };
    let mut recheck = || {
        verify_target()?;
        if let Some(id) = &args.window
            && let Some(permit) = &args.permit
        {
            ipc::claim(&socket, permit, id, o, deadline)?;
        }
        Ok(())
    };
    let mut bus = None;
    let mut snapshot = std::env::var_os("MINDE_A11Y_SNAPSHOT").is_none_or(|v| v != "0");
    let mut request = |op: &Options| -> Res<String> {
        dbus::remaining(deadline)?;
        if batch {
            recheck()?;
        }
        if !op.read_only() {
            snapshot = false;
        }
        if bus.is_none() {
            bus = Some(dbus::Bus::atspi(deadline).map_err(|e| {
                Failure::new(
                    "bus-unavailable",
                    format!("Could not initialize AT-SPI on the session bus: {e}"),
                )
            })?);
        }
        let bus = bus.as_mut().unwrap();

        let mapper = mapping::Mapper {
            socket: &socket,
            window: args.window.as_deref(),
            deadline,
        };
        selector::request(
            bus,
            &target,
            op,
            snapshot,
            &mapper,
            &verify_target,
            &mut recheck,
        )
    };
    if !batch {
        let value = request(o)?;
        if value.len() + 24 > MAX_BODY {
            return Err(Failure::too_large());
        }
        return Ok(format!(r#"{{"ok": true, "result": {value}}}"#));
    }
    let (mut items, count) = Parser::batch(&input).ok_or_else(invalid_batch)?;
    // Reserve the longest size-error envelope (including its newline) before
    // admitting results. A mutation always returns four bytes on success.
    let reserve = partial(&Failure::too_large().json(), count, "").len() + 1;
    progress.started = true;
    let BatchProgress {
        completed,
        count: index,
        ..
    } = progress;
    while !items.eat(']') {
        let op = o.item(items.value(0).ok_or_else(invalid_batch)?)?;
        op.validate(&target)?;
        let used = completed.len() + usize::from(*index > 0) + reserve;
        if !op.read_only() && used + 4 > MAX_BODY {
            return Err(Failure::too_large());
        }
        let value = request(&op)?;
        if used + value.len() > MAX_BODY {
            return Err(Failure::too_large());
        }
        if *index > 0 {
            completed.push(',');
        }
        completed.push_str(&value);
        *index += 1;
        items.eat(',');
    }
    Ok(format!(r#"{{"ok":true,"results":[{completed}]}}"#))
}
fn partial(header: &str, index: usize, completed: &str) -> String {
    format!(r#"{{{header}, "failed_index": {index}, "completed": [{completed}]}}"#)
}
pub fn run_standalone(args: &[OsString], out: &mut Output) -> i32 {
    run_command(args, out, true)
}

fn run_command(args: &[OsString], out: &mut Output, standalone: bool) -> i32 {
    if let Some(text) = help(args, standalone) {
        out.stdout.extend_from_slice(text.as_bytes());
        return 0;
    }
    let args = match Args::parse(args, standalone) {
        Ok(v) => v,
        Err(e) => {
            let program = if standalone { "minde-a11y" } else { "mindectl" };
            let _ = writeln!(out.stderr, "{program}: {}", e.message);
            return e.status;
        }
    };
    let batch = args.options.op == "batch";
    let mut progress = BatchProgress::default();
    let (status, result) = match execute(args, out, &mut progress) {
        Ok(value) => (0, value),
        Err(e) => {
            let BatchProgress {
                completed,
                count: index,
                started,
            } = progress;
            let header = e.json();
            let mut status = e.status;
            let mut error = if batch {
                partial(&header, index, &completed)
            } else if e.code == "response-too-large" {
                format!(r#"{{{header}, "completed": []}}"#)
            } else {
                format!("{{{header}}}")
            };
            let diagnostic =
                if !started && matches!(e.code, "locked" | "unknown-window" | "transport") {
                    format!("mindectl: {}\n", e.message)
                } else {
                    String::new()
                };
            if error.len() + diagnostic.len() + 1 > MAX_BODY {
                status = 1;
                let header = Failure::too_large().json();
                error = if batch {
                    partial(&header, index, &completed)
                } else {
                    format!(r#"{{{header}, "completed": []}}"#)
                };
            } else {
                out.stderr.extend_from_slice(diagnostic.as_bytes());
            }
            (status, error)
        }
    };
    let _ = writeln!(out.stdout, "{result}");
    status
}
