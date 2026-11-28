// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for the periphery of the native control client: the
//! Guile fallback (including the replay server), `batch` and the `a11y` thin
//! client. Everything runs in private temporary directories against mock
//! listeners; nothing touches the live session.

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
        "MINDE_A11Y_DAEMON",
        "MINDE_A11Y_SNAPSHOT",
        "MINDE_A11Y_HELPER",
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

/// A fake helper recording argv (one per line) and stdin, exiting 7.
fn fake_helper(dir: &Dir) -> PathBuf {
    let record = dir.0.display();
    dir.script(
        "helper.sh",
        &format!(
            ": > {record}/ran\nfor a; do printf '%s\\n' \"$a\"; done > {record}/argv\n\
             cat > {record}/stdin\nprintf helper-out\nprintf helper-err >&2\nexit 7\n"
        ),
    )
}

fn private_a11y_dir(dir: &Dir) -> PathBuf {
    let sub = dir.path("minde");
    fs::DirBuilder::new().mode(0o700).create(&sub).unwrap();
    sub
}

/// Serves one connection on `minde/a11y.sock`: records the request, writes
/// REPLY and closes. None when nobody connected within five seconds.
fn daemon_mock(dir: &Dir, reply: Vec<u8>) -> JoinHandle<Option<Vec<u8>>> {
    let path = private_a11y_dir(dir).join("a11y.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if start.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let sizes: Vec<usize> = header
            .split_whitespace()
            .skip(1)
            .map(|field| field.parse().unwrap())
            .collect();
        let mut body = vec![0; sizes.iter().sum()];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(
            reader.read(&mut [0]).unwrap(),
            0,
            "request must be half-closed"
        );
        let _ = stream.write_all(&reply);
        Some([header.into_bytes(), body].concat())
    })
}

fn request_bytes(argv: &[&str], stdin: &[u8], bus: &str) -> Vec<u8> {
    let joined = argv.join("\0");
    let mut request = format!(
        "MINDE-A11Y-V1 {} {} {}\n{bus}{joined}",
        joined.len(),
        stdin.len(),
        bus.len()
    )
    .into_bytes();
    request.extend_from_slice(stdin);
    request
}

fn helper_argv(dir: &Dir, op: &str, window: &str, extra: &[&str]) -> Vec<String> {
    let mut argv = vec![
        op.to_owned(),
        "--window".to_owned(),
        window.to_owned(),
        "--ipc-socket".to_owned(),
        dir.path("minde-ipc.sock").display().to_string(),
    ];
    argv.extend(extra.iter().map(|argument| (*argument).to_owned()));
    argv
}

fn reply_frame(code: u32, stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
    let mut reply =
        format!("MINDE-A11Y-V1 {code} {} {}\n", stdout.len(), stderr.len()).into_bytes();
    reply.extend_from_slice(stdout);
    reply.extend_from_slice(stderr);
    reply
}

fn a11y_extra(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

#[test]
fn a11y_daemon_passes_bytes_through() {
    let dir = Dir::new();
    let helper = fake_helper(&dir);
    let stdout = [0u8, 255, b'\n', b'a', 0xc3];
    let stderr = b"e\xff\0z";
    let mock = daemon_mock(&dir, reply_frame(3, &stdout, stderr));
    let output = mctl(&dir)
        .args(["a11y", "tree", "42", "--depth", "2"])
        .env("MINDE_A11Y_HELPER", &helper)
        .env("AT_SPI_BUS_ADDRESS", "unix:path=/x")
        .output()
        .unwrap();
    let argv = helper_argv(&dir, "tree", "42", &["--depth", "2"]);
    let expected = request_bytes(&a11y_extra(&argv), b"", "unix:path=/x");
    assert_eq!(mock.join().unwrap().as_deref(), Some(&expected[..]));
    assert_eq!(code(&output), 3);
    assert_eq!(output.stdout, stdout);
    assert_eq!(output.stderr, stderr);
    assert!(!dir.path("ran").exists(), "helper must not run");
}

#[test]
fn a11y_batch_forwards_stdin_and_other_ops_do_not_read_it() {
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"ok\n", b""));
    let mut child = mctl(&dir)
        .args(["a11y", "batch", "9"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = b"{\"op\":1}\n\0bin\xff";
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    let argv = helper_argv(&dir, "batch", "9", &[]);
    let expected = request_bytes(&a11y_extra(&argv), input, "");
    assert_eq!(mock.join().unwrap().as_deref(), Some(&expected[..]));
    assert_eq!((code(&output), output.stdout), (0, b"ok\n".to_vec()));

    // `click` never touches stdin even when it is connected.
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
    let mut child = mctl(&dir)
        .args(["a11y", "click", "9"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let output = {
        let stdin = child.stdin.take().unwrap(); // held open, never written
        let output = child.wait_with_output().unwrap();
        drop(stdin);
        output
    };
    let argv = helper_argv(&dir, "click", "9", &[]);
    let expected = request_bytes(&a11y_extra(&argv), b"", "");
    assert_eq!(mock.join().unwrap().as_deref(), Some(&expected[..]));
    assert_eq!(code(&output), 0);
}

fn assert_helper_ran(dir: &Dir, output: &Output, argv: &[String]) {
    assert_eq!(
        code(output),
        7,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"helper-out");
    assert_eq!(output.stderr, b"helper-err");
    assert_eq!(dir.text("argv"), format!("{}\n", argv.join("\n")));
}

#[test]
fn a11y_reaches_the_helper_when_the_daemon_is_unusable() {
    let extra = ["--role", "button", "--name", "Sp ace é"];
    let run = |dir: &Dir, configure: &dyn Fn(&mut Command)| {
        let helper = fake_helper(dir);
        let mut command = mctl(dir);
        command
            .args(["a11y", "find", "5"])
            .args(extra)
            .env("MINDE_A11Y_HELPER", &helper);
        configure(&mut command);
        let output = command.output().unwrap();
        assert_helper_ran(dir, &output, &helper_argv(dir, "find", "5", &extra));
    };
    // Disabled explicitly, even with a daemon listening.
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
    run(&dir, &|command| {
        command.env("MINDE_A11Y_DAEMON", "0");
    });
    drop(mock); // times out on its own, nobody connected
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
    run(&dir, &|command| {
        command.env("MINDE_A11Y_SNAPSHOT", "0");
    });
    drop(mock);
    // Absent socket.
    let dir = Dir::new();
    private_a11y_dir(&dir);
    run(&dir, &|_| {});
    // Directory not private.
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
    fs::set_permissions(dir.path("minde"), fs::Permissions::from_mode(0o755)).unwrap();
    run(&dir, &|_| {});
    drop(mock);
    // Public runtime root, socket permissions, and symlinks are all refused
    // by the Python client even when the immediate parent looks private.
    for entry in ["", "minde/a11y.sock"] {
        let dir = Dir::new();
        let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
        fs::set_permissions(dir.path(entry), fs::Permissions::from_mode(0o755)).unwrap();
        run(&dir, &|_| {});
        drop(mock);
    }
    for entry in ["minde", "minde/a11y.sock"] {
        let dir = Dir::new();
        let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
        fs::rename(dir.path(entry), dir.path("real")).unwrap();
        std::os::unix::fs::symlink(dir.path("real"), dir.path(entry)).unwrap();
        run(&dir, &|_| {});
        drop(mock);
    }
    let dir = Dir::new();
    let mock = daemon_mock(&dir, reply_frame(0, b"", b""));
    let alias = dir.path("alias");
    std::os::unix::fs::symlink(&dir.0, &alias).unwrap();
    let helper = fake_helper(&dir);
    for suffix in ["/", "/."] {
        let result = mctl(&dir)
            .args(["a11y", "tree", "42"])
            .env("MINDE_A11Y_HELPER", &helper)
            .env("XDG_RUNTIME_DIR", format!("{}{suffix}", alias.display()))
            .output()
            .unwrap();
        assert_eq!(code(&result), 7);
    }
    drop(mock);
    // Clean version mismatch.
    let dir = Dir::new();
    let mock = daemon_mock(&dir, b"MINDE-A11Y-VERSION-MISMATCH\n".to_vec());
    run(&dir, &|_| {});
    assert!(mock.join().unwrap().is_some(), "the daemon was asked once");
}

#[test]
fn a11y_batch_stdin_survives_the_direct_path() {
    let dir = Dir::new();
    fs::copy(BINARY, dir.path("mindectl-ipc")).unwrap();
    fs::rename(fake_helper(&dir), dir.path("minde-a11y")).unwrap();
    let mock = daemon_mock(&dir, b"MINDE-A11Y-BUS-MISMATCH\n".to_vec());
    let mut child = run_copy(
        Command::new(dir.path("mindectl-ipc"))
            .env("XDG_RUNTIME_DIR", &dir.0)
            .env_remove("MINDE_A11Y_HELPER")
            .env_remove("MINDE_A11Y_DAEMON")
            .env_remove("MINDE_A11Y_SNAPSHOT")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(["a11y", "batch", "3"])
            .stdin(Stdio::piped()),
        Command::spawn,
    );
    child.stdin.take().unwrap().write_all(b"payload\n").unwrap();
    let output = child.wait_with_output().unwrap();
    mock.join().unwrap().unwrap();
    assert_eq!(code(&output), 7);
    assert_eq!(dir.text("stdin"), "payload\n");
}

#[test]
fn a11y_lost_connection_never_reruns_mutating_operations() {
    for (op, mutating) in [
        ("focus", true),
        ("click", true),
        ("set-text", true),
        ("tree", false),
    ] {
        for reply in [
            &b""[..],
            b"garbage\n",
            b"MINDE-A11Y-BUS-MISMATCH",
            b"MINDE-A11Y-V9 x\n",
            b"MINDE-A11Y-V1 0 5 0\nab",
        ] {
            let dir = Dir::new();
            let helper = fake_helper(&dir);
            let mock = daemon_mock(&dir, reply.to_vec());
            let output = mctl(&dir)
                .args(["a11y", op, "1"])
                .env("MINDE_A11Y_HELPER", &helper)
                .output()
                .unwrap();
            mock.join().unwrap().unwrap();
            if mutating {
                assert_eq!(code(&output), 3, "{op} {reply:?}");
                assert_eq!(output.stdout, b"{\"ok\": false, \"error\": \"transport\", \"message\": \"lost a11y response; inspect the target before retrying\"}\n");
                assert_eq!(
                    output.stderr,
                    b"mindectl: a11y helper connection lost; the operation may have been performed\n"
                );
                assert!(!dir.path("ran").exists(), "{op} must not be re-executed");
            } else {
                assert!(dir.path("ran").exists(), "{op} may be re-run");
                assert_eq!(code(&output), 7);
            }
        }
    }
}

#[test]
fn a11y_argument_errors() {
    let dir = Dir::new();
    let usage = b"usage: mindectl a11y OPERATION WINDOW-ID [OPTIONS]\n";
    for arguments in [
        vec!["a11y"],
        vec!["a11y", "--help"],
        vec!["a11y", "-h", "x"],
        vec!["a11y", "tree"],
        vec!["a11y", "bogus", "1"],
    ] {
        let output = mctl(&dir)
            .args(&arguments)
            .env("MINDE_CTL_DELEGATED", "1") // no Guile client may be used
            .output()
            .unwrap();
        assert_eq!(code(&output), 2, "{arguments:?}");
        assert_eq!(output.stderr, usage, "{arguments:?}");
    }
    for id in ["abc", "", "1x", "-1", "+1"] {
        let output = mctl(&dir).args(["a11y", "tree", id]).output().unwrap();
        assert_eq!(code(&output), 2, "{id:?}");
        assert_eq!(output.stderr, b"mindectl: expected a numeric window ID\n");
    }
    // With a Guile client the usage text has one source: the client.
    let client = dir.script("client.sh", "printf '%s|' \"$@\"; exit 4\n");
    let output = mctl(&dir)
        .args(["a11y", "--help"])
        .env("MINDE_GUILE_CLIENT", &client)
        .output()
        .unwrap();
    assert_eq!(
        (code(&output), output.stdout),
        (4, b"a11y|--help|".to_vec())
    );
}

// ------------------------------------------------------------ fallback

#[test]
fn fallback_runs_the_client_with_its_environment() {
    let dir = Dir::new();
    let client = dir.script(
        "client.sh",
        "echo \"$MINDE_NO_NATIVE_CTL $MINDE_CTL_DELEGATED\"\nfor a; do echo \"[$a]\"; done\nexit 5\n",
    );
    let output = mctl(&dir)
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
fn replay_command(dir: &Dir, requests: &str) -> Option<Command> {
    let python = Command::new("python3")
        .args([
            "-c",
            "import os, sys; print(os.path.realpath(sys.executable))",
        ])
        .output()
        .ok()?;
    assert!(python.status.success());
    let python = std::str::from_utf8(&python.stdout).unwrap().trim();
    assert!(Path::new(python).is_absolute());
    let body = r#"
import os, socket, time
d = os.environ["XDG_RUNTIME_DIR"]
with open(os.environ["READY"], "w") as f: print(os.getpid(), d, file=f)
time.sleep(float(os.environ.get("REPLAY_DELAY", "0")))
for a in os.environ["REQUESTS"].splitlines():
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(d + "/minde-ipc.sock")
        s.sendall(a.encode())
        s.shutdown(socket.SHUT_WR)
        print(s.makefile("rb").read().decode())
print("events:" + os.readlink(d + "/minde-events.sock"))
print("env:" + os.environ["MINDE_NO_NATIVE_CTL"] + os.environ["MINDE_CTL_DELEGATED"])
print("replayed:" + os.environ["MINDE_REPLAY_EXCHANGES"])
print("mode:" + oct(os.stat(d).st_mode & 0o777))
"#;
    let client = dir.path("replay-client");
    fs::write(&client, format!("#!{python}\n{body}")).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = mctl(dir);
    cmd.args(["eval", "(one)"])
        .env("MINDE_GUILE_CLIENT", client)
        .env("READY", dir.path("ready"))
        .env("REQUESTS", requests);
    Some(cmd)
}

#[test]
fn replay_serves_recorded_exchanges_then_relays() {
    let dir = Dir::new();
    let Some(mut cmd) = replay_command(&dir, "(one)\n(two)") else {
        return;
    };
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
    let Some(mut cmd) = replay_command(&dir, "(different)\n(one)") else {
        return;
    };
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
        let Some(mut cmd) = replay_command(&dir, "(one)") else {
            return;
        };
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
    let Some(mut cmd) = replay_command(&dir, "(one)\n(two)") else {
        return;
    };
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

fn cli_is_real() -> bool {
    include_str!("../src/mindectl_ipc/cli.rs").contains("transport::")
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
    if !cli_is_real() || Command::new("guile").arg("--version").output().is_err() {
        eprintln!("skipping: cli.rs is still a stub or guile is missing");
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

/// A fake helper printing its arguments, for commands that must not depend
/// on a compositor: `a11y` with the daemon disabled runs it captured.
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
        .env("MINDE_A11Y_DAEMON", "0")
        .env("MINDE_A11Y_HELPER", helper)
        .env("MINDE_CTL_DELEGATED", "1")
        .stdin(Stdio::piped());
    if framed {
        command.arg("--framed");
    }
    command
}

fn socket_arg(dir: &Dir) -> String {
    dir.path("minde-ipc.sock").display().to_string()
}

#[test]
fn delegated_capture_caps_combined_stdout_and_stderr() {
    let dir = Dir::new();
    let helper = dir.script(
        "large",
        "head -c 8388608 /dev/zero; head -c 8388609 /dev/zero >&2",
    );
    let mut child = batch_command(&dir, true)
        .env_remove("MINDE_CTL_DELEGATED")
        .env("MINDE_GUILE_CLIENT", &helper)
        .env("MINDE_A11Y_HELPER", &helper)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for args in [
        &[&b"check-config"[..], b"x"][..],
        &[&b"a11y"[..], b"tree", b"1"],
    ] {
        stdin.write_all(&frame(args)).unwrap();
    }
    drop(stdin);
    let result = child.wait_with_output().unwrap();
    assert_eq!(code(&result), 0);
    let mut reader = &result.stdout[..];
    for _ in 0..2 {
        let (code, out, err) = read_frame(&mut reader);
        assert_ne!(code, 0);
        assert!(out.is_empty());
        assert!(String::from_utf8_lossy(&err).contains("exceeds 16 MiB"));
    }
}

#[test]
fn batch_ndjson_responses() {
    let dir = Dir::new();
    let mut child = batch_command(&dir, false).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let socket = socket_arg(&dir);
    let mut ask = |line: &str| {
        // One request, one flushed answer, before the next request exists.
        stdin.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        lines.read_line(&mut reply).unwrap();
        reply
    };
    let escaped_arg = "x\\n\\\"q\\\"\\u00e9\\ud83d\\ude00\\/";
    let reply = ask(&format!(
        "  [\"a11y\", \"tree\", \"7\", \"--name\", \"{escaped_arg}\"] \r\n"
    ));
    let expected_out = format!(
        "arg:tree\\narg:--window\\narg:7\\narg:--ipc-socket\\narg:{socket}\\narg:--name\\narg:x\\n\\\"q\\\"\u{e9}\u{1f600}/\\nbin\\u0001\u{fffd}"
    );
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
    let reply = ask("[\"a11y\",\"tree\",\"1\"]\n");
    assert!(reply.starts_with("{\"exit\":7,"), "{reply}");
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
        .write_all(b"[\"a11y\",\"tree\",\"2\"]")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 0);
    assert!(
        output
            .stdout
            .starts_with(b"{\"exit\":7,\"stdout\":\"arg:tree")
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
    let socket = socket_arg(&dir);
    let arguments: [&[u8]; 6] = [b"a11y", b"tree", b"7", b"--name", b"l1\nl2\xff", b""];
    stdin.write_all(&frame(&arguments)).unwrap();
    let (exit, out, err) = read_frame(&mut stdout);
    assert_eq!(exit, 7);
    let mut expected =
        format!("arg:tree\narg:--window\narg:7\narg:--ipc-socket\narg:{socket}\narg:--name\narg:")
            .into_bytes();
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
fn batch_runs_native_commands_when_the_cli_is_real() {
    if !cli_is_real() {
        eprintln!("skipping: cli.rs is still a stub");
        return;
    }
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
