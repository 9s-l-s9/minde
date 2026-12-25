// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, MAX_FRAME, Result,
    json::{self, Json},
    procfs::{Endpoint, browser_path},
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}
pub(crate) fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i > chunk.len() {
                '='
            } else {
                DIGITS[((n >> (18 - i * 6)) & 63) as usize] as char
            })
        }
    }
    out
}
// RFC 6455's opening handshake hashes a 24-byte Base64 nonce and a fixed GUID.
pub fn accept(key: &str) -> String {
    let mut bytes = key.as_bytes().to_vec();
    bytes.extend(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let bits = (bytes.len() as u64) * 8;
    bytes.push(0x80);
    while bytes.len() % 64 != 56 {
        bytes.push(0)
    }
    bytes.extend(bits.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in bytes.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, part) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(part.try_into().unwrap())
        }
        for t in 16..80 {
            w[t] = (w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16]).rotate_left(1)
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (t, word) in w.iter().enumerate() {
            let (f, k) = match t {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (v, add) in h.iter_mut().zip([a, b, c, d, e]) {
            *v = v.wrapping_add(add)
        }
    }
    base64(&h.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>())
}
fn line(r: &mut impl BufRead, max: usize) -> Result<String> {
    let mut bytes = Vec::new();
    r.take((max + 1) as u64).read_until(b'\n', &mut bytes)?;
    if bytes.len() > max || bytes.last() != Some(&b'\n') {
        return Err(Failure::new("invalid-handshake", "Invalid HTTP header"));
    }
    String::from_utf8(bytes).map_err(|_| Failure::new("invalid-handshake", "Invalid HTTP header"))
}
fn headers(r: &mut impl BufRead) -> Result<(String, HashMap<String, String>)> {
    let status = line(r, 4096)?;
    let mut headers = HashMap::new();
    let mut remaining = 65536;
    loop {
        let l = line(r, remaining)?;
        remaining -= l.len();
        if l == "\r\n" || l == "\n" {
            break;
        }
        let (k, v) = l
            .split_once(':')
            .ok_or_else(|| Failure::new("invalid-handshake", "Invalid HTTP header"))?;
        headers
            .entry(k.to_ascii_lowercase())
            .or_insert_with(|| v.trim().to_owned());
    }
    Ok((status, headers))
}
fn version_path(endpoint: &Endpoint, addr: SocketAddr) -> Result<String> {
    let mut r = BufReader::new(endpoint.tcp()?);
    write!(
        r.get_mut(),
        "GET /json/version HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let (status, headers) = headers(&mut r)?;
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(Failure::new(
            "debug-unavailable",
            "Debugger refused /json/version",
        ));
    }
    let oversized = || Failure::new("invalid-endpoint", "Oversized version response");
    let mut body = vec![];
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let l = line(&mut r, 4096)?;
            let n = usize::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| Failure::browser("Invalid chunk size"))?;
            if n == 0 {
                break;
            }
            if n > 65536 - body.len() {
                return Err(oversized());
            }
            let i = body.len();
            body.resize(i + n, 0);
            r.read_exact(&mut body[i..])?;
            if line(&mut r, 2)? != "\r\n" {
                return Err(Failure::browser("Invalid chunk delimiter"));
            }
        }
    } else if let Some(len) = headers.get("content-length") {
        let n = len
            .parse::<usize>()
            .map_err(|_| Failure::browser("Invalid content length"))?;
        if n > 65536 {
            return Err(oversized());
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    } else {
        r.take(65537).read_to_end(&mut body)?;
        if body.len() > 65536 {
            return Err(oversized());
        }
    }
    let message = json::parse(&body)?;
    let url = message.field("webSocketDebuggerUrl")?.string()?;
    let foreign = || Failure::new("unsafe-endpoint", "Debugger advertised another endpoint");
    let (scheme, rest) = url.split_once("://").ok_or_else(foreign)?;
    let (host, path) = rest.split_once('/').ok_or_else(foreign)?;
    let (host, port) = host.rsplit_once(':').ok_or_else(foreign)?;
    let expected = match addr {
        SocketAddr::V4(a) => a.ip().to_string(),
        SocketAddr::V6(a) => format!("[{}]", a.ip()),
    };
    if !scheme.eq_ignore_ascii_case("ws")
        || port.parse::<u16>() != Ok(addr.port())
        || !(host.eq_ignore_ascii_case("localhost") || host == expected)
        || path.contains(['?', '#'])
    {
        return Err(foreign());
    }
    browser_path(&format!("/{path}"))
}
pub struct WebSocket {
    io: BufReader<TcpStream>,
    writer: TcpStream,
}
impl WebSocket {
    pub fn open(endpoint: &Endpoint) -> Result<Self> {
        let Endpoint::Tcp { addr, path, .. } = endpoint else {
            return Err(Failure::browser("Expected TCP endpoint"));
        };
        let path = match path {
            Some(s) => s.clone(),
            None => version_path(endpoint, *addr)?,
        };
        let mut io = BufReader::new(endpoint.tcp()?);
        let key = base64(&random::<16>()?);
        write!(
            io.get_mut(),
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )?;
        let (status, h) = headers(&mut io)?;
        if !status
            .split_ascii_whitespace()
            .take(2)
            .eq(["HTTP/1.1", "101"])
            || h.get("sec-websocket-accept") != Some(&accept(&key))
            || !h
                .get("upgrade")
                .is_some_and(|s| s.eq_ignore_ascii_case("websocket"))
            || !h.get("connection").is_some_and(|s| {
                s.split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            })
        {
            return Err(Failure::new(
                "invalid-handshake",
                "Debugger refused the WebSocket upgrade",
            ));
        }
        let writer = io.get_ref().try_clone()?;
        Ok(Self { io, writer })
    }
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        send(&mut self.writer, 1, data)
    }
    pub fn receive(&mut self) -> Result<Json> {
        receive(&mut self.io, &mut self.writer, MAX_FRAME)
    }
}
fn send(w: &mut impl Write, opcode: u8, data: &[u8]) -> Result<()> {
    let len = data.len();
    if len > if opcode >= 8 { 125 } else { MAX_FRAME } {
        return Err(Failure::new("frame-limit", "WebSocket message too large"));
    }
    let mut frame = Vec::with_capacity(14 + len);
    frame.push(0x80 | opcode);
    match len {
        0..=125 => frame.push(0x80 | len as u8),
        126..=65535 => {
            frame.push(0xfe);
            frame.extend((len as u16).to_be_bytes())
        }
        _ => {
            frame.push(0xff);
            frame.extend((len as u64).to_be_bytes())
        }
    }
    let mask = random::<4>()?;
    frame.extend(mask);
    frame.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    w.write_all(&frame)?;
    Ok(())
}
pub fn receive(r: &mut impl Read, w: &mut impl Write, limit: usize) -> Result<Json> {
    let mut message = Vec::new();
    let mut started = false;
    loop {
        let mut header = [0; 2];
        r.read_exact(&mut header)?;
        let [first, second] = header;
        let opcode = first & 15;
        let fin = first & 128 != 0;
        if first & 0x70 != 0 || second & 128 != 0 {
            return Err(Failure::new("invalid-frame", "Unexpected WebSocket flags"));
        }
        let bad_len = || Failure::new("invalid-frame", "Noncanonical WebSocket payload length");
        let n = match second {
            126 => {
                let mut b = [0; 2];
                r.read_exact(&mut b)?;
                let n = u16::from_be_bytes(b);
                if n < 126 {
                    return Err(bad_len());
                }
                u64::from(n)
            }
            127 => {
                let mut b = [0; 8];
                r.read_exact(&mut b)?;
                let n = u64::from_be_bytes(b);
                if !(65536..1 << 63).contains(&n) {
                    return Err(bad_len());
                }
                n
            }
            n => u64::from(n),
        };
        if opcode >= 8 {
            if !fin || n > 125 {
                return Err(Failure::new(
                    "invalid-frame",
                    "Invalid WebSocket control frame",
                ));
            }
            let mut payload = [0; 125];
            let bytes = &mut payload[..n as usize];
            r.read_exact(bytes)?;
            match opcode {
                8 => return Err(Failure::browser("Debugger closed the WebSocket")),
                9 => send(w, 10, bytes)?,
                10 => {}
                _ => return Err(Failure::new("invalid-frame", "Unexpected WebSocket opcode")),
            }
            continue;
        }
        if n > (limit - message.len()) as u64 {
            return Err(Failure::new("frame-limit", "WebSocket message too large"));
        }
        if opcode != if started { 0 } else { 1 } {
            return Err(Failure::new("invalid-frame", "Unexpected WebSocket opcode"));
        }
        let start = message.len();
        message.resize(start + n as usize, 0);
        r.read_exact(&mut message[start..])?;
        if fin {
            return json::parse(&message);
        }
        started = true;
    }
}
