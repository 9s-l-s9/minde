// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded request/response transport, as `ipc-request` in
//! control-client.scm: same checks, same order, same error datums.

use super::paths;
use super::sexp::{self, Datum, ReadError};
use std::cell::RefCell;
use std::ffi::c_int;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const STREAM_HEADER: &[u8] = b"MINDE-IPC-STREAM-V1\n";
const STREAM_PROBE: &[u8] = b"(quote minde-ipc-stream-v1)";
const STREAM_PROBE_MS: i64 = 100;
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
        Self::reply(
            Datum::Sym(self.code.into()),
            Datum::Str(self.message.into()),
            self.sent,
        )
    }

    pub fn reply(code: Datum, message: Datum, sent: bool) -> Datum {
        fn pair(key: &str, value: Datum) -> Datum {
            Datum::List(vec![Datum::Sym(key.into())], Some(Box::new(value)))
        }
        let sym = |name: &str| Datum::Sym(name.into());
        let (outcome, started) = if sent {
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
                pair("effects-may-have-occurred?", Datum::Bool(sent)),
            ],
            None,
        );
        Datum::List(
            vec![
                sym("error"),
                code,
                Datum::List(vec![], None),
                message,
                Datum::Str(String::new()),
                metadata,
            ],
            None,
        )
    }
}

/// The standalone `wait` deadline error.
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
    UntrustedPeer,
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
            Self::UntrustedPeer => (
                "untrusted-peer",
                "IPC socket peer must have the calling user ID",
            ),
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

#[derive(Clone, Copy)]
pub(super) struct Budget<'a> {
    pub end: i64,
    pub cancelled: Option<&'a dyn Fn() -> bool>,
}

impl From<i64> for Budget<'_> {
    fn from(end: i64) -> Self {
        Self {
            end,
            cancelled: None,
        }
    }
}

impl Budget<'_> {
    fn remaining(self) -> Result<i64, Failure> {
        if self.cancelled.is_some_and(|cancel| cancel()) {
            return Err(Failure::Other);
        }
        let remaining = self.end.saturating_sub(now_ms());
        if remaining <= 0 {
            Err(Failure::Timeout)
        } else {
            Ok(remaining)
        }
    }
}

/// `wait-ready`: poll for readability or writability; EINTR starts over with
/// a fresh remaining time.
fn wait_ready(fd: RawFd, write: bool, deadline: Budget<'_>) -> Result<(), Failure> {
    loop {
        let remaining = deadline.remaining()?;
        let mut entry = libc::pollfd {
            fd,
            events: if write { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        };
        let slice = if deadline.cancelled.is_some() {
            remaining.min(50)
        } else {
            remaining
        };
        let timeout = c_int::try_from(slice).unwrap_or(c_int::MAX);
        // SAFETY: ENTRY is one valid pollfd, matching the count of 1.
        let ready = unsafe { libc::poll(&mut entry, 1, timeout) };
        if ready < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return Err(Failure::Other);
        }
        if ready == 0 && slice < remaining {
            continue;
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
    let metadata = paths::entry_metadata(directory).map_err(|_| Failure::Other)?;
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
fn connect_before_deadline(fd: RawFd, path: &[u8], deadline: Budget<'_>) -> Result<(), Failure> {
    loop {
        deadline.remaining()?;
        if try_connect(fd, path)? {
            break;
        }
        wait_ready(fd, true, deadline)?;
        if socket_error(fd)? != 0 {
            return Err(Failure::ConnectFailed);
        }
        if has_peer(fd)? {
            break;
        }
        let pause = deadline.remaining()?.min(10);
        std::thread::sleep(Duration::from_millis(pause as u64));
    }
    if paths::same_user_peer(fd) {
        Ok(())
    } else {
        Err(Failure::UntrustedPeer)
    }
}

fn connect_socket(path: &Path, deadline: Budget<'_>) -> Result<OwnedFd, Failure> {
    let socket = new_socket()?;
    connect_before_deadline(socket.as_raw_fd(), path.as_os_str().as_bytes(), deadline)?;
    Ok(socket)
}

/// Authenticate before switching to the blocking streaming protocols.
pub fn connect_stream(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::io::{Error, ErrorKind};
    let fd = check_runtime_directory(path)
        .and_then(|()| connect_socket(path, (now_ms() + 2000).into()))
        .map_err(|failure| match failure {
            Failure::Unsafe | Failure::UntrustedPeer => Error::from(ErrorKind::PermissionDenied),
            _ => Error::other(failure.error(false).message),
        })?;
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn send_all(
    fd: RawFd,
    request: &[u8],
    deadline: Budget<'_>,
    sent: &mut bool,
) -> Result<(), Failure> {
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
    items.len() == 5 || items[5].is_symbol_alist()
}

pub(super) fn exchange_bytes(
    path: &Path,
    request: &[u8],
    deadline: Budget<'_>,
) -> Result<Vec<u8>, TransportError> {
    let mut sent = false;
    let mut run = || -> Result<Vec<u8>, Failure> {
        check_runtime_directory(path)?;
        if request.len() > MAX_REQUEST_BYTES {
            return Err(Failure::RequestTooLarge);
        }
        let socket = connect_socket(path, deadline)?;
        let fd = socket.as_raw_fd();
        send_all(fd, request, deadline, &mut sent)?;
        // SAFETY: shutdown(2) on a descriptor this function owns.
        if unsafe { libc::shutdown(fd, libc::SHUT_WR) } < 0 {
            return Err(Failure::Other);
        }
        read_bytes(fd, MAX_REPLY_BYTES, deadline)
    };
    run().map_err(|failure| failure.error(sent))
}

fn read_bytes(fd: RawFd, cap: usize, deadline: Budget<'_>) -> Result<Vec<u8>, Failure> {
    let mut buffer = [0u8; 8192];
    let mut reply = Vec::new();
    loop {
        wait_ready(fd, false, deadline)?;
        match receive(fd, &mut buffer)? {
            None => {}
            Some(0) => break,
            Some(n) => {
                if reply.len() + n > cap {
                    return Err(Failure::ReplyTooLarge);
                }
                reply.extend_from_slice(&buffer[..n]);
            }
        }
    }
    Ok(reply)
}

fn read_frame(fd: RawFd, deadline: Budget<'_>) -> Result<Vec<u8>, Failure> {
    let mut length = 0;
    let mut digits = 0;
    loop {
        let mut byte = [0u8];
        read_exact(fd, &mut byte, deadline)?;
        match byte[0] {
            b'\n' if digits > 0 => break,
            b'0'..=b'9' if digits < 7 => {
                length = length * 10 + usize::from(byte[0] - b'0');
                if length > MAX_REPLY_BYTES {
                    return Err(Failure::ReplyTooLarge);
                }
                digits += 1;
            }
            _ => return Err(Failure::InvalidReply("invalid IPC reply frame length")),
        }
    }
    let mut reply = vec![0; length];
    read_exact(fd, &mut reply, deadline)?;
    Ok(reply)
}

fn read_exact(fd: RawFd, mut buffer: &mut [u8], deadline: Budget<'_>) -> Result<(), Failure> {
    while !buffer.is_empty() {
        wait_ready(fd, false, deadline)?;
        match receive(fd, buffer)? {
            None => {}
            Some(0) => return Err(Failure::Other),
            Some(count) => buffer = &mut buffer[count..],
        }
    }
    Ok(())
}

fn stream_exchange(
    fd: RawFd,
    request: &[u8],
    deadline: Budget<'_>,
) -> Result<Vec<u8>, TransportError> {
    use std::io::Write;
    let mut frame = Vec::with_capacity(request.len() + 6);
    writeln!(frame, "{}", request.len()).expect("writing into Vec");
    frame.extend_from_slice(request);
    let mut sent = false;
    let result = send_all(fd, &frame, deadline, &mut sent).and_then(|()| read_frame(fd, deadline));
    result.map_err(|failure| failure.error(sent))
}

fn open_batch_stream(path: &Path, deadline: Budget<'_>) -> Result<Option<OwnedFd>, Failure> {
    check_runtime_directory(path)?;
    let metadata = paths::entry_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::ConnectFailed
        } else {
            Failure::Other
        }
    })?;
    if metadata.file_type().is_symlink() {
        return Ok(None);
    }
    if !metadata.file_type().is_socket() || metadata.uid() != paths::effective_uid() {
        return Err(Failure::Unsafe);
    }
    let socket = connect_socket(path, deadline)?;
    let fd = socket.as_raw_fd();
    let probe_deadline = deadline.end.min(now_ms() + STREAM_PROBE_MS).into();
    // Old servers wait for EOF. Since they receive only the marker and this
    // inert probe, falling back cannot repeat any user-supplied expression.
    let supported = send_all(fd, STREAM_HEADER, probe_deadline, &mut false).is_ok()
        && stream_exchange(fd, STREAM_PROBE, probe_deadline).is_ok_and(|reply| {
            matches!(
                reply.as_slice(),
                b"(ok minde-ipc-stream-v1)" | b"(ok minde-ipc-stream-v1)\n"
            )
        });
    Ok(supported.then_some(socket))
}

#[derive(Default)]
struct BatchStream {
    path: PathBuf,
    socket: Option<OwnedFd>,
    legacy: bool,
}

impl BatchStream {
    fn exchange(
        &mut self,
        path: &Path,
        request: &[u8],
        deadline: Budget<'_>,
    ) -> Result<Vec<u8>, TransportError> {
        if self.path != path {
            *self = Self {
                path: path.to_owned(),
                ..Self::default()
            };
        }
        if request.len() > MAX_REQUEST_BYTES {
            return exchange_bytes(path, request, deadline);
        }
        if let Some(socket) = self.socket.take() {
            let result = stream_exchange(socket.as_raw_fd(), request, deadline);
            match &result {
                Ok(_) => {
                    self.socket = Some(socket);
                    return result;
                }
                // A peer that closed the idle connection can be replaced
                // only if the kernel accepted no part of the request frame.
                Err(error) if !error.sent && error.code == "connection-failed" => {}
                Err(_) => return result,
            }
        }
        if !self.legacy {
            match open_batch_stream(path, deadline).map_err(|failure| failure.error(false))? {
                Some(socket) => {
                    let result = stream_exchange(socket.as_raw_fd(), request, deadline);
                    if result.is_ok() {
                        self.socket = Some(socket);
                    }
                    return result;
                }
                None => self.legacy = true,
            }
        }
        exchange_bytes(path, request, deadline)
    }
}

thread_local! {
    // The shared CLI entry point stays unchanged. Only requests made inside
    // the batch driver opt into persistent IPC. Replay uses exchange_bytes.
    static BATCH_STREAM: RefCell<Option<BatchStream>> = const { RefCell::new(None) };
}

pub(super) fn with_batch_stream<T>(run: impl FnOnce() -> T) -> T {
    struct ResetBatchStream;
    impl Drop for ResetBatchStream {
        fn drop(&mut self) {
            BATCH_STREAM.with(|stream| stream.replace(None));
        }
    }
    BATCH_STREAM.with(|stream| stream.replace(Some(BatchStream::default())));
    let _reset = ResetBatchStream;
    run()
}

pub(super) fn replay_request(fd: RawFd, deadline: Budget<'_>) -> Option<Vec<u8>> {
    read_bytes(fd, MAX_REQUEST_BYTES, deadline).ok()
}

pub(super) fn replay_reply(fd: RawFd, bytes: &[u8], deadline: Budget<'_>) -> bool {
    send_all(fd, bytes, deadline, &mut false).is_ok()
}

/// `ipc-request`: one bounded exchange with no replay of its own.
pub fn request_until(path: &Path, expression: &str, deadline: i64) -> Response {
    let request = expression.as_bytes();
    let raw = BATCH_STREAM.with(|stream| match stream.borrow_mut().as_mut() {
        Some(stream) => stream.exchange(path, request, deadline.into()),
        None => exchange_bytes(path, request, deadline.into()),
    });
    let raw = match raw {
        Ok(raw) => raw,
        Err(error) => {
            return Response {
                verdict: Verdict::Error(error),
                raw: None,
            };
        }
    };
    let sent = !expression.is_empty();
    let verdict = match std::str::from_utf8(&raw) {
        Ok(text) => match sexp::read_one(text) {
            Ok(reply) if valid_envelope(&reply) => Verdict::Reply(reply),
            Ok(_) => Verdict::Error(Failure::InvalidReply("invalid IPC envelope").error(sent)),
            Err(ReadError::Invalid) => Verdict::Error(
                Failure::InvalidReply("missing, incomplete, or invalid IPC reply").error(sent),
            ),
            Err(ReadError::Exotic) => Verdict::Exotic,
        },
        _ => Verdict::Exotic,
    };
    Response {
        verdict,
        raw: Some(raw),
    }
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
            let events = ipc.with_file_name("minde-events.sock");
            connect_socket(&events, deadline.min(now_ms() + 200).into())
        };
        self.socket = attempt().ok();
    }

    /// `await-event!`: true when event bytes arrived; without a socket it
    /// sleeps DELAY (bounded by the deadline) and returns false.
    pub fn await_event(&mut self, ipc: &Path, deadline: i64, delay: i64, event_delay: i64) -> bool {
        let now = now_ms();
        let event_deadline = deadline.min(now + event_delay);
        self.connect(ipc, event_deadline);
        let Some(fd) = self.socket.as_ref().map(AsRawFd::as_raw_fd) else {
            let pause = (deadline.min(now + delay) - now_ms()).max(0);
            std::thread::sleep(Duration::from_millis(pause as u64));
            return false;
        };
        match self.drain(fd, event_deadline) {
            Ok(seen) => seen,
            Err(failure) => {
                if failure != Failure::Timeout {
                    self.close();
                }
                false
            }
        }
    }

    /// Wait until the next poll, then read at most eight chunks so a flood
    /// cannot delay the safety recheck.
    fn drain(&mut self, fd: RawFd, deadline: i64) -> Result<bool, Failure> {
        wait_ready(fd, false, deadline.into())?;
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
