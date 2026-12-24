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

/// Nearest-neighbor integer upscaling (`zoom` in 2..=4) for zoomed screenshot
/// lenses so UI text and pixel edges stay crisp without interpolation blur.
/// Returns `None` if dimensions overflow or exceed the 8192 px ceiling.
pub(crate) fn upscale_bgra(
    pixels: &[u8],
    width: u32,
    height: u32,
    zoom: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    if zoom <= 1 {
        return Some((pixels.to_vec(), width, height));
    }
    if zoom > 4 || width == 0 || height == 0 {
        return None;
    }
    let out_w = width.checked_mul(zoom)?;
    let out_h = height.checked_mul(zoom)?;
    if out_w > 8192 || out_h > 8192 {
        return None;
    }
    let in_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if pixels.len() < in_len {
        return None;
    }
    let out_len = (out_w as usize)
        .checked_mul(out_h as usize)?
        .checked_mul(4)?;
    let mut out = vec![0u8; out_len];
    let z = zoom as usize;
    let w = width as usize;
    let ow = out_w as usize;
    for y in 0..height as usize {
        let src_row = &pixels[y * w * 4..(y + 1) * w * 4];
        let mut expanded = vec![0u8; ow * 4];
        for x in 0..w {
            let px = &src_row[x * 4..x * 4 + 4];
            for dx in 0..z {
                let dst = (x * z + dx) * 4;
                expanded[dst..dst + 4].copy_from_slice(px);
            }
        }
        for dy in 0..z {
            let dst_off = (y * z + dy) * ow * 4;
            out[dst_off..dst_off + ow * 4].copy_from_slice(&expanded);
        }
    }
    Some((out, out_w, out_h))
}

/// Draws a non-destructive logical-pixel coordinate grid and numeric axis
/// labels onto a BGRA8 screenshot copy. Runs on the PNG worker thread so live
/// compositor rendering is unaffected.
#[cfg(test)]
pub(crate) fn overlay_grid(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    scale: f64,
    step_logical: u32,
) {
    overlay_grid_at(pixels, width, height, scale, 1, step_logical, 0, 0);
}

/// Like [`overlay_grid`], but labels lines in window-relative logical
/// coordinates offset by `(origin_x, origin_y)` for cropped zoomed lenses,
/// locking grid coordinates to the upscaled source pixel grid (`round(delta * scale) * zoom`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn overlay_grid_at(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    scale: f64,
    zoom: u32,
    step_logical: u32,
    origin_x: u32,
    origin_y: u32,
) {
    const DIGITS: [[u8; 7]; 10] = [
        [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e], // 0
        [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e], // 1
        [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f], // 2
        [0x1f, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0e], // 3
        [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02], // 4
        [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e], // 5
        [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e], // 6
        [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08], // 7
        [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e], // 8
        [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c], // 9
    ];
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || !(scale > 0.0 && scale.is_finite()) || step_logical < 25 {
        return;
    }
    let Some(expected) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
        return;
    };
    if pixels.len() < expected {
        return;
    }
    let blend = |buf: &mut [u8], x: usize, y: usize, b: u8, g: u8, r: u8, alpha: u32| {
        if x >= w || y >= h {
            return;
        }
        let i = (y * w + x) * 4;
        let inv = 255 - alpha;
        buf[i] = ((u32::from(buf[i]) * inv + u32::from(b) * alpha) / 255) as u8;
        buf[i + 1] = ((u32::from(buf[i + 1]) * inv + u32::from(g) * alpha) / 255) as u8;
        buf[i + 2] = ((u32::from(buf[i + 2]) * inv + u32::from(r) * alpha) / 255) as u8;
        buf[i + 3] = 255;
    };
    let draw_label = |buf: &mut [u8], x0: usize, y0: usize, value: u32| {
        let text = value.to_string();
        let pill_w = text.len() * 6 + 3;
        let pill_h = 11usize;
        for dy in 0..pill_h {
            for dx in 0..pill_w {
                blend(buf, x0 + dx, y0 + dy, 24, 24, 24, 195);
            }
        }
        for (idx, ch) in text.bytes().enumerate() {
            if !ch.is_ascii_digit() {
                continue;
            }
            let glyph = DIGITS[(ch - b'0') as usize];
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5usize {
                    if bits & (1 << (4 - col)) != 0 {
                        blend(
                            buf,
                            x0 + 2 + idx * 6 + col,
                            y0 + 2 + row,
                            255,
                            255,
                            255,
                            255,
                        );
                    }
                }
            }
        }
    };

    let zoom = zoom.max(1) as usize;
    let effective_scale = scale * zoom as f64;
    let max_lx = origin_x.saturating_add((width as f64 / effective_scale).ceil() as u32);
    let max_ly = origin_y.saturating_add((height as f64 / effective_scale).ceil() as u32);
    let first_x = origin_x
        .checked_div(step_logical)
        .and_then(|q| q.checked_add(1))
        .and_then(|q| q.checked_mul(step_logical))
        .unwrap_or(u32::MAX);
    let mut lx = first_x;
    while lx < max_lx {
        let px = ((((lx - origin_x) as f64) * scale).round() as usize).saturating_mul(zoom);
        if px < w {
            for y in 0..h {
                blend(pixels, px, y, 0, 0, 0, 95);
                if px + 1 < w {
                    blend(pixels, px + 1, y, 255, 255, 255, 85);
                }
            }
            draw_label(pixels, px.saturating_add(2), 2, lx);
        }
        lx = lx.saturating_add(step_logical);
    }
    let first_y = origin_y
        .checked_div(step_logical)
        .and_then(|q| q.checked_add(1))
        .and_then(|q| q.checked_mul(step_logical))
        .unwrap_or(u32::MAX);
    let mut ly = first_y;
    while ly < max_ly {
        let py = ((((ly - origin_y) as f64) * scale).round() as usize).saturating_mul(zoom);
        if py < h {
            for x in 0..w {
                blend(pixels, x, py, 0, 0, 0, 95);
                if py + 1 < h {
                    blend(pixels, x, py + 1, 255, 255, 255, 85);
                }
            }
            draw_label(pixels, 2, py.saturating_add(2), ly);
        }
        ly = ly.saturating_add(step_logical);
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

    #[test]
    fn overlay_grid_draws_lines_and_handles_edge_dimensions() {
        let mut pixels = vec![240u8; 200 * 120 * 4];
        overlay_grid(&mut pixels, 200, 120, 1.0, 50);
        // Line at x=50, y=20 is blended darker than 240.
        let i = (20 * 200 + 50) * 4;
        assert!(pixels[i] < 200);
        // Line at y=50, x=20 is blended darker than 240.
        let j = (50 * 200 + 20) * 4;
        assert!(pixels[j] < 200);
        // Edge cases never panic.
        let mut tiny = vec![0u8; 4];
        overlay_grid(&mut tiny, 1, 1, 1.0, 50);
        overlay_grid(&mut tiny, 0, 0, 1.0, 50);
        overlay_grid(&mut tiny, 1, 1, 1.0, 10);

        // Fractional and HiDPI scales (1.25x, 2.0x) place lines at scaled
        // physical offsets without panicking or overflowing buffer bounds.
        for (scale, expected_x) in [(1.25_f64, 63_usize), (2.0_f64, 100_usize)] {
            let w = (200.0 * scale).round() as usize;
            let h = (120.0 * scale).round() as usize;
            let mut scaled = vec![240u8; w * h * 4];
            overlay_grid(&mut scaled, w as u32, h as u32, scale, 50);
            let idx = (20 * w + expected_x) * 4;
            assert!(
                scaled[idx] < 200,
                "expected vertical grid line at physical x={expected_x} for scale={scale}"
            );
            let off_idx = (20 * w + expected_x + 10) * 4;
            assert_eq!(
                scaled[off_idx], 240,
                "background pixel away from grid line should stay untouched at scale={scale}"
            );
        }

        // Cropped zoomed lens: 2x upscale preserves exact pixels and offsets grid lines.
        let src = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let (up, uw, uh) = upscale_bgra(&src, 2, 2, 2).unwrap();
        assert_eq!((uw, uh), (4, 4));
        assert_eq!(&up[0..4], &[10, 20, 30, 255]);
        assert_eq!(&up[4..8], &[10, 20, 30, 255]);
        assert_eq!(&up[(3 * 4 + 3) * 4..(3 * 4 + 4) * 4], &[100, 110, 120, 255]);
        assert!(upscale_bgra(&src, 2, 2, 5).is_none());

        let mut crop = vec![240u8; 200 * 120 * 4];
        // Origin at x=800, y=120 with step=50 at 1x scale, 2x zoom: first vertical
        // line is logical x=850 -> offset 50 * 2 = 100 physical px.
        overlay_grid_at(&mut crop, 200, 120, 1.0, 2, 50, 800, 120);
        assert!(crop[(20 * 200 + 100) * 4] < 200);
        // First horizontal line is logical y=150 -> offset 30 * 2 = 60 physical px.
        assert!(crop[(60 * 200 + 20) * 4] < 200);

        // Fractional scale (1.25x) + zoom 4 tracks source column round(50 * 1.25) * 4 = 252.
        let mut frac = vec![240u8; 400 * 120 * 4];
        overlay_grid_at(&mut frac, 400, 120, 1.25, 4, 50, 0, 0);
        assert!(frac[(20 * 400 + 252) * 4] < 200);
        assert_eq!(frac[(20 * 400 + 250) * 4], 240);
    }
}
