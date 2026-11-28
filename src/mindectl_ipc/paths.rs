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
        entry_metadata(path).is_ok_and(|metadata| {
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

/// A private directory owned by the effective user.
pub fn is_private_directory(directory: &Path) -> bool {
    entry_metadata(directory).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.uid() == effective_uid() && metadata.mode() & 0o077 == 0
    })
}

/// Strip trailing slashes and dots before lstat: either suffix otherwise
/// causes the kernel to follow a final symlink even with AT_SYMLINK_NOFOLLOW.
pub fn entry_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path.components().as_path())
}

/// Authenticate the connected endpoint before exchanging any application bytes.
pub fn same_user_peer(socket: std::os::fd::RawFd) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let size = std::mem::size_of_val(&cred) as libc::socklen_t;
    let mut len = size;
    // SAFETY: cred and len are writable and describe the complete ucred.
    let rc = unsafe {
        libc::getsockopt(
            socket,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    rc == 0 && len == size && cred.uid == effective_uid()
}
