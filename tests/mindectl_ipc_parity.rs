// SPDX-License-Identifier: GPL-3.0-or-later

//! The native `mindectl-ipc` client against scripted mock compositors.
//!
//! Part one pins exact outputs read off `control-client.scm`. Part two runs
//! the same argv through the real Guile client (one long-lived process, one
//! `control-client-main` call per case) and compares stdout, stderr, exit
//! status, request bytes and connection count. Part two is skipped when
//! `guile` is not on PATH. No test touches the real session: each case owns
//! a private runtime directory with its own sockets.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ mock

#[derive(Clone)]
enum Behavior {
    Reply(Vec<u8>),
    /// Close without a reply.
    Close,
    /// Send BYTES, then hold the connection open for the given milliseconds.
    Partial(Vec<u8>, u64),
    Delayed(u64, Vec<u8>),
    /// A reply of this many bytes.
    Huge(usize),
}

#[derive(Clone)]
enum Wake {
    Send(Vec<u8>),
    Close,
}

#[derive(Clone)]
struct Step {
    behavior: Behavior,
    /// After answering: wait, then act on every event-socket client.
    wake: Option<(u64, Wake)>,
}

impl Step {
    fn wake(mut self, after_ms: u64, wake: Wake) -> Self {
        self.wake = Some((after_ms, wake));
        self
    }
}

fn step(behavior: Behavior) -> Step {
    Step {
        behavior,
        wake: None,
    }
}

fn r(text: &str) -> Step {
    step(Behavior::Reply(text.as_bytes().to_vec()))
}

fn close() -> Step {
    step(Behavior::Close)
}

#[derive(Clone, Default)]
struct Script {
    steps: Vec<Step>,
    events: bool,
    unsafe_dir: bool,
    no_socket: bool,
    never_accept: bool,
}

struct Mock {
    dir: PathBuf,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    events: Arc<Mutex<Vec<UnixStream>>>,
    _held: Vec<UnixListener>,
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn serve(
    listener: UnixListener,
    steps: Vec<Step>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    events: Arc<Mutex<Vec<UnixStream>>>,
    stop: Arc<AtomicBool>,
) {
    let mut steps = steps.into_iter();
    while !stop.load(Ordering::Relaxed) {
        let Ok((mut stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut request = Vec::new();
        let _ = stream.read_to_end(&mut request);
        requests.lock().unwrap().push(request);
        let Some(step) = steps.next() else {
            continue;
        };
        match step.behavior {
            Behavior::Reply(bytes) => {
                let _ = stream.write_all(&bytes);
            }
            Behavior::Close => {}
            Behavior::Partial(bytes, hold) => {
                let _ = stream.write_all(&bytes);
                thread::sleep(Duration::from_millis(hold));
            }
            Behavior::Delayed(delay, bytes) => {
                thread::sleep(Duration::from_millis(delay));
                let _ = stream.write_all(&bytes);
            }
            Behavior::Huge(size) => {
                let chunk = vec![b'x'; 65536];
                let mut left = size;
                while left > 0 {
                    let n = left.min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    left -= n;
                }
            }
        }
        drop(stream);
        if let Some((delay, wake)) = step.wake {
            thread::sleep(Duration::from_millis(delay));
            let mut clients = events.lock().unwrap();
            match wake {
                Wake::Send(bytes) => {
                    for client in clients.iter_mut() {
                        let _ = client.write_all(&bytes);
                    }
                }
                Wake::Close => clients.clear(),
            }
        }
    }
}

impl Mock {
    fn start(script: &Script) -> Mock {
        let dir = PathBuf::from(format!(
            "/tmp/mp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        let mut held = Vec::new();
        if script.events {
            let listener = UnixListener::bind(dir.join("minde-events.sock")).unwrap();
            listener.set_nonblocking(true).unwrap();
            let (events, stop) = (events.clone(), stop.clone());
            threads.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => events.lock().unwrap().push(stream),
                        Err(_) => thread::sleep(Duration::from_millis(2)),
                    }
                }
            }));
        }
        if !script.no_socket {
            let listener = UnixListener::bind(dir.join("minde-ipc.sock")).unwrap();
            if script.never_accept {
                held.push(listener);
            } else {
                listener.set_nonblocking(true).unwrap();
                let (steps, requests, events, stop) = (
                    script.steps.clone(),
                    requests.clone(),
                    events.clone(),
                    stop.clone(),
                );
                threads.push(thread::spawn(move || {
                    serve(listener, steps, requests, events, stop)
                }));
            }
        }
        if script.unsafe_dir {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Mock {
            dir,
            requests,
            stop,
            threads,
            events,
            _held: held,
        }
    }

    fn event_clients(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    fn send_events(&self, bytes: &[u8]) {
        for client in self.events.lock().unwrap().iter_mut() {
            let _ = client.write_all(bytes);
        }
    }

    fn close_events(&self) {
        self.events.lock().unwrap().clear();
    }

    /// Stops the servers and returns every request, in connection order.
    fn finish(self) -> Vec<Vec<u8>> {
        self.stop.store(true, Ordering::Relaxed);
        let requests = self.requests.lock().unwrap().clone();
        for handle in self.threads {
            let _ = handle.join();
        }
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.dir);
        requests
    }
}

// ----------------------------------------------------------------- runners

#[derive(Debug, PartialEq)]
struct Outcome {
    status: i32,
    stdout: String,
    stderr: String,
    requests: Vec<String>,
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Dropping a note Guile prints when a stale compiled file shadows source.
fn without_notes(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.starts_with(";;;"))
        .collect()
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run_with_timeout(mut command: Command, limit: Duration) -> (i32, Vec<u8>, Vec<u8>) {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let id = child.id();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(limit) {
        Ok(output) => {
            let output = output.unwrap();
            (
                output.status.code().unwrap_or(-1),
                output.stdout,
                output.stderr,
            )
        }
        Err(_) => {
            let _ = Command::new("kill").arg("-9").arg(id.to_string()).status();
            panic!("command exceeded {limit:?}");
        }
    }
}

/// How the native client may reach Guile in a test.
#[derive(Clone, Copy, PartialEq)]
enum Guile {
    /// A path that does not exist: the fast path must not need it.
    Absent,
    Script,
}

fn native_env(command: &mut Command, dir: &Path, guile: Guile) {
    native_env_in(command, dir, guile, "C.UTF-8");
}

fn native_env_in(command: &mut Command, dir: &Path, guile: Guile, locale: &str) {
    command
        .env_remove("MINDE_GUILE")
        .env_remove("MINDE_NO_NATIVE_CTL")
        .env_remove("TMPDIR")
        .env_remove("MINDE_CTL_DELEGATED")
        .env("XDG_RUNTIME_DIR", dir)
        .env("LC_ALL", locale)
        .env(
            "MINDE_GUILE_CLIENT",
            match guile {
                Guile::Absent => repo().join("no-such-guile-client"),
                Guile::Script => repo().join("scripts/mindectl"),
            },
        );
}

fn run_native(args: &[&str], script: &Script, guile: Guile) -> Outcome {
    run_native_in(args, script, guile, "C.UTF-8")
}

fn run_native_in(args: &[&str], script: &Script, guile: Guile, locale: &str) -> Outcome {
    let mock = Mock::start(script);
    let mut command = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"));
    command.args(args).current_dir(repo());
    native_env_in(&mut command, &mock.dir, guile, locale);
    let (status, stdout, stderr) = run_with_timeout(command, Duration::from_secs(25));
    let requests = mock.finish().iter().map(|bytes| lossy(bytes)).collect();
    Outcome {
        status,
        stdout: lossy(&stdout),
        stderr: without_notes(&lossy(&stderr)),
        requests,
    }
}

/// `sh scripts/mindectl ARGS` with the native client disabled.
fn run_shell(args: &[&str], script: &Script) -> Outcome {
    run_shell_in(args, script, "C.UTF-8")
}

fn run_shell_in(args: &[&str], script: &Script, locale: &str) -> Outcome {
    let mock = Mock::start(script);
    let mut command = Command::new("sh");
    command
        .arg("scripts/mindectl")
        .args(args)
        .current_dir(repo())
        .env_remove("TMPDIR")
        .env("XDG_RUNTIME_DIR", &mock.dir)
        .env("LC_ALL", locale)
        .env("MINDE_NO_NATIVE_CTL", "1")
        .env("GUILE_AUTO_COMPILE", "0");
    let (status, stdout, stderr) = run_with_timeout(command, Duration::from_secs(25));
    let requests = mock.finish().iter().map(|bytes| lossy(bytes)).collect();
    Outcome {
        status,
        stdout: lossy(&stdout),
        stderr: without_notes(&lossy(&stderr)),
        requests,
    }
}

const GUILE_DRIVER: &str = r#"
(use-modules (minde control-client) (ice-9 rdelim) (rnrs bytevectors))
(define real-out (current-output-port))
(set-port-encoding! (current-input-port) "UTF-8")
(define (hex string)
  (apply string-append
         (map (lambda (b) (string-append (if (< b 16) "0" "") (number->string b 16)))
              (bytevector->u8-list (string->utf8 string)))))
(let loop ()
  (let ((line (read-line)))
    (unless (eof-object? line)
      (let* ((arguments (call-with-input-string line read))
             (out (open-output-string))
             (err (open-output-string))
             (status (with-output-to-port out
                       (lambda ()
                         (with-error-to-port err
                           (lambda () (control-client-main arguments)))))))
        (format real-out "STATUS ~a~%OUT ~a~%ERR ~a~%" status
                (hex (get-output-string out)) (hex (get-output-string err)))
        (force-output real-out)
        (loop)))))
"#;

struct GuileDriver {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn guile_available() -> bool {
    Command::new("guile")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn scheme_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:x};", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn unhex(text: &str) -> String {
    let bytes: Vec<u8> = (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    lossy(&bytes)
}

impl GuileDriver {
    fn start() -> GuileDriver {
        let mut child = Command::new("guile")
            .args([
                "-q",
                "--no-auto-compile",
                "-L",
                "scheme",
                "-c",
                GUILE_DRIVER,
            ])
            .current_dir(repo())
            .env("LC_ALL", "C.UTF-8")
            .env("GUILE_AUTO_COMPILE", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        GuileDriver {
            child,
            stdin,
            stdout,
        }
    }

    fn run(&mut self, args: &[&str], script: &Script) -> Outcome {
        let mock = Mock::start(script);
        let path = mock.dir.join("minde-ipc.sock");
        let mut line = format!("({}", scheme_string(path.to_str().unwrap()));
        for argument in args {
            line.push(' ');
            line.push_str(&scheme_string(argument));
        }
        line.push_str(")\n");
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
        let mut field = |prefix: &str| {
            let mut text = String::new();
            self.stdout.read_line(&mut text).unwrap();
            text.strip_prefix(prefix)
                .unwrap_or_else(|| panic!("driver said {text:?}, wanted {prefix}"))
                .trim_end()
                .to_string()
        };
        let status = field("STATUS ").parse().unwrap();
        let stdout = unhex(&field("OUT "));
        let stderr = unhex(&field("ERR "));
        let requests = mock.finish().iter().map(|bytes| lossy(bytes)).collect();
        Outcome {
            status,
            stdout,
            stderr,
            requests,
        }
    }
}

impl Drop for GuileDriver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ------------------------------------------------------------------- cases

struct Case {
    name: &'static str,
    args: Vec<String>,
    script: Script,
    /// (status, stdout, stderr) pinned by hand.
    expect: Option<(i32, String, String)>,
    expect_requests: Option<Vec<String>>,
    /// Needs the Guile fallback for the native client.
    fallback: bool,
}

fn case(name: &'static str, args: &[&str], steps: Vec<Step>) -> Case {
    Case {
        name,
        args: args.iter().map(|text| text.to_string()).collect(),
        script: Script {
            steps,
            ..Script::default()
        },
        expect: None,
        expect_requests: None,
        fallback: false,
    }
}

impl Case {
    fn expect(mut self, status: i32, stdout: &str, stderr: &str) -> Self {
        self.expect = Some((status, stdout.into(), stderr.into()));
        self
    }
    fn requests(mut self, requests: &[&str]) -> Self {
        self.expect_requests = Some(requests.iter().map(|text| text.to_string()).collect());
        self
    }
    fn events(mut self) -> Self {
        self.script.events = true;
        self
    }
    fn with(mut self, edit: impl FnOnce(&mut Script)) -> Self {
        edit(&mut self.script);
        self
    }
    fn fallback(mut self) -> Self {
        self.fallback = true;
        self
    }
}

const WINDOWS: &str = "((@@ (minde control) windows-snapshot))";

/// The transport error datum text for `--scheme` output.
fn transport(code: &str, message: &str, sent: bool) -> String {
    let (outcome, started) = if sent {
        ("unknown", "unknown")
    } else {
        ("not-started", "#f")
    };
    format!(
        "(error {code} () \"{message}\" \"\" ((stage . transport) (outcome . {outcome}) (execution-started? . {started}) (execution-completed? . #f) (effects-may-have-occurred? . {})))\n",
        if sent { "#t" } else { "#f" }
    )
}

fn validation(message: &str) -> String {
    format!(
        "(error invalid-argument () \"{message}\" \"\" ((stage . validation) (execution-started? . #f) (execution-completed? . #f) (effects-may-have-occurred? . #f)))\n"
    )
}

const ALLOCATION: &str = "(ok ((session . \"s\") (revision . 7) (request-id . \"s:1\")))";
const APPLIED: &str = "(ok ((schema-version . 1) (session . \"s\") (revision . 8) (request-id . \"s:1\") (status . applied) (value . ((focused-window . 42)))))";
const APPLIED_OUT: &str = "(ok ((schema-version . 1) (session . \"s\") (revision . 8) (request-id . \"s:1\") (status . applied) (value (focused-window . 42))))";
const PENDING: &str =
    r#"(ok ((session . "s") (request-id . "s:1") (status . pending) (value . null)))"#;
const DONE: &str =
    r#"(ok ((session . "s") (request-id . "s:1") (status . applied) (value . null)))"#;
const REJECTED: &str = r#"(ok ((session . "s") (request-id . "s:1") (status . error) (error (code . stale-state) (stage . validation))))"#;
const REJECTED_HUMAN: &str = "((session . \"s\") (request-id . \"s:1\") (status . error) (error (code . stale-state) (stage . validation)))\n";
const MISMATCH: &str = r#"(ok ((session . "new") (request-id . "s:1") (status . error) (error (code . session-mismatch) (stage . validation) (effects-may-have-occurred . #f))))"#;
const ERROR_WITH_TRACE: &str = "(error oops () \"failure\" \"TRACE\" ((stage . execution)))";
const GUARDED_CALL: &str = "(perform-action! (quote focus-window!) (quote ((window . 42))) #:session \"s\" #:if-revision 7 #:request-id \"s:1\")";
const DESKTOP: &str = "(ok ((schema-version . 1) (session . \"s\") (windows . #()) (groups . #()) (outputs . #()) (layouts . #(\"wide\")) (focused-window . null)))";
const SNAPSHOT: &str = "(ok ((session . \"s\") (event-sequence . 10) (windows . #())))";
const PAGE: &str = "(ok ((session . \"s\") (sequence . 10) (gap . #f) (events . #())))";

/// `call focus-window! ((window . 42))` followed by EXTRA.
fn ca(extra: &[&'static str]) -> Vec<&'static str> {
    ["call", "focus-window!", "((window . 42))"]
        .into_iter()
        .chain(extra.iter().copied())
        .collect()
}

fn cases() -> Vec<Case> {
    let long = "x".repeat(70_000);
    let huge = 1024 * 1024 + 1;
    let mut cases = vec![
        // ---- eval in every mode
        case("eval human", &["eval", "(+ 1 2)"], vec![r("(ok 3)")])
            .expect(0, "3\n", "")
            .requests(&["(+ 1 2)"]),
        case("eval scheme", &["eval", "(+ 1 2)", "--scheme"], vec![r("(ok 3)")])
            .expect(0, "(ok 3)\n", ""),
        case("eval machine", &["eval", "(+ 1 2)", "--machine"], vec![r("(ok 3)")])
            .expect(0, "(ok 3)\n", ""),
        case("eval json", &["eval", "(+ 1 2)", "--json"], vec![r("(ok 3)")]),
        case("eval json raw list", &["eval", "'((a . 1))", "--json"], vec![r("(ok ((a . 1)))")]),
        case("eval unicode", &["eval", "(list \"#< λ\" 1)"], vec![r("(ok (\"#< λ\" 1))")])
            .expect(0, "(\"#< λ\" 1)\n", ""),
        case("eval error human", &["eval", "(error)"], vec![r(ERROR_WITH_TRACE)])
            .expect(1, "", "mindectl: oops: failure\n"),
        case("eval error backtrace", &["eval", "(error)", "--backtrace"], vec![r(ERROR_WITH_TRACE)])
            .expect(1, "", "mindectl: oops: failure\nTRACE"),
        case("eval error scheme", &["eval", "(error)", "--scheme"], vec![r(ERROR_WITH_TRACE)])
            .expect(1, &format!("{ERROR_WITH_TRACE}\n"), ""),
        case("eval error json", &["eval", "(error)", "--json"], vec![r(ERROR_WITH_TRACE)]),
        case(
            "eval error without metadata",
            &["eval", "(error)"],
            vec![r("(error oops () \"failure\" \"TRACE\")")],
        )
        .expect(1, "", "mindectl: oops: failure\n"),
        case(
            "eval error code is a list",
            &["eval", "x"],
            vec![r("(error (a \"b\" 1) () \"m\" \"\" ((stage . x)))")],
        ),
        case("option before command", &["--scheme", "eval", "1"], vec![r("(ok 1)")])
            .expect(0, "(ok 1)\n", ""),
        case("json flag first", &["--json", "eval", "1"], vec![r("(ok 1)")]),
        case("options between", &["eval", "--timeout-ms", "500", "1", "--scheme"], vec![r("(ok 1)")])
            .expect(0, "(ok 1)\n", "")
            .requests(&["1"]),
        case("duplicate timeout last wins", &["eval", "1", "--timeout-ms", "5", "--timeout-ms", "700"], vec![r("(ok 1)")])
            .expect(0, "1\n", ""),
        case("eval nothing printed", &["eval", ""], vec![r("(ok #t)")]).expect(0, "#t\n", ""),
        // ---- the other commands
        case("capabilities", &["capabilities"], vec![r("(ok ((actions . (((name . a) (effects . unknown))))))")])
            .requests(&["(capabilities)"]),
        case("capabilities json", &["capabilities", "--json"], vec![r("(ok ((actions . (((name . a) (effects . unknown))))))")]),
        case("capabilities scheme", &["capabilities", "--scheme"], vec![r("(ok ((actions . ())))")]),
        case("help", &["help", "focus-window!"], vec![r("(ok ((name . focus-window!)))")])
            .requests(&["(describe-action (quote focus-window!))"]),
        case("help json", &["help", "focus-window!", "--json"], vec![r("(ok ((name . focus-window!)))")]),
        case("help overview human", &["help"], vec![r("(ok \"line1\\nline2\")")])
            .expect(0, "line1\nline2\n", "")
            .requests(&["(help)"]),
        case("help overview json", &["help", "--json"], vec![r("(ok \"line1\\nline2\")")])
            .expect(0, "\"line1\\nline2\"\n", "")
            .requests(&["(help)"]),
        case("help overview scheme", &["help", "--scheme"], vec![r("(ok \"line1\\nline2\")")])
            .expect(0, "(ok \"line1\\nline2\")\n", "")
            .requests(&["(help)"]),
        case("help too many args", &["help", "a", "b"], vec![])
            .expect(2, "", "mindectl: invalid-argument: invalid command or arguments; run mindectl --help\n"),
        case("search", &["search", "foo \"bar\""], vec![r("(ok ())")])
            .requests(&["(search-actions \"foo \\\"bar\\\"\")"]),
        case("search json", &["search", "x", "--json"], vec![r("(ok ((a . 1)))")]),
        case("query desktop", &["query", "desktop"], vec![r(DESKTOP)])
            .requests(&["(desktop-snapshot)"]),
        case("query desktop json", &["query", "desktop", "--json"], vec![r(DESKTOP)]),
        case("query desktop scheme", &["query", "desktop", "--scheme"], vec![r(DESKTOP)])
            .expect(0, &format!("{DESKTOP}\n"), ""),
        case("query windows", &["query", "windows"], vec![r("(ok ((windows . #())))")])
            .requests(&[WINDOWS]),
        case("query windows json", &["query", "windows", "--json"], vec![r("(ok ((windows . #())))")]),
        case("request", &["request"], vec![r(ALLOCATION)]).requests(&["(new-action-request)"]),
        case("request json", &["request", "--json"], vec![r(ALLOCATION)]),
        case("events-since", &["events-since", "5"], vec![r("(ok ((session . \"s\") (sequence . 5) (gap . #f) (events . #())))")])
            .requests(&["(events-since 5)"]),
        case("events-since session", &["events-since", "007", "--session", "s", "--json"], vec![r(PAGE)])
            .requests(&["(events-since 7 #:session \"s\")"]),
        case("events-since hex", &["events-since", "#x10"], vec![r("(ok 1)")]).fallback(),
        case("events-since ratio", &["events-since", "10/2"], vec![r("(ok 1)")]).fallback(),
        case("events-since float", &["events-since", "1e3"], vec![r("(ok 1)")]).fallback(),
        case("events-since negative", &["events-since", "-1", "--scheme"], vec![])
            .expect(2, &validation("sequence must be a nonnegative integer"), ""),
        case("events-since junk", &["events-since", "abc"], vec![])
            .expect(2, "", "mindectl: invalid-argument: sequence must be a nonnegative integer\n"),
        case("events-since missing", &["events-since"], vec![])
            .expect(2, "", "mindectl: invalid-argument: invalid command or arguments; run mindectl --help\n"),
        // ---- usage and option errors, all before connecting
        case("unknown option", &["eval", "1", "--bogus"], vec![])
            .expect(2, "", "mindectl: invalid-argument: unknown or incomplete option: --bogus\n")
            .requests(&[]),
        case("unknown option json", &["eval", "1", "--bogus", "--json"], vec![]),
        case("unknown option scheme", &["eval", "1", "--bogus", "--scheme"], vec![])
            .expect(2, &validation("unknown or incomplete option: --bogus"), ""),
        case("dangling session", &["call", "--session"], vec![])
            .expect(2, "", "mindectl: invalid-argument: unknown or incomplete option: --session\n"),
        case("trailing separator", &["eval", "1", "--"], vec![r("(ok 1)")])
            .expect(0, "1\n", "").requests(&["1"]),
        case("literal mode flag", &["eval", "--", "--json"], vec![r("(ok 42)")])
            .expect(0, "42\n", "").requests(&["--json"]),
        case("literal separator", &["search", "--", "--"], vec![r("(ok ())")])
            .requests(&[r#"(search-actions "--")"#]),
        case("literal flag after bad arity", &["eval", "1", "--", "--json"], vec![])
            .expect(2, "", "mindectl: invalid-argument: invalid command or arguments; run mindectl --help\n"),
        case("mode flag as session value", &["wait", "--session", "--json"], vec![])
            .expect(2, "", "mindectl: invalid-argument: wait requires a receipt ID\n"),
        case("joined values", &ca(&["--request-id=s:1", "--session=s", "--revision=007", "--timeout-ms=300", "--scheme"]), vec![r(APPLIED)])
            .expect(0, &format!("{APPLIED_OUT}\n"), "").requests(&[GUARDED_CALL]),
        case("joined session containing equals", &["events-since", "--session=a=b", "--", "7"], vec![r(PAGE)])
            .requests(&[r#"(events-since 7 #:session "a=b")"#]),
        case("separator is required value", &["events-since", "--session", "--", "7"], vec![r(PAGE)])
            .requests(&[r#"(events-since 7 #:session "--")"#]),
        case("query after separator", &["query", "--scheme", "--", "desktop"], vec![r(DESKTOP)])
            .expect(0, &format!("{DESKTOP}\n"), "").requests(&["(desktop-snapshot)"]),
        case("joined invalid revision", &ca(&["--revision="]), vec![])
            .expect(2, "", "mindectl: invalid-argument: --revision requires a nonnegative integer\n"),
        case("joined count", &["watch", "--count=1", "--"], vec![r(SNAPSHOT)])
            .requests(&["(desktop-snapshot)"]),
        case("single dash is positional", &["eval", "-1"], vec![r("(ok -1)")]).requests(&["-1"]),
        case("timeout zero", &["eval", "1", "--timeout-ms", "0"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --timeout-ms must be between 1 and 3600000\n"),
        case("timeout too big", &["eval", "1", "--timeout-ms", "3600001", "--json"], vec![]),
        case("timeout max", &["eval", "1", "--timeout-ms", "3600000"], vec![r("(ok 1)")]),
        case("timeout negative", &["eval", "1", "--timeout-ms", "-5"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --timeout-ms requires a nonnegative integer\n"),
        case("timeout word", &["eval", "1", "--timeout-ms", "soon"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --timeout-ms requires a nonnegative integer\n"),
        case("timeout float", &["eval", "1", "--timeout-ms", "1e3"], vec![]).fallback(),
        case("timeout hex", &["eval", "1", "--timeout-ms", "#x10"], vec![r("(ok 1)")]).fallback(),
        case("timeout plus", &["eval", "1", "--timeout-ms", "+500"], vec![r("(ok 1)")]),
        case("timeout bignum", &["eval", "1", "--timeout-ms", "99999999999999999999999"], vec![]),
        case("revision negative", &["call", "a", "1", "--revision", "-1"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --revision requires a nonnegative integer\n"),
        case("revision negative zero", &["call", "a", "1", "--revision", "-0", "--request-id", "s:1"], vec![r(APPLIED)]),
        case("count zero", &["watch", "--count", "0"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --count must be positive\n"),
        case("count word", &["watch", "--count", "many"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --count requires a nonnegative integer\n"),
        case("count on eval", &["eval", "1", "--count", "2"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --count does not apply to eval\n"),
        case("live on eval", &["eval", "#t", "--live"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --live does not apply to eval\n"),
        case("session on eval", &["eval", "1", "--session", "s"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --session does not apply to eval\n"),
        case("request id on eval", &["eval", "1", "--request-id", "s:1", "--json"], vec![]),
        case("revision on wait", &["wait", "x", "--revision", "3"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --revision does not apply to wait\n"),
        case("timeout on watch", &["watch", "--timeout-ms", "5"], vec![])
            .expect(2, "", "mindectl: invalid-argument: --timeout-ms does not apply to watch\n"),
        case("json on watch is fine to validate", &["watch", "extra"], vec![])
            .expect(2, "", "mindectl: invalid-argument: watch accepts no positional arguments\n"),
        case("missing command", &["--scheme"], vec![])
            .expect(2, &validation("missing command"), ""),
        case("missing command json", &["--json"], vec![]),
        case("unknown command", &["--scheme", "frobnicate"], vec![])
            .expect(2, &validation("invalid command or arguments; run mindectl --help"), ""),
        case("capabilities with argument", &["capabilities", "x"], vec![])
            .expect(2, "", "mindectl: invalid-argument: invalid command or arguments; run mindectl --help\n"),
        case("query state through client", &["--scheme", "query", "state"], vec![])
            .expect(2, &validation("invalid command or arguments; run mindectl --help"), ""),
        case("wait without id", &["wait"], vec![])
            .expect(2, "", "mindectl: invalid-argument: wait requires a receipt ID\n"),
        case("wait two ids", &["wait", "a", "b", "--json"], vec![]),
        case("call arity", &["call", "only-action"], vec![])
            .expect(2, "", "mindectl: invalid-argument: invalid command or arguments; run mindectl --help\n"),
        case("call empty datum", &["call", "a", ""], vec![])
            .expect(2, "", "mindectl: invalid-argument: expected exactly one Scheme datum\n"),
        case("call two datums", &["call", "a", "1 2"], vec![]).fallback(),
        case("call broken datum", &["call", "a", "(1 2"], vec![]).fallback(),
        case("call reader eval", &["call", "a", "#.(error)", "--json"], vec![]).fallback(),
        // ---- transport failures
        case("missing socket", &["eval", "1", "--scheme"], vec![])
            .with(|s| s.no_socket = true)
            .expect(3, &transport("connection-failed", "IPC connection failed; inspect receipt before retrying any action", false), ""),
        case("missing socket json", &["eval", "1", "--json"], vec![]).with(|s| s.no_socket = true),
        case("unsafe runtime dir", &["eval", "1", "--scheme"], vec![])
            .with(|s| s.unsafe_dir = true)
            .expect(3, &transport("unsafe-runtime-directory", "runtime directory must be private and owned by the calling user", false), "")
            .requests(&[]),
        case("unsafe runtime dir human", &["eval", "1"], vec![]).with(|s| s.unsafe_dir = true)
            .expect(3, "", "mindectl: unsafe-runtime-directory: runtime directory must be private and owned by the calling user\n"),
        case("request too large", &["eval", &long, "--scheme"], vec![])
            .expect(3, &transport("request-too-large", "request exceeds 64 KiB", false), "")
            .requests(&[]),
        case("reply too large", &["eval", "1", "--scheme"], vec![step(Behavior::Huge(huge))])
            .expect(3, &transport("reply-too-large", "IPC reply exceeds 1 MiB", true), ""),
        case("reply just fits", &["eval", "1", "--scheme", "--timeout-ms", "5000"], vec![step(Behavior::Reply(
            format!("(ok \"{}\")", "y".repeat(1024 * 1024 - 7)).into_bytes()))]),
        case("lost reply after send", &["eval", "(set! x 1)", "--scheme"], vec![close()])
            .expect(3, &transport("invalid-reply", "missing, incomplete, or invalid IPC reply", true), ""),
        case("lost reply human", &["eval", "(set! x 1)"], vec![close()])
            .expect(3, "", "mindectl: invalid-reply: missing, incomplete, or invalid IPC reply\n"),
        case("lost reply json", &["eval", "(set! x 1)", "--json"], vec![close()]),
        case("empty request lost reply", &["eval", ""], vec![close()]).requests(&[""]),
        case("truncated reply", &["eval", "1", "--scheme"], vec![r("(ok")]),
        case("two datums reply", &["eval", "1", "--scheme"], vec![r("(ok 1) (ok 2)")]),
        case("reader eval reply", &["eval", "1", "--scheme"], vec![r("#.(+ 1 2)")]).fallback(),
        case("bad envelope", &["eval", "1", "--scheme"], vec![r("(error bad () \"bad\" \"\" 42)")])
            .expect(3, &transport("invalid-reply", "invalid IPC envelope", true), ""),
        case("empty list envelope", &["eval", "1", "--scheme"], vec![r("()")]),
        case("atom envelope", &["eval", "1", "--scheme"], vec![r("42")]),
        case("ok without payload", &["eval", "1", "--scheme"], vec![r("(ok)")]),
        case("ok with two payloads", &["eval", "1", "--scheme"], vec![r("(ok 1 2)")]),
        case("error short", &["eval", "1", "--scheme"], vec![r("(error a () \"m\")")]),
        case("error non-string", &["eval", "1", "--scheme"], vec![r("(error a () m \"\")")]),
        case("error bad metadata entry", &["eval", "1", "--scheme"], vec![r("(error a () \"m\" \"\" (1 2))")]),
        case("error improper metadata", &["eval", "1", "--scheme"], vec![r("(error a () \"m\" \"\" ((a . 1) . 2))")]),
        case("error extra element", &["eval", "1", "--scheme"], vec![r("(error a () \"m\" \"\" ((stage . x)) extra)")]),
        case("error with transport stage", &["eval", "1", "--scheme"], vec![r("(error a () \"m\" \"\" ((stage . transport)))")])
            .expect(3, "(error a () \"m\" \"\" ((stage . transport)))\n", ""),
        case("error empty metadata", &["eval", "1"], vec![r("(error a () \"m\" \"\" ())")])
            .expect(1, "", "mindectl: a: m\n"),
        case("timeout stalled reply", &["eval", "1", "--scheme", "--timeout-ms", "150"], vec![step(Behavior::Partial(b"(ok".to_vec(), 350))])
            .expect(3, &transport("timeout", "IPC deadline exceeded", true), ""),
        case("never accepts", &["eval", "1", "--scheme", "--timeout-ms", "250"], vec![])
            .with(|s| s.never_accept = true)
            .expect(3, &transport("timeout", "IPC deadline exceeded", true), ""),
        case("delayed reply in time", &["eval", "1", "--timeout-ms", "2000"], vec![step(Behavior::Delayed(150, b"(ok 1)".to_vec()))])
            .expect(0, "1\n", ""),
        case("delayed reply too late", &["eval", "1", "--scheme", "--timeout-ms", "100"], vec![step(Behavior::Delayed(300, b"(ok 1)".to_vec()))])
            .expect(3, &transport("timeout", "IPC deadline exceeded", true), ""),
        // ---- query state and the other shell-layer paths use run_shell below
        // ---- call
        case("call explicit receipt", &ca(&["--session", "s", "--revision", "7", "--request-id", "s:1", "--scheme"]),
            vec![r(REJECTED)])
            .expect(1, &format!("{REJECTED}\n"), "")
            .requests(&[GUARDED_CALL]),
        case("call implicit", &ca(&["--scheme"]), vec![r(ALLOCATION), r(APPLIED)])
            .expect(0, &format!("{APPLIED_OUT}\n"), "")
            .requests(&["(new-action-request)", GUARDED_CALL]),
        case("call implicit human", &ca(&[]), vec![r(ALLOCATION), r(APPLIED)]),
        case("call implicit json", &ca(&["--json"]), vec![r(ALLOCATION), r(APPLIED)]),
        case("call keeps given session", &ca(&["--session", "mine", "--scheme"]), vec![r(ALLOCATION), r(MISMATCH)])
            .expect(1, &format!("{MISMATCH}\n"), "")
            .requests(&["(new-action-request)", "(perform-action! (quote focus-window!) (quote ((window . 42))) #:session \"mine\" #:if-revision 7 #:request-id \"s:1\")"]),
        case("call keeps given revision", &ca(&["--revision", "3", "--scheme"]), vec![r(ALLOCATION), r(APPLIED)])
            .requests(&["(new-action-request)", "(perform-action! (quote focus-window!) (quote ((window . 42))) #:session \"s\" #:if-revision 3 #:request-id \"s:1\")"]),
        case("call quoting", &["call", "a b", "((text . \"x\\\" (error)\"))", "--session", "s\"q", "--revision", "7", "--request-id", "s:1", "--scheme"], vec![r(APPLIED)]).fallback(),
        case("call allocation error", &ca(&["--scheme"]), vec![r(ERROR_WITH_TRACE)])
            .expect(1, &format!("{ERROR_WITH_TRACE}\n"), "")
            .requests(&["(new-action-request)"]),
        case("call allocation lost", &ca(&["--scheme"]), vec![close()])
            .expect(3, &transport("invalid-reply", "invalid action request allocation", false), "")
            .requests(&["(new-action-request)"]),
        case("call lost reply", &ca(&["--json"]), vec![r(ALLOCATION), close()]),
        case("call lost reply scheme", &ca(&["--scheme"]), vec![r(ALLOCATION), close()])
            .expect(3, &format!("{}\n", transport("invalid-reply", "missing, incomplete, or invalid IPC reply", true).trim_end().replace("(effects-may-have-occurred? . #t)))", "(effects-may-have-occurred? . #t) (request-id . \"s:1\") (session . \"s\")))")), "")
            .requests(&["(new-action-request)", GUARDED_CALL]),
        case("call explicit lost reply", &ca(&["--request-id", "r:9", "--scheme"]), vec![close()]),
        case("preserve original recovery fields", &ca(&["--request-id=s:1", "--machine"]),
             vec![r(r#"(error oops () "failure" "" ((stage . transport) (request-id . "other:2") (session . "other")))"#)])
            .expect(3, "(error oops () \"failure\" \"\" ((stage . transport) (request-id . \"s:1\") (session . \"s\")))\n", ""),
        case("call error reply gets metadata", &ca(&["--request-id", "r:9", "--scheme"]), vec![r(ERROR_WITH_TRACE)]),
        case("call error reply no metadata", &ca(&["--request-id", "r:9", "--scheme"]), vec![r("(error oops () \"failure\" \"\")")]),
        case("call status error", &ca(&["--request-id=s:1", "--machine"]), vec![r(REJECTED)])
            .expect(1, &format!("{REJECTED}\n"), ""),
        case("call status error human", &ca(&["--request-id=s:1"]), vec![r(REJECTED)])
            .expect(1, "", REJECTED_HUMAN),
        case("call status error json", &ca(&["--request-id=s:1", "--json"]), vec![r(REJECTED)])
            .expect(1, "{\"session\":\"s\",\"request-id\":\"s:1\",\"status\":\"error\",\"error\":{\"code\":\"stale-state\",\"stage\":\"validation\"}}\n", ""),
        case("call unicode datum", &["call", "act", "((t . \"λ é\"))", "--request-id", "s:1", "--scheme"], vec![r(APPLIED)]),
        // ---- call --wait (requests, exit code and both byte streams vs Guile)
        case("call wait applied", &ca(&["--wait", "--scheme"]), vec![r(ALLOCATION), r(APPLIED)]),
        case("call wait bad allocation", &ca(&["--wait", "--json"]), vec![r("(ok ((request-id . 8)))")])
            .requests(&["(new-action-request)"]),
        case("call wait invalid submission", &ca(&["--wait", "--request-id", "s:1"]), vec![r("(ok 7)")])
            .expect(3, "", "mindectl: invalid-reply: invalid action receipt\nmindectl: request-id \"s:1\", session \"s\"\n"),
        case("call wait invalid observation", &ca(&["--wait", "--request-id", "s:1", "--json"]),
             vec![r(PENDING), r("(ok ((status . done) 7))")]),
        case("call wait rejects different receipt", &ca(&["--wait"]), vec![r(ALLOCATION),
             r("(ok ((status . ready) (request-id . \"t:2\") (session . \"t\")))")])
            .expect(3, "", "mindectl: invalid-reply: invalid action receipt\nmindectl: request-id \"s:1\", session \"s\"\n")
            .requests(&["(new-action-request)", GUARDED_CALL]),
        case("call wait infer session", &ca(&["--wait", "--request-id", "a:b:2"]), vec![
            r(r#"(ok ((session . "a:b") (request-id . "a:b:2") (status . pending)))"#),
            r(r#"(ok ((session . "a:b") (request-id . "a:b:2") (status . applied)))"#)])
            .requests(&["(perform-action! (quote focus-window!) (quote ((window . 42))) #:request-id \"a:b:2\")",
                        "(action-status \"a:b:2\" #:session \"a:b\")"]),
        case("call wait returns session validation error", &ca(&["--wait", "--scheme"]), vec![r(ALLOCATION), r(PENDING), r(MISMATCH)])
            .expect(1, &format!("{MISMATCH}\n"), "").requests(&["(new-action-request)", GUARDED_CALL, STATUS_QUERY]),
        case("call wait operation error", &ca(&["--wait", "--request-id", "s:1", "--scheme"]),
             vec![r(PENDING), r(ERROR_WITH_TRACE)]),
        case("call wait observation transport error", &ca(&["--wait", "--request-id", "s:1", "--backtrace"]),
             vec![r(PENDING), close()]),
        case("call wait status misses deadline", &ca(&["--wait", "--timeout-ms", "250", "--json"]),
             vec![r(ALLOCATION), r(PENDING), step(Behavior::Delayed(400, DONE.as_bytes().to_vec()))]),
        case("call wait observation can exceed two seconds", &ca(&["--wait", "--scheme"]),
             vec![r(ALLOCATION), r(PENDING), step(Behavior::Delayed(2200, DONE.as_bytes().to_vec()))])
            .expect(0, &format!("{DONE}\n"), ""),
        case("call wait event deadline", &ca(&["--wait", "--timeout-ms", "250", "--scheme"]),
             vec![r(ALLOCATION), r(PENDING), r(PENDING).wake(10, Wake::Send(vec![1])),
                  step(Behavior::Delayed(350, DONE.as_bytes().to_vec()))]).events(),
        // ---- wait
        case("wait terminal", &["wait", "s:1", "--session", "s", "--scheme"], vec![r(DONE)])
            .expect(0, &format!("{DONE}\n"), "")
            .requests(&["(action-status \"s:1\" #:session \"s\")"]),
        case("wait terminal json", &["wait", "s:1", "--json"], vec![r(DONE)])
            .requests(&["(action-status \"s:1\")"]),
        case("wait error status", &["wait", "s:1", "--scheme"], vec![r(REJECTED)])
            .expect(1, &format!("{REJECTED}\n"), ""),
        case("wait error human", &["wait", "s:1"], vec![r(REJECTED)])
            .expect(1, "", REJECTED_HUMAN),
        case("wait session mismatch", &["wait", "s:1", "--session=s", "--machine"], vec![r(MISMATCH)])
            .expect(1, &format!("{MISMATCH}\n"), ""),
        case("wait rejects a conflicting session guard", &["wait", "s:1", "--session=other"], vec![r(DONE)])
            .expect(3, "", "mindectl: invalid-reply: invalid action receipt\n"),
        case("wait validation error on a literal ID", &["wait", "--", "-h"],
             vec![r(r#"(ok ((session . "s") (request-id . "-h") (status . error) (error (code . invalid-request-id) (stage . validation))))"#)])
            .expect(1, "", "((session . \"s\") (request-id . \"-h\") (status . error) (error (code . invalid-request-id) (stage . validation)))\n"),
        case("wait error reply", &["wait", "s:1"], vec![r(ERROR_WITH_TRACE)]).expect(1, "", "mindectl: oops: failure\n"),
        case("wait unknown status", &["wait", "s:1", "--scheme"], vec![r("(ok ((status . mystery)))")]),
        case("wait non alist", &["wait", "s:1", "--scheme"], vec![r("(ok (1 2))")]),
        case("wait atom payload", &["wait", "s:1", "--scheme"], vec![r("(ok 7)")]),
        case("wait polls with backoff", &["wait", "s:1", "--scheme"], vec![r(PENDING), r(PENDING), r(DONE)])
            .expect(0, &format!("{DONE}\n"), ""),
        case("wait pending timeout no events", &["wait", "s:1", "--timeout-ms", "250", "--scheme"], vec![r(PENDING), r(PENDING), r(PENDING), r(PENDING), r(PENDING), r(PENDING)]),
        case("wait event wake", &["wait", "s:1", "--json"], vec![r(PENDING).wake(250, Wake::Send(b"(automation-result 1 screenshot done)\n".to_vec())), r(DONE)])
            .events(),
        case("wait partial event wake", &["wait", "s:1", "--scheme"], vec![r(PENDING).wake(250, Wake::Send(b"partial".to_vec())), r(DONE)])
            .events(),
        case("wait event close wake", &["wait", "s:1", "--scheme"], vec![r(PENDING).wake(250, Wake::Close), r(DONE)])
            .events(),
        case("wait event deadline", &["wait", "s:1", "--timeout-ms", "200", "--json"], vec![r(PENDING).wake(10, Wake::Close), r(PENDING), r(PENDING), r(PENDING), r(PENDING)])
            .events(),
        // A budget shorter than the first safety poll expires on the quiet socket.
        case("wait event deadline before first poll", &["wait", "s:1", "--timeout-ms", "40", "--scheme"], vec![r(PENDING)])
            .events()
            .expect(3, &transport("observation-timeout", "wait deadline exceeded; action may still complete", true), ""),
        case("wait lost reply", &["wait", "s:1", "--scheme"], vec![close()]),
        // ---- watch
        case("watch snapshot only", &["watch", "--count", "1", "--scheme"], vec![r(SNAPSHOT)])
            .expect(0, "(ok ((type . desktop) (data (session . \"s\") (event-sequence . 10) (windows . #()))))\n", "")
            .requests(&["(desktop-snapshot)"]),
        case("watch snapshot json", &["watch", "--count", "1", "--json"], vec![r(SNAPSHOT)]),
        case("watch pages", &["watch", "--count", "3", "--scheme"], vec![r(SNAPSHOT), r(PAGE), r("(ok ((session . \"s\") (sequence . 11) (gap . #f) (events . #(((sequence . 11) (name . focus-window) (arguments . #(42)))))))")])
            .requests(&["(desktop-snapshot)", "(events-since 10 #:session \"s\")", "(events-since 10 #:session \"s\")"]),
        case("watch pages json", &["watch", "--count", "2", "--json"], vec![r(SNAPSHOT), r(PAGE)]),
        case("watch human", &["watch", "--count", "2"], vec![r(SNAPSHOT), r(PAGE)]),
        case("watch event wake", &["watch", "--count", "3", "--scheme"], vec![r(SNAPSHOT), r(PAGE).wake(350, Wake::Send(b"(focus-window 42)\n".to_vec())), r("(ok ((session . \"s\") (sequence . 11) (gap . #f) (events . #())))")])
            .events(),
        case("watch gap resnapshots", &["watch", "--count", "2", "--scheme"], vec![r(SNAPSHOT), r("(ok ((session . \"s\") (sequence . 99) (gap . #t) (events . #())))"), r("(ok ((session . \"new\") (event-sequence . 1) (windows . #())))")])
            .requests(&["(desktop-snapshot)", "(events-since 10 #:session \"s\")", "(desktop-snapshot)"]),
        case("watch session change", &["watch", "--count", "2", "--scheme"], vec![r(SNAPSHOT), r("(ok ((session . \"new\") (sequence . 1) (gap . #f) (events . #())))"), r(SNAPSHOT)]),
        case("watch reconnects after lost reply", &["watch", "--count", "1", "--scheme"], vec![close(), r(SNAPSHOT)]),
        case("watch error reply reconnects", &["watch", "--count", "1", "--scheme"], vec![r(ERROR_WITH_TRACE), r(SNAPSHOT)]),
        case("watch snapshot without session", &["watch", "--count", "2", "--scheme"], vec![r("(ok ((event-sequence . 1)))"), r("(ok ((event-sequence . 2)))")]),
        // ---- non-alist and odd ok payloads in the other kinds
        case("search atom", &["search", "q", "--scheme"], vec![r("(ok 5)")]),
        case("desktop string payload", &["query", "desktop"], vec![r("(ok \"text\")")]).expect(0, "\"text\"\n", ""),
        case("eval payload with quote", &["eval", "x"], vec![r("(ok (quote a))")]),
        case("eval payload vector", &["eval", "x"], vec![r("(ok #(1 \"two\" three 4.5))")]),
        case("eval payload float", &["eval", "x"], vec![r("(ok 1.5)")]),
        case("eval payload negative zero ratio", &["eval", "x"], vec![r("(ok -12)")]),
        case("call rejects an extreme exponent even for zero", &["call", "act", "0e9999", "--json"], vec![]).fallback().requests(&[]),
        case("extreme zero exponent reply JSON", &["eval","x","--json"], vec![r("(ok 0e9999)")]).fallback().requests(&["x"]),
        // ---- exotic replies the fast reader hands to Guile
        case("exotic char reply", &["eval", "x"], vec![r("(ok #\\a)")]).fallback(),
        case("exotic keyword reply", &["eval", "x", "--scheme"], vec![r("(ok #:kw)")]).fallback(),
        case("exotic rational reply", &["eval", "x"], vec![r("(ok 1/3)")]).fallback(),
        case("exotic quote shorthand", &["eval", "x"], vec![r("(ok 'a)")]).fallback(),
        case("invalid utf8 reply", &["eval", "x"], vec![step(Behavior::Reply(b"(ok \"\xff\")".to_vec()))]).fallback(),
        case("unreadable allocation", &ca(&["--wait","--json"]), vec![r("(ok #<opaque>)")])
            .fallback().requests(&["(new-action-request)"]),
        case("rational allocation", &ca(&["--scheme"]), vec![r("(ok 1/3)")])
            .fallback().requests(&["(new-action-request)"]),
        case("opaque submission", &ca(&["--wait","--json"]), vec![r(ALLOCATION),r("(ok #<opaque>)")])
            .fallback().requests(&["(new-action-request)", GUARDED_CALL]),
        case("unreadable action status", &ca(&["--wait","--machine"]), vec![r(ALLOCATION),r(PENDING),r("(ok #<opaque>)")])
            .fallback().requests(&["(new-action-request)", GUARDED_CALL, STATUS_QUERY]),
        case("opaque wait", &["wait","s:1","--json"], vec![r("(ok #<opaque>)")])
            .fallback().requests(&[r#"(action-status "s:1")"#]),
        case("unrecognized action response", &ca(&["--wait"]), vec![r(ALLOCATION),r("(ok #\\a)")])
            .fallback().requests(&["(new-action-request)", GUARDED_CALL]),
        case("exotic value in terminal observation", &ca(&["--wait","--scheme"]), vec![r(ALLOCATION), r(PENDING),
            r(r#"(ok ((session . "s") (request-id . "s:1") (status . applied) (value . 1/3)))"#)])
            .fallback().requests(&["(new-action-request)", GUARDED_CALL, STATUS_QUERY]),
        case("exotic after allocation", &ca(&["--scheme"]), vec![r(ALLOCATION), r(r#"(ok ((session . "s") (request-id . "s:1") (status . applied) (c . #\x)))"#)]).fallback(),
    ];
    for flag in [
        "--json",
        "--machine",
        "--scheme",
        "--backtrace",
        "--live",
        "--wait",
        "--events",
    ] {
        cases.push(
            case(
                "switch rejects a value",
                &["eval", "1", &format!("{flag}=yes"), "--json"],
                vec![],
            )
            .expect(
                2,
                "",
                &format!("mindectl: invalid-argument: {flag} takes no value\n"),
            )
            .requests(&[]),
        );
    }
    for allocation in [
        "5",
        "()",
        "((other . 1))",
        r#"((request-id . "s:1") (session . "s"))"#,
        r#"((request-id . "s:1") (session . "s") (revision . -1))"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1.0))"#,
        r#"((request-id . "s:1") (session . "s") (revision . "1"))"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1) (revision . 1))"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1) (other . 1) (other . 2))"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1) 7)"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1) . 7)"#,
        r#"((request-id . "s:1") (session . "s") (revision . 1) ("id" . "x"))"#,
        r#"((request-id . "s:1") (session . "t") (revision . 0))"#,
        r#"((request-id . "s:1") (session . "") (revision . 0))"#,
        r#"((request-id . 1) (session . "s") (revision . 0))"#,
        r#"((request-id . "s:") (session . "s") (revision . 0))"#,
        r#"((request-id . "s:0") (session . "s") (revision . 0))"#,
        r#"((request-id . "s:01") (session . "s") (revision . 0))"#,
        r#"((request-id . "s:+1") (session . "s") (revision . 0))"#,
        r#"((request-id . "s:1.0") (session . "s") (revision . 0))"#,
        r#"((request-id . "s:1:2") (session . "s") (revision . 0))"#,
    ] {
        for extra in [&["--scheme"][..], &["--wait", "--scheme"]] {
            cases.push(
                case(
                    "invalid allocation",
                    &ca(extra),
                    vec![r(&format!("(ok {allocation})"))],
                )
                .expect(
                    3,
                    &transport("invalid-reply", "invalid action request allocation", false),
                    "",
                )
                .requests(&["(new-action-request)"]),
            );
        }
    }
    for receipt in [
        "5",
        "\"opaque\"",
        "#f",
        "(1 2)",
        "((status . applied))",
        r#"((status . error) . 7)"#,
        r#"((status . pending) (session . "s"))"#,
        r#"((status . pending) (request-id . "s:1"))"#,
        r#"((status . applied) (session . "s") (request-id . "s:2"))"#,
        r#"((status . pending) (session . "s") (request-id . "s:2"))"#,
        r#"((status . ready) (session . "t") (request-id . "s:1"))"#,
        r#"((status . applied) (session . "s") (request-id . "s:1") (request-id . "s:2"))"#,
        r#"((status . applied) (session . "s") (request-id . "s:1") (status . error))"#,
        r#"((status . applied) (session . "s") (request-id . "s:1") (error (code . invalid)))"#,
        r#"((status . applied) (session . "s") (request-id . "s:1") (revision . -1))"#,
        r#"((status . applied) (session . "s") (request-id . "s:1") (schema-version . "invalid"))"#,
        r#"((status . error) (session . "s") (request-id . "s:1") (error (code . bad) (code . worse)))"#,
        r#"((status . error) (session . "s") (request-id . "s:1") (error (code . session-mismatch) (stage . validation)))"#,
        r#"((status . error) (session . "t") (request-id . "s:1") (error (code . session-mismatch) (stage . validation) (effects-may-have-occurred . #t)))"#,
        r#"((status . error) (session . "t") (request-id . "s:1") (error (code . invalid-request-id) (stage . validation)))"#,
        r#"((status . mystery) (session . "s") (request-id . "s:1"))"#,
        r#"((status . error) (session . "s") (request-id . "s:1") (error . 42))"#,
        r#"((status . error) (session . "t") (request-id . "s:1") (error (code . stale-state) (stage . validation)))"#,
        r#"((status . error) (session . "t") (request-id . "s:1") (error (code . session-mismatch) (stage . execution)))"#,
        r#"((status . error) (session . "t") (request-id . "t:1") (error (code . session-mismatch) (stage . validation)))"#,
    ] {
        let reply = format!("(ok {receipt})");
        cases.push(
            case(
                "invalid submission",
                &ca(&[]),
                vec![r(ALLOCATION), r(&reply)],
            )
            .expect(3, "", "mindectl: invalid-reply: invalid action receipt\n")
            .requests(&["(new-action-request)", GUARDED_CALL]),
        );
        cases.push(case("invalid observation", &ca(&["--wait"]), vec![r(ALLOCATION), r(PENDING), r(&reply)])
            .expect(3, "", "mindectl: invalid-reply: invalid action receipt\nmindectl: request-id \"s:1\", session \"s\"\n")
            .requests(&["(new-action-request)", GUARDED_CALL, STATUS_QUERY]));
        cases.push(
            case(
                "invalid standalone wait",
                &["wait", "s:1", "--machine"],
                vec![r(&reply)],
            )
            .expect(
                3,
                &transport("invalid-reply", "invalid action receipt", true),
                "",
            )
            .requests(&[r#"(action-status "s:1")"#]),
        );
    }
    cases
}

fn check_expectation(case: &Case, outcome: &Outcome) {
    if let Some((status, stdout, stderr)) = &case.expect {
        assert_eq!(
            (outcome.status, &outcome.stdout, &outcome.stderr),
            (*status, stdout, stderr),
            "case {}",
            case.name
        );
    }
    if let Some(requests) = &case.expect_requests {
        assert_eq!(&outcome.requests, requests, "requests of {}", case.name);
    }
}

#[test]
fn native_matches_pinned_outputs() {
    let mut count = 0;
    for case in cases() {
        if case.fallback || case.expect.is_none() && case.expect_requests.is_none() {
            continue;
        }
        let args: Vec<&str> = case.args.iter().map(String::as_str).collect();
        let outcome = run_native(&args, &case.script, Guile::Absent);
        check_expectation(&case, &outcome);
        count += 1;
    }
    assert!(count > 80, "only {count} pinned cases ran");
}

#[test]
fn native_matches_guile_client() {
    if !guile_available() {
        eprintln!("guile not found: differential part skipped");
        return;
    }
    let mut guile = GuileDriver::start();
    let mut count = 0;
    let mut failures = Vec::new();
    for case in cases() {
        let args: Vec<&str> = case.args.iter().map(String::as_str).collect();
        let begun = Instant::now();
        let reference = guile.run(&args, &case.script);
        let guile_time = begun.elapsed();
        let mode = if case.fallback {
            Guile::Script
        } else {
            Guile::Absent
        };
        let begun = Instant::now();
        let native = run_native(&args, &case.script, mode);
        if std::env::var_os("PARITY_TIMES").is_some() {
            eprintln!(
                "{:>5?} guile {:>5?} native  {}",
                guile_time,
                begun.elapsed(),
                case.name
            );
        }
        if native != reference {
            failures.push(format!(
                "{}: {:?}\n  native {native:?}\n  guile  {reference:?}",
                case.name, args
            ));
        }
        count += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    eprintln!("{count} differential cases matched");
}

// ------------------------------------------------- native-only (`--wait`)

fn native(args: &[&str], steps: Vec<Step>, events: bool) -> Outcome {
    let script = Script {
        steps,
        events,
        ..Script::default()
    };
    run_native(args, &script, Guile::Absent)
}

fn timeout_error_with_recovery(session: &str) -> String {
    let mut text = transport(
        "observation-timeout",
        "Action observation deadline exceeded. The action may still complete.",
        true,
    );
    text = text.replace(
        "(effects-may-have-occurred? . #t)))",
        &format!(
            "(effects-may-have-occurred? . #t) (request-id . \"s:1\") (session . \"{session}\")))"
        ),
    );
    text
}

const WAIT_CALL: [&str; 5] = [
    "call",
    "focus-window!",
    "((window . 42))",
    "--wait",
    "--scheme",
];
const STATUS_QUERY: &str = "(action-status \"s:1\" #:session \"s\")";

#[test]
fn call_wait_terminal_submit_needs_no_observation() {
    let outcome = native(&WAIT_CALL, vec![r(ALLOCATION), r(APPLIED)], true);
    assert_eq!(outcome.status, 0);
    assert_eq!(outcome.stdout, format!("{APPLIED_OUT}\n"));
    assert_eq!(outcome.requests, ["(new-action-request)", GUARDED_CALL]);
}

#[test]
fn call_wait_error_reply_is_emitted_at_once() {
    let outcome = native(
        &["call", "a", "1", "--wait", "--request-id", "r", "--scheme"],
        vec![r(ERROR_WITH_TRACE)],
        true,
    );
    assert_eq!(outcome.status, 1);
    assert!(
        outcome
            .stdout
            .contains("(request-id . \"r\") (session . #f)")
    );
    assert_eq!(outcome.requests.len(), 1);
}

#[test]
fn call_wait_observes_pending_until_event() {
    let steps = vec![
        r(ALLOCATION),
        r(PENDING),
        r(PENDING).wake(250, Wake::Send(b"(automation-result 1 x done)\n".to_vec())),
        r(DONE),
    ];
    let started = Instant::now();
    let outcome = native(&WAIT_CALL, steps, true);
    assert_eq!(outcome.status, 0, "{outcome:?}");
    assert_eq!(outcome.stdout, format!("{DONE}\n"));
    assert_eq!(
        outcome.requests,
        [
            "(new-action-request)",
            GUARDED_CALL,
            STATUS_QUERY,
            STATUS_QUERY
        ]
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn call_wait_immediate_recheck_finds_result() {
    let steps = vec![r(ALLOCATION), r(PENDING), r(DONE)];
    let outcome = native(&WAIT_CALL, steps, true);
    assert_eq!(outcome.status, 0, "{outcome:?}");
    assert_eq!(outcome.stdout, format!("{DONE}\n"));
    assert_eq!(outcome.requests.len(), 3);
    assert_eq!(outcome.requests[2], STATUS_QUERY);
}

#[test]
fn flushed_watch_reports_the_last_delivered_cursor_on_exotic_page() {
    let result = native(
        &["watch", "--count", "2", "--json"],
        vec![r(SNAPSHOT), r("(ok ((value . 1/3)))")],
        true,
    );
    assert_eq!(result.status, 3);
    assert_eq!(result.stdout.lines().count(), 1);
    assert!(
        result
            .stderr
            .contains("last delivered session \"s\", cursor 10"),
        "{result:?}"
    );
    assert_eq!(result.requests.len(), 2);
}

#[test]
fn call_wait_status_error_exits_one() {
    let steps = vec![r(ALLOCATION), r(PENDING), r(REJECTED)];
    let outcome = native(&WAIT_CALL, steps, false);
    assert_eq!(outcome.status, 1);
}

#[test]
fn failed_replay_keeps_an_allocated_action_receipt() {
    let mock = Mock::start(&Script {
        steps: vec![
            r(ALLOCATION),
            r(r#"(ok ((session . "s") (request-id . "s:1") (status . applied) (extra . 1/3)))"#),
        ],
        ..Script::default()
    });
    let client = mock.dir.join("client");
    std::fs::write(&client, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"));
    native_env(&mut command, &mock.dir, Guile::Absent);
    command.args(WAIT_CALL).env("MINDE_GUILE_CLIENT", client);
    let (code, out, _) = run_with_timeout(command, Duration::from_secs(4));
    assert_eq!(code, 3);
    assert!(
        lossy(&out).contains("(request-id . \"s:1\") (session . \"s\")"),
        "{}",
        lossy(&out)
    );
    assert_eq!(mock.finish().len(), 2);
}

#[test]
fn call_wait_deadline_appends_recovery_metadata() {
    let steps = vec![
        r(ALLOCATION),
        r(PENDING),
        r(PENDING),
        r(PENDING),
        r(PENDING),
        r(PENDING),
    ];
    let mut args = WAIT_CALL.to_vec();
    args.extend(["--timeout-ms", "400"]);
    let started = Instant::now();
    let outcome = native(&args, steps, true);
    assert_eq!(outcome.status, 3, "{outcome:?}");
    assert_eq!(outcome.stdout, timeout_error_with_recovery("s"));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!((4..=6).contains(&outcome.requests.len()));
}

#[test]
fn quiet_connected_event_socket_rechecks_before_short_timeout() {
    let mut args = WAIT_CALL.to_vec();
    args.extend(["--timeout-ms", "400"]);
    let outcome = native(
        &args,
        vec![r(ALLOCATION), r(PENDING), r(PENDING), r(DONE)],
        true,
    );
    assert_eq!(outcome.status, 0, "{outcome:?}");
    assert_eq!(outcome.requests[2..], [STATUS_QUERY, STATUS_QUERY]);
}

#[test]
fn call_wait_without_event_socket_backs_off() {
    let steps = vec![r(ALLOCATION), r(PENDING), r(PENDING), r(PENDING), r(DONE)];
    let started = Instant::now();
    let outcome = native(&WAIT_CALL, steps, false);
    assert_eq!(outcome.status, 0, "{outcome:?}");
    assert_eq!(outcome.requests.len(), 5);
    // 50 ms then 100 ms between the three observations.
    assert!(started.elapsed() >= Duration::from_millis(140));
}

#[test]
fn call_wait_submit_failure_is_reported_without_observation() {
    let outcome = native(&WAIT_CALL, vec![r(ALLOCATION), close()], true);
    assert_eq!(outcome.status, 3);
    assert!(outcome.stdout.contains("invalid-reply"));
    assert!(
        outcome
            .stdout
            .contains("(request-id . \"s:1\") (session . \"s\")")
    );
    assert_eq!(outcome.requests.len(), 2);
}

#[test]
fn wait_option_only_applies_to_call() {
    let outcome = native(&["eval", "1", "--wait", "--scheme"], vec![], false);
    assert_eq!(outcome.status, 2);
    assert_eq!(outcome.stdout, validation("--wait does not apply to eval"));
    assert!(outcome.requests.is_empty());
    let outcome = native(&["wait", "x", "--wait"], vec![], false);
    assert_eq!(
        outcome.stderr,
        "mindectl: invalid-argument: --wait does not apply to wait\n"
    );
}

// ------------------------------------------------------- shell-layer paths

fn shell_and_native(args: &[&str], script: Script) {
    let native_outcome = run_native(args, &script, Guile::Absent);
    if guile_available() {
        let shell = run_shell(args, &script);
        assert_eq!(native_outcome, shell, "args {args:?}");
    }
}

#[test]
fn state_query_matches_the_shell() {
    let state = "{\"schema_version\":1,\"focused_window\":null}";
    let steps = |reply: &str| Script {
        steps: vec![r(reply)],
        ..Script::default()
    };
    let success = format!("(ok {state:?})");
    let outcome = run_native(
        &["query", "state", "--json"],
        &steps(&success),
        Guile::Absent,
    );
    assert_eq!(outcome.status, 0);
    assert_eq!(outcome.stdout, format!("{state}\n"));
    assert_eq!(outcome.requests, ["(current-state-json)"]);
    shell_and_native(&["query", "state", "--json"], steps(&success));
    shell_and_native(&["query", "state", "--json"], steps(ERROR_WITH_TRACE));
    shell_and_native(&["query", "state", "--json"], steps("(ok (1 \"a\" b))"));
    shell_and_native(&["query", "state", "--json"], steps(""));
    shell_and_native(
        &["query", "state", "--json"],
        Script {
            no_socket: true,
            ..Script::default()
        },
    );
    shell_and_native(
        &["query", "state", "--json"],
        Script {
            unsafe_dir: true,
            ..Script::default()
        },
    );
}

#[test]
fn usage_errors_match_the_shell() {
    for args in [
        &["query", "state"][..],
        &["query", "state", "--json", "x"],
        &["query", "bogus"],
        &["subscribe"],
        &["subscribe", "--bogus"],
        &["subscribe", "--events", "x"],
        &["subscribe", "--events=yes"],
        &["subscribe", "--json=yes", "--"],
        &["report", "--output="],
        &["report"],
        &["frobnicate"],
        &["--help"],
        &["-h"],
        &[],
    ] {
        let outcome = run_native(args, &Script::default(), Guile::Script);
        if guile_available() {
            let shell = run_shell(args, &Script::default());
            assert_eq!(outcome, shell, "args {args:?}");
        }
    }
}

#[test]
fn guide_delegates_the_quoted_proposal_once() {
    let args = ["guide", "preview", r#"("main-stack")"#, "--json"];
    if guile_available() {
        let script = Script {
            steps: vec![r("(ok ((status . waiting) (token . 7)))")],
            ..Script::default()
        };
        let outcome = run_native(&args, &script, Guile::Script);
        assert_eq!(outcome.status, 0);
        assert_eq!(
            outcome.requests,
            [r#"(guidance! "preview" (quote ("main-stack")))"#]
        );
        assert_eq!(outcome, run_shell(&args, &script));
    }
}

/// Everything the native client hands to Guile must come out exactly as
/// the shell script prints it, including after an exchange (replay).
#[test]
fn delegated_commands_match_the_shell() {
    if !guile_available() {
        return;
    }
    let script = Script {
        steps: vec![r("(ok ((actions . ())))")],
        ..Script::default()
    };
    let non_ascii = Script {
        steps: vec![r("(ok \"λ é\")"), r("(ok 1)")],
        ..Script::default()
    };
    let config = repo().join("tests/does-not-exist.scm");
    let config = config.to_str().unwrap();
    for (args, script, locale) in [
        (vec!["repl"], &script, "C.UTF-8"),
        (
            vec!["check-config", config, "--scheme"],
            &Script::default(),
            "C.UTF-8",
        ),
        (vec!["check-config"], &Script::default(), "C.UTF-8"),
        (vec!["eval", "λ"], &non_ascii, "C"),
        (vec!["eval", "x"], &non_ascii, "C"),
        (vec!["eval", "x", "--scheme"], &non_ascii, "C"),
        (vec!["eval", "x", "--json"], &non_ascii, "C"),
        (vec!["search", "ü"], &non_ascii, "C.UTF-8"),
        (
            vec!["eval", "x", "--timeout-ms", "#x20"],
            &non_ascii,
            "C.UTF-8",
        ),
        (
            vec!["wait", "s:1", "--timeout-ms", "1e3"],
            &non_ascii,
            "C.UTF-8",
        ),
    ] {
        let native = run_native_in(&args, script, Guile::Script, locale);
        let shell = run_shell_in(&args, script, locale);
        assert_eq!(native, shell, "args {args:?} in {locale}");
    }
}

/// `subscribe --events` through the native client or the shell script.
fn subscribe_output(native: bool) -> (i32, String, String) {
    let mock = Mock::start(&Script {
        events: true,
        ..Script::default()
    });
    let mut command = if native {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"));
        command.args(["subscribe", "--events"]);
        native_env(&mut command, &mock.dir, Guile::Absent);
        command
    } else {
        let mut command = Command::new("sh");
        command
            .args(["scripts/mindectl", "subscribe", "--events"])
            .env("XDG_RUNTIME_DIR", &mock.dir)
            .env("LC_ALL", "C.UTF-8")
            .env("MINDE_NO_NATIVE_CTL", "1");
        command
    };
    let child = command
        .current_dir(repo())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while mock.event_clients() == 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "no subscriber");
        thread::sleep(Duration::from_millis(10));
    }
    mock.send_events(
        "(new-window 42 \"firefox\" \"org.mozilla.firefox\")\n(focus-window λ)\npartial".as_bytes(),
    );
    thread::sleep(Duration::from_millis(150));
    mock.close_events();
    let output = child.wait_with_output().unwrap();
    mock.finish();
    (
        output.status.code().unwrap_or(-1),
        lossy(&output.stdout),
        without_notes(&lossy(&output.stderr)),
    )
}

#[test]
fn subscribe_events_streams_lines() {
    let (status, stdout, stderr) = subscribe_output(true);
    assert_eq!(status, 0);
    assert_eq!(
        stdout,
        "(new-window 42 \"firefox\" \"org.mozilla.firefox\")\n(focus-window λ)\npartial\n"
    );
    assert_eq!(stderr, "");
    if guile_available() {
        assert_eq!(subscribe_output(false), (status, stdout, stderr));
    }
}

#[test]
fn subscribe_events_without_socket_fails_like_the_shell() {
    let script = Script::default();
    let outcome = run_native(&["subscribe", "--events"], &script, Guile::Absent);
    assert_eq!(outcome.status, 1);
    assert_eq!(
        outcome.stderr,
        "mindectl: compositor event socket is unavailable\n"
    );
    if guile_available() {
        assert_eq!(outcome, run_shell(&["subscribe", "--events"], &script));
    }
}

// ------------------------------------------------------------- batch mode

#[test]
fn eval_is_fast_against_a_mock() {
    let script = Script {
        steps: (0..20).map(|_| r("(ok 3)")).collect(),
        ..Script::default()
    };
    let mock = Mock::start(&script);
    let started = Instant::now();
    for _ in 0..20 {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mindectl-ipc"));
        command.args(["eval", "(+ 1 2)"]).current_dir(repo());
        native_env(&mut command, &mock.dir, Guile::Absent);
        let (status, stdout, _) = run_with_timeout(command, Duration::from_secs(10));
        assert_eq!((status, stdout.as_slice()), (0, &b"3\n"[..]));
    }
    let per_run = started.elapsed() / 20;
    eprintln!("eval \"(+ 1 2)\": {per_run:?} per process");
    assert!(per_run < Duration::from_millis(200));
    assert_eq!(mock.finish().len(), 20);
}

/// One private socket and an enabled trace catch both kinds of unwanted
/// work. Neither launcher should need a working Guile interpreter for help.
fn offline(args: &[&str]) -> String {
    let mock = Mock::start(&Script::default());
    let state = mock.dir.join("minde");
    std::fs::create_dir(&state).unwrap();
    let trace = state.join("trace.jsonl");
    std::fs::write(&trace, "").unwrap();
    let mut baseline = None;
    for (program, forced) in [
        (env!("CARGO_BIN_EXE_mindectl-ipc"), false),
        ("scripts/mindectl", false),
        ("scripts/mindectl", true),
    ] {
        let mut cmd = Command::new(program);
        native_env(&mut cmd, &mock.dir, Guile::Absent);
        cmd.args(args)
            .current_dir(repo())
            .env_remove("MINDE_ENTRYPOINT")
            .env("XDG_STATE_HOME", &mock.dir);
        if forced {
            cmd.env("MINDE_NO_NATIVE_CTL", "1")
                .env("MINDE_GUILE", mock.dir.join("missing"));
        }
        let (status, stdout, stderr) = run_with_timeout(cmd, Duration::from_secs(5));
        assert_eq!(status, 0, "{program} {args:?}: {}", lossy(&stderr));
        assert!(stderr.is_empty(), "{program} {args:?}: {}", lossy(&stderr));
        assert!(!stdout.is_empty());
        if let Some(expected) = &baseline {
            assert_eq!(
                expected,
                &lossy(&stdout),
                "{program} {args:?}, forced={forced}"
            );
        } else {
            baseline = Some(lossy(&stdout));
        }
    }
    assert!(std::fs::read(trace).unwrap().is_empty(), "{args:?}");
    assert!(mock.finish().is_empty(), "{args:?}");
    baseline.unwrap()
}

#[test]
fn offline_help_and_version_match_both_launchers() {
    let version = offline(&["--version"]);
    assert_eq!(version, offline(&["-V"]));
    assert!(version.starts_with(concat!(
        "mindectl (minde) ",
        env!("CARGO_PKG_VERSION"),
        " (",
        env!("MINDE_BUILD_REVISION"),
        ")\n"
    )));
    for phrase in [
        env!("CARGO_PKG_LICENSE"),
        env!("CARGO_PKG_REPOSITORY"),
        "Copyright",
        "NO WARRANTY",
    ] {
        assert!(version.contains(phrase), "{version}");
    }
    let global = offline(&["--help"]);
    assert_eq!(global, offline(&["-h"]));
    assert!(global.contains("batch [--framed]") && global.contains("--version"));
    for prefix in [
        &["mcp"][..],
        &["batch"],
        &["batch", "--framed"],
        &["a11y"],
        &["a11y", "batch"],
        &["a11y", "tree", "7", "--interactive"],
        &["browser"],
        &["browser", "fill"],
        &["browser", "7", "fill"],
        &["browser", "broker", "--chromium"],
        &["browser", "surfaces"],
        &["browser", "7", "surfaces"],
        &["browser", "surfaces", "--json", "--window", "7"],
        &["browser", "--json", "surfaces", "--window=7"],
        &["browser", "eval", "7", "surfaces"],
        &["surfaces"],
        &["surfaces", "--window", "17"],
    ] {
        let help = offline(&[prefix, &["--help"]].concat());
        assert_eq!(help, offline(&[prefix, &["-h"]].concat()));
        assert!(help.starts_with("usage: "), "{prefix:?} {help}");
    }
}

#[test]
fn offline_control_help_matches_direct_guile_without_a_request() {
    let mut driver = guile_available().then(GuileDriver::start);
    for prefix in [
        &["call"][..],
        &["call", "send-input!"],
        &["call", "custom-action!"],
        &["call", "screenshot", "()"],
        &["--json", "call", "--session", "s", "screenshot"],
        &["query"],
        &["query", "desktop"],
        &["query", "windows"],
        &["query", "state", "--json"],
        &["eval"],
        &["eval", "(error)"],
        &["help"],
        &["search"],
        &["wait"],
        &["watch"],
        &["events-since"],
        &["request"],
        &["capabilities"],
        &["guide"],
        &["guide", "preview"],
        &["eval", "--timeout-ms=100"],
        &["call", "send-input!", "--session=s"],
        &["call", "send-input!", "--session", "-h"],
        &["call", "send-input!", "--unknown"],
        &["repl"],
        &["check-config"],
        &["subscribe"],
        &["subscribe", "--events"],
        &["doctor"],
        &["doctor", "screencast"],
        &["report"],
        &["report", "--output", "/dev/null"],
        &["report", "--output=/dev/null"],
        &["report", "--output", "-h"],
        &["report", "--output", "--help"],
        &["report", "--output", "--"],
    ] {
        for flag in ["--help", "-h"] {
            let args = [prefix, &[flag]].concat();
            let text = offline(&args);
            let topic = prefix.iter().find(|word| !word.starts_with('-')).unwrap();
            assert!(
                text.starts_with(&format!("usage: mindectl {topic}")),
                "{args:?} {text}"
            );
            if let ["call", action, ..] = prefix {
                assert!(text.contains(&format!("mindectl help {action}")), "{text}");
            }
            if let Some(driver) = &mut driver {
                let guile = driver.run(&args, &Script::default());
                assert_eq!(guile.status, 0, "{args:?} {guile:?}");
                assert!(
                    guile.requests.is_empty() && guile.stderr.is_empty(),
                    "{guile:?}"
                );
                assert_eq!(text, guile.stdout, "{args:?}");
            }
        }
    }
    assert!(!offline(&["call", "untrusted\nname", "--help"]).contains("untrusted"));
}

#[test]
fn escaped_operands_and_required_values_reach_the_compositor() {
    let mut driver = guile_available().then(GuileDriver::start);
    for (args, request) in [
        (&["eval", "--", "-h"][..], "-h"),
        (&["eval", "--", "--help"], "--help"),
        (&["eval", "--", "--"], "--"),
        (&["eval", "--", "--scheme"], "--scheme"),
        (&["eval", "--", "--wait=yes"], "--wait=yes"),
        (&["search", "--", "--help"], r#"(search-actions "--help")"#),
        (&["help", "--", "-h"], "(describe-action (quote -h))"),
        (&["search", "--", "-h"], r#"(search-actions "-h")"#),
        (&["wait", "--", "-h"], r#"(action-status "-h")"#),
        (
            &["wait", "s:1", "--session", "--help"],
            r#"(action-status "s:1" #:session "--help")"#,
        ),
        (
            &["call", "windows", "--request-id=s:1", "--", "-h"],
            r#"(perform-action! (quote windows) (quote -h) #:request-id "s:1")"#,
        ),
        (
            &["call", "windows", "()", "--request-id", "--help"],
            r#"(perform-action! (quote windows) (quote ()) #:request-id "--help")"#,
        ),
    ] {
        let script = Script {
            steps: vec![r(DONE)],
            ..Script::default()
        };
        let response = run_native(args, &script, Guile::Absent);
        assert_eq!(response.requests, [request], "{args:?} {response:?}");
        if let Some(driver) = &mut driver {
            assert_eq!(response, driver.run(args, &script), "{args:?}");
            assert_eq!(response, run_shell(args, &script), "{args:?}");
        }
    }
}
