// SPDX-License-Identifier: GPL-3.0-or-later
//! JSON on the browser protocols. Keep arbitrary precision integers and
//! insertion order for the externally visible envelopes.
use super::{Failure, Result};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt;

/// JavaScript strings can contain lone UTF-16 surrogates (RFC 8259 §8.2).
/// Keep those code units losslessly, including in object keys. Ordinary
/// Unicode text uses Rust strings throughout the browser clients.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Text {
    Unicode(String),
    Units(Vec<u16>),
}
impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Self::Unicode(s.into())
    }
}
impl From<String> for Text {
    fn from(s: String) -> Self {
        Self::Unicode(s)
    }
}
impl Text {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Unicode(s) => Some(s),
            Self::Units(_) => None,
        }
    }
    fn push_str(&mut self, s: &str) {
        match self {
            Self::Unicode(out) => out.push_str(s),
            Self::Units(out) => out.extend(s.encode_utf16()),
        }
    }
    fn push_unit(&mut self, unit: u16) {
        match self {
            Self::Units(v) => v.push(unit),
            Self::Unicode(s) => {
                if let Some(c) = char::from_u32(unit.into()) {
                    s.push(c)
                } else {
                    let mut units: Vec<_> = s.encode_utf16().collect();
                    units.push(unit);
                    *self = Self::Units(units)
                }
            }
        }
    }
    fn normalize(self) -> Self {
        if let Self::Units(units) = self {
            match String::from_utf16(&units) {
                Ok(s) => Self::Unicode(s),
                Err(_) => Self::Units(units),
            }
        } else {
            self
        }
    }
    pub fn wrapped(self, prefix: &str, suffix: &str) -> Self {
        match self {
            Self::Unicode(s) => Self::Unicode(format!("{prefix}{s}{suffix}")),
            Self::Units(s) => Self::Units(
                prefix
                    .encode_utf16()
                    .chain(s)
                    .chain(suffix.encode_utf16())
                    .collect(),
            ),
        }
    }
    fn quote(&self, out: &mut String) {
        out.push('"');
        match self {
            Self::Unicode(s) => s.chars().for_each(|c| escape(c, out)),
            Self::Units(units) => {
                for c in char::decode_utf16(units.iter().copied()) {
                    match c {
                        Ok(c) => escape(c, out),
                        Err(e) => {
                            let _ = write!(out, "\\u{:04x}", e.unpaired_surrogate());
                        }
                    }
                }
            }
        }
        out.push('"');
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(Text),
    Array(Vec<Json>),
    Object(Vec<(Text, Json)>),
}

macro_rules! obj {
    ($($key:literal => $value:expr),* $(,)?) => {
        Json::Object(vec![$(($key.into(), Json::from($value))),*])
    };
}
pub(crate) use obj;

impl From<&str> for Json {
    fn from(v: &str) -> Self {
        Self::String(v.into())
    }
}
impl From<String> for Json {
    fn from(v: String) -> Self {
        Self::String(v.into())
    }
}
impl From<&OsStr> for Json {
    fn from(v: &OsStr) -> Self {
        if let Some(s) = v.to_str() {
            return s.into();
        }
        let mut units = Vec::new();
        for chunk in v.as_bytes().utf8_chunks() {
            units.extend(chunk.valid().encode_utf16());
            // Match Python's Unix filesystem decoder (surrogateescape).
            units.extend(chunk.invalid().iter().map(|&b| 0xdc00 + u16::from(b)));
        }
        Self::String(Text::Units(units))
    }
}
impl From<bool> for Json {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}
impl From<usize> for Json {
    fn from(v: usize) -> Self {
        Self::Number(v.to_string())
    }
}
impl From<Vec<Json>> for Json {
    fn from(v: Vec<Json>) -> Self {
        Self::Array(v)
    }
}
impl Json {
    pub fn get(&self, k: &str) -> Option<&Json> {
        if let Self::Object(fields) = self {
            fields
                .iter()
                .find(|(n, _)| n.as_str() == Some(k))
                .map(|(_, v)| v)
        } else {
            None
        }
    }
    pub fn field(&self, k: &str) -> Result<&Json> {
        self.get(k)
            .ok_or_else(|| Failure::browser(format!("Missing field {k}")))
    }
    pub fn set(&mut self, k: &str, v: Json) -> Result<()> {
        let Self::Object(fields) = self else {
            return Err(invalid());
        };
        if let Some((_, value)) = fields.iter_mut().find(|(n, _)| n.as_str() == Some(k)) {
            *value = v
        } else {
            fields.push((k.into(), v))
        }
        Ok(())
    }
    pub fn string(&self) -> Result<&str> {
        if let Self::String(v) = self {
            v.as_str().ok_or_else(invalid)
        } else {
            Err(invalid())
        }
    }
    pub fn array(&self) -> Result<&[Json]> {
        if let Self::Array(v) = self {
            Ok(v)
        } else {
            Err(invalid())
        }
    }
    pub fn compact(&self) -> String {
        let mut s = String::new();
        self.emit(&mut s, false);
        s
    }
    pub fn output(&self) -> String {
        let mut s = String::new();
        self.emit(&mut s, true);
        s
    }
    fn emit(&self, out: &mut String, spaces: bool) {
        let comma = if spaces { ", " } else { "," };
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(v) => out.push_str(v),
            Self::String(v) => v.quote(out),
            Self::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(comma)
                    }
                    v.emit(out, spaces)
                }
                out.push(']')
            }
            Self::Object(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push_str(comma)
                    }
                    k.quote(out);
                    out.push_str(if spaces { ": " } else { ":" });
                    v.emit(out, spaces)
                }
                out.push('}')
            }
        }
    }
}
fn escape(c: char, out: &mut String) {
    match c {
        '"' => out.push_str("\\\""),
        '\\' => out.push_str("\\\\"),
        '\x08' => out.push_str("\\b"),
        '\x0c' => out.push_str("\\f"),
        '\n' => out.push_str("\\n"),
        '\t' => out.push_str("\\t"),
        '\r' => out.push_str("\\r"),
        ' '..='~' => out.push(c),
        _ => {
            for u in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{u:04x}");
            }
        }
    }
}
fn invalid() -> Failure {
    Failure::browser("Invalid JSON")
}
pub fn parse(input: &[u8]) -> Result<Json> {
    let mut p = Parser {
        bytes: input,
        pos: 0,
    };
    let v = p.value(0)?;
    p.space();
    if p.pos == input.len() {
        Ok(v)
    } else {
        Err(p.error("Extra data"))
    }
}

// Batch stdin is a file interface. Python's json.loads(bytes) recognizes
// UTF-16/32 byte order from a BOM or the initial ASCII syntax character.
// Wire messages continue to require UTF-8.
pub fn parse_batch(input: &[u8]) -> Result<Json> {
    let (width, little, skip) = if input.starts_with(&[0xff, 0xfe, 0, 0]) {
        (4, true, 4)
    } else if input.starts_with(&[0, 0, 0xfe, 0xff]) {
        (4, false, 4)
    } else if input.starts_with(&[0xff, 0xfe]) {
        (2, true, 2)
    } else if input.starts_with(&[0xfe, 0xff]) {
        (2, false, 2)
    } else if input.starts_with(&[0, 0, 0]) {
        (4, false, 0)
    } else if input.get(1..4) == Some(&[0, 0, 0]) {
        (4, true, 0)
    } else if input.first() == Some(&0) {
        (2, false, 0)
    } else if input.get(1) == Some(&0) {
        (2, true, 0)
    } else {
        return parse(input.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(input));
    };
    let chunks = input[skip..].chunks_exact(width);
    if !chunks.remainder().is_empty() {
        return Err(invalid());
    }
    let text: String = if width == 2 {
        char::decode_utf16(chunks.map(|w| {
            let pair = [w[0], w[1]];
            if little {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        }))
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| invalid())?
    } else {
        chunks
            .map(|w| {
                let word = w.try_into().unwrap();
                char::from_u32(if little {
                    u32::from_le_bytes(word)
                } else {
                    u32::from_be_bytes(word)
                })
                .ok_or_else(invalid)
            })
            .collect::<Result<_>>()?
    };
    parse(text.as_bytes())
}
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl Parser<'_> {
    fn error(&self, message: &str) -> Failure {
        let prefix = String::from_utf8_lossy(&self.bytes[..self.pos]);
        let line = 1 + prefix.bytes().filter(|&b| b == b'\n').count();
        let column = 1 + prefix.rsplit('\n').next().unwrap_or("").chars().count();
        Failure::browser(format!(
            "{message}: line {line} column {column} (char {})",
            prefix.chars().count()
        ))
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1
        }
    }
    fn eat(&mut self, b: u8) -> bool {
        if self.peek() == Some(b) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn need(&mut self, b: u8) -> Result<()> {
        self.eat(b).then_some(()).ok_or_else(|| {
            self.error(match b {
                b',' => "Expecting ',' delimiter",
                b':' => "Expecting ':' delimiter",
                b'"' => "Expecting property name enclosed in double quotes",
                _ => "Invalid control character at",
            })
        })
    }
    fn word(&mut self, s: &[u8]) -> Result<()> {
        if self.bytes[self.pos..].starts_with(s) {
            self.pos += s.len();
            Ok(())
        } else {
            Err(self.error("Expecting value"))
        }
    }
    fn value(&mut self, depth: usize) -> Result<Json> {
        if depth > 256 {
            return Err(Failure::browser("JSON nesting limit exceeded"));
        }
        self.space();
        match self.peek() {
            Some(b'n') => {
                self.word(b"null")?;
                Ok(Json::Null)
            }
            Some(b't') => {
                self.word(b"true")?;
                Ok(true.into())
            }
            Some(b'f') => {
                self.word(b"false")?;
                Ok(false.into())
            }
            Some(b'"') => self.string().map(Json::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b'[') => {
                self.pos += 1;
                self.space();
                let mut a = vec![];
                if !self.eat(b']') {
                    loop {
                        a.push(self.value(depth + 1)?);
                        self.space();
                        if self.eat(b']') {
                            break;
                        }
                        self.need(b',')?
                    }
                }
                Ok(Json::Array(a))
            }
            Some(b'{') => {
                self.pos += 1;
                self.space();
                let mut fields = Vec::new();
                let mut positions = std::collections::HashMap::new();
                if !self.eat(b'}') {
                    loop {
                        self.space();
                        let k = self.string()?;
                        self.space();
                        self.need(b':')?;
                        let v = self.value(depth + 1)?;
                        if let Some(&i) = positions.get(&k) {
                            let pair: &mut (Text, Json) = &mut fields[i];
                            pair.1 = v
                        } else {
                            positions.insert(k.clone(), fields.len());
                            fields.push((k, v))
                        }
                        self.space();
                        if self.eat(b'}') {
                            break;
                        }
                        self.need(b',')?
                    }
                }
                Ok(Json::Object(fields))
            }
            _ => Err(self.error("Expecting value")),
        }
    }
    fn digits(&mut self) -> Result<()> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1
        }
        if self.pos > start {
            Ok(())
        } else {
            Err(invalid())
        }
    }
    fn number(&mut self) -> Result<Json> {
        let start = self.pos;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?
        }
        if self.eat(b'.') {
            self.digits()?
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            self.digits()?
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| invalid())?;
        if !s.contains(['.', 'e', 'E']) {
            return Ok(Json::Number(if s == "-0" { "0" } else { s }.into()));
        }
        // Python decodes fractional and exponent forms as IEEE binary64.
        // Both reprs use shortest round-trip digits. Python additionally
        // requires a sign and at least two exponent digits.
        let value: f64 = s.parse().map_err(|_| invalid())?;
        if !value.is_finite() {
            return Err(Failure::browser(
                "Out of range float values are not JSON compliant",
            ));
        }
        let mut rendered = format!("{value:?}");
        let (mantissa, exponent) = rendered.split_once('e').unwrap_or((&rendered, ""));
        // Rust's shortest formatter can choose the upper decimal at an
        // exact midpoint. Python rounds the last significant digit to even.
        // Fixed precision uses ties-to-even while preserving the chosen
        // number of shortest digits.
        if mantissa
            .as_bytes()
            .last()
            .is_some_and(|digit| digit % 2 == 1)
        {
            let precision = mantissa.split_once('.').map_or(0, |(_, frac)| frac.len());
            rendered = if exponent.is_empty() {
                format!("{value:.precision$}")
            } else {
                format!("{value:.precision$e}")
            };
        }
        let rendered = if let Some((mantissa, exponent)) = rendered.split_once('e') {
            let exponent: i32 = exponent.parse().map_err(|_| invalid())?;
            format!("{mantissa}e{exponent:+03}")
        } else {
            rendered
        };
        Ok(Json::Number(rendered))
    }
    fn hex(&mut self) -> Result<u16> {
        let bytes = self.bytes.get(self.pos..self.pos + 4).ok_or_else(invalid)?;
        if !bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid());
        }
        self.pos += 4;
        u16::from_str_radix(std::str::from_utf8(bytes).unwrap(), 16).map_err(|_| invalid())
    }
    fn string(&mut self) -> Result<Text> {
        self.need(b'"')?;
        let mut out = Text::Unicode(String::new());
        loop {
            let start = self.pos;
            while self
                .peek()
                .is_some_and(|b| b >= 32 && b != b'"' && b != b'\\')
            {
                self.pos += 1
            }
            out.push_str(std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| invalid())?);
            if self.eat(b'"') {
                return Ok(out.normalize());
            }
            self.need(b'\\')?;
            let b = self.peek().ok_or_else(invalid)?;
            self.pos += 1;
            let unit = match b {
                b'"' | b'\\' | b'/' => b as char,
                b'b' => '\x08',
                b'f' => '\x0c',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    out.push_unit(self.hex()?);
                    continue;
                }
                _ => return Err(invalid()),
            };
            out.push_unit(unit as u16);
        }
    }
}
