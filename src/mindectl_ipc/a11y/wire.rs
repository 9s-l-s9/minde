// SPDX-License-Identifier: GPL-3.0-or-later
//! A D-Bus body starts on an eight-byte boundary. All offsets, including
//! offsets inside variants and arrays, are relative to that same origin.
use std::io::{Error, ErrorKind, Result};

pub fn malformed() -> Error {
    Error::new(ErrorKind::InvalidData, "invalid D-Bus message")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    Double(f64),
    Str(String),
    Path(String),
    Sig(String),
    Variant(Box<Value>),
    Array(String, Vec<Value>),
    Struct(Vec<Value>),
    Dict(Vec<Value>),
}

impl Value {
    pub fn signature(&self) -> String {
        match self {
            Self::Array(element, _) => format!("a{element}"),
            Self::Struct(fields) => format!("({})", signature(fields)),
            Self::Dict(fields) => format!("{{{}}}", signature(fields)),
            value => String::from(char::from(match value {
                Self::Byte(_) => b'y',
                Self::Bool(_) => b'b',
                Self::I16(_) => b'n',
                Self::U16(_) => b'q',
                Self::I32(_) => b'i',
                Self::U32(_) => b'u',
                Self::I64(_) => b'x',
                Self::U64(_) => b't',
                Self::Double(_) => b'd',
                Self::Str(_) => b's',
                Self::Path(_) => b'o',
                Self::Sig(_) => b'g',
                Self::Variant(_) => b'v',
                _ => unreachable!(),
            })),
        }
    }

    pub fn text(&self) -> Result<&str> {
        if let Self::Str(s) = self {
            Ok(s)
        } else {
            Err(malformed())
        }
    }
    pub fn array(&self, sig: &str) -> Result<&[Value]> {
        if let Self::Array(element, values) = self
            && element == sig
        {
            Ok(values)
        } else {
            Err(malformed())
        }
    }
}
pub fn signature(values: &[Value]) -> String {
    values.iter().map(Value::signature).collect()
}
fn align(tag: u8) -> usize {
    match tag {
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b's' | b'o' | b'a' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 1,
    }
}

// Return the length of the first complete type. Bound signature recursion
// separately from value recursion (variants carry new signatures).
fn type_len(sig: &[u8], depth: usize, dict_allowed: bool) -> Result<usize> {
    if depth > 32 {
        return Err(malformed());
    }
    match sig.first().copied() {
        Some(
            b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
            | b'v',
        ) => Ok(1),
        Some(b'a') => Ok(1 + type_len(&sig[1..], depth + 1, true)?),
        Some(b'(') => {
            let mut i = 1;
            while sig.get(i) != Some(&b')') {
                i += type_len(&sig[i..], depth + 1, false)?;
            }
            if i == 1 { Err(malformed()) } else { Ok(i + 1) }
        }
        Some(b'{') if dict_allowed && sig.get(1).is_some_and(|x| b"ybnqiuxtdsog".contains(x)) => {
            let end = 2 + type_len(&sig[2..], depth + 1, false)?;
            if sig.get(end) == Some(&b'}') {
                Ok(end + 1)
            } else {
                Err(malformed())
            }
        }
        _ => Err(malformed()),
    }
}

pub fn pad(buf: &mut Vec<u8>, alignment: usize) {
    buf.resize(buf.len().next_multiple_of(alignment), 0);
}
fn string(buf: &mut Vec<u8>, s: &str, short: bool) -> Result<()> {
    if s.as_bytes().contains(&0) {
        return Err(malformed());
    }
    if short {
        buf.push(s.len().try_into().map_err(|_| malformed())?);
    } else {
        buf.extend(
            u32::try_from(s.len())
                .map_err(|_| malformed())?
                .to_le_bytes(),
        );
    }
    buf.extend(s.bytes());
    buf.push(0);
    Ok(())
}
pub fn encode(buf: &mut Vec<u8>, v: &Value) -> Result<()> {
    let sig = v.signature();
    let tag = sig.as_bytes()[0];
    pad(buf, align(tag));
    match v {
        Value::Byte(n) => buf.push(*n),
        Value::Bool(n) => buf.extend(u32::from(*n).to_le_bytes()),
        Value::I16(n) => buf.extend(n.to_le_bytes()),
        Value::U16(n) => buf.extend(n.to_le_bytes()),
        Value::I32(n) => buf.extend(n.to_le_bytes()),
        Value::U32(n) => buf.extend(n.to_le_bytes()),
        Value::I64(n) => buf.extend(n.to_le_bytes()),
        Value::U64(n) => buf.extend(n.to_le_bytes()),
        Value::Double(n) => buf.extend(n.to_le_bytes()),
        Value::Str(s) | Value::Path(s) => string(buf, s, false)?,
        Value::Sig(s) => string(buf, s, true)?,
        Value::Variant(inner) => {
            string(buf, &inner.signature(), true)?;
            encode(buf, inner)?;
        }
        Value::Struct(fields) | Value::Dict(fields) => {
            for field in fields {
                encode(buf, field)?;
            }
        }
        Value::Array(element, items) => {
            if type_len(element.as_bytes(), 0, true)? != element.len() {
                return Err(malformed());
            }
            let pos = buf.len();
            buf.extend([0; 4]);
            pad(buf, align(element.as_bytes()[0]));
            let start = buf.len();
            for item in items {
                if item.signature() != *element {
                    return Err(malformed());
                }
                encode(buf, item)?;
            }
            let len = u32::try_from(buf.len() - start).map_err(|_| malformed())?;
            buf[pos..pos + 4].copy_from_slice(&len.to_le_bytes());
        }
    }
    Ok(())
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pub pos: usize,
    le: bool,
    remaining_values: usize,
}
impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8], pos: usize, le: bool) -> Self {
        Self {
            buf,
            pos,
            le,
            remaining_values: 2_000_000,
        }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(malformed)?;
        let bytes = self.buf.get(self.pos..end).ok_or_else(malformed)?;
        self.pos = end;
        Ok(bytes)
    }
    pub fn align(&mut self, n: usize) -> Result<()> {
        self.take(self.pos.next_multiple_of(n) - self.pos)?;
        Ok(())
    }
    fn number<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes: [u8; N] = self.take(N)?.try_into().unwrap();
        if !self.le {
            bytes.reverse();
        }
        Ok(bytes)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.number()?))
    }
    fn borrowed_string(&mut self, short: bool) -> Result<&'a str> {
        let n = if short {
            usize::from(self.take(1)?[0])
        } else {
            self.u32()? as usize
        };
        let bytes = self.take(n)?;
        if self.take(1)? != [0] || bytes.contains(&0) {
            return Err(malformed());
        }
        std::str::from_utf8(bytes).map_err(|_| malformed())
    }
    fn string(&mut self, short: bool) -> Result<String> {
        Ok(self.borrowed_string(short)?.into())
    }
    pub fn text(&mut self) -> Result<&'a str> {
        self.align(4)?;
        self.borrowed_string(false)
    }
    pub fn word(&mut self) -> Result<u32> {
        self.align(4)?;
        self.u32()
    }
    pub fn done(&self) -> bool {
        self.pos == self.buf.len()
    }
    pub fn array_region(&mut self, element_alignment: usize) -> Result<Self> {
        let size = self.word()? as usize;
        self.align(element_alignment)?;
        let start = self.pos;
        self.take(size)?;
        // Keep the original alignment origin even if the first element
        // itself needs less alignment than some of its nested fields.
        Ok(Self {
            buf: &self.buf[..self.pos],
            pos: start,
            le: self.le,
            remaining_values: self.remaining_values,
        })
    }
    fn fields(&mut self, mut sig: &[u8], depth: usize) -> Result<Vec<Value>> {
        let mut fields = vec![];
        while !sig.is_empty() {
            let n = type_len(sig, 0, false)?;
            fields.push(self.value(&sig[..n], depth)?);
            sig = &sig[n..];
        }
        Ok(fields)
    }
    pub fn decode(&mut self, sig: &str) -> Result<Vec<Value>> {
        if sig.len() > 255 {
            return Err(malformed());
        }
        self.fields(sig.as_bytes(), 0)
    }
    fn value(&mut self, sig: &[u8], depth: usize) -> Result<Value> {
        if depth > 64 || self.remaining_values == 0 {
            return Err(malformed());
        }
        self.remaining_values -= 1;
        self.align(align(sig[0]))?;
        Ok(match sig[0] {
            b'y' => Value::Byte(self.take(1)?[0]),
            b'b' => Value::Bool(match self.u32()? {
                0 => false,
                1 => true,
                _ => return Err(malformed()),
            }),
            b'n' => Value::I16(i16::from_le_bytes(self.number()?)),
            b'q' => Value::U16(u16::from_le_bytes(self.number()?)),
            b'i' => Value::I32(i32::from_le_bytes(self.number()?)),
            b'u' => Value::U32(self.u32()?),
            b'x' => Value::I64(i64::from_le_bytes(self.number()?)),
            b't' => Value::U64(u64::from_le_bytes(self.number()?)),
            b'd' => Value::Double(f64::from_le_bytes(self.number()?)),
            b's' => Value::Str(self.text()?.into()),
            b'o' => Value::Path(self.string(false)?),
            b'g' => Value::Sig(self.string(true)?),
            b'v' => {
                let inner = self.string(true)?;
                if type_len(inner.as_bytes(), 0, false)? != inner.len() {
                    return Err(malformed());
                }
                Value::Variant(Box::new(self.value(inner.as_bytes(), depth + 1)?))
            }
            b'(' | b'{' => {
                let values = self.fields(&sig[1..sig.len() - 1], depth + 1)?;
                if sig[0] == b'(' {
                    Value::Struct(values)
                } else {
                    Value::Dict(values)
                }
            }
            b'a' => {
                let mut region = self.array_region(align(sig[1]))?;
                let mut items = vec![];
                while !region.done() {
                    items.push(region.value(&sig[1..], depth + 1)?);
                }
                self.remaining_values = region.remaining_values;
                Value::Array(
                    std::str::from_utf8(&sig[1..])
                        .map_err(|_| malformed())?
                        .into(),
                    items,
                )
            }
            _ => return Err(malformed()),
        })
    }
}
