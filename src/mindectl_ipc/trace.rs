// SPDX-License-Identifier: GPL-3.0-or-later

//! One JSON line per `mindectl` call, to learn where agents struggle.
//!
//! Every harness and model goes through this client, so this is the one place
//! that sees them all. Tracing is on while `$XDG_STATE_HOME/minde/trace.jsonl`
//! exists. Text in string literals is dropped before anything is written, and
//! no failure here may change the outcome of a command.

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
    let mut words: Vec<String> = tool.map(str::to_owned).into_iter().collect();
    words.extend(
        arguments
            .iter()
            .map(|word| word.to_string_lossy().into_owned()),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis());
    let callers: Vec<String> = callers().iter().map(|name| quoted(name)).collect();
    let head = format!(
        "{{\"ts_ms\":{now},\"callers\":[{}],\"command\":{},\"arguments\":{}",
        callers.join(","),
        quoted(words.first().map_or("", String::as_str)),
        quoted(&clipped(&redacted_arguments(&words)))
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
        quoted(&clipped(&complaint(out)))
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

/// The error code of a structured reply, else the first line of the message.
fn complaint(out: &Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let is_code = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    for key in ["\"error\":", "\"code\":", "(code . "] {
        for (index, _) in stdout.match_indices(key) {
            let rest = stdout[index + key.len()..].trim_start();
            let rest = rest.strip_prefix('"').unwrap_or(rest);
            let code: String = rest.chars().take_while(|c| is_code(*c)).collect();
            if code.starts_with(|c: char| c.is_ascii_lowercase()) {
                return code;
            }
        }
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = [&stderr, &stdout]
        .iter()
        .flat_map(|text| text.lines())
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .to_owned();
    without_strings(&first)
}

fn is_a11y_option(name: &str) -> bool {
    matches!(
        name,
        "--window"
            | "--pid"
            | "--title"
            | "--role"
            | "--name"
            | "--within-role"
            | "--within-name"
            | "--depth"
            | "--value"
            | "--permit"
            | "--ipc-socket"
            | "--interactive"
            | "--bounds"
            | "--json"
    )
}

fn is_browser_fill_option(name: &str) -> bool {
    matches!(
        name,
        "--window"
            | "--selector"
            | "--name"
            | "--role"
            | "--value"
            | "--permit"
            | "--ipc-socket"
            | "--json"
    )
}

/// Scheme source keeps its structure; elsewhere only options, numbers and
/// names of operations stay readable.  `call send-input!`, `a11y set-text`,
/// and `browser fill` redact all values and unknown flags so typed or numeric
/// secrets can never enter the trace.
fn redacted_arguments(words: &[String]) -> String {
    let command = words.first().map_or("", String::as_str);
    let sensitive_call =
        command == "call" && words.get(1).map(String::as_str) == Some("send-input!");
    let sensitive_set_text =
        command == "a11y" && words.get(1).map(String::as_str) == Some("set-text");
    let sensitive_browser_fill =
        command == "browser" && words.get(1).map(String::as_str) == Some("fill");
    if sensitive_set_text || sensitive_browser_fill {
        let is_known_opt = |w: &str| {
            if sensitive_set_text {
                is_a11y_option(w)
            } else {
                is_browser_fill_option(w)
            }
        };
        let mut kept = Vec::with_capacity(words.len().saturating_sub(1));
        let mut expect_value_for: Option<&str> = None;
        for (index, word) in words.iter().enumerate().skip(1) {
            if index == 1 {
                kept.push(word.clone());
                continue;
            }
            if let Some(opt) = expect_value_for.take() {
                if matches!(opt, "--window" | "--pid" | "--depth") && word.parse::<i64>().is_ok() {
                    kept.push(word.clone());
                } else {
                    kept.push("…".to_owned());
                }
                continue;
            }
            if index == 2 && word.bytes().all(|b| b.is_ascii_digit()) && !word.is_empty() {
                kept.push(word.clone());
            } else if let Some((option, _)) =
                word.split_once('=').filter(|_| word.starts_with("--"))
            {
                if is_known_opt(option) {
                    kept.push(format!("{option}=…"));
                } else {
                    kept.push("…".to_owned());
                }
            } else if is_known_opt(word) {
                kept.push(word.clone());
                if !matches!(word.as_str(), "--interactive" | "--bounds" | "--json") {
                    expect_value_for = Some(word.as_str());
                }
            } else {
                kept.push("…".to_owned());
            }
        }
        return kept.join(" ");
    }
    let scheme =
        !sensitive_call && matches!(command, "eval" | "call" | "guide" | "request" | "wait");
    let named = matches!(
        command,
        "call" | "guide" | "a11y" | "browser" | "help" | "search" | "query" | "doctor"
    );
    let kept: Vec<String> = words
        .iter()
        .enumerate()
        .skip(1)
        .map(|(index, word)| {
            if scheme || (named && index == 1) {
                without_strings(word)
            } else if let Some((option, _)) =
                word.split_once('=').filter(|_| word.starts_with("--"))
            {
                format!("{option}=…")
            } else if word.starts_with('-') || word.parse::<f64>().is_ok() {
                word.clone()
            } else {
                "…".to_owned()
            }
        })
        .collect();
    kept.join(" ")
}

/// TEXT with the contents of every string literal replaced by an ellipsis.
/// Respects Scheme `;...\n` line comments and `#|...|#` block comments so an
/// unmatched quote inside a comment cannot invert string scanning.
fn without_strings(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ';' {
            kept.push(';');
            for next in chars.by_ref() {
                if next == '\n' {
                    kept.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '#' && chars.peek() == Some(&'|') {
            chars.next();
            kept.push_str("#|…|#");
            let mut depth = 1usize;
            while let Some(next) = chars.next() {
                if next == '#' && chars.peek() == Some(&'|') {
                    chars.next();
                    depth += 1;
                } else if next == '|' && chars.peek() == Some(&'#') {
                    chars.next();
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            continue;
        }
        kept.push(c);
        if c == '"' && !kept.ends_with("#\\\"") {
            kept.push('…');
            while let Some(c) = chars.next() {
                match c {
                    '\\' => drop(chars.next()),
                    '"' => {
                        kept.push('"');
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    kept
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
        redacted_arguments(
            &words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn typed_text_never_reaches_the_trace() {
        assert_eq!(
            arguments(&["eval", r#"(begin (wm-type "pass\"word") (wm-click 'left))"#]),
            r#"(begin (wm-type "…") (wm-click 'left))"#
        );
        assert_eq!(
            arguments(&["eval", r#"(wm-type "open end"#]),
            r#"(wm-type "…"#
        );
        assert_eq!(
            arguments(&["eval", r##"(list #\" "x" 1)"##]),
            r##"(list #\" "…" 1)"##
        );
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
        assert_eq!(
            arguments(&["eval", "; comment with \"\n(wm-type \"secret\")"]),
            ";\n(wm-type \"…\")"
        );
        assert_eq!(
            arguments(&["eval", "#| block \" |#(wm-type \"secret\")"]),
            "#|…|#(wm-type \"…\")"
        );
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
    fn a_complaint_is_the_code_or_the_first_line() {
        let mut out = Output::captured();
        out.stderr = b"\nUnbound variable: wm-clik \"title\"\nmore".to_vec();
        assert_eq!(complaint(&out), "Unbound variable: wm-clik \"…\"");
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
