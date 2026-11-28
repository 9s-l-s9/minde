// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded request/response transport, as `ipc-request` in
//! control-client.scm: same checks, same order, same error datums.

use super::paths;
use super::sexp::{self, Datum, ReadError};
use std::ffi::c_int;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Milliseconds on the monotonic clock, as `(milliseconds)` in the Scheme.
pub fn now_ms() -> i64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: NOW is a valid, writable timespec for the duration of the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec * 1000 + now.tv_nsec / 1_000_000
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `would-block?`: errors that deliver no data and merit another wait.
fn would_block(code: i32) -> bool {
    matches!(
        code,
        libc::EAGAIN | libc::EINPROGRESS | libc::EINTR // EWOULDBLOCK == EAGAIN
    )
}

/// What `transport-error` builds: a code, a message and whether any request
/// byte left this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    pub code: &'static str,
    pub message: &'static str,
    pub sent: bool,
}

impl TransportError {
    pub const fn new(code: &'static str, message: &'static str, sent: bool) -> Self {
        Self {
            code,
            message,
            sent,
        }
    }

    /// The reply datum, exactly as the Scheme's `transport-error`.
    pub fn datum(&self) -> Datum {
        fn pair(key: &str, value: Datum) -> Datum {
            Datum::List(vec![Datum::Sym(key.into())], Some(Box::new(value)))
        }
        let sym = |name: &str| Datum::Sym(name.into());
        let (outcome, started) = if self.sent {
            (sym("unknown"), sym("unknown"))
        } else {
            (sym("not-started"), Datum::Bool(false))
        };
        let metadata = Datum::List(
            vec![
                pair("stage", sym("transport")),
                pair("outcome", outcome),
                pair("execution-started?", started),
                pair("execution-completed?", Datum::Bool(false)),
                pair("effects-may-have-occurred?", Datum::Bool(self.sent)),
            ],
            None,
        );
        Datum::List(
            vec![
                sym("error"),
                sym(self.code),
                Datum::List(vec![], None),
                Datum::Str(self.message.into()),
                Datum::Str(String::new()),
                metadata,
            ],
            None,
        )
    }
}

/// The wait deadline error shared by `wait` and `call --wait`.
pub const fn observation_timeout() -> TransportError {
    TransportError::new(
        "observation-timeout",
        "wait deadline exceeded; action may still complete",
        true,
    )
}

/// The error `request-before-deadline` returns when no time is left.
pub const fn expired_before_sending() -> TransportError {
    TransportError::new(
        "timeout",
        "IPC deadline exceeded before sending request",
        false,
    )
}

/// Why one exchange stopped: a `transport-failure` or any other exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Timeout,
    Unsafe,
    RequestTooLarge,
    ConnectFailed,
    ReplyTooLarge,
    InvalidReply(&'static str),
    /// A system error, which the Scheme reports as the generic message.
    Other,
}

impl Failure {
    fn error(self, sent: bool) -> TransportError {
        let (code, message) = match self {
            Self::Timeout => ("timeout", "IPC deadline exceeded"),
            Self::Unsafe => (
                "unsafe-runtime-directory",
                "runtime directory must be private and owned by the calling user",
            ),
            Self::RequestTooLarge => ("request-too-large", "request exceeds 64 KiB"),
            Self::ConnectFailed => ("connection-failed", "could not connect to IPC socket"),
            Self::ReplyTooLarge => ("reply-too-large", "IPC reply exceeds 1 MiB"),
            Self::InvalidReply(message) => ("invalid-reply", message),
            Self::Other => (
                "connection-failed",
                "IPC connection failed; inspect receipt before retrying any action",
            ),
        };
        TransportError::new(code, message, sent)
    }
}

/// How an exchange ended.
#[derive(Debug)]
pub enum Verdict {
    /// A valid envelope.
    Reply(Datum),
    Error(TransportError),
    /// The reply is complete but outside the fast reader's subset (or not
    /// UTF-8); only Guile can judge it.
    Exotic,
}

#[derive(Debug)]
pub struct Response {
    pub verdict: Verdict,
    /// The complete reply bytes whenever the peer reached end of stream,
    /// valid or not: what a replay must answer.
    pub raw: Option<Vec<u8>>,
}

fn remaining_time(deadline: i64) -> Result<i64, Failure> {
    let remaining = deadline - now_ms();
    if remaining <= 0 {
        Err(Failure::Timeout)
    } else {
        Ok(remaining)
    }
}

/// `wait-ready`: poll for readability or writability; EINTR starts over with
/// a fresh remaining time.
fn wait_ready(fd: RawFd, write: bool, deadline: i64) -> Result<(), Failure> {
    loop {
        let remaining = remaining_time(deadline)?;
        let mut entry = libc::pollfd {
            fd,
            events: if write { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        };
        let timeout = c_int::try_from(remaining).unwrap_or(c_int::MAX);
        // SAFETY: ENTRY is one valid pollfd, matching the count of 1.
        let ready = unsafe { libc::poll(&mut entry, 1, timeout) };
        if ready < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return Err(Failure::Other);
        }
        // Any event, including error and hangup, is readiness as select's.
        return if ready == 0 || entry.revents == 0 {
            Err(Failure::Timeout)
        } else {
            Ok(())
        };
    }
}

/// `check-runtime-directory!`. A directory that cannot be examined is a
/// system error in the Scheme, not an unsafe directory.
fn check_runtime_directory(path: &Path) -> Result<(), Failure> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let metadata = std::fs::metadata(directory).map_err(|_| Failure::Other)?;
    if metadata.is_dir() && metadata.uid() == paths::effective_uid() && metadata.mode() & 0o077 == 0
    {
        Ok(())
    } else {
        Err(Failure::Unsafe)
    }
}

fn new_socket() -> Result<OwnedFd, Failure> {
    // SAFETY: plain socket(2); the descriptor is owned immediately below.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(Failure::Other);
    }
    // SAFETY: FD is a fresh descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// One `connect(2)` attempt: Ok(true) connected, Ok(false) pending or
/// would-block, Err for anything permanent.
fn try_connect(fd: RawFd, path: &[u8]) -> Result<bool, Failure> {
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // Guile rejects a path that does not fit sun_path with its terminator.
    if path.len() >= address.sun_path.len() || path.contains(&0) {
        return Err(Failure::Other);
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(path) {
        *slot = *byte as libc::c_char;
    }
    let length = std::mem::size_of::<libc::sa_family_t>() + path.len() + 1;
    // SAFETY: ADDRESS is initialised and LENGTH does not exceed its size.
    let result = unsafe {
        libc::connect(
            fd,
            (&raw const address).cast::<libc::sockaddr>(),
            length as libc::socklen_t,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    match errno() {
        libc::EISCONN => Ok(true),
        code if would_block(code) || code == libc::EALREADY => Ok(false),
        _ => Err(Failure::Other),
    }
}

fn socket_error(fd: RawFd) -> Result<c_int, Failure> {
    let mut value: c_int = 0;
    let mut length = std::mem::size_of::<c_int>() as libc::socklen_t;
    // SAFETY: VALUE and LENGTH are valid for an int-sized SO_ERROR result.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut value).cast(),
            &mut length,
        )
    };
    if result < 0 {
        Err(Failure::Other)
    } else {
        Ok(value)
    }
}

/// Whether the socket has a peer; a full accept queue leaves it writable
/// without one.
fn has_peer(fd: RawFd) -> Result<bool, Failure> {
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: ADDRESS and LENGTH describe a writable sockaddr_un buffer.
    let result =
        unsafe { libc::getpeername(fd, (&raw mut address).cast::<libc::sockaddr>(), &mut length) };
    if result == 0 {
        return Ok(true);
    }
    match errno() {
        libc::ENOTCONN | libc::EINTR => Ok(false),
        _ => Err(Failure::Other),
    }
}

/// `connect-before-deadline`, including the retry for a full accept queue.
fn connect_before_deadline(fd: RawFd, path: &[u8], deadline: i64) -> Result<(), Failure> {
    loop {
        remaining_time(deadline)?;
        if try_connect(fd, path)? {
            return Ok(());
        }
        wait_ready(fd, true, deadline)?;
        if socket_error(fd)? != 0 {
            return Err(Failure::ConnectFailed);
        }
        if has_peer(fd)? {
            return Ok(());
        }
        let pause = remaining_time(deadline)?.min(10);
        std::thread::sleep(Duration::from_millis(pause as u64));
    }
}

fn send_all(fd: RawFd, request: &[u8], deadline: i64, sent: &mut bool) -> Result<(), Failure> {
    let mut rest = request;
    while !rest.is_empty() {
        wait_ready(fd, true, deadline)?;
        // SAFETY: REST is a valid readable buffer of the given length;
        // MSG_NOSIGNAL turns a broken pipe into EPIPE instead of SIGPIPE.
        let n = unsafe { libc::send(fd, rest.as_ptr().cast(), rest.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            if would_block(errno()) {
                continue;
            }
            return Err(Failure::Other);
        }
        if n > 0 {
            // Any delivered byte makes a later failure an unknown outcome.
            *sent = true;
            rest = &rest[n as usize..];
        }
    }
    Ok(())
}

/// One `recv(2)`: Ok(None) when it would block.
fn receive(fd: RawFd, buffer: &mut [u8]) -> Result<Option<usize>, Failure> {
    // SAFETY: BUFFER is a valid writable buffer of the given length.
    let n = unsafe { libc::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
    if n >= 0 {
        Ok(Some(n as usize))
    } else if would_block(errno()) {
        Ok(None)
    } else {
        Err(Failure::Other)
    }
}

fn valid_envelope(reply: &Datum) -> bool {
    let Datum::List(items, None) = reply else {
        return false;
    };
    let head = |name: &str| matches!(items.first(), Some(Datum::Sym(symbol)) if symbol == name);
    if items.len() == 2 && head("ok") {
        return true;
    }
    if items.len() < 5 || !head("error") {
        return false;
    }
    if !matches!(items[3], Datum::Str(_)) || !matches!(items[4], Datum::Str(_)) {
        return false;
    }
    items.len() == 5
        || matches!(&items[5], Datum::List(entries, None) if entries.iter().all(|entry| {
            matches!(entry, Datum::List(parts, _) if matches!(parts.first(), Some(Datum::Sym(_))))
        }))
}

fn exchange(
    path: &Path,
    request: &[u8],
    deadline: i64,
    sent: &mut bool,
    raw: &mut Option<Vec<u8>>,
) -> Result<(), Failure> {
    check_runtime_directory(path)?;
    if request.len() > MAX_REQUEST_BYTES {
        return Err(Failure::RequestTooLarge);
    }
    let socket = new_socket()?;
    let fd = socket.as_raw_fd();
    connect_before_deadline(fd, path.as_os_str().as_bytes(), deadline)?;
    send_all(fd, request, deadline, sent)?;
    // SAFETY: shutdown(2) on a descriptor this function owns.
    if unsafe { libc::shutdown(fd, libc::SHUT_WR) } < 0 {
        return Err(Failure::Other);
    }
    let mut buffer = [0u8; 8192];
    let mut reply = Vec::new();
    loop {
        wait_ready(fd, false, deadline)?;
        match receive(fd, &mut buffer)? {
            None => {}
            Some(0) => break,
            Some(n) => {
                if reply.len() + n > MAX_REPLY_BYTES {
                    return Err(Failure::ReplyTooLarge);
                }
                reply.extend_from_slice(&buffer[..n]);
            }
        }
    }
    *raw = Some(reply);
    Ok(())
}

/// `ipc-request`: one bounded exchange with no replay of its own.
pub fn request(path: &Path, expression: &str, timeout_ms: i64) -> Response {
    let deadline = now_ms() + timeout_ms;
    let mut sent = false;
    let mut raw = None;
    if let Err(failure) = exchange(path, expression.as_bytes(), deadline, &mut sent, &mut raw) {
        return Response {
            verdict: Verdict::Error(failure.error(sent)),
            raw: None,
        };
    }
    let verdict = match raw.as_deref().map(std::str::from_utf8) {
        Some(Ok(text)) => match sexp::read_one(text) {
            Ok(reply) if valid_envelope(&reply) => Verdict::Reply(reply),
            Ok(_) => Verdict::Error(Failure::InvalidReply("invalid IPC envelope").error(sent)),
            Err(ReadError::Invalid) => Verdict::Error(
                Failure::InvalidReply("missing, incomplete, or invalid IPC reply").error(sent),
            ),
            Err(ReadError::Exotic) => Verdict::Exotic,
        },
        _ => Verdict::Exotic,
    };
    Response { verdict, raw }
}

/// The event-socket wakeup of `wait` and `watch`: a hint only, the journal
/// stays authoritative.
#[derive(Default)]
pub struct Wake {
    socket: Option<OwnedFd>,
    next_attempt: i64,
    buffer: Vec<u8>,
}

impl Wake {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn close(&mut self) {
        self.socket = None;
    }

    /// `connect-event-wakeup!`: best effort, at most 200 ms, at most one
    /// attempt per second.
    pub fn connect(&mut self, ipc: &Path, deadline: i64) {
        if self.socket.is_some() || now_ms() < self.next_attempt {
            return;
        }
        self.next_attempt = now_ms() + 1000;
        let attempt = || -> Result<OwnedFd, Failure> {
            check_runtime_directory(ipc)?;
            let socket = new_socket()?;
            let events = ipc.with_file_name("minde-events.sock");
            let limit = deadline.min(now_ms() + 200);
            connect_before_deadline(socket.as_raw_fd(), events.as_os_str().as_bytes(), limit)?;
            Ok(socket)
        };
        self.socket = attempt().ok();
    }

    /// `await-event!`: true when event bytes arrived; without a socket it
    /// sleeps DELAY (bounded by the deadline) and returns false.
    pub fn await_event(&mut self, ipc: &Path, deadline: i64, delay: i64) -> bool {
        self.connect(ipc, deadline);
        let Some(fd) = self.socket.as_ref().map(AsRawFd::as_raw_fd) else {
            let pause = delay.min(deadline - now_ms()).max(0);
            std::thread::sleep(Duration::from_millis(pause as u64));
            return false;
        };
        match self.drain(fd, deadline) {
            Ok(seen) => seen,
            Err(failure) => {
                if failure != Failure::Timeout {
                    self.close();
                }
                false
            }
        }
    }

    /// Wait up to two seconds, then read at most eight chunks so a flood
    /// cannot delay the safety recheck.
    fn drain(&mut self, fd: RawFd, deadline: i64) -> Result<bool, Failure> {
        wait_ready(fd, false, deadline.min(now_ms() + 2000))?;
        if self.buffer.is_empty() {
            self.buffer = vec![0; 8192];
        }
        let mut seen = false;
        for left in (1..=8).rev() {
            match receive(fd, &mut self.buffer)? {
                None => return Ok(seen),
                Some(0) => {
                    self.close();
                    return Ok(false);
                }
                Some(_) if left == 1 => return Ok(true),
                Some(_) => seen = true,
            }
        }
        Ok(seen)
    }
}
