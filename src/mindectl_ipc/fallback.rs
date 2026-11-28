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
use super::paths;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// One completed exchange with the compositor: the exact request bytes that
/// were sent and the exact reply bytes that came back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exchange {
    pub request: Vec<u8>,
    pub reply: Vec<u8>,
}

/// The IPC protocol's request cap (control-client.scm `%max-request-bytes`).
const MAX_REQUEST: usize = 64 * 1024;
/// A replayed request must arrive within this long.
const REQUEST_WAIT: Duration = Duration::from_secs(10);
/// A relayed exchange (compositor evaluation included) may take this long.
const RELAY_WAIT: Duration = Duration::from_secs(60);
const RELAY_REPLY_CAP: usize = 16 * 1024 * 1024;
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
        return match command.output() {
            Ok(result) => {
                out.stdout.extend_from_slice(&result.stdout);
                out.stderr.extend_from_slice(&result.stderr);
                status_code(result.status)
            }
            Err(error) => exec_failure(out, &client, &error),
        };
    }
    let _ = out.flush();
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
        if !fs::metadata(&base).is_ok_and(|metadata| metadata.is_dir()) {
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

enum Wait {
    Ready,
    ChildGone,
    Timeout,
}

/// Waits for FD to become readable, the child (PIDFD) to exit, or DEADLINE.
/// A negative PIDFD is ignored by poll(2).
fn wait_readable(fd: RawFd, pidfd: RawFd, deadline: Option<Instant>) -> Wait {
    loop {
        let timeout = match deadline {
            None if pidfd < 0 => 20,
            None => -1,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Wait::Timeout;
                }
                i32::try_from(left.as_millis().max(1)).unwrap_or(i32::MAX)
            }
        };
        let mut fds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pidfd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: FDS is a valid array of two pollfd structures.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Wait::Timeout;
        }
        if fds[1].revents != 0 {
            return Wait::ChildGone;
        }
        if fds[0].revents != 0 {
            return Wait::Ready;
        }
        if deadline.is_none() {
            return Wait::Timeout; // slice elapsed without pidfd support
        }
    }
}

/// Reads to EOF; None on overflow, error, timeout or child exit.
fn read_request(stream: &mut UnixStream, pidfd: RawFd) -> Option<Vec<u8>> {
    let deadline = Instant::now() + REQUEST_WAIT;
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match wait_readable(stream.as_raw_fd(), pidfd, Some(deadline)) {
            Wait::Ready => {}
            _ => return None,
        }
        match stream.read(&mut buffer) {
            Ok(0) => return Some(data),
            Ok(n) => {
                data.extend_from_slice(&buffer[..n]);
                if data.len() > MAX_REQUEST {
                    return None;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Sends REQUEST to the real compositor and streams its reply to CLIENT. The
/// request is already known to be the Guile client's own; this is the only
/// place a fresh exchange reaches the compositor.
fn relay(client: &mut UnixStream, request: &[u8], ipc_socket: &Path, pidfd: RawFd) {
    let Ok(mut upstream) = UnixStream::connect(ipc_socket) else {
        return;
    };
    let _ = upstream.set_write_timeout(Some(Duration::from_secs(5)));
    if upstream.write_all(request).is_err() || upstream.shutdown(std::net::Shutdown::Write).is_err()
    {
        return;
    }
    let deadline = Instant::now() + RELAY_WAIT;
    let mut total = 0;
    let mut buffer = [0u8; 8192];
    while let Wait::Ready = wait_readable(upstream.as_raw_fd(), pidfd, Some(deadline)) {
        match upstream.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => {
                total += n;
                if total > RELAY_REPLY_CAP || client.write_all(&buffer[..n]).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn serve_connection(
    mut stream: UnixStream,
    index: usize,
    recorded: &[Exchange],
    ipc_socket: &Path,
    pidfd: RawFd,
) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(request) = read_request(&mut stream, pidfd) else {
        return;
    };
    match recorded.get(index) {
        // Never answer a different question than the one that was asked.
        Some(exchange) if exchange.request == request => {
            let _ = stream.write_all(&exchange.reply);
        }
        Some(_) => {}
        None => relay(&mut stream, &request, ipc_socket, pidfd),
    }
}

fn pidfd_open(child: &Child) -> RawFd {
    // SAFETY: pidfd_open takes a pid and flags and touches no memory.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };
    RawFd::try_from(fd).unwrap_or(-1)
}

fn serve(
    child: &mut Child,
    listener: &UnixListener,
    recorded: &[Exchange],
    ipc_socket: &Path,
) -> ExitStatus {
    let pidfd = pidfd_open(child);
    let mut index = 0;
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                serve_connection(stream, index, recorded, ipc_socket, pidfd);
                index += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_readable(listener.as_raw_fd(), pidfd, None);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                let _ = child.kill();
                break child.wait().unwrap_or_default();
            }
        }
    };
    if pidfd >= 0 {
        // SAFETY: PIDFD came from pidfd_open above and is closed once.
        unsafe { libc::close(pidfd) };
    }
    status
}

/// Hands the command over after exchanges took place. The Guile client runs
/// the same arguments against a private replay socket: its first
/// `recorded.len()` connections are answered from RECORDED and never reach
/// the compositor; later connections are relayed to IPC_SOCKET.
pub fn delegate_with_replay(
    arguments: &[OsString],
    recorded: &[Exchange],
    ipc_socket: &Path,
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
    let captured = out.is_captured();
    if captured {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    } else {
        let _ = out.flush();
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return exec_failure(out, &client, &error),
    };
    let readers = captured.then(|| (drain(child.stdout.take()), drain(child.stderr.take())));
    let status = serve(&mut child, &listener, recorded, ipc_socket);
    if let Some((stdout, stderr)) = readers {
        out.stdout.extend(stdout.join().unwrap_or_default());
        out.stderr.extend(stderr.join().unwrap_or_default());
    }
    drop(listener);
    drop(directory);
    status_code(status)
}

fn drain<R: Read + Send + 'static>(stream: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut data = Vec::new();
        if let Some(mut stream) = stream {
            let _ = stream.read_to_end(&mut data);
        }
        data
    })
}
