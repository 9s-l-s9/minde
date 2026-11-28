// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Failure, Result,
    json::{self, Json},
};
use std::io::BufRead;

pub enum Frame {
    Message(Json),
    Malformed { head: Vec<u8>, tail: Vec<u8> },
    Oversized { head: Vec<u8>, tail: Vec<u8> },
}
const PREVIEW: usize = 512;
pub fn read(r: &mut impl BufRead, limit: usize) -> Result<Frame> {
    let mut data = Vec::new();
    let mut previews = None;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Err(Failure::browser("CDP pipe closed"));
        }
        let end = buf.iter().position(|&b| b == 0);
        let n = end.unwrap_or(buf.len());
        let bytes = &buf[..n];
        if previews.is_none() && n > limit - data.len() {
            let head = data[..data.len().min(PREVIEW)].to_vec();
            let tail = data[data.len().saturating_sub(PREVIEW)..].to_vec();
            previews = Some((head, tail));
            data = Vec::new();
        }
        if let Some((head, tail)) = &mut previews {
            head.extend(&bytes[..n.min(PREVIEW - head.len())]);
            let suffix = &bytes[n.saturating_sub(PREVIEW)..];
            let drop = (tail.len() + suffix.len()).saturating_sub(PREVIEW);
            tail.drain(..drop);
            tail.extend(suffix);
        } else {
            data.extend(bytes)
        }
        r.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return match previews {
                Some((head, tail)) => Ok(Frame::Oversized { head, tail }),
                None => match json::parse(&data) {
                    Ok(msg) => Ok(Frame::Message(msg)),
                    Err(_) => Ok(Frame::Malformed {
                        head: data[..data.len().min(PREVIEW)].to_vec(),
                        tail: data[data.len().saturating_sub(PREVIEW)..].to_vec(),
                    }),
                },
            };
        }
    }
}
fn trim(s: &[u8]) -> &[u8] {
    s.trim_ascii_start()
}
fn after<'a>(s: &'a [u8], token: &[u8]) -> Option<&'a [u8]> {
    trim(s).strip_prefix(token).map(trim)
}
fn after_session(s: &[u8]) -> Option<&[u8]> {
    let s = after(after(after(s, b"\"sessionId\"")?, b":")?, b"\"")?;
    let close = s.iter().position(|b| *b == b'"')?;
    Some(trim(&s[close + 1..]))
}
fn id(s: &[u8]) -> Option<(usize, &[u8])> {
    let s = after(after(s, b"\"id\"")?, b":")?;
    let n = s.iter().take_while(|b| b.is_ascii_digit()).count();
    Some((
        std::str::from_utf8(&s[..n]).ok()?.parse().ok()?,
        trim(&s[n..]),
    ))
}
// Chromium places id around result/error, optionally with a flattened sessionId.
// Ignore oversized events and late replies. An unidentified reply wakes the
// single outstanding caller so it need not wait out the whole pipe deadline.
pub fn matches_reply(head: &[u8], tail: &[u8], seq: usize) -> bool {
    if let Some(start) = after(head, b"{") {
        let start = after_session(start)
            .and_then(|s| after(s, b","))
            .unwrap_or(start);
        if [b"\"method\"".as_slice(), b"\"params\""]
            .iter()
            .any(|k| after(start, k).and_then(|s| after(s, b":")).is_some())
        {
            return false;
        }
        if let Some((n, rest)) = id(start)
            && matches!(rest.first(), Some(b',' | b'}'))
        {
            return n == seq;
        }
    }
    for (i, b) in tail.iter().enumerate().rev() {
        if *b == b','
            && let Some((n, rest)) = id(&tail[i + 1..])
        {
            let rest = after(rest, b",").and_then(after_session).unwrap_or(rest);
            if rest.trim_ascii_end() == b"}" {
                return n == seq;
            }
        }
    }
    true
}
