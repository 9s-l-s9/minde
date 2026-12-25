// SPDX-License-Identifier: GPL-3.0-or-later

//! One JSON line per `mindectl` call, to learn where agents struggle.
//!
//! Every harness and model goes through this client, so this is the one place
//! that sees them all. Tracing is on while `$XDG_STATE_HOME/minde/trace.jsonl`
//! exists. Only recognized command syntax is recorded. Tracing must never
//! change the outcome of a command.

use super::output::Output;
use super::paths;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_FILE: u64 = 100 << 20;
const MAX_TEXT: usize = 600;

struct Pending {
    file: std::fs::File,
    started: Instant,
    head: String,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

fn path() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let state = set("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/state")))?;
    Some(state.join("minde/trace.jsonl"))
}

/// Remembers the call if tracing is on. TOOL names a standalone entry point.
pub fn begin(tool: Option<&str>, arguments: &[OsString]) {
    let Some(file) = path().and_then(|path| {
        std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()
    }) else {
        return;
    };
    let usable = file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.uid() == paths::effective_uid() && m.len() < MAX_FILE);
    if !usable {
        return;
    }
    let words: Vec<_> = tool
        .into_iter()
        .chain(
            arguments
                .iter()
                .map(|word| word.to_str().unwrap_or_default()),
        )
        .collect();
    let (command, arguments) = redacted_call(&words);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis());
    let callers: Vec<String> = callers().iter().map(|name| quoted(name)).collect();
    let head = format!(
        "{{\"ts_ms\":{now},\"callers\":[{}],\"command\":{},\"arguments\":{}",
        callers.join(","),
        quoted(command),
        quoted(&clipped(&arguments))
    );
    if let Ok(mut pending) = PENDING.lock() {
        *pending = Some(Pending {
            file,
            started: Instant::now(),
            head,
        });
    }
}

/// Appends the line. CODE is absent when the Guile client takes over.
pub fn end(code: Option<i32>, out: &Output) {
    let Some(mut call) = PENDING.lock().ok().and_then(|mut pending| pending.take()) else {
        return;
    };
    let result = match code {
        None => "delegated",
        Some(0) if out.stdout.trim_ascii() == b"#f" => "refused",
        Some(0) => "ok",
        Some(_) => "error",
    };
    let error = if result == "error" {
        quoted(complaint(out))
    } else {
        "null".to_owned()
    };
    let line = format!(
        "{},\"ms\":{},\"result\":\"{result}\",\"code\":{},\"error\":{error}}}\n",
        call.head,
        call.started.elapsed().as_millis(),
        code.map_or("null".to_owned(), |code| code.to_string()),
    );
    let _ = call.file.write_all(line.as_bytes());
}

/// Never copy a diagnostic line. Even a code-shaped string can come from
/// user input (for example an exception thrown by eval).
fn complaint(out: &Output) -> &str {
    let stdout = std::str::from_utf8(&out.stdout).unwrap_or_default();
    for key in ["\"error\":", "\"code\":", "(code . "] {
        for rest in stdout.split(key).skip(1) {
            let code = rest
                .trim_start()
                .trim_start_matches('"')
                .split(['"', ')', ' ', ','])
                .next()
                .unwrap_or_default();
            if matches!(
                code,
                "invalid-argument"
                    | "invalid-path"
                    | "invalid-step"
                    | "invalid-request-id"
                    | "invalid-result"
                    | "request-id-conflict"
                    | "session-mismatch"
                    | "stale-state"
                    | "unknown-command"
                    | "unknown-window"
                    | "unknown-group"
                    | "unknown-layout"
                    | "unknown-frame"
                    | "dynamic-layout"
                    | "locked"
                    | "destination-exists"
                    | "target-unavailable"
                    | "target-changed"
                    | "operation-failed"
                    | "execution-failed"
                    | "postcondition-failed"
                    | "request-rejected"
                    | "outcome-unknown"
                    | "timeout"
                    | "transport"
                    | "connection-failed"
                    | "invalid-reply"
                    | "client-error"
                    | "not-found"
                    | "ambiguous"
                    | "disabled"
                    | "unsupported-action"
                    | "tree-limit"
                    | "invalid-selector"
                    | "invalid-target"
                    | "invalid-operation"
                    | "invalid-option"
                    | "invalid-batch"
                    | "missing-value"
                    | "missing-action"
                    | "response-too-large"
                    | "unverified-target"
                    | "debug-unavailable"
                    | "denied-app"
                    | "browser-error"
                    | "javascript-error"
                    | "stale-target"
                    | "stale-snapshot"
            ) {
                return code;
            }
        }
    }
    if out.stderr.trim_ascii().is_empty() && out.stdout.trim_ascii().is_empty() {
        "no-diagnostic"
    } else {
        "unclassified"
    }
}

fn known_command(word: &str) -> bool {
    matches!(
        word,
        "eval"
            | "capabilities"
            | "help"
            | "search"
            | "query"
            | "request"
            | "guide"
            | "call"
            | "wait"
            | "events-since"
            | "watch"
            | "batch"
            | "mcp"
            | "a11y"
            | "browser"
            | "surfaces"
            | "repl"
            | "check-config"
            | "subscribe"
            | "doctor"
            | "report"
    )
}

fn known_operation(command: &str, word: &str) -> bool {
    match command {
        "browser" => word == "broker" || super::browser::OPS.contains(&word),
        "a11y" => super::a11y::OPS.contains(&word),
        "query" => matches!(word, "desktop" | "windows" | "state"),
        "doctor" => word == "screencast",
        "call" | "help" => matches!(
            word,
            "desktop-snapshot"
                | "windows"
                | "focus-window!"
                | "switch-group!"
                | "move-window-to-group!"
                | "set-window-floating!"
                | "set-window-fullscreen!"
                | "split-frame!"
                | "apply-layout!"
                | "resize-frame-width!"
                | "arrange-pair!"
                | "close-window!"
                | "screenshot"
                | "send-input!"
        ),
        _ => false,
    }
}

/// Keep only syntax whose role we can establish. In particular, Scheme
/// source is opaque: a symbol, a number or a comment can contain input just
/// as easily as a quoted string. Unknown options make later roles ambiguous.
fn redacted_call<'a>(words: &[&'a str]) -> (&'a str, String) {
    let mut command = "";
    let mut operation = None;
    // With a named target, even a preceding numeric positional argument
    // can be an eval expression (minde-browser eval 123 --window 42).
    let mut target = words.iter().any(|w| {
        matches!(*w, "--window" | "--pid") || w.starts_with("--window=") || w.starts_with("--pid=")
    });
    let mut kept = Vec::new();
    let mut rest = words.iter();
    while let Some(&word) = rest.next() {
        if matches!(
            word,
            "--machine"
                | "--scheme"
                | "--json"
                | "--backtrace"
                | "--live"
                | "--wait"
                | "--framed"
                | "--events"
                | "--all"
                | "--interactive"
                | "--bounds"
                | "--chromium"
        ) {
            kept.push(word.to_owned());
            continue;
        }
        let (name, joined) = word
            .split_once('=')
            .map_or((word, false), |(name, _)| (name, true));
        if matches!(
            name,
            "--session"
                | "--revision"
                | "--request-id"
                | "--timeout-ms"
                | "--count"
                | "--output"
                | "--window"
                | "--pid"
                | "--title"
                | "--ipc-socket"
                | "--permit"
                | "--name"
                | "--role"
                | "--within-name"
                | "--within-role"
                | "--depth"
                | "--action"
                | "--value"
                | "--selector"
                | "--expression"
                | "--file"
                | "--user-data-dir"
        ) {
            if joined {
                kept.push(format!("{name}=…"));
            } else {
                kept.push(name.to_owned());
                if rest.next().is_some() {
                    kept.push("…".to_owned());
                }
            }
            continue;
        }
        if command.is_empty() {
            if !known_command(word) {
                return ("…", "…".into());
            }
            command = word;
        } else if word.starts_with('-') || operation == Some("broker") {
            kept.push("…".to_owned());
            break;
        } else if operation.is_none() && known_operation(command, word) {
            operation = Some(word);
            kept.push(word.to_owned());
        } else if !target && !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
            // Keep an ID only in an unambiguous target slot. In particular,
            // a stray PIN after a selector is not a trusted window ID.
            let is_id = match command {
                "surfaces" => true,
                "browser" if operation.is_none() => rest
                    .as_slice()
                    .first()
                    .is_some_and(|op| super::browser::OPS.contains(op)),
                "a11y" | "browser" => {
                    operation.is_some() && kept.last().map(String::as_str) == operation
                }
                _ => false,
            };
            target = true;
            kept.push(if is_id { word } else { "…" }.to_owned());
        } else {
            // No later positional word can be trusted as an operation or ID.
            target = true;
            operation = Some("");
            kept.push("…".to_owned());
        }
    }
    (command, kept.join(" "))
}

fn clipped(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

fn quoted(text: &str) -> String {
    let mut json = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            c if c < ' ' => json.push_str(&format!("\\u{:04x}", c as u32)),
            c => json.push(c),
        }
    }
    json.push('"');
    json
}

/// The processes above this one as `name:pid`, nearest first. Interpreters
/// appear under the name of their script.
fn callers() -> Vec<String> {
    let mut found = Vec::new();
    // SAFETY: getppid has no preconditions.
    let mut pid = unsafe { libc::getppid() };
    while pid > 1 && found.len() < 12 {
        let read = |name: &str| std::fs::read(format!("/proc/{pid}/{name}")).unwrap_or_default();
        let stat = String::from_utf8_lossy(&read("stat")).into_owned();
        let Some((left, right)) = stat.rsplit_once(')') else {
            break;
        };
        let mut name = left.split_once('(').map_or("", |(_, name)| name).to_owned();
        let interpreter = [
            "node",
            "bun",
            "python",
            "guile",
            "MainThread",
            ".guile",
            "deno",
        ];
        if interpreter.iter().any(|prefix| name.starts_with(prefix)) {
            let command = read("cmdline");
            let script = command
                .split(|byte| *byte == 0)
                .skip(1)
                .map(String::from_utf8_lossy)
                .find(|word| word.starts_with('/'));
            if let Some(script) = script {
                name = script.rsplit('/').next().unwrap_or_default().to_owned();
            }
        }
        found.push(format!("{name}:{pid}"));
        let parent = right.split_whitespace().nth(1);
        pid = parent.and_then(|parent| parent.parse().ok()).unwrap_or(0);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(words: &[&str]) -> String {
        redacted_call(words).1
    }

    #[test]
    fn typed_text_never_reaches_the_trace() {
        assert_eq!(
            arguments(&[
                "a11y",
                "set-text",
                "7",
                "--role",
                "text",
                "--value=secret",
                "secret"
            ]),
            "set-text 7 --role … --value=… …"
        );
        let pin_trace = arguments(&[
            "a11y", "set-text", "42", "--name", "PIN", "--value", "123456",
        ]);
        assert_eq!(pin_trace, "set-text 42 --name … --value …");
        assert!(!pin_trace.contains("123456"));
        let stray_pin = arguments(&["a11y", "set-text", "42", "--name", "PIN", "123456"]);
        assert_eq!(stray_pin, "set-text 42 --name … …");
        assert!(!stray_pin.contains("123456"));
        let secret_flag = arguments(&["a11y", "set-text", "42", "--SECRET"]);
        assert_eq!(secret_flag, "set-text 42 …");
        assert!(!secret_flag.contains("SECRET"));
        let browser_pin = arguments(&[
            "browser",
            "fill",
            "0",
            "--selector",
            "#pin",
            "--value",
            "123456",
        ]);
        assert_eq!(browser_pin, "fill 0 --selector … --value …");
        assert!(!browser_pin.contains("123456"));
        assert_eq!(arguments(&["check-config", "/home/me/x.scm"]), "…");
        let send_input_trace = arguments(&[
            "call",
            "send-input!",
            "; \"\n((window . 0) (steps . ((type \"secret-1\") (replace \"secret-2\"))))",
            "--wait",
        ]);
        assert_eq!(send_input_trace, "send-input! … --wait");
        assert!(!send_input_trace.contains("secret"));
    }

    #[test]
    fn reordered_and_attached_options_never_expose_values() {
        for (words, expected) in [
            (
                &[
                    "browser",
                    "42",
                    "fill",
                    "--selector=#pin",
                    "--value",
                    "123456",
                ][..],
                "42 fill --selector=… --value …",
            ),
            (
                &["browser", "--json", "eval", "--window", "42", "123456"],
                "--json eval --window … …",
            ),
            (
                &["browser", "eval", "42", "--expression=secret"],
                "eval 42 --expression=…",
            ),
            (
                &[
                    "a11y",
                    "--role",
                    "entry",
                    "set-text",
                    "--window=42",
                    "--value",
                    "--json",
                ],
                "--role … set-text --window=… --value …",
            ),
            (
                &[
                    "call",
                    "--session",
                    "secret",
                    "--wait",
                    "send-input!",
                    "123456",
                ],
                "--session … --wait send-input! …",
            ),
            (
                &["browser", "42", "--json", "fill", "--value=123456"],
                "… --json fill --value=…",
            ),
            (
                &["browser", "eval", "42", "--json", "123456"],
                "eval 42 --json …",
            ),
            (&["eval", "-h"], "…"),
            (&["eval", "--json", "(wm-type secret)"], "--json …"),
            (&["search", "secret"], "…"),
        ] {
            assert_eq!(arguments(words), expected, "{words:?}");
        }
        assert_eq!(
            redacted_call(&[
                "--json",
                "call",
                "--request-id=secret",
                "send-input!",
                "123456"
            ]),
            ("call", "--json --request-id=… send-input! …".into())
        );
        for words in [
            &["--secret", "123456"][..],
            &["secret", "--json", "123456"],
            &["a11y", "set-text", "42", "--secret=123456"],
            &["browser", "42", "eval", "--", "--secret", "123456"],
            &["browser", "--window=42", "eval", "123456"],
            &["browser", "eval", "123456", "--window", "42"],
            &["a11y", "set-text", "--name", "PIN", "123456"],
            &["browser", "fill", "--unknown", "123456", "--value=secret"],
            &["browser", "fill", "--selector", "#pin", "123456"],
            &["browser", "eval", "--expression=secret", "123456"],
            &["call", "send-input!", "--secret", "123456"],
            &["--scheme", "eval", "; \"\n(wm-type \"secret\")"],
            &["--machine", "eval", "#| block \" |#(wm-type \"secret\")"],
            &["eval", "123456"],
        ] {
            let (command, args) = redacted_call(words);
            for secret in ["secret", "123456"] {
                assert!(
                    !command.contains(secret) && !args.contains(secret),
                    "{words:?}"
                );
            }
        }
    }

    #[test]
    fn a_complaint_only_reports_known_codes() {
        let mut out = Output::captured();
        assert_eq!(complaint(&out), "no-diagnostic");
        out.stderr = b"unrecognized arguments: secret 123456\nmore".to_vec();
        assert_eq!(complaint(&out), "unclassified");
        out.stdout = br#"{"error":"secret","message":"(code . secret)"}"#.to_vec();
        assert_eq!(complaint(&out), "unclassified");
        out.stdout = br#"{"ok": false, "error": "not-found", "message": "m"}"#.to_vec();
        assert_eq!(complaint(&out), "not-found");
        out.stdout = br#"{"status":"error","error":{"code":"invalid-path"}}"#.to_vec();
        assert_eq!(complaint(&out), "invalid-path");
        out.stdout = b"((status . error) (error (code . stale-state)))".to_vec();
        assert_eq!(complaint(&out), "stale-state");
    }

    #[test]
    fn quoted_text_is_json() {
        assert_eq!(quoted("a\"\\\n"), "\"a\\\"\\\\\\u000a\"");
    }
}
