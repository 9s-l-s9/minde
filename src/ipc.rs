// SPDX-License-Identifier: GPL-3.0-or-later

//! Local control socket evaluated on the compositor event-loop thread.
//!
//! Legacy clients send one Scheme expression and half-close the socket.
//! Stream clients send MINDE-IPC-STREAM-V1 followed by a newline, then
//! exchange decimal length-prefixed requests and replies. Both protocols
//! use nonblocking I/O and evaluate synchronously on the event-loop thread.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::io::{self, ErrorKind, IoSlice, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::{
    self, EventLoop, EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
    generic::Generic, timer::Timer,
};

use crate::{
    MindeState,
    guile::{self, Utf8Text, ffi},
    socket_line::try_write_line,
};

const STREAM_HEADER: &[u8] = b"MINDE-IPC-STREAM-V1\n";
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const CLIENT_DEADLINE: Duration = Duration::from_millis(250);
const STREAM_IDLE: Duration = Duration::from_secs(60);
const MAX_STREAMS: usize = 16;

pub fn socket_path() -> io::Result<PathBuf> {
    crate::runtime_dir::socket_path("minde-ipc.sock")
}

enum Reply {
    Scheme(Utf8Text),
    Cached(Rc<str>),
    Error(&'static str),
}

impl Reply {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Scheme(text) => text.as_str().as_bytes(),
            Self::Cached(text) => text.as_bytes(),
            Self::Error(error) => error.as_bytes(),
        }
    }
}

fn evaluate(framed: bool, request: &[u8]) -> Reply {
    if request.len() > MAX_REQUEST_BYTES {
        return Reply::Error("(error request-too-large ())");
    }
    match std::str::from_utf8(request) {
        Ok(source) => {
            if framed && let Some(reply) = cached_read(source) {
                return Reply::Cached(reply);
            }
            guile::eval_ipc(source)
                .map_or(Reply::Error("(error evaluation-failed ())"), Reply::Scheme)
        }
        Err(_) => Reply::Error("(error invalid-utf8 ())"),
    }
}

/// Avoid general eval and repeat serialization for two exact stream
/// queries. The prepared Guile closure returns #f if a binding changed.
fn cached_read(source: &str) -> Option<Rc<str>> {
    let capabilities = match source {
        "(capabilities)" => true,
        "(desktop-snapshot)" => false,
        _ => return None,
    };
    static READER: OnceLock<Option<ffi::Scm>> = OnceLock::new();
    let reader = (*READER.get_or_init(|| {
        let reader = guile::eval_string(
            "(let ((make-reader (module-ref (resolve-module '(minde control)) \
                 'make-ipc-cached-reader #f))) (and make-reader (make-reader)))",
        )?;
        if reader == ffi::SCM_BOOL_F {
            return None;
        }
        // SAFETY: IPC evaluation runs on Guile's compositor thread. The
        // prepared procedure is owned for the lifetime of the process.
        unsafe { ffi::scm_gc_protect_object(reader) };
        Some(reader)
    }))?;

    thread_local! {
        static REPLIES: RefCell<[Option<Rc<str>>; 2]> = const { RefCell::new([None, None]) };
    }
    let slot = usize::from(capabilities);
    let has_reply = REPLIES.with(|replies| replies.borrow()[slot].is_some());
    unsafe extern "C" fn call(data: *mut c_void) -> ffi::Scm {
        // SAFETY: the catch body is synchronous and data points to these
        // stack-held Guile values for the duration of the call.
        let (reader, arguments) = unsafe { &*data.cast::<(ffi::Scm, [ffi::Scm; 2])>() };
        unsafe { ffi::scm_call_n(*reader, arguments.as_ptr(), arguments.len()) }
    }
    unsafe extern "C" fn fallback(_: *mut c_void, _: ffi::Scm, _: ffi::Scm) -> ffi::Scm {
        ffi::SCM_BOOL_F
    }
    let mut call_data = (
        reader,
        [guile::from_bool(capabilities), guile::from_bool(has_reply)],
    );
    // SAFETY: Guile is entered on its owning thread under a catch-all tag.
    let result = unsafe {
        ffi::scm_internal_catch(
            ffi::SCM_BOOL_T,
            call,
            (&raw mut call_data).cast(),
            fallback,
            std::ptr::null_mut(),
        )
    };
    // Guile returns #t when the datum is unchanged and we offered to reuse
    // its UTF-8 bytes. #f clears our copy and defers to the ordinary eval.
    if result == ffi::SCM_BOOL_T {
        return REPLIES.with(|replies| replies.borrow()[slot].clone());
    }
    let reply = guile::to_string_lossy(result).map(Rc::from);
    REPLIES.with(|replies| replies.borrow_mut()[slot] = reply.clone());
    reply
}

enum Protocol {
    Detect,
    OneShot,
    Stream,
}

enum ReadState {
    Pending,
    Complete,
    Closed,
}

struct PendingReply {
    reply: Reply,
    prefix: String,
    written: usize,
}

impl PendingReply {
    fn flush(&mut self, mut socket: &UnixStream) -> io::Result<bool> {
        let bytes = self.reply.as_bytes();
        if self.prefix.is_empty() {
            return try_write_line(&mut socket, bytes, &mut self.written);
        }
        let prefix = self.prefix.as_bytes();
        while self.written < prefix.len() + bytes.len() {
            let result = if self.written < prefix.len() {
                socket.write_vectored(&[IoSlice::new(&prefix[self.written..]), IoSlice::new(bytes)])
            } else {
                socket.write(&bytes[self.written - prefix.len()..])
            };
            match result {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(count) => self.written += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}

struct Exchange {
    protocol: Protocol,
    streams: Rc<Cell<usize>>,
    idle_timeout: Duration,
    idle: bool,
    deadline: Instant,
    request: Vec<u8>,
    frame_length: Option<usize>,
    reply: Option<PendingReply>,
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if matches!(self.protocol, Protocol::Stream) {
            self.streams.set(self.streams.get() - 1);
        }
    }
}

impl Exchange {
    fn read_request(&mut self, socket: &UnixStream) -> io::Result<ReadState> {
        let mut buffer = [0u8; 4096];
        while matches!(self.protocol, Protocol::Detect) {
            let remaining = STREAM_HEADER.len() - self.request.len();
            let Some(count) = read(socket, &mut buffer[..remaining])? else {
                return Ok(ReadState::Pending);
            };
            if count == 0 {
                return Ok(ReadState::Complete);
            }
            self.request.extend_from_slice(&buffer[..count]);
            if !STREAM_HEADER.starts_with(&self.request) {
                self.protocol = Protocol::OneShot;
            } else if self.request.len() == STREAM_HEADER.len() {
                if Instant::now() >= self.deadline || self.streams.get() >= MAX_STREAMS {
                    return Ok(ReadState::Closed);
                }
                self.streams.set(self.streams.get() + 1);
                self.protocol = Protocol::Stream;
                self.request.clear();
                self.enter_idle();
            }
        }

        if matches!(self.protocol, Protocol::OneShot) {
            while self.request.len() <= MAX_REQUEST_BYTES {
                match read(socket, &mut buffer)? {
                    None => return Ok(ReadState::Pending),
                    Some(0) => break,
                    Some(count) => self.request.extend_from_slice(&buffer[..count]),
                }
            }
            return Ok(ReadState::Complete);
        }

        // Consume exactly one frame per readiness dispatch. A queued next
        // frame stays readable in the kernel while we flush the current reply.
        while self.frame_length.is_none() {
            match read(socket, &mut buffer[..1])? {
                None => return Ok(ReadState::Pending),
                Some(0) => return Ok(ReadState::Closed),
                Some(_) => {}
            }
            if self.idle {
                self.idle = false;
                self.deadline = Instant::now() + CLIENT_DEADLINE;
            }
            match buffer[0] {
                b'0'..=b'9' if self.request.len() < 5 => self.request.push(buffer[0]),
                b'\n' if !self.request.is_empty() => {
                    let length = self
                        .request
                        .iter()
                        .fold(0, |n, digit| n * 10 + usize::from(*digit - b'0'));
                    if length > MAX_REQUEST_BYTES {
                        return Ok(ReadState::Closed);
                    }
                    self.frame_length = Some(length);
                    self.request.clear();
                }
                _ => return Ok(ReadState::Closed),
            }
        }
        let length = self.frame_length.unwrap();
        while self.request.len() < length {
            let remaining = (length - self.request.len()).min(buffer.len());
            match read(socket, &mut buffer[..remaining])? {
                None => return Ok(ReadState::Pending),
                Some(0) => return Ok(ReadState::Closed),
                Some(count) => self.request.extend_from_slice(&buffer[..count]),
            }
        }
        Ok(ReadState::Complete)
    }

    fn enter_idle(&mut self) {
        self.idle = true;
        self.deadline = Instant::now() + self.idle_timeout;
    }

    fn drive(
        &mut self,
        socket: &UnixStream,
        mut evaluate: impl FnMut(bool, &mut Vec<u8>) -> Reply,
    ) -> io::Result<PostAction> {
        if self.reply.is_none() {
            match self.read_request(socket)? {
                ReadState::Pending => return Ok(PostAction::Continue),
                ReadState::Closed => return Ok(PostAction::Remove),
                ReadState::Complete => {}
            }
            let start = Instant::now();
            if start >= self.deadline && matches!(self.protocol, Protocol::Stream) {
                return Ok(PostAction::Remove);
            }
            let framed = matches!(self.protocol, Protocol::Stream);
            let reply = evaluate(framed, &mut self.request);
            let prefix = if framed {
                // Scheme runs synchronously. Charge the deadline for I/O
                // time spent reading and flushing the frame.
                self.deadline += start.elapsed();
                format!("{}\n", reply.as_bytes().len())
            } else {
                String::new()
            };
            self.reply = Some(PendingReply {
                reply,
                prefix,
                written: 0,
            });
        }
        if !self.reply.as_mut().unwrap().flush(socket)? {
            return Ok(PostAction::Continue);
        }
        if matches!(self.protocol, Protocol::Stream) {
            self.reply = None;
            self.request.clear();
            self.frame_length = None;
            self.enter_idle();
            Ok(PostAction::Continue)
        } else {
            Ok(PostAction::Remove)
        }
    }
}

fn read(mut socket: &UnixStream, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        match socket.read(buffer) {
            Ok(count) => return Ok(Some(count)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(None),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// One registration owns the fd and its timer. Write interest is enabled
/// only while a reply is back-pressured.
struct Client {
    socket: Generic<UnixStream>,
    timer: Timer,
    exchange: Exchange,
}

impl Client {
    fn new(socket: UnixStream, streams: Rc<Cell<usize>>, idle_timeout: Duration) -> Self {
        let deadline = Instant::now() + CLIENT_DEADLINE;
        Self {
            socket: Generic::new(socket, Interest::READ, Mode::Level),
            timer: Timer::from_deadline(deadline),
            exchange: Exchange {
                protocol: Protocol::Detect,
                streams,
                idle_timeout,
                idle: false,
                deadline,
                request: Vec::new(),
                frame_length: None,
                reply: None,
            },
        }
    }
}

impl EventSource for Client {
    type Event = bool;
    type Metadata = Vec<u8>;
    type Ret = Reply;
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> io::Result<PostAction>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        // The timer only wakes us. Check the current deadline in case the
        // loop has already queued readiness for an older deadline.
        if Instant::now() >= self.exchange.deadline {
            let exchange = &mut self.exchange;
            if exchange.reply.is_some() || matches!(exchange.protocol, Protocol::Stream) {
                return Ok(PostAction::Remove);
            }
            // A timer wakeup can precede socket dispatch after a loop stall.
            // Only a complete, already buffered one-shot gets a reply budget.
            let result = exchange.drive(self.socket.get_ref(), &mut callback);
            if matches!(result, Ok(PostAction::Continue)) && exchange.reply.is_some() {
                exchange.deadline = Instant::now() + CLIENT_DEADLINE;
                self.timer.set_deadline(exchange.deadline);
                return Ok(PostAction::Reregister);
            }
            return Ok(PostAction::Remove);
        }

        let exchange = &mut self.exchange;
        let action = self.socket.process_events(readiness, token, |_, socket| {
            match exchange.drive(socket, &mut callback) {
                Ok(action) => Ok(action),
                Err(error) => {
                    tracing::debug!(component = "ipc", %error, "closing IPC connection");
                    Ok(PostAction::Remove)
                }
            }
        })?;
        if action == PostAction::Remove {
            return Ok(action);
        }

        if self.socket.interest.writable != exchange.reply.is_some()
            || self.timer.current_deadline() != Some(exchange.deadline)
        {
            self.timer.set_deadline(exchange.deadline);
            Ok(PostAction::Reregister)
        } else {
            Ok(PostAction::Continue)
        }
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.socket.register(poll, factory)?;
        self.timer.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        let writing = self.exchange.reply.is_some();
        if self.socket.interest.writable != writing {
            self.socket.interest = if writing {
                Interest::WRITE
            } else {
                Interest::READ
            };
            self.socket.reregister(poll, factory)?;
        } else {
            // Reserve the socket's original subtoken when only the deadline
            // changed so the timer keeps a distinct token.
            factory.token();
        }
        self.timer.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.timer.unregister(poll)?;
        self.socket.unregister(poll)
    }
}

pub fn init(
    event_loop: &mut EventLoop<'static, MindeState>,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = socket_path()?;
    crate::runtime_dir::remove_stale_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let handle = event_loop.handle();
    let streams = Rc::new(Cell::new(0));
    event_loop.handle().insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, _state| {
            loop {
                // Safety: the listener remains registered in this source and
                // is neither moved nor dropped through this reference.
                match unsafe { listener.get_mut() }.accept() {
                    Ok((stream, _)) => {
                        if let Err(error) = stream.set_nonblocking(true) {
                            tracing::warn!(component = "ipc", %error,
                                "failed to make IPC client socket non-blocking");
                            continue;
                        }
                        if let Err(error) = handle.insert_source(
                            Client::new(stream, streams.clone(), STREAM_IDLE),
                            |framed, request, _state| evaluate(framed, request),
                        ) {
                            tracing::warn!(component = "ipc", action = "register", %error,
                                "failed to register IPC client source");
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => {
                        tracing::warn!(component = "ipc", action = "accept", %error,
                            "failed to accept IPC connection");
                        break;
                    }
                }
            }
            Ok(PostAction::Continue)
        },
    )?;

    tracing::info!(component = "ipc", path = %path.display(), mode = "0600",
        "main-thread IPC listening");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::Shutdown;

    #[test]
    fn socket_is_scoped_to_the_current_user() {
        let name = socket_path()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(name, "minde-ipc.sock");
    }

    #[test]
    fn flush_drains_a_ready_socket() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        let mut written = 0;
        assert!(try_write_line(&mut a, b"(ok 42)", &mut written).unwrap());
        let mut reply = [0; 8];
        b.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"(ok 42)\n");
    }

    #[test]
    fn flush_reports_error_when_the_peer_is_gone() {
        let (mut a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        drop(b);
        assert!(try_write_line(&mut a, b"reply", &mut 0).is_err());
    }

    fn attach(
        event_loop: &EventLoop<'_, Vec<Vec<u8>>>,
        streams: &Rc<Cell<usize>>,
        idle: Duration,
        reply: &'static str,
    ) -> UnixStream {
        let (client, server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        event_loop
            .handle()
            .insert_source(
                Client::new(server, streams.clone(), idle),
                move |_, request, seen| {
                    seen.push(request.clone());
                    Reply::Error(reply)
                },
            )
            .unwrap();
        client
    }

    #[test]
    fn expired_one_shot_serves_buffered_request() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let mut client = attach(&event_loop, &Rc::new(Cell::new(0)), STREAM_IDLE, "(ok 1)");
        client.write_all(b"1").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        std::thread::sleep(CLIENT_DEADLINE);
        let mut seen = vec![];
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "(ok 1)\n");
        assert_eq!(seen, [b"1"]);
    }

    #[test]
    fn stream_exchanges_fragmented_and_pipelined_frames_then_releases_slot() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let streams = Rc::new(Cell::new(0));
        let mut socket = attach(&event_loop, &streams, STREAM_IDLE, "(ok 3)");
        let mut seen = Vec::new();
        let split = STREAM_HEADER.len() - 2;
        socket.write_all(&STREAM_HEADER[..split]).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(streams.get(), 0);
        socket.write_all(&STREAM_HEADER[split..]).unwrap();
        socket.write_all(b"3\no").unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(streams.get(), 1);
        assert!(seen.is_empty());

        socket.write_all(b"ne3\ntwo").unwrap();
        for _ in 0..2 {
            event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        }
        assert_eq!(seen, [b"one", b"two"]);
        let mut socket = BufReader::new(socket);
        for _ in 0..2 {
            let mut length = String::new();
            socket.read_line(&mut length).unwrap();
            assert_eq!(length, "6\n");
            let mut body = [0; 6];
            socket.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"(ok 3)");
        }
        socket.get_ref().shutdown(Shutdown::Write).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(socket.read(&mut [0u8; 1]).unwrap(), 0);
        assert_eq!(streams.get(), 0);
    }

    #[test]
    fn stream_rejects_bad_lengths_and_truncated_requests() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let streams = Rc::new(Cell::new(0));
        let mut seen = Vec::new();
        for frame in [b"65537\n".as_slice(), b"+1\nx", b"1", b"2\nx"] {
            let mut socket = attach(&event_loop, &streams, STREAM_IDLE, "unused");
            socket.write_all(STREAM_HEADER).unwrap();
            socket.write_all(frame).unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
            match socket.read(&mut [0u8; 1]) {
                Ok(0) => {}
                // Dropping a connection with unread bytes can reset it.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                other => panic!("expected the peer to close, got {other:?}"),
            }
            assert_eq!(streams.get(), 0);
        }
        assert!(seen.is_empty());
    }

    #[test]
    fn stream_caps_persistent_connections_without_affecting_one_shot_clients() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let streams = Rc::new(Cell::new(0));
        let mut seen = Vec::new();
        let held: Vec<_> = (0..MAX_STREAMS)
            .map(|_| {
                let mut socket = attach(&event_loop, &streams, STREAM_IDLE, "unused");
                socket.write_all(STREAM_HEADER).unwrap();
                socket
            })
            .collect();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(streams.get(), MAX_STREAMS);
        let mut rejected = attach(&event_loop, &streams, STREAM_IDLE, "unused");
        rejected.write_all(STREAM_HEADER).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(rejected.read(&mut [0u8; 1]).unwrap(), 0);

        let mut legacy = attach(&event_loop, &streams, STREAM_IDLE, "(ok 3)");
        legacy.write_all(b"(+ 1 2)").unwrap();
        legacy.shutdown(Shutdown::Write).unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        let mut reply = String::new();
        legacy.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "(ok 3)\n");
        assert_eq!(seen, [b"(+ 1 2)"]);

        drop(held);
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(streams.get(), 0);
    }

    #[test]
    fn stream_idle_partial_frame_and_blocked_reply_expire() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let streams = Rc::new(Cell::new(0));
        let mut seen = Vec::new();
        let idle = Duration::from_millis(25);
        let mut idle_peer = attach(&event_loop, &streams, idle, "unused");
        idle_peer.write_all(STREAM_HEADER).unwrap();
        let mut stalled = attach(&event_loop, &streams, STREAM_IDLE, "unused");
        stalled.write_all(STREAM_HEADER).unwrap();
        stalled.write_all(b"3\nx").unwrap();
        static LARGE_REPLY: [u8; 1024 * 1024] = [b'x'; 1024 * 1024];
        let mut blocked = attach(
            &event_loop,
            &streams,
            STREAM_IDLE,
            std::str::from_utf8(&LARGE_REPLY).unwrap(),
        );
        blocked.write_all(STREAM_HEADER).unwrap();
        blocked.write_all(b"1\ny").unwrap();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert_eq!(streams.get(), 3);
        assert_eq!(seen, [b"y"]);
        let limit = Instant::now() + Duration::from_secs(1);
        while streams.get() > 0 && Instant::now() < limit {
            event_loop
                .dispatch(Duration::from_millis(500), &mut seen)
                .unwrap();
        }
        assert_eq!(streams.get(), 0);
        assert_eq!(idle_peer.read(&mut [0u8; 1]).unwrap(), 0);
        assert_eq!(stalled.read(&mut [0u8; 1]).unwrap(), 0);
        let mut partial = Vec::new();
        blocked.read_to_end(&mut partial).unwrap();
        assert!(partial.starts_with(b"1048576\n"));
        assert!(partial.len() < LARGE_REPLY.len());
    }
}
