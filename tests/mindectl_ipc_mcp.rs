// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end tests for `mindectl mcp` stdio transport and screenshot inlining.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "minde-mcp-e2e-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spawn_mock_ipc(
    dir: &TempDir,
    shot_dir: PathBuf,
    shot_path: PathBuf,
    locked: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let sock = dir.0.join("minde-ipc.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut req = String::new();
            let _ = stream.read_to_string(&mut req);
            let req = req.trim();
            let reply = if req.contains("wm-session-locked?") {
                if locked.load(Ordering::SeqCst) {
                    "(ok #t)\n".to_owned()
                } else {
                    "(ok #f)\n".to_owned()
                }
            } else if req.contains("wm-screenshot-directory") {
                format!("(ok \"{}\")\n", shot_dir.display())
            } else if req.contains("windows-snapshot") {
                "(ok ((windows . #())))\n".to_owned()
            } else if req.contains("new-action-request") {
                "(ok ((session . \"s1\") (revision . 1) (request-id . \"s1:1\")))\n".to_owned()
            } else if req.contains("perform-action!") || req.contains("action-status") {
                let operation = if req.contains("send-input!") || req.contains("action-status") {
                    "input-sequence"
                } else {
                    "screenshot"
                };
                format!(
                    "(ok ((schema-version . 1) (session . \"s1\") (request-id . \"s1:1\") (status . applied) (revision . 1) (value . ((token . 1) (operation . {operation}) (path . \"{}\")))))\n",
                    shot_path.display()
                )
            } else {
                "(ok #t)\n".to_owned()
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    })
}

#[test]
fn mcp_inlines_authorized_png_and_respects_lock_and_rejects_nested() {
    let dir = TempDir::new("main");
    let shot_dir = dir.0.join("shots");
    fs::create_dir_all(&shot_dir).unwrap();
    let valid_png = shot_dir.join("shot.png");
    fs::write(&valid_png, PNG_BYTES).unwrap();

    let locked = Arc::new(AtomicBool::new(false));
    let _server = spawn_mock_ipc(&dir, shot_dir.clone(), valid_png.clone(), locked.clone());

    let mut child = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
        .arg("mcp")
        .env("XDG_RUNTIME_DIR", &dir.0)
        .env("LC_ALL", "C.UTF-8")
        .env_remove("MINDE_NO_NATIVE_CTL")
        .env_remove("MINDE_GUILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut send = |msg: &str, expect_reply: bool| -> String {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        if expect_reply {
            reader.read_line(&mut line).unwrap();
        }
        line
    };

    // 1. Handshake & tool listing.
    let init = send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        true,
    );
    assert!(init.contains(r#""name":"minde-mcp""#), "{init}");
    send(
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        false,
    );
    let tools = send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, true);
    assert!(tools.contains(r#""name":"minde""#), "{tools}");

    for phrase in [
        "one-shot",
        "256 arguments",
        "1 MiB",
        "watch, subscribe, repl, batch, mcp",
        "browser broker",
        "a11y batch",
        "browser batch",
        "no stdin",
        r#"[\"call\",\"screenshot\",\"((window . 0))\",\"--wait\",\"--json\"]"#,
        "applied",
        "authorized PNG",
        "8 MiB",
        "best-effort",
    ] {
        assert!(tools.contains(phrase), "missing {phrase:?} in {tools}");
    }

    // 2. Query works and returns text only.
    let q = send(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"minde","arguments":{"args":["query","windows","--json"]}}}"#,
        true,
    );
    assert!(q.contains(r#""isError":false"#), "{q}");
    assert!(!q.contains(r#""type":"image""#), "{q}");

    // 3. Screenshot while unlocked returns both text receipt AND base64 PNG image block.
    let shot = send(
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"minde","arguments":{"args":["call","screenshot","()","--json"]}}}"#,
        true,
    );
    assert!(shot.contains(r#""isError":false"#), "{shot}");
    assert!(shot.contains(r#""type":"image""#), "{shot}");
    assert!(shot.contains(r#""mimeType":"image/png""#), "{shot}");

    for (id, args) in [
        (
            7,
            r#"["call","send-input!","((window . 0) (steps . ((click 1 1))) (screenshot . focused))","--wait","--json"]"#,
        ),
        (8, r#"["wait","--scheme","--","s1:1"]"#),
        (9, r#"["wait","s1:1","--session=s1"]"#),
    ] {
        let reply = send(&tool_call(id, args), true);
        for expected in [
            r#""isError":false"#,
            "input-sequence",
            "shot.png",
            r#""type":"image""#,
        ] {
            assert!(reply.contains(expected), "{reply}");
        }
    }

    // 4. Screenshot while locked MUST suppress the inline image block.
    locked.store(true, Ordering::SeqCst);
    let locked_shot = send(
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"minde","arguments":{"args":["call","screenshot","()","--json"]}}}"#,
        true,
    );
    assert!(!locked_shot.contains(r#""type":"image""#), "{locked_shot}");

    // 5. Nested MCP is rejected as a tool error.
    let nested = send(
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"minde","arguments":{"args":["mcp"]}}}"#,
        true,
    );
    assert!(nested.contains(r#""isError":true"#), "{nested}");
    assert!(nested.contains("nested mcp"), "{nested}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

fn tool_call(id: usize, args: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"minde","arguments":{{"args":{args}}}}}}}"#
    )
}

#[test]
fn mcp_rejects_stdin_batches_and_reports_silent_child_failures() {
    let dir = TempDir::new("failures");
    let mut child = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
        .args(["mcp", "--"])
        .env("XDG_RUNTIME_DIR", &dir.0)
        .env_remove("MINDE_NO_NATIVE_CTL")
        .env_remove("MINDE_GUILE")
        .env_remove("MINDE_CTL_DELEGATED")
        .env("MINDE_GUILE_CLIENT", "false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cases = [
        (r#"["a11y","batch","42"]"#, "a11y batch requires stdin"),
        (
            r#"["a11y","--name","--help","--","batch","42"]"#,
            "a11y batch requires stdin",
        ),
        (
            r#"["browser","batch","42"]"#,
            "browser batch requires stdin",
        ),
        (
            r#"["browser","--json","42","batch"]"#,
            "browser batch requires stdin",
        ),
        (
            r#"["browser","--selector=batch","--","batch","42"]"#,
            "browser batch requires stdin",
        ),
        (
            r#"["check-config","candidate.scm"]"#,
            "mindectl exited with status 1",
        ),
    ];
    let mut input = child.stdin.take().unwrap();
    let initialize = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#;
    writeln!(input, "{initialize}").unwrap();
    for (index, (args, _)) in cases.iter().enumerate() {
        writeln!(input, "{}", tool_call(index + 1, args)).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let out = String::from_utf8(output.stdout).unwrap();
    let mut lines = out.lines();
    assert!(lines.next().unwrap().contains("minde-mcp"), "{out}");
    for (args, expected) in cases {
        let line = lines.next().unwrap();
        assert!(line.contains(r#""isError":true"#), "{args}: {line}");
        assert!(
            line.contains(r#""type":"text""#) && line.contains(expected),
            "{args}: {line}"
        );
    }
    assert!(lines.next().is_none());
}

#[test]
fn mcp_help_is_plain_stdout_before_the_protocol_starts() {
    for flag in ["-h", "--help"] {
        let out = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"))
            .args(["mcp", flag])
            .env("MINDE_GUILE_CLIENT", "/dev/null")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(out.stdout, b"usage: mindectl mcp\n");
        assert!(out.stderr.is_empty());
    }
}
