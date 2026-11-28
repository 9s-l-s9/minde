// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, MAX_FRAME, Result, TIMEOUT, frames,
    json::{Json, obj},
    procfs, ws,
};
use crate::paths;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

const LARGE: &str = "CDP pipe message too large";

// A Chromium descendant may inherit fd 4. Let the broker stop the drain
// even when reaping the original browser did not close the last writer.
struct DrainReader {
    pipe: File,
    stop: File,
}
impl Read for DrainReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut fds = [self.pipe.as_raw_fd(), self.stop.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        loop {
            // SAFETY: both poll entries refer to live files for this call.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if fds[1].revents != 0 {
                return Ok(0);
            }
            return self.pipe.read(buf);
        }
    }
}

fn pipe() -> io::Result<(File, File)> {
    let mut fds = [-1; 2];
    // SAFETY: pipe2 writes two new descriptors, each adopted exactly once.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])))
    }
}
fn above_four(f: &File) -> io::Result<File> {
    // SAFETY: f is live and fcntl returns a fresh descriptor.
    unsafe {
        let fd = libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5);
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(File::from_raw_fd(fd))
        }
    }
}
pub fn nonblocking(f: &File) -> io::Result<()> {
    // SAFETY: f is a live descriptor. Preserve its other status flags.
    unsafe {
        let flags = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
pub struct Chromium(pub Child);
impl Drop for Chromium {
    fn drop(&mut self) {
        let pid = self.0.id() as libc::pid_t;
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            // SAFETY: this unreaped Child owns its PID.
            unsafe { libc::kill(pid, signal) };
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if !matches!(self.0.try_wait(), Ok(None)) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        // A task stuck in uninterruptible kernel I/O can outlive SIGKILL.
        // Reap it when it exits without holding the foreground broker open.
        thread::spawn(move || {
            loop {
                // SAFETY: null discards the status. waitpid only reaps this child.
                if unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } >= 0
                    || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        });
    }
}
pub fn launch(program: &OsStr, args: &[OsString]) -> Result<(Chromium, File, File)> {
    let (input, writer) = pipe()?;
    let (reader, output) = pipe()?;
    let input = above_four(&input)?;
    let output = above_four(&output)?;
    let mut cmd = Command::new(program);
    cmd.args(args).env_remove("MINDE_ENTRYPOINT");
    // SAFETY: only async-signal-safe dup2 and errno retrieval after fork.
    // Both sources are CLOEXEC and above both destinations.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(input.as_raw_fd(), 3) < 0 || libc::dup2(output.as_raw_fd(), 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = Chromium(cmd.spawn()?);
    nonblocking(&writer)?;
    Ok((child, writer, reader))
}
#[derive(Default)]
struct Pending {
    seq: usize,
    reply: Option<Json>,
    closed: bool,
    expired_attaches: BTreeSet<usize>,
}
#[derive(Default)]
pub struct Replies {
    pending: Mutex<Pending>,
    writing: Mutex<()>,
    ready: Condvar,
    poisoned: AtomicBool,
}
impl Replies {
    pub fn drain(&self, reader: impl Read, limit: usize, writer: &File) {
        let mut reader = BufReader::with_capacity(65536, reader);
        while let Ok(frame) = frames::read(&mut reader, limit) {
            let mut pending = self.pending.lock().unwrap();
            if let frames::Frame::Message(msg) = &frame
                && let Some(Json::Number(id)) = msg.get("id")
                && let Ok(id) = id.parse::<usize>()
                && pending.expired_attaches.remove(&id)
            {
                drop(pending);
                if let Some(session) = msg.get("result").and_then(|result| result.get("sessionId"))
                    && session.string().is_ok()
                {
                    let detach = obj!("id"=>0usize,"method"=>"Target.detachFromTarget","params"=>obj!("sessionId"=>session.clone()));
                    if self
                        .send(writer, &detach, Instant::now() + TIMEOUT)
                        .is_err()
                    {
                        self.poisoned.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                continue;
            }
            let seq = pending.seq;
            let msg = match frame {
                frames::Frame::Message(v) if v.get("id") == Some(&seq.into()) => v,
                frames::Frame::Malformed { head, tail }
                    if seq != 0
                        && pending.reply.is_none()
                        && frames::matches_reply(&head, &tail, seq) =>
                {
                    obj!("id"=>seq,"error"=>obj!("message"=>"Invalid CDP JSON frame"))
                }
                frames::Frame::Oversized { head, tail }
                    if seq != 0
                        && pending.reply.is_none()
                        && frames::matches_reply(&head, &tail, seq) =>
                {
                    obj!("id"=>seq,"error"=>obj!("message"=>LARGE))
                }
                _ => continue,
            };
            pending.reply = Some(msg);
            self.ready.notify_one()
        }
        self.pending.lock().unwrap().closed = true;
        self.ready.notify_all()
    }
    // Only the single active relay calls exchange. Its drain thread delivers
    // the matching reply while the next client waits in the listen backlog.
    pub fn exchange(&self, writer: &File, request: &Json, deadline: Instant) -> Result<Json> {
        if self.poisoned.load(Ordering::Relaxed) {
            return Err(Failure::browser("CDP command pipe is unusable"));
        }
        let id = request.field("id")?.clone();
        let seq = {
            let mut pending = self.pending.lock().unwrap();
            if pending.expired_attaches.len() >= 64
                && request.get("method") == Some(&"Target.attachToTarget".into())
            {
                return Err(Failure::browser("Too many unanswered attaches"));
            }
            if pending.closed {
                return Err(Failure::browser("Browser closed its pipe"));
            }
            pending.seq += 1;
            pending.reply = None;
            pending.seq
        };
        let mut msg = request.clone();
        msg.set("id", seq.into())?;
        self.send(writer, &msg, deadline)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (mut pending, timed) = self
            .ready
            .wait_timeout_while(self.pending.lock().unwrap(), remaining, |p| {
                p.reply.is_none() && !p.closed
            })
            .unwrap();
        if timed.timed_out() && pending.reply.is_none() {
            if request.get("method") == Some(&"Target.attachToTarget".into()) {
                pending.expired_attaches.insert(seq);
            }
            return Err(Failure::browser("CDP pipe timed out"));
        }
        let mut reply = pending
            .reply
            .take()
            .ok_or_else(|| Failure::browser("Browser closed its pipe"))?;
        reply.set("id", id)?;
        Ok(reply)
    }
    fn send(&self, mut writer: &File, msg: &Json, deadline: Instant) -> Result<()> {
        let _lock = self.writing.lock().unwrap();
        if self.poisoned.load(Ordering::Relaxed) {
            return Err(Failure::browser("CDP command pipe is unusable"));
        }
        let mut bytes = msg.compact().into_bytes();
        bytes.push(0);
        let mut sent = 0;
        while sent < bytes.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut poll = libc::pollfd {
                fd: writer.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: poll points at one initialized pollfd.
            let rc = unsafe {
                libc::poll(
                    &mut poll,
                    1,
                    remaining.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32,
                )
            };
            if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if rc == 0 || Instant::now() >= deadline {
                self.poisoned.store(sent != 0, Ordering::Relaxed);
                return Err(Failure::browser("CDP pipe write timed out"));
            }
            let n = if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                writer.write(&bytes[sent..])
            };
            match n {
                Ok(0) => {
                    self.poisoned.store(true, Ordering::Relaxed);
                    return Err(Failure::browser("Browser closed its pipe"));
                }
                Ok(n) => sent += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    self.poisoned.store(true, Ordering::Relaxed);
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }
}
pub fn relay(
    mut client: UnixStream,
    mut exchange: impl FnMut(&Json, Instant) -> Result<Json>,
) -> Result<()> {
    client.set_read_timeout(Some(TIMEOUT))?;
    client.set_write_timeout(Some(TIMEOUT))?;
    let mut sessions = BTreeSet::new();
    let mut reader = BufReader::new(client.try_clone()?);
    let result = (|| loop {
        let frames::Frame::Message(req) = frames::read(&mut reader, MAX_FRAME)? else {
            return Err(Failure::new("frame-limit", LARGE));
        };
        if !matches!(req.get("id"),Some(Json::Number(s)) if !s.contains(['.','e','E'])) {
            return Err(Failure::new("invalid-frame", "Invalid CDP request"));
        }
        let method = req.field("method")?.string()?;
        let reply = exchange(&req, Instant::now() + TIMEOUT)?;
        if let Some(result) = reply.get("result") {
            match method {
                "Target.attachToTarget" => {
                    sessions.insert(result.field("sessionId")?.string()?.to_owned());
                }
                "Target.detachFromTarget" => {
                    if let Some(Ok(id)) = req
                        .get("params")
                        .and_then(|p| p.get("sessionId"))
                        .map(Json::string)
                    {
                        sessions.remove(id);
                    }
                }
                _ => {}
            }
        }
        let mut bytes = reply.compact().into_bytes();
        bytes.push(0);
        client.write_all(&bytes)?;
    })();
    let deadline = Instant::now() + TIMEOUT;
    let count = sessions.len();
    for (i, s) in sessions.into_iter().enumerate() {
        let now = Instant::now();
        let end = now + deadline.saturating_duration_since(now) / (count - i) as u32;
        let _ = exchange(
            &obj!("id"=>0usize,"method"=>"Target.detachFromTarget","params"=>obj!("sessionId"=>s)),
            end,
        );
    }
    result
}
struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
struct TempProfile(PathBuf);
impl Drop for TempProfile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn temp_profile(dir: &Path) -> Result<TempProfile> {
    loop {
        let suffix: u64 = u64::from_ne_bytes(ws::random()?);
        let path = dir.join(format!("chromium-profile-{suffix:x}"));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(TempProfile(path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}
static TERMINATE: AtomicI32 = AtomicI32::new(0);
extern "C" fn terminate(signal: libc::c_int) {
    TERMINATE.store(signal, Ordering::Relaxed)
}
struct Signal(libc::c_int, libc::sigaction);
impl Signal {
    fn install(signal: libc::c_int) -> io::Result<Self> {
        // SAFETY: sigactions are initialized, handler only stores an atomic flag.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            action.sa_sigaction = terminate as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, &mut old) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(signal, old))
        }
    }
}
impl Drop for Signal {
    fn drop(&mut self) {
        unsafe { libc::sigaction(self.0, &self.1, std::ptr::null_mut()) };
    }
}
pub fn run(profile: Option<PathBuf>, extra: &[OsString]) -> Result<i32> {
    let dir = procfs::broker_directory(true)?;
    for arg in extra {
        let name = arg
            .as_bytes()
            .split(|c| *c == b'=')
            .next()
            .unwrap_or_default();
        let name = &name[name.iter().take_while(|b| **b == b'-').count()..];
        if name.starts_with(b"remote-debugging-") || name == b"user-data-dir" {
            return Err(Failure::new(
                "invalid-arguments",
                "The broker supplies its own debugging transport and profile",
            ));
        }
    }
    TERMINATE.store(0, Ordering::Relaxed);
    let _signals = [
        Signal::install(libc::SIGTERM)?,
        Signal::install(libc::SIGINT)?,
        Signal::install(libc::SIGHUP)?,
    ];
    let temp = if profile.is_none() {
        Some(temp_profile(&dir)?)
    } else {
        None
    };
    let profile = std::path::absolute(
        profile
            .as_deref()
            .or_else(|| temp.as_ref().map(|p| p.0.as_path()))
            .unwrap(),
    )?;
    let mut flag = OsString::from("--user-data-dir=");
    flag.push(profile);
    let mut argv = vec!["--remote-debugging-pipe".into(), flag];
    argv.extend_from_slice(extra);
    let (mut child, writer, reader) = launch(OsStr::new("chromium"), &argv)?;
    let path = dir.join(format!("chromium-{}.sock", child.0.id()));
    if paths::entry_metadata(&path)
        .is_ok_and(|m| m.file_type().is_socket() && m.uid() == paths::effective_uid())
    {
        fs::remove_file(&path)?
    }
    // Publish with restricted permissions from the instant of bind. This
    // runs in the broker process before either worker thread is started.
    let mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(&path);
    unsafe { libc::umask(mask) };
    let listener = listener?;
    let path = SocketPath(path);
    fs::set_permissions(&path.0, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let replies = Arc::new(Replies::default());
    let drain = replies.clone();
    let (stop, stop_writer) = pipe()?;
    let cleanup_writer = writer.try_clone()?;
    let worker = thread::spawn(move || {
        drain.drain(
            DrainReader { pipe: reader, stop },
            MAX_FRAME,
            &cleanup_writer,
        )
    });
    let mut relay_thread: Option<(UnixStream, thread::JoinHandle<()>)> = None;
    let writer = Arc::new(writer);
    let result = (|| loop {
        let signal = TERMINATE.load(Ordering::Relaxed);
        if signal != 0 {
            return Ok(128 + signal);
        }
        if let Some(status) = child.0.try_wait()? {
            return Ok(status
                .code()
                .unwrap_or_else(|| -status.signal().unwrap_or(1)));
        }
        if relay_thread.as_ref().is_some_and(|(_, h)| h.is_finished())
            && let Some((_, h)) = relay_thread.take()
        {
            let _ = h.join();
        }
        if relay_thread.is_none() {
            match listener.accept() {
                Ok((conn, _)) if procfs::peer_pid(&conn).is_some() => {
                    let control = conn.try_clone()?;
                    let replies = replies.clone();
                    let writer = writer.clone();
                    relay_thread = Some((
                        control,
                        thread::spawn(move || {
                            let _ = relay(conn, |req, end| replies.exchange(&writer, req, end));
                        }),
                    ))
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        thread::sleep(Duration::from_millis(10))
    })();
    drop(path);
    drop(stop_writer);
    drop(child);
    if let Some((conn, h)) = relay_thread {
        let _ = conn.shutdown(std::net::Shutdown::Both);
        let _ = h.join();
    }
    drop(writer);
    let _ = worker.join();
    result
}
