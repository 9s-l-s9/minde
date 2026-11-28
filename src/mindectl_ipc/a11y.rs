// SPDX-License-Identifier: GPL-3.0-or-later

//! `mindectl a11y`: thin client of the `minde-a11y --serve` helper daemon.
//!
//! Wire format (all lengths are decimal byte counts):
//!
//! ```text
//! request: MINDE-A11Y-V1 <ARGV_LEN> <STDIN_LEN> <BUS_LEN>\n
//!          <AT_SPI_BUS_ADDRESS> <argv joined by NUL> <stdin>
//! reply:   MINDE-A11Y-V1 <EXIT_CODE> <STDOUT_LEN> <STDERR_LEN>\n
//!          <stdout> <stderr>
//! ```
//!
//! Without a usable daemon the helper script runs directly. Once a complete
//! request was sent, a mutating operation is never re-executed.

use super::fallback;
use super::output::Output;
use super::paths;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const OPERATIONS: [&[u8]; 9] = [
    b"tree",
    b"find",
    b"inspect",
    b"focus",
    b"invoke",
    b"click",
    b"set-text",
    b"select",
    b"batch",
];
const READ_ONLY: [&[u8]; 3] = [b"tree", b"find", b"inspect"];
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
const MAX_HEADER: usize = 128;
const PREFIX: &[u8] = b"MINDE-A11Y-";
const VERSION: &[u8] = b"MINDE-A11Y-V1 ";
const CONNECT_WAIT: Duration = Duration::from_millis(1000);
const USAGE: &str = "usage: mindectl a11y OPERATION WINDOW-ID [OPTIONS]\n";

/// How the daemon exchange ended.
enum Attempt {
    Done(i32),
    /// Nothing was performed (or the operation is read-only): run directly.
    /// Carries stdin already consumed for `batch`.
    Direct(Option<Vec<u8>>),
    /// The complete request left and the answer is unknown.
    Lost,
}

fn usage_error(arguments: &[OsString], out: &mut Output) -> i32 {
    if fallback::available() {
        let mut forwarded = vec![OsString::from("a11y")];
        forwarded.extend_from_slice(arguments);
        return fallback::delegate(&forwarded, out);
    }
    out.stderr.extend_from_slice(USAGE.as_bytes());
    2
}

/// ARGUMENTS follow the word `a11y`.
pub fn run(arguments: &[OsString], out: &mut Output) -> i32 {
    let help = arguments
        .first()
        .is_some_and(|first| first == "-h" || first == "--help");
    if help || arguments.len() < 2 {
        return usage_error(arguments, out);
    }
    let operation = arguments[0].as_bytes();
    if !OPERATIONS.contains(&operation) {
        return usage_error(arguments, out);
    }
    let window = arguments[1].as_bytes();
    if window.is_empty() || !window.iter().all(u8::is_ascii_digit) {
        out.stderr
            .extend_from_slice(b"mindectl: expected a numeric window ID\n");
        return 2;
    }
    let mut argv: Vec<OsString> = vec![
        arguments[0].clone(),
        "--window".into(),
        arguments[1].clone(),
        "--ipc-socket".into(),
        paths::ipc_socket().into_os_string(),
    ];
    argv.extend_from_slice(&arguments[2..]);

    let mut stdin = None;
    if std::env::var_os("MINDE_A11Y_DAEMON").is_none_or(|value| value != "0") {
        match through_daemon(&argv, operation, out) {
            Attempt::Done(code) => return code,
            Attempt::Lost => {
                out.stderr.extend_from_slice(
                    b"mindectl: a11y helper connection lost; the operation may have been performed\n",
                );
                return 3;
            }
            Attempt::Direct(consumed) => stdin = consumed,
        }
    }
    let helper = helper_path("MINDE_A11Y_HELPER", "minde-a11y");
    run_helper(helper, "minde-a11y", &argv, stdin, out)
}

/// A helper script: the override variable, next to this executable, or
/// `scripts/` in a checkout.
fn helper_path(variable: &str, name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
        return Some(path.into());
    }
    let exe = std::env::current_exe().ok()?;
    let directory = exe.parent()?;
    let sibling = directory.join(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    let in_target = directory
        .file_name()
        .is_some_and(|name| name == "debug" || name == "release");
    let script = directory.join("../../scripts").join(name);
    (in_target && script.is_file()).then_some(script)
}

/// `mindectl browser OPERATION WINDOW-ID …` when no Guile client can route
/// it: the adjacent `minde-browser` gets the window the way `minde-a11y`
/// does. ARGUMENTS follow the word `browser`. Returns `None` when there is
/// no helper or the arguments do not have that shape.
pub fn run_browser(arguments: &[OsString], out: &mut Output) -> Option<i32> {
    let [operation, window, rest @ ..] = arguments else {
        return None;
    };
    let digits = window.as_bytes();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let helper = helper_path("MINDE_BROWSER_HELPER", "minde-browser")?;
    let mut argv: Vec<OsString> = vec![
        operation.clone(),
        "--window".into(),
        window.clone(),
        "--ipc-socket".into(),
        paths::ipc_socket().into_os_string(),
    ];
    argv.extend_from_slice(rest);
    Some(run_helper(Some(helper), "minde-browser", &argv, None, out))
}

fn run_helper(
    helper: Option<PathBuf>,
    name: &str,
    argv: &[OsString],
    stdin: Option<Vec<u8>>,
    out: &mut Output,
) -> i32 {
    let Some(helper) = helper else {
        let text = format!("mindectl: cannot find {name}\n");
        out.stderr.extend_from_slice(text.as_bytes());
        return 1;
    };
    let mut command = Command::new(&helper);
    command.args(argv);
    if !out.is_captured() && stdin.is_none() {
        let _ = out.flush();
        let error = command.exec();
        let text = format!("mindectl: cannot run {}: {error}\n", helper.display());
        out.stderr.extend_from_slice(text.as_bytes());
        return 1;
    }
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let text = format!("mindectl: cannot run {}: {error}\n", helper.display());
            out.stderr.extend_from_slice(text.as_bytes());
            return 1;
        }
    };
    // Feed stdin from a thread so a full pipe in either direction cannot deadlock.
    let feeder = child.stdin.take().zip(stdin).map(|(mut pipe, data)| {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        })
    });
    let result = child.wait_with_output();
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    match result {
        Ok(result) => {
            out.stdout.extend_from_slice(&result.stdout);
            out.stderr.extend_from_slice(&result.stderr);
            fallback::status_code(result.status)
        }
        Err(error) => {
            let text = format!("mindectl: {}: {error}\n", helper.display());
            out.stderr.extend_from_slice(text.as_bytes());
            1
        }
    }
}

/// A unix connect that cannot hang on a full accept queue.
fn connect_bounded(path: &std::path::Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un is plain data; all-zero is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: plain socket(2) call.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: FD is a fresh socket owned by nobody else; the stream closes it.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let deadline = Instant::now() + CONNECT_WAIT;
    loop {
        // SAFETY: ADDRESS is a valid sockaddr_un and the length is its size.
        let status = unsafe {
            libc::connect(
                fd,
                std::ptr::from_ref(&address).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if status == 0 {
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            // A full accept queue reports EAGAIN on AF_UNIX.
            io::ErrorKind::WouldBlock if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            io::ErrorKind::WouldBlock => return Err(io::ErrorKind::TimedOut.into()),
            _ => return Err(error),
        }
    }
}

fn read_stdin() -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PAYLOAD as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > MAX_PAYLOAD {
        return Err(io::Error::other("stdin exceeds 64 MiB"));
    }
    Ok(data)
}

fn through_daemon(argv: &[OsString], operation: &[u8], out: &mut Output) -> Attempt {
    let directory = paths::runtime_dir().join("minde");
    if !paths::is_private_directory(&directory) {
        return Attempt::Direct(None);
    }
    let Ok(mut stream) = connect_bounded(&paths::a11y_socket()) else {
        return Attempt::Direct(None);
    };
    let mut stdin = Vec::new();
    if operation == b"batch" && !out.is_captured() {
        match read_stdin() {
            Ok(data) => stdin = data,
            Err(error) => {
                let text = format!("mindectl: cannot read stdin: {error}\n");
                out.stderr.extend_from_slice(text.as_bytes());
                return Attempt::Done(2);
            }
        }
    }
    let consumed = || (operation == b"batch" && !out.is_captured()).then(|| stdin.clone());
    let joined = argv
        .iter()
        .map(|argument| argument.as_bytes())
        .collect::<Vec<_>>()
        .join(&0u8);
    let bus = std::env::var_os("AT_SPI_BUS_ADDRESS").unwrap_or_default();
    let mut request = format!(
        "MINDE-A11Y-V1 {} {} {}\n",
        joined.len(),
        stdin.len(),
        bus.len()
    )
    .into_bytes();
    request.extend_from_slice(bus.as_bytes());
    request.extend_from_slice(&joined);
    request.extend_from_slice(&stdin);
    if stream.write_all(&request).is_err() {
        return Attempt::Direct(consumed());
    }
    // Past this point the daemon may have acted.
    let fallback_or_lost = |direct: bool| {
        if direct && READ_ONLY.contains(&operation) {
            Attempt::Direct(consumed())
        } else {
            Attempt::Lost
        }
    };
    let Some(header) = read_header(&mut stream) else {
        return fallback_or_lost(true);
    };
    if header.starts_with(PREFIX) && !header.starts_with(VERSION) {
        return Attempt::Direct(consumed());
    }
    let Some((code, stdout_len, stderr_len)) = parse_header(&header) else {
        return fallback_or_lost(true);
    };
    let mut body = vec![0u8; stdout_len + stderr_len];
    if stream.read_exact(&mut body).is_err() {
        return fallback_or_lost(true);
    }
    out.stdout.extend_from_slice(&body[..stdout_len]);
    out.stderr.extend_from_slice(&body[stdout_len..]);
    Attempt::Done(code)
}

/// The first line without its newline; None when it is missing or too long.
/// Reads byte by byte so no body byte is consumed by accident.
fn read_header(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() <= MAX_HEADER {
        match stream.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => return Some(line),
            Ok(1) => line.push(byte[0]),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    // A short line that already names another protocol version is still a clean mismatch.
    (line.starts_with(PREFIX) && !line.starts_with(VERSION) && line.len() <= MAX_HEADER)
        .then_some(line)
}

fn number(text: &[u8]) -> Option<usize> {
    if text.is_empty() || text.len() > 10 || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// `MINDE-A11Y-V1 EXIT STDOUT STDERR`, single spaces, decimal digits only.
fn parse_header(line: &[u8]) -> Option<(i32, usize, usize)> {
    let rest = line.strip_prefix(VERSION)?;
    let mut fields = rest.split(|byte| *byte == b' ');
    let code = number(fields.next()?)?;
    let stdout_len = number(fields.next()?)?;
    let stderr_len = number(fields.next()?)?;
    if fields.next().is_some() || code > 255 {
        return None;
    }
    if stdout_len > MAX_PAYLOAD || stderr_len > MAX_PAYLOAD {
        return None;
    }
    Some((i32::try_from(code).ok()?, stdout_len, stderr_len))
}
