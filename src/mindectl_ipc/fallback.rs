// SPDX-License-Identifier: GPL-3.0-or-later

//! The one-way route to the Guile client.
//!
//! Discovery order: `MINDE_GUILE_CLIENT` (an executable taking mindectl's
//! argv), `mindectl-guile` next to this executable, a different `mindectl`
//! next to it, then the checkout layout `target/{debug,release}/../../scripts/mindectl`.
//! The child always carries `MINDE_NO_NATIVE_CTL=1` and
//! `MINDE_CTL_DELEGATED=1`; a process that already has the latter never
//! delegates again, so the route cannot recurse.

use super::output::Output;
use super::{paths, sexp, transport};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering},
};
use std::time::Duration;

/// One completed exchange with the compositor: the exact request bytes that
/// were sent and the exact reply bytes that came back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exchange {
    pub request: Vec<u8>,
    pub reply: Vec<u8>,
}

const SOCKET_NAME: &str = "minde-ipc.sock";
/// `sun_path` holds 108 bytes including the terminating NUL.
const SUN_PATH_MAX: usize = 107;

fn delegated() -> bool {
    std::env::var_os("MINDE_CTL_DELEGATED").is_some_and(|value| value == "1")
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn find_client() -> Option<PathBuf> {
    if let Some(client) = std::env::var_os("MINDE_GUILE_CLIENT").filter(|value| !value.is_empty()) {
        return Some(client.into());
    }
    let exe = std::env::current_exe().ok()?;
    let directory = exe.parent()?;
    let sibling = directory.join("mindectl-guile");
    if is_file(&sibling) {
        return Some(sibling);
    }
    let sibling = directory.join("mindectl");
    if is_file(&sibling) && !same_file(&sibling, &exe) {
        return Some(sibling);
    }
    let in_target = directory
        .file_name()
        .is_some_and(|name| name == "debug" || name == "release");
    if in_target {
        let script = directory.join("../../scripts/mindectl");
        if is_file(&script) {
            return Some(script);
        }
    }
    None
}

/// Whether a Guile client can be found at all.
pub fn available() -> bool {
    !delegated() && find_client().is_some()
}

pub fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

fn client_command(client: &Path, arguments: &[OsString]) -> Command {
    let mut command = Command::new(client);
    command
        .args(arguments)
        .env_remove("MINDE_ENTRYPOINT")
        .env("MINDE_NO_NATIVE_CTL", "1")
        .env("MINDE_CTL_DELEGATED", "1");
    command
}

fn message(out: &mut Output, text: &str) {
    out.stderr.extend_from_slice(text.as_bytes());
}

/// Hands the whole command to the Guile client. Only valid while nothing has
/// been sent. Direct output: replaces the process and returns only on
/// failure. Captured output: runs the client as a child and captures it.
pub fn delegate(arguments: &[OsString], out: &mut Output) -> i32 {
    let client = if delegated() { None } else { find_client() };
    let Some(client) = client else {
        message(
            out,
            "mindectl: this command needs the Guile client, which was not found (set MINDE_GUILE_CLIENT)\n",
        );
        return 1;
    };
    let mut command = client_command(&client, arguments);
    if out.is_captured() {
        command.stdin(Stdio::null());
        return run_captured(&mut command, out)
            .unwrap_or_else(|error| exec_failure(out, &client, &error));
    }
    if let Err(e) = out.flush() {
        return super::output::write_error(e);
    }
    super::trace::end(None, out);
    let error = command.exec();
    exec_failure(out, &client, &error)
}

fn exec_failure(out: &mut Output, client: &Path, error: &io::Error) -> i32 {
    message(
        out,
        &format!("mindectl: cannot run {}: {error}\n", client.display()),
    );
    1
}

const CAPTURE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct CaptureState {
    bytes: AtomicUsize,
    failed: AtomicBool,
    finished: AtomicBool,
}

struct Capture {
    state: Arc<CaptureState>,
    readers: Vec<std::thread::JoinHandle<io::Result<Vec<u8>>>>,
}

impl Capture {
    fn start(command: &mut Command) -> io::Result<Self> {
        let state = Arc::new(CaptureState::default());
        let mut readers = Vec::new();
        for stderr in [false, true] {
            let (mut reader, writer) = UnixStream::pair()?;
            reader.set_read_timeout(Some(Duration::from_millis(50)))?;
            let writer = Stdio::from(OwnedFd::from(writer));
            if stderr {
                command.stderr(writer);
            } else {
                command.stdout(writer);
            }
            let state = Arc::clone(&state);
            readers.push(std::thread::spawn(move || {
                let mut result = Vec::new();
                let mut buffer = [0; 8192];
                loop {
                    if state.failed.load(Ordering::Relaxed) {
                        break;
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            if state.bytes.fetch_add(n, Ordering::Relaxed) + n > CAPTURE_LIMIT {
                                state.failed.store(true, Ordering::Relaxed);
                                return Err(io::Error::other("delegated output exceeds 16 MiB"));
                            }
                            result.extend_from_slice(&buffer[..n]);
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            if state.finished.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            state.failed.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                    }
                }
                Ok(result)
            }));
        }
        Ok(Self { state, readers })
    }

    fn collect(self, out: &mut Output) -> io::Result<()> {
        self.state.finished.store(true, Ordering::Relaxed);
        let mut streams = Vec::new();
        for reader in self.readers {
            streams.push(
                reader
                    .join()
                    .map_err(|_| io::Error::other("output reader panicked"))?,
            );
        }
        let [stdout, stderr]: [_; 2] = streams.try_into().expect("two capture readers");
        let (stdout, stderr) = (stdout?, stderr?);
        out.stdout.extend(stdout);
        out.stderr.extend(stderr);
        Ok(())
    }
}

pub(super) fn run_captured(command: &mut Command, out: &mut Output) -> io::Result<i32> {
    let capture = Capture::start(command)?;
    let mut child = command.spawn()?;
    // Command retains its configured descriptors for subsequent spawns.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let status = loop {
        if capture.state.failed.load(Ordering::Relaxed) {
            let _ = child.kill();
            break child.wait()?;
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    capture.collect(out)?;
    Ok(status_code(status))
}

/// Removes the replay directory on every exit path.
struct ReplayDirectory(PathBuf);

impl Drop for ReplayDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_replay_directory(base: &Path) -> io::Result<ReplayDirectory> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut attempts = 0;
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("minde-ctl-replay.{}.{n}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(ReplayDirectory(path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempts < 100 => {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// The private directory and its bound socket, in the runtime directory when
/// the socket path fits `sun_path`, else in the system temp directory.
fn open_replay_endpoint() -> io::Result<(ReplayDirectory, UnixListener)> {
    let mut last = io::Error::other("no directory for the replay socket");
    for base in [paths::runtime_dir(), std::env::temp_dir()] {
        // A private base or a root-owned sticky temp directory protects the
        // exclusively created child from being renamed by another user.
        let safe_tmp = base == std::env::temp_dir()
            && paths::entry_metadata(&base)
                .is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o1000 != 0);
        if !paths::is_private_directory(&base) && !safe_tmp {
            continue;
        }
        let directory = match create_replay_directory(&base) {
            Ok(directory) => directory,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let socket = directory.0.join(SOCKET_NAME);
        if std::os::unix::ffi::OsStrExt::as_bytes(socket.as_os_str()).len() > SUN_PATH_MAX {
            last = io::Error::other("replay socket path too long");
            continue;
        }
        match UnixListener::bind(&socket) {
            Ok(listener) => return Ok((directory, listener)),
            Err(error) => last = error,
        }
    }
    Err(last)
}

static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn interrupt(signal: libc::c_int) {
    INTERRUPTED.store(signal, Ordering::Relaxed);
}

/// Restore the process dispositions when a batch command returns.
struct ReplaySignals(Vec<(i32, libc::sigaction)>);
impl ReplaySignals {
    fn install() -> io::Result<Self> {
        INTERRUPTED.store(0, Ordering::Relaxed);
        let mut guard = Self(Vec::new());
        for sig in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: both structs contain valid scalar fields and sigemptyset
            // initializes the mask. The handler only stores an atomic integer.
            unsafe {
                let mut previous = std::mem::zeroed();
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = interrupt as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(sig, &action, &mut previous) != 0 {
                    return Err(io::Error::last_os_error());
                }
                guard.0.push((sig, previous));
            }
        }
        Ok(guard)
    }
}
impl Drop for ReplaySignals {
    fn drop(&mut self) {
        for (sig, old) in &self.0 {
            // SAFETY: old was returned by sigaction for this signal.
            unsafe {
                libc::sigaction(*sig, old, std::ptr::null_mut());
            }
        }
    }
}

fn serve_connection(
    stream: UnixStream,
    recorded: Option<&Exchange>,
    ipc_socket: &Path,
    deadline: Option<i64>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    if !paths::same_user_peer(stream.as_raw_fd()) {
        return Err(io::Error::other("untrusted replay socket peer"));
    }
    stream.set_nonblocking(true)?;
    let budget = |ms| transport::Budget {
        end: transport::now_ms() + ms,
        cancelled: Some(cancelled),
    };
    let fd = stream.as_raw_fd();
    let request = transport::replay_request(fd, budget(10_000))
        .ok_or_else(|| io::Error::other("incomplete replay request"))?;
    let fresh;
    let reply = match recorded {
        Some(exchange) if exchange.request == request => &exchange.reply,
        Some(_) => return Err(io::Error::other("replay request mismatch")),
        None => {
            let mut limit = budget(2_000);
            if let Some(deadline) = deadline {
                limit.end = deadline;
            }
            fresh =
                transport::exchange_bytes(ipc_socket, &request, limit).unwrap_or_else(|error| {
                    let mut text = String::new();
                    sexp::write(&error.datum(), &mut text);
                    text.into_bytes()
                });
            &fresh
        }
    };
    if !transport::replay_reply(fd, reply, budget(5_000)) {
        return Err(io::Error::other("incomplete replay reply"));
    }
    stream.shutdown(std::net::Shutdown::Write)
}

fn serve(
    child: &mut Child,
    listener: &UnixListener,
    history: &[Exchange],
    ipc: &Path,
    deadline: Option<i64>,
    capture: Option<&Capture>,
) -> io::Result<i32> {
    let cancelled = || {
        INTERRUPTED.load(Ordering::Relaxed) != 0
            || capture.is_some_and(|c| c.state.failed.load(Ordering::Relaxed))
    };
    let mut index = 0;
    loop {
        if cancelled() {
            return Err(io::Error::other("replay interrupted"));
        }
        if let Some(status) = child.try_wait()? {
            if status.success() && index != history.len() {
                return Err(io::Error::other(
                    "client exited with replay history outstanding",
                ));
            }
            return Ok(status_code(status));
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let exchange = history.get(index);
                serve_connection(stream, exchange, ipc, deadline, &cancelled)?;
                index += usize::from(exchange.is_some());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // Wake immediately for a connection, periodically for signals,
                // capture overflow or child exit (also on kernels without pidfds).
                let mut entry = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: entry is one valid pollfd.
                unsafe {
                    libc::poll(&mut entry, 1, 25);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Hands the command over after exchanges took place. The Guile client runs
/// the same arguments against a private replay socket: its first
/// `recorded.len()` connections are answered from RECORDED and never reach
/// the compositor; later connections are relayed to IPC_SOCKET.
pub fn delegate_with_replay(
    arguments: &[OsString],
    recorded: &[Exchange],
    ipc_socket: &Path,
    deadline: Option<i64>,
    out: &mut Output,
) -> i32 {
    let client = if delegated() { None } else { find_client() };
    let Some(client) = client else {
        message(
            out,
            "mindectl: reply needs the Guile client, which was not found (set MINDE_GUILE_CLIENT)\n",
        );
        return 2;
    };
    let _signals = match ReplaySignals::install() {
        Ok(guard) => guard,
        Err(error) => return exec_failure(out, &client, &error),
    };
    let (directory, listener) = match open_replay_endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            message(
                out,
                &format!("mindectl: cannot create the replay socket: {error}\n"),
            );
            return 2;
        }
    };
    if listener.set_nonblocking(true).is_err() {
        message(out, "mindectl: cannot configure the replay socket\n");
        return 2;
    }
    // The event stream is read-only and never replayed.
    let _ = std::os::unix::fs::symlink(
        paths::events_socket(),
        directory.0.join("minde-events.sock"),
    );
    let mut command = client_command(&client, arguments);
    command.env("XDG_RUNTIME_DIR", &directory.0);
    command.env("MINDE_REPLAY_EXCHANGES", recorded.len().to_string());
    if let Some(deadline) = deadline {
        command.env("MINDE_WAIT_DEADLINE_MS", deadline.to_string());
    }
    let capture = if out.is_captured() {
        command.stdin(Stdio::null());
        match Capture::start(&mut command) {
            Ok(capture) => Some(capture),
            Err(error) => return exec_failure(out, &client, &error),
        }
    } else {
        if let Err(e) = out.flush() {
            return super::output::write_error(e);
        }
        None
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return exec_failure(out, &client, &error),
    };
    drop(command);
    let result = serve(
        &mut child,
        &listener,
        recorded,
        ipc_socket,
        deadline,
        capture.as_ref(),
    );
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(capture) = capture
        && let Err(e) = capture.collect(out)
    {
        return exec_failure(out, &client, &e);
    }
    let signal = INTERRUPTED.load(Ordering::Relaxed);
    if signal != 0 {
        return 128 + signal;
    }
    result.unwrap_or_else(|e| {
        message(out, &format!("mindectl: replay aborted: {e}\n"));
        3
    })
}
