// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for the periphery of the native control client: the
//! Guile fallback, native entrypoints and batch framing. All fixtures run in
//! private temporary directories.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_mindectl-ipc");

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static N: AtomicU32 = AtomicU32::new(0);
        let path = PathBuf::from(format!(
            "/tmp/mcl-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Dir(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mctl(dir: &Dir) -> Command {
    let mut command = Command::new(BINARY);
    for name in [
        "MINDE_GUILE",
        "MINDE_GUILE_CLIENT",
        "MINDE_ENTRYPOINT",
        "MINDE_CTL_DELEGATED",
        "MINDE_NO_NATIVE_CTL",
        "AT_SPI_BUS_ADDRESS",
    ] {
        command.env_remove(name);
    }
    command
        .env("XDG_RUNTIME_DIR", &dir.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Another test thread forking while a fresh copy is open for writing makes
/// exec fail with ETXTBSY for a moment; retry.
fn run_copy<T>(command: &mut Command, run: fn(&mut Command) -> std::io::Result<T>) -> T {
    for _ in 0..100 {
        match run(command) {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result.unwrap(),
        }
    }
    run(command).unwrap()
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exited normally")
}

// ---------------------------------------------------------------- a11y

#[test]
fn standalone_entrypoints_ignore_guile_switches() {
    let dir = Dir::new();
    for entry in ["minde-a11y", "minde-browser"] {
        let link = dir.path(entry);
        std::os::unix::fs::symlink(BINARY, &link).unwrap();
        for switch in ["MINDE_GUILE", "MINDE_NO_NATIVE_CTL"] {
            let mut shim = mctl(&dir);
            shim.env("MINDE_ENTRYPOINT", entry);
            for mut command in [Command::new(&link), shim] {
                let output = command.env(switch, "").arg("--help").output().unwrap();
                assert_eq!(code(&output), 0);
                assert!(
                    output
                        .stdout
                        .starts_with(format!("usage: {entry} ").as_bytes())
                );
            }
        }
    }
}

#[test]
fn mindectl_routes_native_commands_before_fallback() {
    let dir = Dir::new();
    for (command, expected) in [
        ("a11y", "usage: mindectl a11y "),
        ("browser", "usage: minde-browser "),
        ("surfaces", "usage: mindectl surfaces "),
    ] {
        let output = mctl(&dir)
            .env("MINDE_GUILE_CLIENT", dir.path("missing"))
            .args([command, "--help"])
            .output()
            .unwrap();
        assert_eq!(code(&output), 0);
        assert!(output.stdout.starts_with(expected.as_bytes()));
    }
    for id in ["abc", "", "1x", "-1", "+1"] {
        let output = mctl(&dir).args(["a11y", "tree", id]).output().unwrap();
        assert_eq!(code(&output), 2, "{id:?}");
        assert_eq!(output.stderr, b"mindectl: expected a numeric window ID\n");
    }
}

#[test]
fn help_and_switch_errors_are_local_before_the_separator() {
    let dir = Dir::new();
    let socket = UnixListener::bind(dir.path("minde-ipc.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();
    let run = |args: &[&str]| {
        mctl(&dir)
            .env("MINDE_GUILE_CLIENT", dir.path("missing"))
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["eval", "-h"][..],
        &["call", "--session=-h", "screenshot", "-h"],
        &["wait", "--session", "-h", "--help"],
        &["browser", "fill", "7", "--value", "-h", "--help"],
        &["a11y", "find", "--name", "--help", "7", "-h"],
        &["batch", "--framed", "-h"],
        &["mcp", "-h", "--"],
    ] {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?} {output:?}");
        assert!(output.stdout.starts_with(b"usage: "), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
    for args in [
        &["eval", "--json=yes", "x"][..],
        &["call", "a", "()", "--wait=no", "--scheme"],
        &["subscribe", "--events=1"],
        &["browser", "text", "7", "--json="],
        &["a11y", "tree", "7", "--json=false"],
    ] {
        let output = run(args);
        assert_eq!(code(&output), 2, "{args:?} {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("takes no value"),
            "{args:?}"
        );
    }
    for args in [["batch", "--", "-h"], ["mcp", "--", "--help"]] {
        let output = run(&args);
        assert_eq!(code(&output), 2, "{args:?} {output:?}");
        assert!(output.stdout.is_empty());
    }
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

// ------------------------------------------------------------ fallback

#[test]
fn fallback_runs_the_client_with_its_environment() {
    let dir = Dir::new();
    let client = dir.script(
        "client.sh",
        "[ -z \"${MINDE_ENTRYPOINT+x}\" ] || exit 99\necho \"$MINDE_NO_NATIVE_CTL $MINDE_CTL_DELEGATED\"\nfor a; do echo \"[$a]\"; done\nexit 5\n",
    );
    let output = mctl(&dir)
        .env("MINDE_ENTRYPOINT", "mindectl")
        .args(["check-config", "a b", "", "--live"])
        .env("MINDE_GUILE_CLIENT", &client)
        .output()
        .unwrap();
    assert_eq!(code(&output), 5);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "1 1\n[check-config]\n[a b]\n[]\n[--live]\n"
    );
}

#[test]
fn forced_fallback_preserves_empty_switches_and_argument_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = Dir::new();
    let client = dir.script("client", "printf '%s' \"$2\"");
    for switch in ["MINDE_GUILE", "MINDE_NO_NATIVE_CTL"] {
        let run = || {
            let mut cmd = mctl(&dir);
            cmd.env(switch, "")
                .env("MINDE_GUILE_CLIENT", &client)
                .arg("eval")
                .arg(std::ffi::OsStr::from_bytes(b"bad\xff"));
            cmd
        };
        let output = run().output().unwrap();
        assert_eq!((code(&output), output.stdout), (0, b"bad\xff".to_vec()));
        assert_eq!(
            code(&run().env("MINDE_CTL_DELEGATED", "1").output().unwrap()),
            1
        );
    }
}

#[test]
fn control_rejects_a_symlinked_runtime_root_before_sending() {
    let dir = Dir::new();
    let alias = dir.path("alias");
    std::os::unix::fs::symlink(&dir.0, &alias).unwrap();
    let listener = UnixListener::bind(dir.path("minde-ipc.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let result = mctl(&dir)
        .env("XDG_RUNTIME_DIR", alias)
        .args(["eval", "x", "--scheme"])
        .output()
        .unwrap();
    assert_eq!(code(&result), 3);
    assert!(String::from_utf8_lossy(&result.stdout).contains("unsafe-runtime-directory"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn final_flush_failure_changes_exit_status() {
    let dir = Dir::new();
    let server = counting_server(&dir, b"(ok 42)", 1);
    let result = mctl(&dir)
        .args(["eval", "1"])
        .stdout(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .status()
        .unwrap();
    assert_eq!(result.code(), Some(1));
    server.join().unwrap();
}

#[test]
fn fallback_never_recurses() {
    let dir = Dir::new();
    let client = dir.script("client.sh", "touch \"$0.ran\"\n");
    let output = mctl(&dir)
        .args(["check-config", "x"])
        .env("MINDE_GUILE_CLIENT", &client)
        .env("MINDE_CTL_DELEGATED", "1")
        .output()
        .unwrap();
    assert_eq!(code(&output), 1);
    assert_eq!(
        output.stderr,
        b"mindectl: this command needs the Guile client, which was not found (set MINDE_GUILE_CLIENT)\n"
    );
    assert!(!dir.path("client.sh.ran").exists());
}

#[test]
fn guide_reports_a_missing_client_even_when_its_help_is_builtin() {
    let dir = Dir::new();
    let run = |args: &[&str]| {
        mctl(&dir)
            .env("MINDE_CTL_DELEGATED", "1")
            .args(args)
            .output()
            .unwrap()
    };
    let help = run(&["--help"]);
    assert_eq!(code(&help), 0);
    assert!(String::from_utf8_lossy(&help.stdout).contains("mindectl guide OPERATION ARGS-DATUM"));
    let result = run(&["guide", "point-start", "()", "--json"]);
    assert_eq!(code(&result), 1);
    assert!(String::from_utf8_lossy(&result.stderr).contains("MINDE_GUILE_CLIENT"));
}

#[test]
fn fallback_discovers_siblings_of_the_executable() {
    let dir = Dir::new();
    let copy = dir.path("mindectl-ipc");
    fs::copy(BINARY, &copy).unwrap();
    let run = |dir: &Dir| {
        let mut command = Command::new(&copy);
        command
            .args(["check-config", "q"])
            .env_remove("MINDE_GUILE_CLIENT")
            .env_remove("MINDE_CTL_DELEGATED")
            .env("XDG_RUNTIME_DIR", &dir.0)
            .stdin(Stdio::null());
        run_copy(&mut command, Command::output)
    };
    let output = run(&dir);
    assert_eq!(code(&output), 1, "nothing next to the executable yet");
    dir.script("mindectl", "echo plain\n");
    assert_eq!(run(&dir).stdout, b"plain\n");
    dir.script("mindectl-guile", "echo guile\n");
    assert_eq!(run(&dir).stdout, b"guile\n", "mindectl-guile wins");
    // A `mindectl` that is only a link to ourselves is not a Guile client.
    let dir = Dir::new();
    let copy2 = dir.path("mindectl-ipc");
    fs::copy(BINARY, &copy2).unwrap();
    std::os::unix::fs::symlink(&copy2, dir.path("mindectl")).unwrap();
    let output = run_copy(
        Command::new(&copy2)
            .args(["check-config", "q"])
            .env_remove("MINDE_GUILE_CLIENT")
            .env_remove("MINDE_CTL_DELEGATED")
            .stdin(Stdio::null()),
        Command::output,
    );
    assert_eq!(code(&output), 1);
}

/// Drive the public binary into replay with one Guile-only reply. The
/// fixture receives its requests in its own environment, independently of
/// every other test and of the native argv.
fn replay_command(dir: &Dir, requests: &str) -> Command {
    let interpreter = Command::new("sh")
        .args(["-c", "command -v guile"])
        .output()
        .unwrap();
    assert!(interpreter.status.success(), "replay tests require Guile");
    let guile = std::str::from_utf8(&interpreter.stdout).unwrap().trim();
    assert!(Path::new(guile).is_absolute());
    let body = r#"!#
(use-modules (ice-9 textual-ports))
(define dir (getenv "XDG_RUNTIME_DIR"))
(call-with-output-file (getenv "READY")
  (lambda (port) (format port "~a ~a~%" (getpid) dir)))
(usleep (inexact->exact (round (* 1000000 (string->number (or (getenv "REPLAY_DELAY") "0"))))))
(for-each
 (lambda (request)
   (let ((sock (socket AF_UNIX SOCK_STREAM 0)))
     (connect sock AF_UNIX (string-append dir "/minde-ipc.sock"))
     (display request sock) (force-output sock) (shutdown sock 1)
     (format #t "~a~%" (get-string-all sock)) (close-port sock)))
 (string-split (getenv "REQUESTS") #\newline))
(format #t "events:~a~%env:~a~a~%replayed:~a~%mode:0o~a~%"
        (readlink (string-append dir "/minde-events.sock"))
        (getenv "MINDE_NO_NATIVE_CTL") (getenv "MINDE_CTL_DELEGATED")
        (getenv "MINDE_REPLAY_EXCHANGES") (number->string (stat:perms (stat dir)) 8))
"#;
    let client = dir.path("replay-client");
    fs::write(&client, format!("#!{guile} --no-auto-compile\n{body}")).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = mctl(dir);
    cmd.args(["eval", "(one)"])
        .env("MINDE_GUILE_CLIENT", client)
        .env("READY", dir.path("ready"))
        .env("REQUESTS", requests);
    cmd
}

#[test]
fn replay_serves_recorded_exchanges_then_relays() {
    let dir = Dir::new();
    let mut cmd = replay_command(&dir, "(one)\n(two)");
    let server = counting_server(&dir, b"(ok 1/2)", 1);
    let output = cmd.output().unwrap();
    assert_eq!(code(&output), 0, "{:?}", output.stderr);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "(ok 1/2)\n(ok 1/2)\nevents:{}\nenv:11\nreplayed:1\nmode:0o700\n",
            dir.path("minde-events.sock").display()
        )
    );
    assert_eq!(server.join().unwrap(), [b"(one)", b"(two)"]);
    assert!(!fs::read_dir(&dir.0).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("minde-ctl-replay")
    }));
}

#[test]
fn mismatched_replay_cannot_advance_to_live_forwarding() {
    let dir = Dir::new();
    let mut cmd = replay_command(&dir, "(different)\n(one)");
    let server = counting_server(&dir, b"(ok 1/2)", 1);
    let output = cmd.output().unwrap();
    assert_eq!(code(&output), 3);
    assert!(String::from_utf8_lossy(&output.stderr).contains("replay request mismatch"));
    assert_eq!(
        server.join().unwrap(),
        [b"(one)"],
        "only the original request reached the compositor"
    );
}

#[test]
fn replay_signals_reap_the_child_and_remove_its_directory() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let dir = Dir::new();
        let mut cmd = replay_command(&dir, "(one)");
        let server = counting_server(&dir, b"(ok 1/2)", 1);
        let mut process = cmd.env("REPLAY_DELAY", "30").spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(4);
        let ready = loop {
            let text = dir.text("ready");
            if text.ends_with('\n') {
                break text;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        };
        let (child, replay_dir) = ready.trim_end().split_once(' ').unwrap();
        // SAFETY: target the specific live test subprocess.
        assert_eq!(unsafe { libc::kill(process.id() as i32, signal) }, 0);
        assert_eq!(process.wait().unwrap().code(), Some(128 + signal));
        assert!(!Path::new(replay_dir).exists());
        assert!(!Path::new("/proc").join(child).exists());
        server.join().unwrap();
    }
}

#[test]
fn replay_deadline_prevents_a_fresh_exchange() {
    let dir = Dir::new();
    let mut cmd = replay_command(&dir, "(one)\n(two)");
    let server = counting_server(&dir, b"(ok 1/2)", 1);
    let output = cmd
        .args(["--timeout-ms", "150"])
        .env("REPLAY_DELAY", "0.2")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("timeout"));
    assert_eq!(server.join().unwrap(), [b"(one)"]);
}

#[test]
fn an_unreadable_action_reply_never_succeeds_or_sends_another_request() {
    for (args, request) in [
        (
            &["call", "windows", "()", "--json"][..],
            "(new-action-request)",
        ),
        (
            &["call", "windows", "()", "--request-id=s:1", "--json"],
            r#"(perform-action! (quote windows) (quote ()) #:request-id "s:1")"#,
        ),
        (
            &["wait", "--session=s", "--json", "--", "s:1"],
            r#"(action-status "s:1" #:session "s")"#,
        ),
    ] {
        let dir = Dir::new();
        let server = counting_server(&dir, b"(ok #\\a)", 1);
        let output = mctl(&dir)
            .env("MINDE_GUILE_CLIENT", dir.path("missing"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(server.join().unwrap(), [request.as_bytes()]);
        assert_eq!(code(&output), 3, "{args:?} {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("invalid-reply"), "{text}");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn replay_without_a_client_fails_without_retrying() {
    let dir = Dir::new();
    let server = counting_server(&dir, b"(ok 1/2)", 1);
    let result = mctl(&dir)
        .args(["eval", "(one)"])
        .env("MINDE_CTL_DELEGATED", "1")
        .output()
        .unwrap();
    assert_eq!(code(&result), 2);
    assert_eq!(server.join().unwrap(), [b"(one)"]);
}

/// Answers every connection with REPLY; returns the requests seen.
fn counting_server(dir: &Dir, reply: &'static [u8], seconds: u64) -> JoinHandle<Vec<Vec<u8>>> {
    let listener = UnixListener::bind(dir.path("minde-ipc.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut request = Vec::new();
                    let _ = stream.read_to_end(&mut request);
                    let _ = stream.write_all(reply);
                    seen.push(request);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        seen
    })
}

#[test]
fn exotic_datum_matches_guile_and_is_requested_once() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/mindectl");
    if Command::new("guile").arg("--version").output().is_err() {
        eprintln!("skipping: Guile is unavailable");
        return;
    }
    for datum in ["(ok #\\a)", "(ok #u8(1 2))"] {
        let reply: &'static [u8] = Box::leak(format!("{datum}\n").into_bytes().into_boxed_slice());
        let run = |native: bool| {
            let dir = Dir::new();
            let server = counting_server(&dir, reply, 3);
            let mut command = if native {
                let mut command = mctl(&dir);
                command.env("MINDE_GUILE_CLIENT", &script);
                command
            } else {
                let mut command = Command::new(&script);
                command
                    .env("XDG_RUNTIME_DIR", &dir.0)
                    .env("MINDE_NO_NATIVE_CTL", "1")
                    .env("MINDE_CTL_DELEGATED", "1")
                    .stdin(Stdio::null());
                command
            };
            let output = command.args(["eval", "(anything)"]).output().unwrap();
            let seen = server.join().unwrap();
            (code(&output), output.stdout, output.stderr, seen.len())
        };
        let native = run(true);
        let guile = run(false);
        assert_eq!(native, guile, "{datum}");
        assert_eq!(native.3, 1, "{datum}: exactly one connection");
    }
}

// --------------------------------------------------------------- batch

/// A stand-in for the delegated Guile client that preserves arbitrary argv bytes.
fn echo_helper(dir: &Dir) -> PathBuf {
    dir.script(
        "echo-helper.sh",
        "for a; do printf 'arg:%s\\n' \"$a\"; done\nprintf 'bin\\001\\377' \necho err >&2\nexit 7\n",
    )
}

fn batch_command(dir: &Dir, framed: bool) -> Command {
    let helper = echo_helper(dir);
    let mut command = mctl(dir);
    command
        .arg("batch")
        .env("MINDE_GUILE_CLIENT", helper)
        .stdin(Stdio::piped());
    if framed {
        command.arg("--framed");
    }
    command
}

#[test]
fn forced_guile_handles_control_commands_inside_native_streams() {
    let dir = Dir::new();
    let client = dir.script("control", r#"printf 'delegated %s %s %s' "$1" "$2" "$3""#);
    for (stream, input) in [
        ("batch", r#"["eval","--","-h"]"#),
        (
            "mcp",
            concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"minde","arguments":{"args":["eval","--","-h"]}}}"#
            ),
        ),
    ] {
        let mut child = mctl(&dir)
            .args([stream, "--"])
            .env("MINDE_NO_NATIVE_CTL", "1")
            .env("MINDE_GUILE_CLIENT", &client)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 0, "{stream}: {output:?}");
        assert!(output.stderr.is_empty(), "{stream}: {output:?}");
        let reply = String::from_utf8(output.stdout).unwrap();
        assert!(reply.contains("delegated eval -- -h"), "{stream}: {reply}");
    }
}

#[test]
fn delegated_capture_caps_combined_stdout_and_stderr() {
    let dir = Dir::new();
    let helper = dir.script(
        "large",
        "head -c 8388608 /dev/zero; head -c 8388609 /dev/zero >&2",
    );
    let mut child = batch_command(&dir, true)
        .env("MINDE_GUILE_CLIENT", &helper)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&frame(&[b"check-config", b"x"])).unwrap();
    drop(stdin);
    let result = child.wait_with_output().unwrap();
    assert_eq!(code(&result), 0);
    let (exit, out, err) = read_frame(&mut result.stdout.as_slice());
    assert_ne!(exit, 0);
    assert!(out.is_empty());
    assert!(String::from_utf8_lossy(&err).contains("exceeds 16 MiB"));
}

#[test]
fn batch_ndjson_responses() {
    let dir = Dir::new();
    let mut child = batch_command(&dir, false).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut ask = |line: &str| {
        // One request, one flushed answer, before the next request exists.
        stdin.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        lines.read_line(&mut reply).unwrap();
        reply
    };
    let escaped_arg = "x\\n\\\"q\\\"\\u00e9\\ud83d\\ude00\\/";
    let reply = ask(&format!("  [\"check-config\", \"{escaped_arg}\"] \r\n"));
    let expected_out = "arg:check-config\\narg:x\\n\\\"q\\\"\u{e9}\u{1f600}/\\nbin\\u0001\u{fffd}";
    assert_eq!(
        reply,
        format!("{{\"exit\":7,\"stdout\":\"{expected_out}\",\"stderr\":\"err\\n\"}}\n")
    );
    // Blank lines are skipped without a response; the line number still counts them.
    let reply = ask("\n   \n{\n");
    assert_eq!(
        reply,
        "{\"exit\":2,\"stdout\":\"\",\"stderr\":\"mindectl batch: invalid request line 4: not a JSON array of strings\\n\"}\n"
    );
    for (line, reason) in [
        ("[\"a\",1]\n", "not a JSON array of strings"),
        ("[\"a\"] x\n", "trailing characters after the array"),
        ("[\"\\ud800\"]\n", "unpaired surrogate"),
        ("[\"a\\u0000\"]\n", "argument contains NUL"),
        ("[\"a\"\n", "expected , or ] after an element"),
    ] {
        let reply = ask(line);
        assert!(
            reply.starts_with(
                "{\"exit\":2,\"stdout\":\"\",\"stderr\":\"mindectl batch: invalid request line"
            ) && reply.contains(reason),
            "{line:?} -> {reply:?}"
        );
    }
    let reply = ask("[\"batch\"]\n");
    assert_eq!(
        reply,
        "{\"exit\":2,\"stdout\":\"\",\"stderr\":\"mindectl batch: nested batch is not supported\\n\"}\n"
    );
    let reply = ask("[\"a11y\",\"bogus\",\"1\"]\n");
    assert!(reply.starts_with("{\"exit\":2,"), "{reply}");
    // An over-long line is refused and the batch continues.
    let long = format!("[\"{}\"]\n", "a".repeat(1024 * 1024));
    let reply = ask(&long);
    assert!(reply.contains("line exceeds 1 MiB"), "{reply}");
    let reply = ask("[\"browser\",\"broker\",\"--help\"]\n");
    assert!(
        reply.contains("browser broker is not available in batch mode"),
        "{reply}"
    );
    for command in ["a11y", "browser", "surfaces"] {
        let reply = ask(&format!("[\"{command}\",\"--help\"]\n"));
        assert!(
            reply.starts_with("{\"exit\":0,\"stdout\":\"usage: "),
            "{reply}"
        );
    }
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn batch_ndjson_accepts_a_last_line_without_newline() {
    let dir = Dir::new();
    let mut child = batch_command(&dir, false).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"[\"check-config\",\"two\"]")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 0);
    assert!(
        output
            .stdout
            .starts_with(b"{\"exit\":7,\"stdout\":\"arg:check-config")
    );
}

fn frame(arguments: &[&[u8]]) -> Vec<u8> {
    let mut payload = Vec::new();
    for argument in arguments {
        payload.extend_from_slice(argument);
        payload.push(0);
    }
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend(payload);
    frame
}

fn read_frame(reader: &mut impl Read) -> (u32, Vec<u8>, Vec<u8>) {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).unwrap();
    let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
    let mut stdout = vec![0; word(4) as usize];
    reader.read_exact(&mut stdout).unwrap();
    let mut stderr = vec![0; word(8) as usize];
    reader.read_exact(&mut stderr).unwrap();
    (word(0), stdout, stderr)
}

#[test]
fn batch_framed_is_binary_safe() {
    let dir = Dir::new();
    let mut child = batch_command(&dir, true).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let arguments: [&[u8]; 3] = [b"check-config", b"l1\nl2\xff", b""];
    stdin.write_all(&frame(&arguments)).unwrap();
    let (exit, out, err) = read_frame(&mut stdout);
    assert_eq!(exit, 7);
    let mut expected = b"arg:check-config\narg:".to_vec();
    expected.extend_from_slice(b"l1\nl2\xff\narg:\nbin\x01\xff");
    assert_eq!(out, expected);
    assert_eq!(err, b"err\n");
    // Usage error and nested batch come back as frames; the session continues.
    stdin.write_all(&frame(&[b"a11y", b"bogus", b"1"])).unwrap();
    assert_eq!(read_frame(&mut stdout).0, 2);
    stdin.write_all(&frame(&[b"batch"])).unwrap();
    let (exit, _, err) = read_frame(&mut stdout);
    assert_eq!(
        (exit, err),
        (
            2,
            b"mindectl batch: nested batch is not supported\n".to_vec()
        )
    );
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn batch_framed_truncated_frames_are_protocol_errors() {
    for bytes in [
        &[5u8, 0][..],              // truncated header
        &[5, 0, 0, 0, b'a', 0][..], // truncated payload
        &[0, 0, 0x20, 0][..],       // length over 1 MiB
    ] {
        let dir = Dir::new();
        let mut child = batch_command(&dir, true).spawn().unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 2, "{bytes:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).starts_with("mindectl batch: "));
    }
}

#[test]
fn batch_unknown_option_is_a_usage_error() {
    let dir = Dir::new();
    let output = mctl(&dir).args(["batch", "--bogus"]).output().unwrap();
    assert_eq!(code(&output), 2);
}

#[test]
fn batch_runs_native_commands() {
    let dir = Dir::new();
    let server = counting_server(&dir, b"(ok 3)\n", 2);
    let mut child = mctl(&dir)
        .arg("batch")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"[\"eval\",\"(+ 1 2)\"]\n[\"eval\",\"(+ 2 1)\"]\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 0);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.lines().count(), 2);
    assert!(
        text.lines()
            .all(|line| line.starts_with("{\"exit\":0,\"stdout\":\"3")),
        "{text}"
    );
    let seen = server.join().unwrap();
    assert_eq!(
        seen[0],
        b"MINDE-IPC-STREAM-V1\n27\n(quote minde-ipc-stream-v1)"
    );
    assert_eq!(seen[1..], [b"(+ 1 2)", b"(+ 2 1)"]);
}

fn read_stream_frame(socket: &mut BufReader<UnixStream>) -> Vec<u8> {
    let mut length = String::new();
    socket.read_line(&mut length).unwrap();
    let mut payload = vec![0; length.trim_end().parse().unwrap()];
    socket.read_exact(&mut payload).unwrap();
    payload
}

fn accept_stream(listener: &UnixListener) -> BufReader<UnixStream> {
    let (socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut socket = BufReader::new(socket);
    let mut header = String::new();
    socket.read_line(&mut header).unwrap();
    assert_eq!(header, "MINDE-IPC-STREAM-V1\n");
    assert_eq!(
        read_stream_frame(&mut socket),
        b"(quote minde-ipc-stream-v1)"
    );
    socket
        .get_mut()
        .write_all(b"24\n(ok minde-ipc-stream-v1)")
        .unwrap();
    socket
}

#[test]
fn batch_uses_one_shot_for_private_socket_alias() {
    let dir = Dir::new();
    let listener = UnixListener::bind(dir.path("real.sock")).unwrap();
    std::os::unix::fs::symlink("real.sock", dir.path("minde-ipc.sock")).unwrap();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut request = String::new();
        conn.read_to_string(&mut request).unwrap();
        assert_eq!(request.trim(), "1");
        conn.write_all(b"(ok 1)").unwrap();
    });
    let mut child = mctl(&dir)
        .arg("batch")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"[\"eval\",\"1\"]\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    server.join().unwrap();
}

#[test]
fn batch_keeps_one_ipc_connection_in_both_input_modes() {
    for framed in [false, true] {
        let dir = Dir::new();
        let listener = UnixListener::bind(dir.path("minde-ipc.sock")).unwrap();
        let server = std::thread::spawn(move || {
            let mut socket = accept_stream(&listener);
            for expected in [b"(+ 1 2)", b"(+ 2 1)"] {
                assert_eq!(read_stream_frame(&mut socket), expected);
                socket.get_mut().write_all(b"6\n(ok 3)").unwrap();
            }
            assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0);
        });
        let mut command = mctl(&dir);
        command.arg("batch").stdin(Stdio::piped());
        if framed {
            command.arg("--framed");
        }
        let mut child = command.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        for expression in ["(+ 1 2)", "(+ 2 1)"] {
            let request = if framed {
                frame(&[b"eval", expression.as_bytes()])
            } else {
                format!("[\"eval\",\"{expression}\"]\n").into_bytes()
            };
            input.write_all(&request).unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 0, "{output:?}");
        if framed {
            let mut bytes = output.stdout.as_slice();
            assert_eq!(read_frame(&mut bytes), (0, b"3\n".to_vec(), vec![]));
            assert_eq!(read_frame(&mut bytes), (0, b"3\n".to_vec(), vec![]));
            assert!(bytes.is_empty());
        } else {
            assert_eq!(
                output.stdout,
                b"{\"exit\":0,\"stdout\":\"3\\n\",\"stderr\":\"\"}\n".repeat(2)
            );
        }
        server.join().unwrap();
    }
}

#[test]
fn batch_reconnects_after_idle_close_but_does_not_resend_a_delivered_request() {
    let dir = Dir::new();
    let listener = UnixListener::bind(dir.path("minde-ipc.sock")).unwrap();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut socket = accept_stream(&listener);
        assert_eq!(read_stream_frame(&mut socket), b"(+ 1 2)");
        socket.get_mut().write_all(b"6\n(ok 3)").unwrap();
        drop(socket);
        closed_tx.send(()).unwrap();

        let mut socket = accept_stream(&listener);
        assert_eq!(read_stream_frame(&mut socket), b"(set! counter 1)");
        drop(socket);

        let mut socket = accept_stream(&listener);
        assert_eq!(read_stream_frame(&mut socket), b"counter");
        socket.get_mut().write_all(b"6\n(ok 1)").unwrap();
    });
    let mut child = mctl(&dir)
        .arg("batch")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut request = |line: &[u8]| {
        input.write_all(line).unwrap();
        let mut reply = String::new();
        output.read_line(&mut reply).unwrap();
        reply
    };
    assert!(request(b"[\"eval\",\"(+ 1 2)\"]\n").contains("\"exit\":0"));
    closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let failed = request(b"[\"eval\",\"(set! counter 1)\",\"--json\"]\n");
    assert!(failed.contains("connection-failed"), "{failed}");
    assert!(
        failed.contains(r#"effects-may-have-occurred?\":true"#),
        "{failed}"
    );
    assert!(request(b"[\"eval\",\"counter\"]\n").contains("\"stdout\":\"1"));
    drop(input);
    assert!(child.wait().unwrap().success());
    server.join().unwrap();
}

#[test]
fn a_trace_is_written_only_while_its_file_exists() {
    let dir = Dir::new();
    let run = || {
        Command::new(BINARY)
            .args(["a11y", "click", "7", "--name", "Secret"])
            .env("XDG_STATE_HOME", dir.path("state"))
            .env("XDG_RUNTIME_DIR", dir.path("runtime"))
            .output()
            .unwrap()
    };
    let untraced = run();
    assert!(!dir.path("state").exists());
    fs::create_dir_all(dir.path("state/minde")).unwrap();
    fs::write(dir.path("state/minde/trace.jsonl"), "").unwrap();
    let traced = run();
    assert_eq!(untraced.stdout, traced.stdout);
    assert_eq!(untraced.stderr, traced.stderr);
    assert_eq!(untraced.status, traced.status);
    let trace = dir.text("state/minde/trace.jsonl");
    assert_eq!(trace.lines().count(), 1, "{trace}");
    assert!(
        trace.contains(r#""command":"a11y","arguments":"click 7 --name …""#),
        "{trace}"
    );
    assert!(
        trace.contains(r#""result":"error""#) && !trace.contains("Secret"),
        "{trace}"
    );
    assert!(
        trace.contains(&format!(":{}\"", std::process::id())),
        "{trace}"
    );
}

#[test]
fn trace_masks_failed_delegated_and_mcp_arguments() {
    let dir = Dir::new();
    fs::create_dir(dir.path("minde")).unwrap();
    fs::write(dir.path("minde/trace.jsonl"), "").unwrap();
    let client = dir.script("client", "exit 1");
    let run = || {
        let mut cmd = mctl(&dir);
        cmd.env("XDG_STATE_HOME", &dir.0)
            .env("MINDE_GUILE_CLIENT", &client);
        cmd
    };
    for args in [
        &[
            "browser",
            "17",
            "fill",
            "--selector=#private",
            "--value",
            "218764",
            "private",
        ][..],
        &["browser", "eval", "17", "private", "private"],
        &[
            "--json",
            "call",
            "--session",
            "private",
            "send-input!",
            "((type . private))",
        ],
        &["check-config", "private"],
        &["private", "--private"],
    ] {
        assert!(!run().args(args).output().unwrap().status.success());
    }
    let mut mcp = run().arg("mcp").stdin(Stdio::piped()).spawn().unwrap();
    mcp.stdin.take().unwrap().write_all(
        br#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"minde","arguments":{"args":["search","private"]}}}
"#,
    ).unwrap();
    assert!(mcp.wait_with_output().unwrap().status.success());
    let trace = dir.text("minde/trace.jsonl");
    assert_eq!(trace.lines().count(), 6, "{trace}");
    for expected in [
        r#""result":"delegated""#,
        r#""command":"search""#,
        "send-input!",
        "17 fill",
    ] {
        assert!(trace.contains(expected), "{trace}");
    }
    assert!(
        !trace.contains("private") && !trace.contains("218764"),
        "{trace}"
    );
}

#[test]
fn batch_help_and_standalone_versions_are_local() {
    let dir = Dir::new();
    for flag in ["-h", "--help"] {
        for args in [&["batch", flag][..], &["batch", "--framed", flag]] {
            let out = mctl(&dir).args(args).output().unwrap();
            assert_eq!(code(&out), 0);
            assert!(out.stderr.is_empty());
            assert_eq!(out.stdout, b"usage: mindectl batch [--framed]\n");
        }
    }
    for entry in ["minde-a11y", "minde-browser"] {
        for flag in ["-V", "--version"] {
            let out = mctl(&dir)
                .env("MINDE_ENTRYPOINT", entry)
                .arg(flag)
                .output()
                .unwrap();
            assert_eq!(code(&out), 0);
            assert!(out.stderr.is_empty());
            let version = format!("{entry} (minde) {} (", env!("CARGO_PKG_VERSION"));
            assert!(out.stdout.starts_with(version.as_bytes()));
        }
    }
}
