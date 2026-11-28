// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Failure, Result, TIMEOUT};
use crate::paths;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const DENIED: &[&str] = &[
    "bitwarden",
    "keepass",
    "1password",
    "onepassword",
    "lastpass",
    "protonpass",
    "enpass",
    "dashlane",
    "nordpass",
    "passwordsafe",
    "seahorse",
    "kwallet",
];
pub fn inferred(app: &str) -> Option<&'static str> {
    let app = app.to_lowercase();
    if ["zen", "firefox", "librewolf", "waterfox", "floorp"]
        .iter()
        .any(|s| app.contains(s))
    {
        Some("marionette")
    } else if ["chrom", "brave", "vivaldi", "electron", "edge"]
        .iter()
        .any(|s| app.contains(s))
    {
        Some("cdp")
    } else {
        None
    }
}
pub fn broker_directory(create: bool) -> Result<PathBuf> {
    let base = paths::runtime_dir();
    let dir = base.join("minde");
    for path in [&base, &dir] {
        if create
            && let Err(e) = fs::DirBuilder::new().mode(0o700).create(path)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        if !paths::is_private_directory(path) {
            return Err(Failure::browser(
                "runtime directory must be private and owned by the calling user",
            ));
        }
    }
    Ok(dir)
}
fn flag<'a>(args: &'a [OsString], names: &[&str]) -> Option<&'a OsStr> {
    for (i, arg) in args.iter().enumerate() {
        let b = arg.as_bytes();
        let end = b.iter().position(|c| *c == b'=').unwrap_or(b.len());
        if names.iter().any(|n| n.as_bytes() == &b[..end]) {
            return if end < b.len() {
                Some(OsStr::from_bytes(&b[end + 1..]))
            } else {
                args.get(i + 1).map(OsString::as_os_str)
            };
        }
    }
    None
}
fn port_file(profile: Option<&OsStr>, name: &str, process: &Path) -> Result<Vec<String>> {
    let profile = profile.filter(|s| !s.is_empty()).ok_or_else(|| {
        Failure::new(
            "debug-unavailable",
            format!("An explicit profile is required to read {name}"),
        )
    })?;
    let unavailable = |_| Failure::new("debug-unavailable", format!("Cannot read {name}"));
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(process.join("cwd").join(profile).join(name))
        .map_err(unavailable)?;
    let m = f.metadata().map_err(unavailable)?;
    if !m.is_file() || m.uid() != paths::effective_uid() || m.mode() & 0o022 != 0 {
        return Err(Failure::new(
            "unsafe-endpoint",
            format!("Invalid owner or type for {name}"),
        ));
    }
    let mut data = vec![];
    f.take(4097).read_to_end(&mut data).map_err(unavailable)?;
    if data.len() > 4096 {
        return Err(Failure::new("unsafe-endpoint", format!("Invalid {name}")));
    }
    if !data.is_ascii() {
        return Err(Failure::new(
            "debug-unavailable",
            format!("Cannot read {name}"),
        ));
    }
    Ok(String::from_utf8(data)
        .unwrap()
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(String::from)
        .collect())
}
fn port(s: &str) -> Result<u16> {
    let n = s
        .trim()
        .parse::<i64>()
        .map_err(|_| Failure::browser(format!("invalid literal for int() with base 10: '{s}'")))?;
    u16::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Failure::new("debug-unavailable", "Invalid debugging port"))
}
pub fn browser_path(s: &str) -> Result<String> {
    if s.strip_prefix("/devtools/browser/").is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        Ok(s.into())
    } else {
        Err(Failure::new(
            "unsafe-endpoint",
            "Invalid browser WebSocket path",
        ))
    }
}
pub fn listener_host(pid: u32, port: u16) -> Result<IpAddr> {
    let mut links = HashSet::new();
    for fd in fs::read_dir(format!("/proc/{pid}/fd"))? {
        match fs::read_link(fd?.path()) {
            Ok(link) => {
                links.insert(link);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    for (table, ip) in [
        ("tcp", IpAddr::V4(Ipv4Addr::LOCALHOST)),
        ("tcp6", IpAddr::V6(Ipv6Addr::LOCALHOST)),
    ] {
        let octets = match ip {
            IpAddr::V4(ip) => ip.octets().to_vec(),
            IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        let lo: String = octets
            .chunks_exact(4)
            .map(|w| format!("{:08X}", u32::from_ne_bytes(w.try_into().unwrap())))
            .collect();
        let table = match fs::read_to_string(format!("/proc/net/{table}")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let mut found = false;
        let mut owned = true;
        for line in table.lines().skip(1) {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if fields.get(3) != Some(&"0A") {
                continue;
            }
            let Some((addr, num)) = fields[1].split_once(':') else {
                continue;
            };
            if u16::from_str_radix(num, 16) != Ok(port) {
                continue;
            }
            if addr.bytes().all(|b| b == b'0') {
                return Err(Failure::new(
                    "unsafe-endpoint",
                    "Debugger listens on a wildcard address",
                ));
            }
            if addr == lo {
                found = true;
                owned &= fields.get(9).is_some_and(|inode| {
                    links.contains(&PathBuf::from(format!("socket:[{inode}]")))
                })
            }
        }
        if found && owned {
            return Ok(ip);
        }
    }
    Err(Failure::new(
        "unowned-endpoint",
        "No loopback listener for this port belongs to the window PID",
    ))
}

#[derive(Clone, Debug)]
pub enum Endpoint {
    Pipe {
        pid: u32,
        path: PathBuf,
    },
    Tcp {
        pid: u32,
        addr: SocketAddr,
        path: Option<String>,
        gecko: bool,
    },
}
impl Endpoint {
    pub fn protocol(&self) -> &'static str {
        if matches!(self, Self::Tcp { gecko: true, .. }) {
            "marionette"
        } else {
            "cdp"
        }
    }
    pub fn tcp(&self) -> Result<TcpStream> {
        let Self::Tcp { pid, addr, .. } = self else {
            return Err(Failure::browser("Expected TCP endpoint"));
        };
        let sock = TcpStream::connect_timeout(addr, TIMEOUT)?;
        sock.set_read_timeout(Some(TIMEOUT))?;
        sock.set_write_timeout(Some(TIMEOUT))?;
        if listener_host(*pid, addr.port())? != addr.ip() {
            return Err(Failure::new(
                "unowned-endpoint",
                "Debugger listener ownership changed",
            ));
        }
        sock.set_nodelay(true)?;
        Ok(sock)
    }
    pub fn unix(&self) -> Result<UnixStream> {
        let Self::Pipe { pid, path } = self else {
            return Err(Failure::browser("Expected pipe endpoint"));
        };
        let stream = crate::transport::connect_stream(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                Failure::new(
                    "unowned-endpoint",
                    "Broker did not launch the selected window PID",
                )
            } else {
                e.into()
            }
        })?;
        let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        let parent = status
            .lines()
            .find_map(|l| l.strip_prefix("PPid:"))
            .and_then(|s| s.trim().parse::<i32>().ok());
        if parent.is_none() || peer_pid(&stream) != parent {
            return Err(Failure::new(
                "unowned-endpoint",
                "Broker did not launch the selected window PID",
            ));
        }
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        Ok(stream)
    }
}
pub fn peer_pid(stream: &UnixStream) -> Option<i32> {
    let mut cred = libc::ucred {
        uid: 0,
        gid: 0,
        pid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the kernel writes at most len bytes into cred.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (rc == 0
        && len as usize == size_of::<libc::ucred>()
        && cred.uid == paths::effective_uid()
        && cred.pid > 0)
        .then_some(cred.pid)
}

pub fn discover(pid: u32, app: &str) -> Result<Endpoint> {
    let norm: String = app
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if DENIED.iter().any(|s| norm.contains(s)) {
        return Err(Failure::new(
            "denied-app",
            "Browser debugging is disabled for password managers",
        ));
    }
    let process = PathBuf::from(format!("/proc/{pid}"));
    if process
        .metadata()
        .map_err(|e| Failure::at_path(e, &process))?
        .uid()
        != paths::effective_uid()
    {
        return Err(Failure::new(
            "unsafe-endpoint",
            "Window PID belongs to a different user",
        ));
    }
    let cmdline = process.join("cmdline");
    let raw = fs::read(&cmdline).map_err(|e| Failure::at_path(e, &cmdline))?;
    let mut args: Vec<_> = raw
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| OsString::from_vec(s.to_vec()))
        .collect();
    if args.len() == 1 {
        args = args[0]
            .as_bytes()
            .split(u8::is_ascii_whitespace)
            .filter(|s| !s.is_empty())
            .map(|s| OsString::from_vec(s.to_vec()))
            .collect()
    }
    if let Some(i) = args.iter().position(|s| s == "--") {
        args.truncate(i)
    }
    if args.iter().any(|s| s.as_bytes().starts_with(b"--type=")) {
        return Err(Failure::new(
            "debug-unavailable",
            "Window PID is a browser subprocess",
        ));
    }
    if args.iter().any(|s| s == "--remote-debugging-pipe") {
        let path = broker_directory(false)?.join(format!("chromium-{pid}.sock"));
        let m = paths::entry_metadata(&path).map_err(|e| Failure::at_path(e, &path))?;
        if !m.file_type().is_socket()
            || m.uid() != paths::effective_uid()
            || m.mode() & 0o7777 != 0o600
        {
            return Err(Failure::new(
                "unsafe-endpoint",
                "Expected a private 0600 broker socket",
            ));
        }
        return Ok(Endpoint::Pipe { pid, path });
    }
    let gecko = args.iter().any(|s| {
        [b"-marionette".as_slice(), b"--marionette"]
            .iter()
            .any(|f| s.as_bytes().eq_ignore_ascii_case(f))
    });
    let (num, path) = if gecko {
        let lines = port_file(
            flag(&args, &["-profile", "--profile"]),
            "MarionetteActivePort",
            &process,
        )?;
        let [num] = lines.as_slice() else {
            return Err(Failure::new(
                "invalid-endpoint",
                "Invalid MarionetteActivePort",
            ));
        };
        (port(num)?, None)
    } else if let Some(v) = flag(&args, &["--remote-debugging-port"]) {
        let v = v.to_string_lossy();
        if v.trim().parse::<i64>() == Ok(0) {
            let lines = port_file(
                flag(&args, &["--user-data-dir"]),
                "DevToolsActivePort",
                &process,
            )?;
            let [num, path] = lines.as_slice() else {
                return Err(Failure::new(
                    "invalid-endpoint",
                    "Invalid DevToolsActivePort",
                ));
            };
            (port(num)?, Some(browser_path(path)?))
        } else {
            (port(&v)?, None)
        }
    } else {
        return Err(Failure::new(
            "debug-unavailable",
            "Window PID has no opted-in debugging endpoint",
        ));
    };
    Ok(Endpoint::Tcp {
        pid,
        addr: SocketAddr::new(listener_host(pid, num)?, num),
        gecko,
        path,
    })
}
