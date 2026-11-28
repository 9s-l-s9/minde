// SPDX-License-Identifier: GPL-3.0-or-later

//! Where one command's stdout and stderr go. A single-shot command writes to
//! the process descriptors; `batch` captures both streams per command.

use std::io::{self, Write};

#[derive(Debug, Default)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    captured: bool,
}

impl Output {
    /// Buffers until `flush`, which writes to descriptors 1 and 2.
    pub fn direct() -> Self {
        Self::default()
    }

    /// Keeps everything in memory for the caller; `flush` does nothing.
    pub fn captured() -> Self {
        Self {
            captured: true,
            ..Self::default()
        }
    }

    /// True inside `batch`: the command must not exec, must not read stdin,
    /// and must terminate.
    pub fn is_captured(&self) -> bool {
        self.captured
    }

    /// Streaming commands call this after every record. Stdout goes first.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.captured {
            return Ok(());
        }
        let mut result = Ok(());
        if !self.stdout.is_empty() {
            let mut stdout = io::stdout().lock();
            result = stdout.write_all(&self.stdout).and_then(|()| stdout.flush());
            self.stdout.clear();
        }
        if !self.stderr.is_empty() {
            let written = io::stderr().lock().write_all(&self.stderr);
            self.stderr.clear();
            result = result.and(written);
        }
        result
    }
}

/// Shell-compatible status for a failed write, including the final flush.
pub fn write_error(error: io::Error) -> i32 {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return 141;
    }
    let _ = writeln!(io::stderr().lock(), "mindectl: output error: {error}");
    1
}
