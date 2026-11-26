// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{self, ErrorKind, IoSlice, Write};

/// Writes a line and its delimiter without materializing a contiguous buffer.
/// The offset includes the delimiter once it has been written.
pub(crate) fn try_write_line(
    stream: &mut impl Write,
    line: &[u8],
    written: &mut usize,
) -> io::Result<bool> {
    while *written <= line.len() {
        let result = if *written == line.len() {
            stream.write(b"\n")
        } else {
            stream.write_vectored(&[IoSlice::new(&line[*written..]), IoSlice::new(b"\n")])
        };
        match result {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(count) => *written += count,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}
