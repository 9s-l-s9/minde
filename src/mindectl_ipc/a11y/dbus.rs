// SPDX-License-Identifier: GPL-3.0-or-later
use super::wire::{self, Reader, Value, malformed};
use crate::paths;
use std::io::{self, Error, ErrorKind, Read, Result, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub const DBUS: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";
const CALL_TIMEOUT: Duration = Duration::from_millis(1200);
const FRAME_LIMIT: usize = 64 << 20;

pub(super) fn remaining(end: Instant) -> Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::TimedOut,
                "AT-SPI request exceeded its time limit",
            )
        })
}

fn connect(name: &[u8], abstract_ns: bool, end: Instant) -> Result<UnixStream> {
    // SAFETY: the address is initialized, including the leading null byte of
    // abstract names. Its length, not a terminating null, delimits those names.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if name.is_empty() || name.len() >= addr.sun_path.len() || (!abstract_ns && name.contains(&0)) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid Unix socket address",
        ));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (slot, byte) in addr.sun_path[usize::from(abstract_ns)..]
        .iter_mut()
        .zip(name)
    {
        *slot = *byte as _;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1;
    // Nonblocking connect avoids an unbounded wait on a full accept queue.
    loop {
        remaining(end)?;
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: ownership of the new descriptor passes immediately to stream.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let rc = unsafe { libc::connect(fd, (&raw const addr).cast(), len as _) };
        if rc == 0 {
            if !paths::same_user_peer(fd) {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    "untrusted D-Bus peer UID",
                ));
            }
            return Ok(stream);
        }
        let e = Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn unescape(s: &str) -> Result<Vec<u8>> {
    let mut it = s.bytes();
    let mut v = Vec::new();
    while let Some(b) = it.next() {
        if b != b'%' {
            v.push(b);
            continue;
        }
        let mut digit = || {
            it.next()
                .and_then(|c| char::from(c).to_digit(16))
                .map(|d| d as u8)
                .ok_or_else(malformed)
        };
        v.push(digit()? * 16 + digit()?);
    }
    Ok(v)
}

fn transfer(
    stream: &UnixStream,
    end: Instant,
    write: bool,
    mut operation: impl FnMut() -> Result<usize>,
) -> Result<usize> {
    loop {
        let time = remaining(end)?;
        match operation() {
            Ok(0) => {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "D-Bus connection closed",
                ));
            }
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        let mut poll = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: if write { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        };
        // SAFETY: poll refers to one initialized pollfd and a bounded timeout.
        if unsafe {
            libc::poll(
                &mut poll,
                1,
                (time.as_millis() + 1).min(i32::MAX as u128) as i32,
            )
        } < 0
        {
            let e = Error::last_os_error();
            if e.kind() != ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}
fn read(mut stream: &UnixStream, mut buf: &mut [u8], end: Instant) -> Result<()> {
    while !buf.is_empty() {
        let n = transfer(stream, end, false, || stream.read(buf))?;
        buf = &mut buf[n..];
    }
    Ok(())
}
fn send(mut stream: &UnixStream, mut buf: &[u8], end: Instant) -> Result<()> {
    while !buf.is_empty() {
        let n = transfer(stream, end, true, || stream.write(buf))?;
        buf = &buf[n..];
    }
    Ok(())
}
/// An authenticated, serial-correlated method return. A bulk consumer
/// can walk its body directly without allocating a generic value per field.
pub struct Reply {
    pub signature: String,
    frame: Vec<u8>,
    start: usize,
    little_endian: bool,
}
impl Reply {
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.frame[self.start..], 0, self.little_endian)
    }
}
pub struct Bus {
    stream: UnixStream,
    serial: u32,
    pub deadline: Instant,
}

impl Bus {
    pub fn atspi(deadline: Instant) -> Result<Self> {
        let explicit = std::env::var("AT_SPI_BUS_ADDRESS").unwrap_or_default();
        let address = if !explicit.is_empty() {
            explicit
        } else {
            let session = std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .ok()
                .filter(|s| !s.is_empty());
            let mut bus = if let Some(s) = session {
                Self::open(&s, deadline, None)?
            } else {
                use std::os::unix::ffi::OsStrExt;
                Self::hello(
                    connect(
                        paths::runtime_dir().join("bus").as_os_str().as_bytes(),
                        false,
                        deadline,
                    )?,
                    deadline,
                    None,
                )?
            };
            let service = Value::Str("org.a11y.Bus".into());
            // GetNameOwner does not activate a service on a fresh session bus.
            bus.one(
                DBUS,
                DBUS_PATH,
                DBUS,
                "StartServiceByName",
                &[service.clone(), Value::U32(0)],
            )?;
            let owner = bus.one(DBUS, DBUS_PATH, DBUS, "GetNameOwner", &[service])?;
            let owner = owner.text()?;
            if !owner.starts_with(':') {
                return Err(malformed());
            }
            bus.one(owner, "/org/a11y/bus", "org.a11y.Bus", "GetAddress", &[])?
                .text()?
                .to_owned()
        };
        Self::open(&address, deadline, None)
    }
    pub(super) fn open(address: &str, end: Instant, peer: Option<u32>) -> Result<Self> {
        let mut last = Error::new(ErrorKind::InvalidInput, "no supported Unix D-Bus address");
        for candidate in address.split(';').filter_map(|s| s.strip_prefix("unix:")) {
            for (key, value) in candidate.split(',').filter_map(|s| s.split_once('=')) {
                if !matches!(key, "path" | "abstract") {
                    continue;
                }
                match connect(&unescape(value)?, key == "abstract", end) {
                    Ok(stream) => return Self::hello(stream, end, peer),
                    Err(e) => last = e,
                }
            }
        }
        Err(last)
    }
    fn hello(stream: UnixStream, deadline: Instant, peer: Option<u32>) -> Result<Self> {
        if let Some(pid) = peer
            && paths::peer_pid(stream.as_raw_fd()).and_then(|n| u32::try_from(n).ok()) != Some(pid)
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "AT-SPI application PID changed",
            ));
        }
        let end = deadline.min(Instant::now() + CALL_TIMEOUT);
        let uid: String = paths::effective_uid()
            .to_string()
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        send(
            &stream,
            format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes(),
            end,
        )?;
        let mut line = Vec::new();
        while line.len() < 1024 && !line.ends_with(b"\r\n") {
            let mut byte = [0];
            read(&stream, &mut byte, end)?;
            line.push(byte[0]);
        }
        if !line
            .strip_prefix(b"OK ")
            .and_then(|s| s.strip_suffix(b"\r\n"))
            .is_some_and(|guid| guid.len() == 32 && guid.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "D-Bus EXTERNAL authentication failed",
            ));
        }
        send(&stream, b"BEGIN\r\n", end)?;
        let mut bus = Self {
            stream,
            serial: 0,
            deadline,
        };
        if peer.is_none() {
            bus.one(DBUS, DBUS_PATH, DBUS, "Hello", &[])?.text()?;
        }
        Ok(bus)
    }

    pub fn one(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        args: &[Value],
    ) -> Result<Value> {
        let reply = self.call(dest, path, iface, member, args)?;
        let mut reader = reply.reader();
        let mut values = reader.decode(&reply.signature)?;
        if !reader.done() || values.len() != 1 {
            return Err(malformed());
        }
        Ok(values.pop().unwrap())
    }
    pub fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        args: &[Value],
    ) -> Result<Reply> {
        self.serial = self.serial.checked_add(1).ok_or_else(malformed)?;
        let end = self.deadline.min(Instant::now() + CALL_TIMEOUT);
        let mut frame = vec![b'l', 1, 0, 1, 0, 0, 0, 0];
        frame.extend(self.serial.to_le_bytes());
        frame.extend([0; 4]);
        let mut header = |field, kind, text: &str| -> Result<()> {
            wire::pad(&mut frame, 8);
            frame.extend([field, 1, kind, 0]);
            match kind {
                b'g' => wire::encode(&mut frame, &Value::Sig(text.into())),
                b'o' => wire::encode(&mut frame, &Value::Path(text.into())),
                _ => wire::encode(&mut frame, &Value::Str(text.into())),
            }
        };
        header(1, b'o', path)?;
        header(2, b's', iface)?;
        header(3, b's', member)?;
        if !dest.is_empty() {
            header(6, b's', dest)?;
        }
        if !args.is_empty() {
            header(8, b'g', &wire::signature(args))?;
        }
        let hlen = (frame.len() - 16) as u32;
        frame[12..16].copy_from_slice(&hlen.to_le_bytes());
        wire::pad(&mut frame, 8);
        let start = frame.len();
        for arg in args {
            wire::encode(&mut frame, arg)?;
        }
        let len = (frame.len() - start) as u32;
        frame[4..8].copy_from_slice(&len.to_le_bytes());
        send(&self.stream, &frame, end)?;
        loop {
            let mut fixed = [0; 16];
            read(&self.stream, &mut fixed, end)?;
            let le = match fixed[0] {
                b'l' => true,
                b'B' => false,
                _ => return Err(malformed()),
            };
            let word = |s: &[u8]| {
                let a = s.try_into().unwrap();
                (if le {
                    u32::from_le_bytes(a)
                } else {
                    u32::from_be_bytes(a)
                }) as usize
            };
            let hlen = word(&fixed[12..16]);
            let blen = word(&fixed[4..8]);
            if fixed[3] != 1 || hlen > 1 << 20 || blen > FRAME_LIMIT {
                return Err(malformed());
            }
            let mut body = vec![0; hlen.next_multiple_of(8) + blen];
            read(&self.stream, &mut body, end)?;
            if !matches!(fixed[1], 2 | 3) {
                continue;
            }
            let mut r = Reader::new(&body[..hlen], 0, le);
            let (mut reply, mut sig, mut error, mut sender) =
                (0, String::new(), String::new(), String::new());
            while r.pos < hlen {
                let fields = r.decode("(yv)")?;
                let [Value::Struct(pair)] = fields.as_slice() else {
                    return Err(malformed());
                };
                let [Value::Byte(code), Value::Variant(v)] = pair.as_slice() else {
                    return Err(malformed());
                };
                match (code, v.as_ref()) {
                    (5, Value::U32(s)) => reply = *s,
                    (8, Value::Sig(s)) => sig = s.clone(),
                    (4, Value::Str(s)) => error = s.clone(),
                    (7, Value::Str(s)) => sender = s.clone(),
                    _ => {}
                }
            }
            if reply != self.serial
                || ((dest.starts_with(':') || dest == DBUS)
                    && sender != dest
                    && !(fixed[1] == 3 && sender == DBUS))
            {
                continue;
            }
            let reply = Reply {
                signature: sig,
                frame: body,
                start: hlen.next_multiple_of(8),
                little_endian: le,
            };
            if fixed[1] == 3 {
                let mut r = reply.reader();
                let values = r.decode(&reply.signature)?;
                if !r.done() {
                    return Err(malformed());
                }
                let msg = values.first().and_then(|v| v.text().ok()).unwrap_or("");
                let kind = match error.strip_prefix("org.freedesktop.DBus.Error.") {
                    Some(
                        "UnknownMethod" | "UnknownProperty" | "UnknownInterface" | "NotSupported",
                    ) => ErrorKind::Unsupported,
                    Some("UnknownObject" | "NameHasNoOwner" | "ServiceUnknown") => {
                        ErrorKind::NotFound
                    }
                    Some("AccessDenied" | "AuthFailed") => ErrorKind::PermissionDenied,
                    Some("NoReply" | "Timeout" | "TimedOut") => ErrorKind::TimedOut,
                    _ => ErrorKind::Other,
                };
                return Err(io::Error::new(kind, format!("{error}: {msg}")));
            }
            return Ok(reply);
        }
    }
}
