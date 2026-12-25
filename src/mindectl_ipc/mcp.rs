// SPDX-License-Identifier: GPL-3.0-or-later

//! `mindectl mcp`: thin harness-agnostic Model Context Protocol (MCP) stdio
//! transport overlay over `mindectl`.
//!
//! No window-management logic lives here: every tool call dispatches directly
//! through `cli::run` (compositor Scheme policy/commands and out-of-process
//! `a11y`/`browser` bridges).  The sole transport addition over the CLI is
//! returning authorized PNG screenshots inline as MCP `image` content alongside
//! the JSON/text receipt so multimodal agents do not spend a second turn
//! reading the PNG from disk.

use super::browser::json::{self, Json, obj};
use super::browser::ws;
use super::output::Output;
use super::sexp::{self, Datum};
use super::{cli, trace, transport};
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const USAGE: &str = "usage: mindectl mcp\n";
const MAX_REQUEST: usize = 1024 * 1024;
const MAX_ARGS: usize = 256;
const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PROTOCOL_VERSION: &str = "2024-11-05";

const TOOL_DESCRIPTION: &str = concat!(
    "Run a one-shot mindectl command (up to 256 arguments, 1 MiB per request). ",
    "Use query, help, call, eval, surfaces, a11y or browser. ",
    "The tool rejects watch, subscribe, repl, batch, mcp and browser broker. ",
    "Bridge batches cannot read stdin here. ",
    r#"Omit path for an automatic screenshot name, e.g. ["call","screenshot","((window . 0))","--wait","--json"]. "#,
    "An applied receipt from call screenshot, call send-input! or wait may include an ",
    "authorized PNG up to 8 MiB. Inline delivery is best-effort while unlocked. Always check the receipt."
);

pub fn help(arguments: &[OsString]) -> Option<&'static str> {
    match arguments {
        [flag] if flag == "--help" || flag == "-h" => Some(USAGE),
        _ => None,
    }
}

/// `arguments` follow the word `mcp`. Speaks newline-delimited JSON-RPC 2.0 on
/// stdin/stdout per the MCP 2024-11-05 stdio transport specification.
pub fn run(arguments: &[OsString]) -> i32 {
    if !arguments.is_empty() {
        eprint!("{USAGE}");
        return 2;
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    let (mut input, mut output) = (stdin.lock(), stdout.lock());
    let result = transport::with_batch_stream(|| serve(&mut input, &mut output));
    match result {
        Ok(()) => 0,
        Err(error) => {
            if error.kind() != io::ErrorKind::BrokenPipe {
                eprintln!("mindectl mcp: {error}");
            }
            1
        }
    }
}

enum Line {
    Text(Vec<u8>),
    TooLong,
    End,
}

fn read_line(input: &mut impl BufRead) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut seen = false;
    loop {
        let (consumed, done) = {
            let available = input.fill_buf()?;
            if available.is_empty() {
                break;
            }
            seen = true;
            match available.iter().position(|byte| *byte == b'\n') {
                Some(end) => {
                    if !too_long && line.len() + end <= MAX_REQUEST {
                        line.extend_from_slice(&available[..end]);
                    } else {
                        too_long = true;
                    }
                    (end + 1, true)
                }
                None => {
                    if !too_long && line.len() + available.len() <= MAX_REQUEST {
                        line.extend_from_slice(available);
                    } else {
                        too_long = true;
                    }
                    (available.len(), false)
                }
            }
        };
        input.consume(consumed);
        if done {
            break;
        }
    }
    Ok(match (seen, too_long) {
        (false, _) => Line::End,
        (true, true) => Line::TooLong,
        (true, false) => Line::Text(line),
    })
}

fn jsonrpc_ok(id: Json, result: Json) -> Json {
    obj!("jsonrpc" => "2.0", "id" => id, "result" => result)
}

fn jsonrpc_error(id: Json, code: i64, message: &str) -> Json {
    obj!(
        "jsonrpc" => "2.0",
        "id" => id,
        "error" => obj!(
            "code" => Json::Number(code.to_string()),
            "message" => message
        )
    )
}

fn write_json(output: &mut impl Write, payload: &Json) -> io::Result<()> {
    let mut line = payload.compact();
    line.push('\n');
    output.write_all(line.as_bytes())?;
    output.flush()
}

fn is_valid_request_id(id: &Json) -> bool {
    match id {
        Json::String(_) => true,
        Json::Number(raw) => raw.parse::<i64>().is_ok(),
        _ => false,
    }
}

fn tool_schema() -> Json {
    obj!(
        "tools" => Json::Array(vec![obj!(
            "name" => "minde",
            "description" => TOOL_DESCRIPTION,
            "inputSchema" => obj!(
                "type" => "object",
                "properties" => obj!(
                    "args" => obj!(
                        "type" => "array",
                        "items" => obj!("type" => "string"),
                        "minItems" => Json::Number("1".into()),
                        "maxItems" => Json::Number(MAX_ARGS.to_string()),
                        "description" => "mindectl CLI arguments, e.g. [\"query\",\"windows\",\"--json\"], [\"surfaces\",\"0\"], [\"call\",\"send-input!\",\"((window . 0) (steps . ((click 320 240))) (wait-quiet . #t) (screenshot . focused) (grid . #t))\",\"--wait\",\"--json\"], or [\"a11y\",\"tree\",\"0\",\"--interactive\"]"
                    )
                ),
                "required" => Json::Array(vec![Json::from("args")]),
                "additionalProperties" => false
            )
        )])
    )
}

fn next_positional<'a, I>(words: &mut I) -> Option<&'a str>
where
    I: Iterator<Item = &'a str>,
{
    while let Some(word) = words.next() {
        if matches!(
            word,
            "--count" | "--revision" | "--request-id" | "--session" | "--timeout-ms"
        ) {
            let _ = words.next();
            continue;
        }
        if word.starts_with("--") {
            continue;
        }
        return Some(word);
    }
    None
}

/// Identifies the subcommand word, skipping leading options that take operands,
/// and rejects interactive or nested server subcommands before dispatch.
fn rejected_subcommand(arguments: &[OsString]) -> Option<&'static str> {
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if matches!(
            word.to_str(),
            Some("--count" | "--revision" | "--request-id" | "--session" | "--timeout-ms")
        ) {
            words.next();
            continue;
        }
        if word.as_encoded_bytes().starts_with(b"--") {
            continue;
        }
        return match word.to_str() {
            Some("mcp") => Some("nested mcp is not supported"),
            Some("batch") => Some("batch is not available inside mcp"),
            Some("subscribe") => Some("subscribe is not available inside mcp"),
            Some("watch") => Some("watch is not available inside mcp"),
            Some("repl") => Some("repl is not available inside mcp"),
            Some("browser") if words.next().and_then(|w| w.to_str()) == Some("broker") => {
                Some("browser broker is not available inside mcp")
            }
            _ => None,
        };
    }
    None
}

/// Whether this command is allowed to inline a returned screenshot PNG.
fn may_attach_screenshot(arguments: &[OsString]) -> bool {
    let mut words = arguments.iter().filter_map(|w| w.to_str());
    match next_positional(&mut words) {
        Some("wait") => true,
        Some("call") => matches!(
            next_positional(&mut words),
            Some("screenshot" | "send-input!")
        ),
        _ => false,
    }
}

/// Extracts an applied screenshot path from either `--json` or `--scheme`
/// control-action stdout, requiring matching operation provenance
/// (`screenshot` -> `path`, `input-sequence` -> `screenshot`) and no error.
fn extract_applied_screenshot_path(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(parsed) = json::parse(trimmed.as_bytes())
        && parsed.get("status").and_then(|v| v.string().ok()) == Some("applied")
        && parsed
            .get("error")
            .is_none_or(|e| matches!(e, Json::Null | Json::Bool(false)))
        && let Some(val) = parsed.get("value")
    {
        let op = val.get("operation").and_then(|v| v.string().ok())?;
        let key = match op {
            "screenshot" => "path",
            "input-sequence" => "screenshot",
            _ => return None,
        };
        let path = val.get(key).and_then(|v| v.string().ok())?;
        return (!path.is_empty()).then(|| path.to_owned());
    }
    if let Ok(datum) = sexp::read_one(trimmed) {
        let receipt = match &datum {
            Datum::List(items, None) if items.len() == 2 && items[0].is_sym("ok") => &items[1],
            other => other,
        };
        let has_error = receipt
            .assq_ref("error")
            .is_some_and(|e| !matches!(*e, Datum::Bool(false)) && !e.is_sym("null"));
        if !has_error
            && receipt
                .assq_ref("status")
                .is_some_and(|s| s.is_sym("applied"))
            && let Some(value) = receipt.assq_ref("value")
        {
            let key = match value.assq_ref("operation").as_deref() {
                Some(op) if op.is_sym("screenshot") => "path",
                Some(op) if op.is_sym("input-sequence") => "screenshot",
                _ => return None,
            };
            if let Some(Datum::Str(path)) = value.assq_ref(key).as_deref()
                && !path.is_empty()
            {
                return Some(path.clone());
            }
        }
    }
    None
}

fn compositor_is_unlocked() -> bool {
    let mut out = Output::captured();
    let args = [
        OsString::from("eval"),
        OsString::from("(wm-session-locked?)"),
        OsString::from("--scheme"),
    ];
    let code = cli::run(&args, &mut out);
    code == 0 && String::from_utf8_lossy(&out.stdout).trim() == "(ok #f)"
}

fn authorized_screenshot_dir() -> Option<PathBuf> {
    let mut out = Output::captured();
    let args = [
        OsString::from("eval"),
        OsString::from("(wm-screenshot-directory)"),
        OsString::from("--scheme"),
    ];
    let code = cli::run(&args, &mut out);
    if code != 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let datum = sexp::read_one(text.trim()).ok()?;
    let Datum::List(items, None) = datum else {
        return None;
    };
    if items.len() != 2 || !items[0].is_sym("ok") {
        return None;
    }
    let Datum::Str(dir) = &items[1] else {
        return None;
    };
    let path = PathBuf::from(dir);
    path.is_absolute().then_some(path)
}

fn openat_fd(dir_fd: libc::c_int, name: &CString, flags: libc::c_int) -> Option<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and `openat` returns either -1 or a new owned fd.
    let raw = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
    if raw < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    }
}

/// Pins `shot_dir` with `O_DIRECTORY | O_NOFOLLOW` and walks every relative
/// component with `openat(..., O_NOFOLLOW | O_NONBLOCK)` so neither parent
/// directory swaps nor leaf symlinks nor FIFOs can escape or stall the read.
fn read_verified_png(path_str: &str, shot_dir: &Path) -> Option<Vec<u8>> {
    let path = Path::new(path_str);
    if !path.is_absolute()
        || !shot_dir.is_absolute()
        || path.extension().and_then(|e| e.to_str()) != Some("png")
    {
        return None;
    }
    let rel = path.strip_prefix(shot_dir).ok()?;
    let mut parts: Vec<CString> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                parts.push(CString::new(seg.as_bytes()).ok()?);
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }

    // Pin the trusted screenshot directory without following a symlinked root.
    let dir_c = CString::new(shot_dir.as_os_str().as_bytes()).ok()?;
    let mut cur_fd = openat_fd(
        libc::AT_FDCWD,
        &dir_c,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )?;

    // Walk any intermediate subdirectories with O_NOFOLLOW on every segment.
    let (leaf, parents) = parts.split_last()?;
    for seg in parents {
        cur_fd = openat_fd(
            std::os::fd::AsRawFd::as_raw_fd(&cur_fd),
            seg,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )?;
    }

    // Open the final PNG leaf relative to the pinned parent fd with O_NOFOLLOW
    // and O_NONBLOCK (so a FIFO replacement cannot hang the server before fstat).
    let leaf_fd = openat_fd(
        std::os::fd::AsRawFd::as_raw_fd(&cur_fd),
        leaf,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )?;
    let mut file = File::from(leaf_fd);
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.len() > MAX_PNG_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(fd_meta.len() as usize);
    Read::by_ref(&mut file)
        .take((MAX_PNG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_PNG_BYTES || bytes.len() < PNG_MAGIC.len() || &bytes[..8] != PNG_MAGIC {
        return None;
    }
    Some(bytes)
}

fn try_inline_screenshot(arguments: &[OsString], stdout: &str) -> Option<String> {
    if !may_attach_screenshot(arguments) {
        return None;
    }
    let path = extract_applied_screenshot_path(stdout)?;
    if !compositor_is_unlocked() {
        return None;
    }
    let shot_dir = authorized_screenshot_dir()?;
    let bytes = read_verified_png(&path, &shot_dir)?;
    // Recheck lock state after reading so a lock race never returns desktop pixels.
    if !compositor_is_unlocked() {
        return None;
    }
    Some(ws::base64(&bytes))
}

struct Session {
    initialized: bool,
}

impl Session {
    fn new() -> Self {
        Self { initialized: false }
    }

    fn handle_tool_call(&self, id: Json, params: Option<&Json>) -> Json {
        if !self.initialized {
            return jsonrpc_error(id, -32002, "server not initialized");
        }
        let Some(params) = params else {
            return jsonrpc_error(id, -32602, "missing params");
        };
        let Ok(name) = params.field("name").and_then(Json::string) else {
            return jsonrpc_error(id, -32602, "params.name must be a string");
        };
        if name != "minde" {
            return jsonrpc_error(id, -32602, "unknown tool; only 'minde' is registered");
        }
        let Some(Json::Object(arg_fields)) = params.get("arguments") else {
            return jsonrpc_error(id, -32602, "params.arguments must be an object");
        };
        if arg_fields.iter().any(|(k, _)| k.as_str() != Some("args")) {
            return jsonrpc_error(
                id,
                -32602,
                "params.arguments only accepts the 'args' property",
            );
        }
        let Some(args_val) = params.get("arguments").and_then(|a| a.get("args")) else {
            return jsonrpc_error(id, -32602, "params.arguments.args must be a string array");
        };
        let Ok(items) = args_val.array() else {
            return jsonrpc_error(id, -32602, "params.arguments.args must be an array");
        };
        if items.is_empty() || items.len() > MAX_ARGS {
            return jsonrpc_error(
                id,
                -32602,
                "params.arguments.args must contain between 1 and 256 strings",
            );
        }
        let mut os_args = Vec::with_capacity(items.len());
        for item in items {
            let Ok(s) = item.string() else {
                return jsonrpc_error(id, -32602, "every element of args must be a string");
            };
            if s.contains('\0') {
                return jsonrpc_error(id, -32602, "args must not contain NUL bytes");
            }
            os_args.push(OsString::from(s));
        }

        if let Some(reason) = rejected_subcommand(&os_args) {
            return jsonrpc_ok(
                id,
                obj!(
                    "content" => Json::Array(vec![obj!(
                        "type" => "text",
                        "text" => format!("mindectl mcp: {reason}")
                    )]),
                    "isError" => true
                ),
            );
        }

        let mut out = Output::captured();
        trace::begin(None, &os_args);
        let code = cli::run(&os_args, &mut out);
        trace::end(Some(code), &out);

        let stdout_str = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr_str = String::from_utf8_lossy(&out.stderr).into_owned();
        let text = match (stdout_str.trim().is_empty(), stderr_str.trim().is_empty()) {
            (false, true) => stdout_str.clone(),
            (true, false) => stderr_str,
            (false, false) => format!("{stdout_str}\n[stderr]\n{stderr_str}"),
            (true, true) => format!("exit {code}"),
        };

        let mut content = vec![obj!("type" => "text", "text" => text)];
        if code == 0
            && let Some(b64) = try_inline_screenshot(&os_args, &stdout_str)
        {
            content.push(obj!(
                "type" => "image",
                "data" => b64,
                "mimeType" => "image/png"
            ));
        }
        jsonrpc_ok(
            id,
            obj!(
                "content" => Json::Array(content),
                "isError" => code != 0
            ),
        )
    }

    fn dispatch(&mut self, raw: &[u8]) -> Option<Json> {
        let parsed = match json::parse(raw) {
            Ok(v) => v,
            Err(_) => return Some(jsonrpc_error(Json::Null, -32700, "parse error")),
        };
        if !matches!(parsed, Json::Object(_)) {
            return Some(jsonrpc_error(
                Json::Null,
                -32600,
                "invalid request: expected JSON object",
            ));
        }
        let id = parsed.get("id").cloned();
        if let Some(ref req_id) = id
            && !is_valid_request_id(req_id)
        {
            return Some(jsonrpc_error(
                Json::Null,
                -32600,
                "invalid request: id must be a string or integer",
            ));
        }
        if parsed.get("jsonrpc").and_then(|v| v.string().ok()) != Some("2.0") {
            return Some(jsonrpc_error(
                id.unwrap_or(Json::Null),
                -32600,
                "invalid request: jsonrpc must be \"2.0\"",
            ));
        }
        let Some(method) = parsed.get("method").and_then(|v| v.string().ok()) else {
            return Some(jsonrpc_error(
                id.unwrap_or(Json::Null),
                -32600,
                "invalid request: missing method",
            ));
        };
        // JSON-RPC notifications carry no id and must not receive a response.
        let id = id?;
        let params = parsed.get("params");
        Some(match method {
            "initialize" => {
                self.initialized = true;
                jsonrpc_ok(
                    id,
                    obj!(
                        "protocolVersion" => PROTOCOL_VERSION,
                        "capabilities" => obj!("tools" => obj!()),
                        "serverInfo" => obj!(
                            "name" => "minde-mcp",
                            "version" => env!("CARGO_PKG_VERSION")
                        )
                    ),
                )
            }
            "ping" => jsonrpc_ok(id, obj!()),
            "tools/list" => {
                if !self.initialized {
                    jsonrpc_error(id, -32002, "server not initialized")
                } else {
                    jsonrpc_ok(id, tool_schema())
                }
            }
            "tools/call" => self.handle_tool_call(id, params),
            _ => jsonrpc_error(id, -32601, "method not found"),
        })
    }
}

fn serve(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
    let mut session = Session::new();
    loop {
        let line = match read_line(input)? {
            Line::End => return Ok(()),
            Line::TooLong => {
                write_json(
                    output,
                    &jsonrpc_error(Json::Null, -32600, "request exceeds 1 MiB"),
                )?;
                continue;
            }
            Line::Text(text) => text,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(reply) = session.dispatch(&line) {
            write_json(output, &reply)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "minde-mcp-unit-{tag}-{}-{}",
            std::process::id(),
            transport::now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn extracts_screenshot_from_applied_screenshot_or_input_sequence_only() {
        let json_shot =
            r#"{"status":"applied","value":{"operation":"screenshot","path":"/tmp/shot/a.png"}}"#;
        assert_eq!(
            extract_applied_screenshot_path(json_shot).as_deref(),
            Some("/tmp/shot/a.png")
        );
        let json_seq = r#"{"status":"applied","value":{"operation":"input-sequence","screenshot":"/tmp/shot/b.png"}}"#;
        assert_eq!(
            extract_applied_screenshot_path(json_seq).as_deref(),
            Some("/tmp/shot/b.png")
        );
        // Unrelated operation with a path/screenshot key must be ignored.
        let json_other = r#"{"status":"applied","value":{"operation":"focus-window!","path":"/tmp/shot/x.png"}}"#;
        assert_eq!(extract_applied_screenshot_path(json_other), None);
        // Error receipt or error-bearing envelope must be ignored.
        let json_err = r#"{"status":"error","error":{"code":"operation-failed"},"value":{"operation":"screenshot","path":"/tmp/shot/c.png"}}"#;
        assert_eq!(extract_applied_screenshot_path(json_err), None);

        let scheme_ok = r#"(ok ((status . applied) (value . ((operation . input-sequence) (screenshot . "/tmp/shot/d.png")))))"#;
        assert_eq!(
            extract_applied_screenshot_path(scheme_ok).as_deref(),
            Some("/tmp/shot/d.png")
        );
        let scheme_pending = r#"(ok ((status . pending) (value . ((operation . screenshot) (path . "/tmp/shot/e.png")))))"#;
        assert_eq!(extract_applied_screenshot_path(scheme_pending), None);
    }

    #[test]
    fn verified_png_rejects_symlinks_parent_links_fifos_traversal_and_non_png() {
        let base = unique_dir("png");
        let dir = base.join("shots");
        let outside_dir = base.join("outside");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let outside = outside_dir.join("secret.png");
        let mut valid_png = PNG_MAGIC.to_vec();
        valid_png.extend_from_slice(b"mock-body");
        fs::write(&outside, &valid_png).unwrap();

        let inside = dir.join("ok.png");
        fs::write(&inside, &valid_png).unwrap();
        assert_eq!(
            read_verified_png(inside.to_str().unwrap(), &dir).as_deref(),
            Some(valid_png.as_slice())
        );

        // Leaf symlink pointing outside must be refused.
        let link = dir.join("link.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(read_verified_png(link.to_str().unwrap(), &dir).is_none());

        // Intermediate directory symlink pointing outside must be refused.
        let sub_link = dir.join("sub");
        std::os::unix::fs::symlink(&outside_dir, &sub_link).unwrap();
        assert!(read_verified_png(sub_link.join("secret.png").to_str().unwrap(), &dir).is_none());

        // Parent traversal component must be refused.
        let traversal = format!("{}/../outside/secret.png", dir.display());
        assert!(read_verified_png(&traversal, &dir).is_none());

        // FIFO named *.png must fail immediately without blocking.
        let fifo = dir.join("pipe.png");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(read_verified_png(fifo.to_str().unwrap(), &dir).is_none());

        // Non-PNG bytes with .png extension must be refused.
        let bad = dir.join("bad.png");
        fs::write(&bad, b"not a png").unwrap();
        assert!(read_verified_png(bad.to_str().unwrap(), &dir).is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_nested_and_interactive_subcommands_and_handles_leading_options() {
        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(rejected_subcommand(&os(&["mcp"])).is_some());
        assert!(rejected_subcommand(&os(&["batch"])).is_some());
        assert!(rejected_subcommand(&os(&["subscribe", "--events"])).is_some());
        assert!(rejected_subcommand(&os(&["watch"])).is_some());
        assert!(rejected_subcommand(&os(&["repl"])).is_some());
        assert!(rejected_subcommand(&os(&["browser", "broker"])).is_some());
        assert!(rejected_subcommand(&os(&["query", "windows", "--json"])).is_none());
        assert!(may_attach_screenshot(&os(&[
            "--json",
            "call",
            "screenshot",
            "()"
        ])));
        assert!(may_attach_screenshot(&os(&[
            "call",
            "--wait",
            "send-input!",
            "()"
        ])));
        assert!(!may_attach_screenshot(&os(&[
            "eval",
            "(wm-screenshot-directory)"
        ])));
    }

    #[test]
    fn protocol_enforces_jsonrpc_envelope_and_initialization_gate() {
        let mut session = Session::new();

        // Calling tools/list before initialize returns -32002.
        let early = session
            .dispatch(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        assert!(early.get("error").is_some());

        // Non-object and missing jsonrpc return -32600.
        assert!(session.dispatch(b"{}").unwrap().get("error").is_some());
        assert!(session.dispatch(b"[]").unwrap().get("error").is_some());
        assert!(
            session
                .dispatch(br#"{"id":1,"method":"ping"}"#)
                .unwrap()
                .get("error")
                .is_some()
        );
        // Invalid id type returns -32600.
        assert!(
            session
                .dispatch(br#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#)
                .unwrap()
                .get("error")
                .is_some()
        );

        let init = session
            .dispatch(br#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#)
            .unwrap();
        assert_eq!(
            init.get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(|v| v.string().ok()),
            Some("2024-11-05")
        );
        assert!(
            session
                .dispatch(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );

        let tools = session
            .dispatch(br#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
            .unwrap();
        assert_eq!(
            tools
                .get("result")
                .and_then(|r| r.get("tools"))
                .and_then(|t| t.array().ok())
                .and_then(|arr| arr.first())
                .and_then(|t| t.get("name"))
                .and_then(|n| n.string().ok()),
            Some("minde")
        );

        // Extra argument property rejected by additionalProperties check.
        let extra = session
            .dispatch(br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"minde","arguments":{"args":["help"],"extra":1}}}"#)
            .unwrap();
        assert!(extra.get("error").is_some());
    }
}
