// SPDX-License-Identifier: GPL-3.0-or-later

//! Confined, non-overwriting screenshot publication. Directory descriptors
//! keep deferred writes from following a replaced path or a symlink.

use smithay::reexports::rustix::{
    fs::{AtFlags, Mode, OFlags, RenameFlags, open, openat, renameat_with, statat, unlinkat},
    io::Errno,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, BufWriter, Write},
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[cfg(test)]
std::thread_local! {
    static TEST_DIRECTORY_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_directory_override(path: Option<PathBuf>) -> Option<PathBuf> {
    TEST_DIRECTORY_OVERRIDE.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), path))
}

pub(crate) fn directory() -> io::Result<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_DIRECTORY_OVERRIDE.with(|slot| slot.borrow().clone()) {
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "screenshot directory must be absolute without '..'",
            ));
        }
        return Ok(path);
    }
    let path = match std::env::var_os("MINDE_SCREENSHOT_DIR").filter(|p| !p.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => crate::runtime_dir::socket_path("minde/screenshots")?,
    };
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "screenshot directory must be absolute without '..'",
        ));
    }
    Ok(path)
}

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn descend(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    Ok(openat(parent, name, DIRECTORY_FLAGS, Mode::empty())?.into())
}

#[derive(Debug)]
pub(crate) enum PrepareError {
    DestinationExists,
    Other(io::Error),
}

impl PrepareError {
    #[cfg(test)]
    pub(crate) fn into_io(self) -> io::Error {
        match self {
            Self::DestinationExists => io::Error::new(
                io::ErrorKind::AlreadyExists,
                "screenshot destination already exists",
            ),
            Self::Other(error) => error,
        }
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DestinationExists => f.write_str("screenshot destination already exists"),
            Self::Other(error) => error.fmt(f),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Destination {
    parent: Arc<File>,
    name: OsString,
    path: PathBuf,
}

impl Destination {
    #[cfg(test)]
    pub(crate) fn prepare(path: &Path) -> io::Result<Self> {
        Self::prepare_checked(path).map_err(PrepareError::into_io)
    }

    pub(crate) fn prepare_checked(path: &Path) -> Result<Self, PrepareError> {
        let root = directory().map_err(PrepareError::Other)?;
        Self::prepare_at_checked(&root, path)
    }

    #[cfg(test)]
    fn prepare_at(root: &Path, path: &Path) -> io::Result<Self> {
        Self::prepare_at_checked(root, path).map_err(PrepareError::into_io)
    }

    fn prepare_at_checked(root: &Path, path: &Path) -> Result<Self, PrepareError> {
        let invalid = || {
            PrepareError::Other(io::Error::new(
                io::ErrorKind::InvalidInput,
                "screenshot path must stay below its configured directory",
            ))
        };
        if !root.is_absolute()
            || path.as_os_str().as_bytes().ends_with(b"/")
            || path.components().any(|c| c == Component::ParentDir)
        {
            return Err(invalid());
        }
        let relative = path.strip_prefix(root).map_err(|_| invalid())?;
        let mut parts: Vec<_> = relative
            .components()
            .map(|c| match c {
                Component::Normal(name) => Ok(name),
                _ => Err(invalid()),
            })
            .collect::<Result<_, _>>()?;
        let name = parts.pop().ok_or_else(invalid)?.to_os_string();
        // The configured root is trusted and may lie behind a symbolic link,
        // such as a linked home or picture directory. Only the requested
        // path below it must never follow one.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(PrepareError::Other)?;
        let mut parent: File = open(
            root,
            DIRECTORY_FLAGS.difference(OFlags::NOFOLLOW),
            Mode::empty(),
        )
        .map_err(|error| PrepareError::Other(error.into()))?
        .into();
        for name in parts {
            parent = descend(&parent, name).map_err(PrepareError::Other)?;
        }
        match statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => (),
            Ok(_) => return Err(PrepareError::DestinationExists),
            Err(error) => return Err(PrepareError::Other(error.into())),
        }
        Ok(Self {
            parent: Arc::new(parent),
            name,
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn write_bgra(
        &self,
        encoder: &mut crate::png::Encoder,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> io::Result<()> {
        self.publish(|out| encoder.write(out, width, height, pixels))
    }

    fn publish(
        &self,
        encode: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let name = format!(
                ".minde-screenshot-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let fd = match openat(
                &*self.parent,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => fd,
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            };
            let mut file = BufWriter::new(File::from(fd));
            let result = (|| {
                encode(&mut file)?;
                file.flush()?;
                // Unlike rename(), NOREPLACE also rejects a destination
                // created after prepare(), including a dangling symlink.
                renameat_with(
                    &*self.parent,
                    &name,
                    &*self.parent,
                    &self.name,
                    RenameFlags::NOREPLACE,
                )?;
                Ok(())
            })();
            if result.is_err() {
                let _ = unlinkat(&*self.parent, &name, AtFlags::empty());
            }
            return result;
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot allocate screenshot temporary file",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    struct Directory(PathBuf);
    impl Directory {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("minde-screenshot-{}-{label}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn prepare(&self, name: &str) -> io::Result<Destination> {
            Destination::prepare_at(&self.0, &self.0.join(name))
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn publishes_a_complete_private_png_without_temporary_files() {
        let root = Directory::new("png");
        let target = root.prepare("image.png").unwrap();
        assert!(!target.path().exists());
        target
            .write_bgra(&mut Default::default(), 1, 1, &[255, 0, 0, 255])
            .unwrap();
        let bytes = fs::read(target.path()).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert!(bytes.windows(4).any(|v| v == b"IEND"));
        assert_eq!(
            fs::metadata(target.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        assert_eq!(
            root.prepare("image.png").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(matches!(
            Destination::prepare_at_checked(&root.0, &root.0.join("image.png")),
            Err(PrepareError::DestinationExists)
        ));
        let file_root = root.0.join("not-a-dir");
        fs::write(&file_root, b"occupied").unwrap();
        assert!(matches!(
            Destination::prepare_at_checked(&file_root, &file_root.join("shot.png")),
            Err(PrepareError::Other(_))
        ));
    }

    #[test]
    fn accepts_a_configured_directory_behind_a_symbolic_link() {
        let real = Directory::new("linked-target");
        let holder = Directory::new("linked-holder");
        let linked = holder.0.join("pictures");
        symlink(&real.0, &linked).unwrap();
        // A missing level below the link is created, as below a plain root.
        let root = linked.join("minde");
        let target = Destination::prepare_at(&root, &root.join("image.png")).unwrap();
        target
            .write_bgra(&mut Default::default(), 1, 1, &[255, 0, 0, 255])
            .unwrap();
        assert!(real.0.join("minde/image.png").is_file());
        // Links below the configured directory remain rejected.
        symlink(&holder.0, root.join("escape")).unwrap();
        assert!(Destination::prepare_at(&root, &root.join("escape/new")).is_err());
    }

    #[test]
    fn rejects_escape_paths_and_symlinks_without_touching_targets() {
        let root = Directory::new("paths");
        let outside = Directory::new("outside");
        fs::write(outside.0.join("keep"), b"keep").unwrap();
        symlink(&outside.0, root.0.join("link")).unwrap();
        symlink(outside.0.join("keep"), root.0.join("file")).unwrap();
        symlink(outside.0.join("missing"), root.0.join("dangling")).unwrap();
        for path in [
            outside.0.join("new"),
            root.0.join("../new"),
            root.0.join("link/new"),
            root.0.join("file"),
            root.0.join("dangling"),
            root.0.clone(),
        ] {
            assert!(
                Destination::prepare_at(&root.0, &path).is_err(),
                "{}",
                path.display()
            );
        }
        assert!(
            Destination::prepare_at(
                &root.0,
                &PathBuf::from(format!("{}-other/new", root.0.display()))
            )
            .is_err()
        );
        assert_eq!(fs::read(outside.0.join("keep")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 1);
    }

    #[test]
    fn deferred_write_does_not_follow_a_replaced_parent() {
        let root = Directory::new("parent");
        let outside = Directory::new("replacement");
        fs::create_dir(root.0.join("child")).unwrap();
        let target = root.prepare("child/image.png").unwrap();
        fs::rename(root.0.join("child"), root.0.join("original")).unwrap();
        symlink(&outside.0, root.0.join("child")).unwrap();
        target
            .write_bgra(&mut Default::default(), 1, 1, &[0; 4])
            .unwrap();
        assert!(root.0.join("original/image.png").is_file());
        assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 0);
    }

    #[test]
    fn partial_write_failure_removes_the_temporary_file() {
        let root = Directory::new("partial");
        let destination = root.prepare("image.png").unwrap();
        let result = destination.publish(|out| {
            out.write_all(b"incomplete")?;
            out.flush()?;
            Err(io::Error::other("injected failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    }

    #[test]
    fn concurrent_publications_never_replace_the_winner() {
        let root = Directory::new("race");
        let first = root.prepare("image.png").unwrap();
        let second = root.prepare("image.png").unwrap();
        let a = std::thread::spawn(move || first.publish(|out| out.write_all(b"first")));
        let b = std::thread::spawn(move || second.publish(|out| out.write_all(b"second")));
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(
            fs::read(root.0.join("image.png")).unwrap(),
            if a.is_ok() {
                b"first".as_slice()
            } else {
                b"second".as_slice()
            }
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }
}
