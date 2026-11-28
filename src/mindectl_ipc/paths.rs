// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime paths, derived exactly as `scripts/mindectl` and
//! `src/runtime_dir.rs` derive them.

use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

pub fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and does not dereference memory.
    unsafe { libc::geteuid() }
}

fn non_empty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// `${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}/minde-$(id -u)}`.
pub fn runtime_dir() -> PathBuf {
    non_empty("XDG_RUNTIME_DIR").map_or_else(
        || {
            PathBuf::from(non_empty("TMPDIR").unwrap_or_else(|| "/tmp".into()))
                .join(format!("minde-{}", effective_uid()))
        },
        PathBuf::from,
    )
}

pub fn ipc_socket() -> PathBuf {
    runtime_dir().join("minde-ipc.sock")
}

pub fn events_socket() -> PathBuf {
    runtime_dir().join("minde-events.sock")
}

/// Match minde-a11y's lstat checks on both directories and the socket.
pub fn private_a11y_socket() -> Option<PathBuf> {
    let root = runtime_dir();
    let directory = root.join("minde");
    let socket = directory.join("a11y.sock");
    let private = |path: &Path, kind: fn(&std::fs::FileType) -> bool| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| {
            kind(&metadata.file_type())
                && metadata.uid() == effective_uid()
                && metadata.mode() & 0o077 == 0
        })
    };
    (root.is_absolute()
        && private(&root, std::fs::FileType::is_dir)
        && private(&directory, std::fs::FileType::is_dir)
        && private(&socket, std::fs::FileType::is_socket))
    .then_some(socket)
}

/// The client-side trust check: a directory (symlinks followed, as Guile's
/// `stat` does) owned by the effective user with no group or other access.
pub fn is_private_directory(directory: &Path) -> bool {
    std::fs::metadata(directory).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.uid() == effective_uid() && metadata.mode() & 0o077 == 0
    })
}
