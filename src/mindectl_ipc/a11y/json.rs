// SPDX-License-Identifier: GPL-3.0-or-later
//! Slice an entire JSON batch before dispatch. Retain only one parsed
//! operation at a time, even when the input contains millions of small items.
use std::fmt::Write;

pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    write!(out, "\\u{unit:04x}").unwrap();
                }
            }
        }
    }
    out.push('"');
    out
}
pub fn strings(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| quote(s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}
pub struct Parser<'a> {
    s: &'a str,
}
impl<'a> Parser<'a> {
    pub fn new(s: &'a str) -> Self {
        Self { s }
    }
    fn ws(&mut self) {
        self.s = self.s.trim_start_matches([' ', '\n', '\t', '\r']);
    }
    pub fn eat(&mut self, c: char) -> bool {
        self.ws();
        if let Some(s) = self.s.strip_prefix(c) {
            self.s = s;
            true
        } else {
            false
        }
    }
    fn byte(&self) -> Option<u8> {
        self.s.as_bytes().first().copied()
    }
    fn hex(&mut self) -> Option<u32> {
        let hex = self.s.get(..4)?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let n = u32::from_str_radix(hex, 16).ok()?;
        self.s = &self.s[4..];
        Some(n)
    }
    pub fn string(&mut self) -> Option<String> {
        if !self.eat('"') {
            return None;
        }
        let mut result = String::new();
        loop {
            let at = self
                .s
                .bytes()
                .position(|b| b == b'"' || b == b'\\' || b < 32)?;
            result.push_str(&self.s[..at]);
            self.s = &self.s[at..];
            match self.byte()? {
                b'"' => {
                    self.s = &self.s[1..];
                    return Some(result);
                }
                b'\\' => self.s = &self.s[1..],
                _ => return None,
            }
            let b = self.byte()?;
            self.s = self.s.get(1..)?;
            result.push(match b {
                b'"' | b'/' | b'\\' => b as char,
                b'b' => '\x08',
                b'f' => '\x0c',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let mut n = self.hex()?;
                    if (0xd800..=0xdbff).contains(&n) {
                        self.s = self.s.strip_prefix("\\u")?;
                        let low = self.hex()?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return None;
                        }
                        n = 0x10000 + (n - 0xd800) * 1024 + (low - 0xdc00);
                    }
                    char::from_u32(n)?
                }
                _ => return None,
            });
        }
    }
    fn digits(&mut self) -> Option<()> {
        let count = self.s.bytes().take_while(u8::is_ascii_digit).count();
        if count == 0 {
            return None;
        }
        self.s = &self.s[count..];
        Some(())
    }
    pub fn value(&mut self, depth: usize) -> Option<&'a str> {
        if depth > 128 {
            return None;
        }
        self.ws();
        let start = self.s;
        match self.byte()? {
            b'[' | b'{' => {
                let obj = self.byte() == Some(b'{');
                let close = if obj { '}' } else { ']' };
                self.s = &self.s[1..];
                if !self.eat(close) {
                    loop {
                        if obj {
                            self.string()?;
                            if !self.eat(':') {
                                return None;
                            }
                        }
                        self.value(depth + 1)?;
                        if self.eat(close) {
                            break;
                        }
                        if !self.eat(',') {
                            return None;
                        }
                    }
                }
            }
            b'"' => {
                self.string()?;
            }
            b'n' => self.s = self.s.strip_prefix("null")?,
            b'f' => self.s = self.s.strip_prefix("false")?,
            b't' => self.s = self.s.strip_prefix("true")?,
            _ => {
                self.s = self.s.strip_prefix('-').unwrap_or(self.s);
                if let Some(t) = self.s.strip_prefix('0') {
                    self.s = t;
                } else {
                    self.digits()?;
                }
                if let Some(t) = self.s.strip_prefix('.') {
                    self.s = t;
                    self.digits()?;
                }
                if let Some(t) = self.s.strip_prefix(['e', 'E']) {
                    self.s = t.strip_prefix(['-', '+']).unwrap_or(t);
                    self.digits()?;
                }
            }
        }
        Some(&start[..start.len() - self.s.len()])
    }
    pub fn batch(data: &'a str) -> Option<(Self, usize)> {
        let mut p = Self::new(data.strip_prefix('\u{feff}').unwrap_or(data));
        if !p.eat('[') {
            return None;
        }
        let mut check = Self::new(p.s);
        let mut count = 0;
        if !check.eat(']') {
            loop {
                check.value(1)?;
                count += 1;
                if check.eat(']') {
                    break;
                }
                if !check.eat(',') {
                    return None;
                }
            }
        }
        check.ws();
        check.s.is_empty().then_some((p, count))
    }
}
