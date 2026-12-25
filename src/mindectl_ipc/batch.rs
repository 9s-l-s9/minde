// SPDX-License-Identifier: GPL-3.0-or-later

//! `mindectl batch [--framed]`: many commands through one process.
//!
//! Commands run strictly one after another; each response is written and
//! flushed before the next request is read, so a coprocess driver can write
//! one request and wait for its answer. Exit status is 0 at end of input and
//! 2 for a usage or protocol error. A `batch` command inside a batch is
//! refused.
//!
//! NDJSON (default). Each stdin line is one JSON array of strings (the
//! command's arguments, without the program name), for example
//! `["query","windows","--json"]`. Whitespace around the array is allowed
//! and blank lines are skipped. Each request yields one line, with keys in
//! this order:
//!
//! ```text
//! {"exit":0,"stdout":"...","stderr":""}
//! ```
//!
//! Output bytes that are not UTF-8 become U+FFFD. A line that is not a JSON
//! array of strings, or is over 1 MiB, yields exit 2 with stderr
//! `mindectl batch: invalid request line N: REASON` and the batch continues.
//!
//! Framed (`--framed`, binary safe). A request frame is a u32 little-endian
//! payload length (at most 1 MiB) followed by the payload: every argument
//! followed by one NUL byte (length 0 means no arguments). The response
//! frame is u32 LE exit status, u32 LE stdout length, u32 LE stderr length,
//! the stdout bytes, then the stderr bytes. A frame truncated by end of input
//! is a protocol error (message on stderr, exit 2).

use super::output::Output;
use super::{cli, transport};
use std::ffi::OsString;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStringExt;

const USAGE: &str = "usage: mindectl batch [--framed]\n";
const MAX_REQUEST: usize = 1024 * 1024;

pub fn help(arguments: &[OsString]) -> Option<&'static str> {
    match arguments {
        [flag] if flag == "--help" || flag == "-h" => Some(USAGE),
        [framed, flag] if framed == "--framed" && (flag == "--help" || flag == "-h") => Some(USAGE),
        _ => None,
    }
}

/// ARGUMENTS follow the word `batch`. Reads stdin, writes stdout.
pub fn run(arguments: &[OsString]) -> i32 {
    let framed = match arguments {
        [] => false,
        [flag] if flag == "--framed" => true,
        _ => {
            eprint!("{USAGE}");
            return 2;
        }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let (mut input, mut output) = (stdin.lock(), stdout.lock());
    let result = transport::with_batch_stream(|| {
        if framed {
            run_framed(&mut input, &mut output)
        } else {
            run_ndjson(&mut input, &mut output)
        }
    });
    match result {
        Ok(code) => code,
        Err(error) => {
            // A closed stdout ends the session quietly.
            if error.kind() != io::ErrorKind::BrokenPipe {
                eprintln!("mindectl batch: {error}");
            }
            1
        }
    }
}

/// Runs one command with its own captured output.
fn execute(arguments: Vec<OsString>) -> (i32, Output) {
    let mut out = Output::captured();
    if arguments.first().is_some_and(|command| command == "batch") {
        out.stderr
            .extend_from_slice(b"mindectl batch: nested batch is not supported\n");
        return (2, out);
    }
    // Identify the command before UTF-8 conversion, option validation or
    // Guile delegation. Options with an operand may precede the command.
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if matches!(
            word.to_str(),
            Some("--count" | "--revision" | "--request-id" | "--session" | "--timeout-ms")
        ) {
            words.next();
            continue;
        }
        if word.as_encoded_bytes().starts_with(b"--") {
            continue;
        }
        if matches!(word.to_str(), Some("subscribe" | "watch" | "repl")) {
            out.stderr = format!(
                "mindectl batch: {} is not available in batch mode\n",
                word.display()
            )
            .into_bytes();
            return (2, out);
        }
        break;
    }
    let code = cli::run(&arguments, &mut out);
    (code, out)
}

enum Line {
    Text(Vec<u8>),
    TooLong,
    End,
}

/// One physical line without its newline; an over-long line is consumed and
/// reported without being kept.
fn read_line(input: &mut impl BufRead) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut seen = false;
    loop {
        let (consumed, done) = {
            let available = input.fill_buf()?;
            if available.is_empty() {
                break;
            }
            seen = true;
            match available.iter().position(|byte| *byte == b'\n') {
                Some(end) => {
                    if !too_long && line.len() + end <= MAX_REQUEST {
                        line.extend_from_slice(&available[..end]);
                    } else {
                        too_long = true;
                    }
                    (end + 1, true)
                }
                None => {
                    if !too_long && line.len() + available.len() <= MAX_REQUEST {
                        line.extend_from_slice(available);
                    } else {
                        too_long = true;
                    }
                    (available.len(), false)
                }
            }
        };
        input.consume(consumed);
        if done {
            break;
        }
    }
    Ok(match (seen, too_long) {
        (false, _) => Line::End,
        (true, true) => Line::TooLong,
        (true, false) => Line::Text(line),
    })
}

fn run_ndjson(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<i32> {
    let mut number = 0usize;
    loop {
        number += 1;
        let parsed = match read_line(input)? {
            Line::End => return Ok(0),
            Line::TooLong => Err("line exceeds 1 MiB".to_owned()),
            Line::Text(text) => {
                if text.iter().all(|byte| byte.is_ascii_whitespace()) {
                    continue;
                }
                parse_request(&text)
            }
        };
        let (code, out) = match parsed {
            Ok(arguments) => execute(arguments),
            Err(reason) => {
                let mut out = Output::captured();
                out.stderr = format!("mindectl batch: invalid request line {number}: {reason}\n")
                    .into_bytes();
                (2, out)
            }
        };
        let mut response = Vec::with_capacity(out.stdout.len() + out.stderr.len() + 48);
        response.extend_from_slice(format!("{{\"exit\":{code},\"stdout\":").as_bytes());
        encode_string(&out.stdout, &mut response);
        response.extend_from_slice(b",\"stderr\":");
        encode_string(&out.stderr, &mut response);
        response.extend_from_slice(b"}\n");
        output.write_all(&response)?;
        output.flush()?;
    }
}

fn encode_string(bytes: &[u8], into: &mut Vec<u8>) {
    into.push(b'"');
    for ch in String::from_utf8_lossy(bytes).chars() {
        match ch {
            '"' => into.extend_from_slice(b"\\\""),
            '\\' => into.extend_from_slice(b"\\\\"),
            '\n' => into.extend_from_slice(b"\\n"),
            '\r' => into.extend_from_slice(b"\\r"),
            '\t' => into.extend_from_slice(b"\\t"),
            ch if ch < ' ' || ch == '\u{7f}' => {
                into.extend_from_slice(format!("\\u{:04x}", u32::from(ch)).as_bytes());
            }
            ch => {
                let mut buffer = [0u8; 4];
                into.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    into.push(b'"');
}

/// Parses `["a","b"]` into arguments. The reason text names the first problem.
fn parse_request(line: &[u8]) -> Result<Vec<OsString>, String> {
    let text = std::str::from_utf8(line).map_err(|_| "not valid UTF-8".to_owned())?;
    let mut parser = Parser {
        bytes: text.as_bytes(),
        at: 0,
    };
    parser.skip_space();
    if !parser.eat(b'[') {
        return Err("not a JSON array of strings".to_owned());
    }
    let mut arguments = Vec::new();
    parser.skip_space();
    if !parser.eat(b']') {
        loop {
            parser.skip_space();
            if parser.peek() != Some(b'"') {
                return Err("not a JSON array of strings".to_owned());
            }
            let argument = parser.string()?;
            if argument.contains(&0) {
                return Err("argument contains NUL".to_owned());
            }
            arguments.push(OsString::from_vec(argument));
            parser.skip_space();
            if parser.eat(b',') {
                continue;
            }
            if parser.eat(b']') {
                break;
            }
            return Err("expected , or ] after an element".to_owned());
        }
    }
    parser.skip_space();
    if parser.at != parser.bytes.len() {
        return Err("trailing characters after the array".to_owned());
    }
    Ok(arguments)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn skip_space(&mut self) {
        while self
            .peek()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.at += 1;
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .ok_or("truncated \\u escape")?;
        let value = std::str::from_utf8(digits)
            .ok()
            .filter(|text| text.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|text| u32::from_str_radix(text, 16).ok())
            .ok_or("bad \\u escape")?;
        self.at += 4;
        Ok(value)
    }

    /// At the opening quote; returns the decoded bytes.
    fn string(&mut self) -> Result<Vec<u8>, String> {
        self.at += 1;
        let mut value = Vec::new();
        loop {
            let byte = self.peek().ok_or("unterminated string")?;
            self.at += 1;
            match byte {
                b'"' => return Ok(value),
                0..=0x1f => return Err("control character in string".to_owned()),
                b'\\' => {
                    let escape = self.peek().ok_or("unterminated string")?;
                    self.at += 1;
                    let plain = match escape {
                        b'"' | b'\\' | b'/' => escape,
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            let ch = self.unicode_escape()?;
                            let mut buffer = [0u8; 4];
                            value.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                            continue;
                        }
                        _ => return Err("bad escape in string".to_owned()),
                    };
                    value.push(plain);
                }
                _ => value.push(byte),
            }
        }
    }

    /// After `\u`: one code unit, or a surrogate pair.
    fn unicode_escape(&mut self) -> Result<char, String> {
        let first = self.hex4()?;
        let code = match first {
            0xd800..=0xdbff => {
                if !(self.eat(b'\\') && self.eat(b'u')) {
                    return Err("unpaired surrogate".to_owned());
                }
                let second = self.hex4()?;
                if !(0xdc00..=0xdfff).contains(&second) {
                    return Err("unpaired surrogate".to_owned());
                }
                0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
            }
            0xdc00..=0xdfff => return Err("unpaired surrogate".to_owned()),
            _ => first,
        };
        char::from_u32(code).ok_or_else(|| "bad \\u escape".to_owned())
    }
}

fn protocol_error(text: &str) -> i32 {
    eprintln!("mindectl batch: {text}");
    2
}

/// Fills BUFFER; Ok(false) on end of input before the first byte.
fn read_exact_or_end(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<Option<bool>> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(Some(false)),
            Ok(0) => return Ok(None),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(true))
}

fn run_framed(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<i32> {
    loop {
        let mut header = [0u8; 4];
        match read_exact_or_end(input, &mut header)? {
            Some(false) => return Ok(0),
            None => return Ok(protocol_error("truncated frame header")),
            Some(true) => {}
        }
        let length = u32::from_le_bytes(header) as usize;
        if length > MAX_REQUEST {
            return Ok(protocol_error("frame exceeds 1 MiB"));
        }
        let mut payload = vec![0u8; length];
        match read_exact_or_end(input, &mut payload)? {
            Some(true) => {}
            _ => return Ok(protocol_error("truncated frame payload")),
        }
        let (code, out) = if payload.last().is_some_and(|byte| *byte != 0) {
            let mut out = Output::captured();
            out.stderr =
                b"mindectl batch: invalid frame: argument without NUL terminator\n".to_vec();
            (2, out)
        } else {
            let mut arguments: Vec<&[u8]> = payload.split(|byte| *byte == 0).collect();
            arguments.pop(); // the empty piece after the final NUL
            execute(
                arguments
                    .into_iter()
                    .map(|argument| OsString::from_vec(argument.to_vec()))
                    .collect(),
            )
        };
        let stdout_size = frame_size(out.stdout.len())?;
        let stderr_size = frame_size(out.stderr.len())?;
        output.write_all(&code.to_le_bytes())?;
        output.write_all(&stdout_size.to_le_bytes())?;
        output.write_all(&stderr_size.to_le_bytes())?;
        output.write_all(&out.stdout)?;
        output.write_all(&out.stderr)?;
        output.flush()?;
    }
}

fn frame_size(length: usize) -> io::Result<u32> {
    u32::try_from(length).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeds u32 frame length",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interactive_commands_are_rejected_before_dispatch() {
        for args in [
            vec!["subscribe", "--events"],
            vec!["subscribe", "--json"],
            vec!["watch", "--count", "1"],
            vec!["--scheme", "repl"],
            vec!["--json", "--count", "#x1", "watch"],
        ] {
            let (code, out) = execute(args.into_iter().map(OsString::from).collect());
            assert_eq!(code, 2);
            assert!(out.stderr.ends_with(b"is not available in batch mode\n"));
        }
    }
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn frame_length_never_truncates() {
        assert_eq!(frame_size(u32::MAX as usize).unwrap(), u32::MAX);
        assert!(frame_size(u32::MAX as usize + 1).is_err());
    }
}
