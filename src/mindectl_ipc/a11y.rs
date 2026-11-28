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
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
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
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
const MAX_HEADER: usize = 128;
const BUS_MISMATCH: &[u8] = b"MINDE-A11Y-BUS-MISMATCH\n";
const VERSION_MISMATCH: &[u8] = b"MINDE-A11Y-VERSION-MISMATCH\n";
const VERSION: &[u8] = b"MINDE-A11Y-V1 ";
const CONNECT_WAIT: Duration = Duration::from_secs(2);
const USAGE: &str = "usage: mindectl a11y OPERATION WINDOW-ID [OPTIONS]\n";

/// How the daemon exchange ended.
enum Attempt {
    Done(i32),
    /// Start the ordinary helper, which can warm up its own daemon.
    Cold(Option<Vec<u8>>),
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

    let helper = || helper_path("MINDE_A11Y_HELPER", "minde-a11y");
    // An explicit socket override is interpreted relative to the caller's
    // cwd. The helper normalizes it before forwarding to its detached daemon.
    if arguments[2..]
        .iter()
        .any(|a| a == "--ipc-socket" || a.as_bytes().starts_with(b"--ipc-socket="))
    {
        return run_helper(helper(), "minde-a11y", &argv, None, false, out);
    }
    let mut input = None;
    if ["MINDE_A11Y_DAEMON", "MINDE_A11Y_SNAPSHOT"]
        .iter()
        .all(|name| std::env::var_os(name).is_none_or(|value| value != "0"))
    {
        match through_daemon(&argv, operation, out) {
            Attempt::Done(code) => return code,
            Attempt::Lost => {
                out.stderr.extend_from_slice(
                    b"mindectl: a11y helper connection lost; the operation may have been performed\n",
                );
                return 3;
            }
            Attempt::Cold(stdin) => input = stdin,
            Attempt::Direct(stdin) => {
                return run_helper(helper(), "minde-a11y", &argv, stdin, true, out);
            }
        }
    }
    run_helper(helper(), "minde-a11y", &argv, input, false, out)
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
    Some(run_helper(
        Some(helper),
        "minde-browser",
        &argv,
        None,
        false,
        out,
    ))
}

fn run_helper(
    helper: Option<PathBuf>,
    name: &str,
    argv: &[OsString],
    stdin: Option<Vec<u8>>,
    one_shot: bool,
    out: &mut Output,
) -> i32 {
    let Some(helper) = helper else {
        let text = format!("mindectl: cannot find {name}\n");
        out.stderr.extend_from_slice(text.as_bytes());
        return 1;
    };
    let mut command = Command::new(&helper);
    command.args(argv);
    if one_shot {
        command.env("MINDE_A11Y_DAEMON", "0");
    }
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
    Ok(data)
}

/// Mirror the helper's 30 seconds of queueing plus 15 seconds per operation.
/// Only top-level array separators count. The helper validates JSON itself.
fn batch_read_timeout(input: &[u8]) -> Duration {
    let input = input
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(input)
        .trim_ascii();
    let mut count = 1;
    if let Some(body) = input.strip_prefix(b"[").and_then(|s| s.strip_suffix(b"]")) {
        let mut depth = 0_usize;
        let mut quoted = false;
        let mut escaped = false;
        for &byte in body {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth = depth.saturating_sub(1),
                    b',' if depth == 0 => count += 1,
                    _ => {}
                }
            }
        }
    }
    Duration::from_secs(30 + 15 * count)
}

fn through_daemon(argv: &[OsString], operation: &[u8], out: &mut Output) -> Attempt {
    let Some(socket) = paths::private_a11y_socket() else {
        return Attempt::Cold(None);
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
    let joined = argv
        .iter()
        .map(|argument| argument.as_bytes())
        .collect::<Vec<_>>()
        .join(&0u8);
    let bus = std::env::var_os("AT_SPI_BUS_ADDRESS").unwrap_or_default();
    // The helper reports oversize requests before dispatch, including when
    // only the batch input fits but argv and the bus address would not.
    let size_error = if stdin.len() > MAX_PAYLOAD {
        Some(("invalid-batch", "batch input exceeds size limit"))
    } else if joined.len() + stdin.len() + bus.len() > MAX_PAYLOAD {
        Some(("invalid-request", "a11y message exceeds size limit"))
    } else {
        None
    };
    if let Some((code, message)) = size_error {
        let json =
            format!("{{\"ok\": false, \"error\": \"{code}\", \"message\": \"{message}\"}}\n");
        out.stdout.extend_from_slice(json.as_bytes());
        out.stderr
            .extend_from_slice(format!("mindectl: {message}\n").as_bytes());
        return Attempt::Done(1);
    }
    // json.loads also accepts UTF-16/32, whose ASCII syntax contains NULs.
    // Let Python decode and time those batches before anything is dispatched.
    if stdin.starts_with(b"\xff\xfe")
        || stdin.starts_with(b"\xfe\xff")
        || stdin.first() == Some(&0)
        || stdin.get(1) == Some(&0)
    {
        return Attempt::Cold(Some(stdin));
    }
    // Read the batch first: a slow stdin producer must not occupy the daemon
    // while it waits for the first request header.
    let Ok(mut stream) = connect_bounded(&socket) else {
        return Attempt::Cold((operation == b"batch").then_some(stdin));
    };
    let read_wait = batch_read_timeout(&stdin);
    if stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .is_err()
        || stream.set_read_timeout(Some(read_wait)).is_err()
    {
        return Attempt::Direct((operation == b"batch").then_some(stdin));
    }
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
    let consumed = (operation == b"batch" && !out.is_captured()).then_some(stdin);
    // Once writing starts, only the server's explicit pre-dispatch rejection
    // is enough to retry a mutation.
    let lost = || {
        if READ_ONLY.contains(&operation) {
            Attempt::Direct(None)
        } else {
            Attempt::Lost
        }
    };
    if stream.write_all(&request).is_err() || stream.shutdown(Shutdown::Write).is_err() {
        return lost();
    }
    let mut reader = BufReader::new(stream);
    let mut header = Vec::new();
    if (&mut reader)
        .take(MAX_HEADER as u64)
        .read_until(b'\n', &mut header)
        .is_err()
    {
        return lost();
    }
    if header == BUS_MISMATCH || header == VERSION_MISMATCH {
        return Attempt::Direct(consumed);
    }
    let Some((code, stdout_len, stderr_len)) = header.strip_suffix(b"\n").and_then(parse_header)
    else {
        return lost();
    };
    let mut body = vec![0u8; stdout_len + stderr_len];
    if reader.read_exact(&mut body).is_err() {
        return lost();
    }
    out.stdout.extend_from_slice(&body[..stdout_len]);
    out.stderr.extend_from_slice(&body[stdout_len..]);
    Attempt::Done(code)
}

fn number(text: &[u8]) -> Option<usize> {
    if text.is_empty() || text.len() > 9 || !text.iter().all(u8::is_ascii_digit) {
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
    if fields.next().is_some() {
        return None;
    }
    if code + stdout_len + stderr_len > MAX_PAYLOAD {
        return None;
    }
    // Python exits with this status; POSIX exposes its low eight bits.
    Some((i32::from(code as u8), stdout_len, stderr_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_fields_follow_the_helper_limits() {
        assert_eq!(parse_header(b"MINDE-A11Y-V1 257 3 4"), Some((1, 3, 4)));
        assert!(parse_header(b"MINDE-A11Y-V1 0 16777216 0").is_some());
        assert!(parse_header(b"MINDE-A11Y-V1 1 16777216 0").is_none());
        assert!(parse_header(b"MINDE-A11Y-V1 0 0000000000 0").is_none());
    }

    #[test]
    fn batch_deadlines_count_top_level_elements() {
        for (batch, seconds) in [
            (&b""[..], 45),
            (b"[]", 45),
            (b"{}", 45),
            (br#"[{"op":"set-text","value":"a,\"{[b"}]"#, 45),
            (br#" [[], "quoted,comma", {"nested":[4,5],"x":true}] "#, 75),
        ] {
            assert_eq!(batch_read_timeout(batch), Duration::from_secs(seconds));
        }
    }
}
