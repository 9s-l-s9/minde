// SPDX-License-Identifier: GPL-3.0-or-later

//! Fast reader and canonical writer for the common subset of Guile data.
//!
//! The contract is byte identity with Guile 3.0 `read`/`write`/`display`.
//! Whatever is not modelled exactly is `ReadError::Exotic`, and the caller
//! hands the text to a real Guile instead.

use std::borrow::Cow;

#[path = "unicode_table.rs"]
mod unicode_table;

/// Nesting beyond this is `Exotic`; it keeps the recursive parts of the
/// reader, writer and `Drop` far from the stack limit.
const MAX_DEPTH: usize = 200;

/// One Scheme datum of the fast subset. Every value `read_one` returns can be
/// written back byte-for-byte as Guile's `write` prints it.
#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    Bool(bool),
    /// Exact integer in canonical decimal: optional `-`, no leading zeros.
    Int(String),
    Float(f64),
    Str(String),
    /// A symbol whose `write` form is its plain name; build with [`symbol`].
    Sym(String),
    /// A list. `tail` is `None` for a proper list (the empty list is
    /// `List(vec![], None)`) and otherwise a non-list datum after the dot.
    List(Vec<Datum>, Option<Box<Datum>>),
    Vector(Vec<Datum>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Guile's `read-one-datum` certainly rejects this text too.
    Invalid,
    /// Outside the fast subset: let Guile decide.
    Exotic,
}

impl Datum {
    pub fn nil() -> Datum {
        Datum::List(Vec::new(), None)
    }

    /// `(cons head tail)`, keeping the "tail is never a list" invariant.
    pub fn cons(head: Datum, tail: Datum) -> Datum {
        match tail {
            Datum::List(mut items, rest) => {
                items.insert(0, head);
                Datum::List(items, rest)
            }
            other => Datum::List(vec![head], Some(Box::new(other))),
        }
    }

    /// Proper lists only.
    pub fn as_list(&self) -> Option<&[Datum]> {
        match self {
            Datum::List(items, None) => Some(items),
            _ => None,
        }
    }

    /// A proper list of pairs with symbol keys, as used by IPC metadata and receipts.
    pub fn is_symbol_alist(&self) -> bool {
        self.as_list().is_some_and(|entries| {
            entries.iter().all(|entry| match entry {
                Datum::List(fields, _) => fields.first().and_then(Datum::as_sym).is_some(),
                _ => false,
            })
        })
    }

    pub fn as_sym(&self) -> Option<&str> {
        match self {
            Datum::Sym(name) => Some(name),
            _ => None,
        }
    }

    pub fn is_sym(&self, name: &str) -> bool {
        self.as_sym() == Some(name)
    }

    pub fn is_false(&self) -> bool {
        matches!(self, Datum::Bool(false))
    }

    /// Guile's `assq-ref`: sloppy on purpose. Entries that are not pairs are
    /// skipped, a non-list ALIST or an improper tail yields `#f`, and the
    /// value of `(key a b)` is the list `(a b)`. `None` stands for the `#f`
    /// of a missing key; a stored `#f` comes back as `Some(Bool(false))`.
    pub fn assq_ref(&self, key: &str) -> Option<Cow<'_, Datum>> {
        let Datum::List(entries, _) = self else {
            return None;
        };
        for entry in entries {
            if let Datum::List(items, tail) = entry
                && items.first().is_some_and(|head| head.is_sym(key))
            {
                return Some(match (items.len(), tail) {
                    (1, Some(tail)) => Cow::Borrowed(&**tail),
                    (1, None) => Cow::Owned(Datum::nil()),
                    _ => Cow::Owned(Datum::List(items[1..].to_vec(), tail.clone())),
                });
            }
        }
        None
    }
}

/// True iff `(write (string->symbol name))` prints exactly NAME and the
/// reader of this module reads NAME back as that symbol. Deliberately narrow:
/// ASCII, no number lookalikes, nothing that read options could change.
pub fn plain_symbol(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if name == "..." {
        return true;
    }
    if !bytes.iter().all(|&b| symbol_byte(b)) || name.ends_with(':') {
        return false;
    }
    match first {
        b'+' | b'-' => {
            bytes.len() == 1
                || matches!(
                    bytes[1],
                    b'>' | b'<'
                        | b'='
                        | b'!'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'*'
                        | b'/'
                        | b'?'
                        | b'^'
                        | b'_'
                        | b'~'
                )
                || (bytes[1].is_ascii_alphabetic()
                    && !matches!(bytes[1], b'i' | b'I' | b'n' | b'N'))
        }
        b if b.is_ascii_alphabetic() => true,
        b'!' | b'$' | b'%' | b'&' | b'*' | b'/' | b'<' | b'=' | b'>' | b'?' | b'^' | b'_'
        | b'~' => true,
        _ => false,
    }
}

fn symbol_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'$'
                | b'%'
                | b'&'
                | b'*'
                | b'/'
                | b':'
                | b'<'
                | b'='
                | b'>'
                | b'?'
                | b'^'
                | b'_'
                | b'~'
                | b'+'
                | b'-'
                | b'.'
                | b'@'
        )
}

/// `Some` iff `write` of the symbol certainly prints NAME bare.
pub fn symbol(name: &str) -> Option<Datum> {
    plain_symbol(name).then(|| Datum::Sym(name.to_string()))
}

/// `Some` iff `write` of the string is certain, i.e. it holds no unassigned
/// code point (a newer Guile may classify those differently).
pub fn string(text: &str) -> Option<Datum> {
    text.chars()
        .all(|c| unicode_table::class(c) != unicode_table::UNASSIGNED)
        .then(|| Datum::Str(text.to_string()))
}

// ---------------------------------------------------------------- reading

/// Exactly one datum, as `read-one-datum` in control-client.scm.
pub fn read_one(text: &str) -> Result<Datum, ReadError> {
    let mut reader = Reader {
        text,
        bytes: text.as_bytes(),
        pos: 0,
    };
    let datum = match reader.item(0)? {
        Item::Datum(datum) => datum,
        // A stray `)` or an empty input; both are errors in Guile as well.
        Item::Close => return Err(ReadError::Invalid),
        Item::Dot => return Err(ReadError::Exotic),
    };
    reader.skip()?;
    if reader.pos < reader.bytes.len() {
        // The rest is a second datum or a read error; either way rejected.
        return Err(ReadError::Invalid);
    }
    Ok(datum)
}

enum Item {
    Datum(Datum),
    Close,
    Dot,
}

struct Reader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_delimiter(byte: u8) -> bool {
    is_space(byte) || matches!(byte, b'(' | b')' | b'"' | b';')
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Skips whitespace and `;` comments. Block and datum comments are not
    /// modelled.
    fn skip(&mut self) -> Result<(), ReadError> {
        while let Some(byte) = self.peek() {
            if is_space(byte) {
                self.pos += 1;
            } else if byte == b';' {
                match self.bytes[self.pos..].iter().position(|&b| b == b'\n') {
                    Some(offset) => self.pos += offset + 1,
                    None => self.pos = self.bytes.len(),
                }
            } else if byte == b'#'
                && matches!(self.bytes.get(self.pos + 1), Some(b'|' | b';' | b'!'))
            {
                return Err(ReadError::Exotic);
            } else {
                break;
            }
        }
        Ok(())
    }

    /// The next datum; `Close` and `Dot` are returned for the list readers.
    fn item(&mut self, depth: usize) -> Result<Item, ReadError> {
        if depth > MAX_DEPTH {
            return Err(ReadError::Exotic);
        }
        self.skip()?;
        let Some(byte) = self.peek() else {
            return Err(ReadError::Invalid);
        };
        match byte {
            b'(' => {
                self.pos += 1;
                self.list(depth).map(Item::Datum)
            }
            b')' => {
                self.pos += 1;
                Ok(Item::Close)
            }
            b'[' | b']' | b'{' | b'}' | b'|' | b'\\' => Err(ReadError::Exotic),
            b'"' => self.string().map(|text| Item::Datum(Datum::Str(text))),
            b'\'' => self.quote(depth, "quote", 1),
            b'`' => self.quote(depth, "quasiquote", 1),
            b',' if self.bytes.get(self.pos + 1) == Some(&b'@') => {
                self.quote(depth, "unquote-splicing", 2)
            }
            b',' => self.quote(depth, "unquote", 1),
            b'#' => self.hash(depth),
            _ => self.token(),
        }
    }

    fn quote(&mut self, depth: usize, name: &str, width: usize) -> Result<Item, ReadError> {
        self.pos += width;
        match self.item(depth + 1)? {
            Item::Datum(datum) => Ok(Item::Datum(Datum::List(
                vec![Datum::Sym(name.to_string()), datum],
                None,
            ))),
            Item::Close | Item::Dot => Err(ReadError::Exotic),
        }
    }

    fn list(&mut self, depth: usize) -> Result<Datum, ReadError> {
        let mut items = Vec::new();
        loop {
            match self.item(depth + 1)? {
                Item::Datum(datum) => items.push(datum),
                Item::Close => return Ok(Datum::List(items, None)),
                Item::Dot => {
                    if items.is_empty() {
                        // `( . a)` reads as `a` in Guile; not worth modelling.
                        return Err(ReadError::Exotic);
                    }
                    let tail = match self.item(depth + 1)? {
                        Item::Datum(datum) => datum,
                        Item::Close => return Err(ReadError::Invalid),
                        // `(a . .)` reads a second dot as the symbol `.`.
                        Item::Dot => return Err(ReadError::Exotic),
                    };
                    self.skip()?;
                    if self.peek() != Some(b')') {
                        return Err(ReadError::Invalid);
                    }
                    self.pos += 1;
                    return Ok(match tail {
                        Datum::List(rest, rest_tail) => {
                            items.extend(rest);
                            Datum::List(items, rest_tail)
                        }
                        other => Datum::List(items, Some(Box::new(other))),
                    });
                }
            }
        }
    }

    fn hash(&mut self, depth: usize) -> Result<Item, ReadError> {
        let rest = &self.text[self.pos..];
        if rest.starts_with("#(") {
            self.pos += 2;
            // Guile reads the elements as a list, so `#(a . ())` is `#(a)`.
            return match self.list(depth)? {
                Datum::List(items, None) => Ok(Item::Datum(Datum::Vector(items))),
                // `#(a . b)` raises in Guile.
                _ => Err(ReadError::Invalid),
            };
        }
        for (literal, value) in [
            ("#true", true),
            ("#false", false),
            ("#t", true),
            ("#f", false),
        ] {
            if let Some(after) = rest.strip_prefix(literal) {
                // `#tx` reads as `#t` then `x`; only delimited forms are safe.
                if after.as_bytes().first().is_none_or(|&b| is_delimiter(b)) {
                    self.pos += literal.len();
                    return Ok(Item::Datum(Datum::Bool(value)));
                }
                return Err(ReadError::Exotic);
            }
        }
        Err(ReadError::Exotic)
    }

    fn string(&mut self) -> Result<String, ReadError> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.pos..];
            let Some(offset) = rest.find(['"', '\\']) else {
                // Unterminated string: Guile fails at end of input.
                return Err(ReadError::Invalid);
            };
            check_printable(&rest[..offset])?;
            out.push_str(&rest[..offset]);
            self.pos += offset;
            let quote = self.bytes[self.pos];
            self.pos += 1;
            if quote == b'"' {
                return Ok(out);
            }
            let Some(&escape) = self.bytes.get(self.pos) else {
                return Err(ReadError::Invalid);
            };
            self.pos += 1;
            let ch = match escape {
                b'n' => '\n',
                b't' => '\t',
                b'"' => '"',
                b'\\' => '\\',
                b'a' => '\x07',
                b'b' => '\x08',
                b'f' => '\x0c',
                b'v' => '\x0b',
                b'r' => '\r',
                b'0' => '\0',
                b'\n' => continue,
                b'x' => self.hex(2)?,
                b'u' => self.hex(4)?,
                b'U' => self.hex(6)?,
                _ => return Err(ReadError::Exotic),
            };
            if unicode_table::class(ch) == unicode_table::UNASSIGNED {
                return Err(ReadError::Exotic);
            }
            out.push(ch);
        }
    }

    /// Exactly `digits` hex digits; Guile has no `;` terminator form.
    fn hex(&mut self, digits: usize) -> Result<char, ReadError> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + digits)
            .ok_or(ReadError::Exotic)?;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return Err(ReadError::Exotic);
        }
        self.pos += digits;
        let text = std::str::from_utf8(slice).map_err(|_| ReadError::Exotic)?;
        let code = u32::from_str_radix(text, 16).map_err(|_| ReadError::Exotic)?;
        char::from_u32(code).ok_or(ReadError::Exotic)
    }

    fn token(&mut self) -> Result<Item, ReadError> {
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if is_delimiter(byte) {
                break;
            }
            if !symbol_byte(byte) {
                return Err(ReadError::Exotic);
            }
            self.pos += 1;
        }
        let token = &self.text[start..self.pos];
        if token == "." {
            return match self.peek() {
                None | Some(b')') => Ok(Item::Dot),
                Some(byte) if is_space(byte) => Ok(Item::Dot),
                Some(_) => Err(ReadError::Exotic),
            };
        }
        let bytes = token.as_bytes();
        let numeric = bytes[0].is_ascii_digit()
            || (matches!(bytes[0], b'+' | b'-' | b'.')
                && (bytes.get(1).is_some_and(u8::is_ascii_digit)
                    || (bytes.get(1) == Some(&b'.')
                        && bytes.get(2).is_some_and(u8::is_ascii_digit))));
        if numeric {
            return parse_number(token).map(Item::Datum);
        }
        if plain_symbol(token) {
            Ok(Item::Datum(Datum::Sym(token.to_string())))
        } else {
            Err(ReadError::Exotic)
        }
    }
}

fn check_printable(text: &str) -> Result<(), ReadError> {
    if text
        .chars()
        .any(|c| !c.is_ascii() && unicode_table::class(c) == unicode_table::UNASSIGNED)
    {
        Err(ReadError::Exotic)
    } else {
        Ok(())
    }
}

/// Decimal integers and floats; anything else numeric-looking is `Exotic`.
fn parse_number(token: &str) -> Result<Datum, ReadError> {
    let (negative, body) = match token.as_bytes()[0] {
        b'-' => (true, &token[1..]),
        b'+' => (false, &token[1..]),
        _ => (false, token),
    };
    let digits_end = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let int_len = digits_end(body);
    let (int_part, mut rest) = body.split_at(int_len);
    let mut frac_part = "";
    let mut has_point = false;
    if let Some(after) = rest.strip_prefix('.') {
        has_point = true;
        let len = digits_end(after);
        (frac_part, rest) = after.split_at(len);
    }
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(ReadError::Exotic);
    }
    let mut exponent = None;
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let (sign, digits) = match after.as_bytes().first() {
            Some(b'-') => ("-", &after[1..]),
            Some(b'+') => ("", &after[1..]),
            _ => ("", after),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 4 {
            return Err(ReadError::Exotic);
        }
        // Guile bounds the exponent before considering even a zero mantissa.
        if digits.parse::<u16>().map_err(|_| ReadError::Exotic)? > 308 {
            return Err(ReadError::Exotic);
        }
        exponent = Some(format!("{sign}{digits}"));
        rest = "";
    }
    if !rest.is_empty() {
        return Err(ReadError::Exotic);
    }
    if !has_point && exponent.is_none() {
        let trimmed = int_part.trim_start_matches('0');
        return Ok(Datum::Int(if trimmed.is_empty() {
            "0".to_string()
        } else if negative {
            format!("-{trimmed}")
        } else {
            trimmed.to_string()
        }));
    }
    let canonical = format!(
        "{}{}.{}e{}",
        if negative { "-" } else { "" },
        if int_part.is_empty() { "0" } else { int_part },
        if frac_part.is_empty() { "0" } else { frac_part },
        exponent.as_deref().unwrap_or("0"),
    );
    let value: f64 = canonical.parse().map_err(|_| ReadError::Exotic)?;
    let zero_mantissa = int_part.bytes().chain(frac_part.bytes()).all(|b| b == b'0');
    // Overflow raises in Guile, and subnormals are not worth the risk.
    let fine = value.is_finite()
        && if zero_mantissa {
            value == 0.0
        } else {
            value.abs() >= f64::MIN_POSITIVE
        };
    if fine && !shortest_is_tie(value) {
        Ok(Datum::Float(value))
    } else {
        Err(ReadError::Exotic)
    }
}

/// True when the shortest digits of VALUE sit exactly halfway between two
/// candidates (for example ...22.25 as 16 digits). Rust rounds such ties up and
/// Guile's dtoa to even, so the text must be left to Guile.
fn shortest_is_tie(value: f64) -> bool {
    let shortest = format!("{:e}", value.abs());
    let mantissa = shortest.split('e').next().unwrap_or("");
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).count();
    if digits < 15 {
        return false;
    }
    // Exact expansion; a tie needs digit `digits` to be 5 and the rest zero.
    for precision in [40, 800] {
        let exact = format!("{:.*e}", precision, value.abs());
        let all: Vec<u8> = exact
            .split('e')
            .next()
            .unwrap_or("")
            .bytes()
            .filter(u8::is_ascii_digit)
            .collect();
        if all[digits] != b'5' || all[digits + 1..].iter().any(|&b| b != b'0') {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------- writing

/// Appends DATUM exactly as Guile's `write` prints it.
pub fn write(datum: &Datum, out: &mut String) {
    emit(datum, out, true);
}

/// Appends DATUM as Guile's `display` prints it: strings raw, also nested.
pub fn display(datum: &Datum, out: &mut String) {
    emit(datum, out, false);
}

pub fn to_written(datum: &Datum) -> String {
    let mut out = String::new();
    write(datum, &mut out);
    out
}

fn emit(datum: &Datum, out: &mut String, written: bool) {
    match datum {
        Datum::Bool(true) => out.push_str("#t"),
        Datum::Bool(false) => out.push_str("#f"),
        Datum::Int(digits) => out.push_str(digits),
        Datum::Float(value) => write_float(*value, out),
        Datum::Str(text) if written => write_string(text, out),
        Datum::Str(text) => out.push_str(text),
        Datum::Sym(name) => out.push_str(name),
        Datum::List(items, tail) => {
            out.push('(');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(' ');
                }
                emit(item, out, written);
            }
            if let Some(tail) = tail {
                out.push_str(" . ");
                emit(tail, out, written);
            }
            out.push(')');
        }
        Datum::Vector(items) => {
            out.push_str("#(");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(' ');
                }
                emit(item, out, written);
            }
            out.push(')');
        }
    }
}

fn write_string(text: &str, out: &mut String) {
    use std::fmt::Write as _;
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            _ if unicode_table::class(ch) == unicode_table::PRINTABLE => out.push(ch),
            _ => {
                let code = ch as u32;
                let _ = if code < 0x100 {
                    write!(out, "\\x{code:02x}")
                } else if code < 0x10000 {
                    write!(out, "\\u{code:04x}")
                } else {
                    write!(out, "\\U{code:06x}")
                };
            }
        }
    }
    out.push('"');
}

/// Guile's `number->string` for doubles: shortest round-trip digits, laid out
/// positionally for `-2 <= decpt <= max(7, ndigits + 3)` and as `d.ddde±x`
/// otherwise (rules measured against Guile 3.0.11).
fn write_float(value: f64, out: &mut String) {
    if value.is_nan() {
        out.push_str("+nan.0");
        return;
    }
    if value.is_infinite() {
        out.push_str(if value < 0.0 { "-inf.0" } else { "+inf.0" });
        return;
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return;
    }
    let sci = format!("{:e}", value.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|&c| c != '.').collect();
    let count = digits.len() as i32;
    let decpt = exp + 1;
    if (-2..=7.max(count + 3)).contains(&decpt) {
        if decpt <= 0 {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-decpt) as usize));
            out.push_str(&digits);
        } else if decpt >= count {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', (decpt - count) as usize));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..decpt as usize]);
            out.push('.');
            out.push_str(&digits[decpt as usize..]);
        }
    } else {
        out.push_str(&digits[..1]);
        out.push('.');
        out.push_str(if count > 1 { &digits[1..] } else { "0" });
        out.push('e');
        out.push_str(&exp.to_string());
    }
}
