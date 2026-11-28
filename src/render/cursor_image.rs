// SPDX-License-Identifier: MIT
//! Select the first Xcursor image at the closest nominal size. The pinned
//! xcursor parser decodes every animation frame into two pixel layouts.
//! Rendering needs only a borrowed slice of the selected frame's native bytes.

const IMAGE_TYPE: u32 = 0xfffd_0002;

pub(super) struct Image<'a> {
    pub width: u32,
    pub height: u32,
    pub xhot: u32,
    pub yhot: u32,
    pub pixels: &'a [u8],
}

fn words<const N: usize>(bytes: &[u8]) -> Option<[u32; N]> {
    Some(
        bytes
            .as_chunks::<4>()
            .0
            .first_chunk::<N>()?
            .map(u32::from_le_bytes),
    )
}

pub(super) fn select(bytes: &[u8], target: u32) -> Option<Image<'_>> {
    let [magic, header, _, count] = words(bytes)?;
    if magic != u32::from_le_bytes(*b"Xcur") {
        return None;
    }
    let toc = bytes
        .get(header as usize..)?
        .get(..(count as usize).checked_mul(12)?)?;
    let mut nearest = None;
    for entry in toc.chunks_exact(12) {
        let [kind, _, offset] = words(entry)?;
        if kind != IMAGE_TYPE {
            continue;
        }
        // Validate even the unselected image chunks. A malformed theme
        // takes the existing fallback path, including a truncated last frame.
        let chunk = bytes.get(offset as usize..)?;
        let [36, IMAGE_TYPE, size, 1, width, height, xhot, yhot, _] = words(chunk)? else {
            return None;
        };
        if !(1..=0x7fff).contains(&width)
            || !(1..=0x7fff).contains(&height)
            || xhot > width
            || yhot > height
        {
            return None;
        }
        let pixels = chunk.get(36..)?.get(..(width * height * 4) as usize)?;
        let distance = size.abs_diff(target);
        if nearest.as_ref().is_none_or(|(best, _)| distance < *best) {
            nearest = Some((
                distance,
                Image {
                    width,
                    height,
                    xhot,
                    yhot,
                    pixels,
                },
            ));
        }
    }
    nearest.map(|(_, image)| image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(sizes: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut put = |words: &[u32]| bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        put(&[
            u32::from_le_bytes(*b"Xcur"),
            16,
            0x10000,
            sizes.len() as u32,
        ]);
        let mut offset = 16 + 12 * sizes.len() as u32;
        for size in sizes {
            put(&[IMAGE_TYPE, *size, offset]);
            offset += 36 + size * size * 4;
        }
        for (i, size) in sizes.iter().copied().enumerate() {
            bytes.extend(
                [36, IMAGE_TYPE, size, 1, size, size, size / 2, size / 3, 40]
                    .into_iter()
                    .flat_map(u32::to_le_bytes),
            );
            bytes.resize(bytes.len() + (4 * size * size) as usize, i as u8);
        }
        bytes
    }

    #[test]
    fn selection_matches_xcursor_including_ties_and_invalid_unselected_frames() {
        let mut data = fixture(&[8, 8, 16, 24, 16]);
        // The parser selects the nominal size in the chunk, not the TOC.
        data[20..24].copy_from_slice(&128u32.to_le_bytes());
        let reference = xcursor::parser::parse_xcursor(&data).unwrap();
        for target in [1, 8, 12, 16, 20, u32::MAX] {
            let old = reference
                .iter()
                .min_by_key(|i| i.size.abs_diff(target))
                .unwrap();
            let actual = select(&data, target).unwrap();
            assert_eq!(
                (actual.width, actual.height, actual.xhot, actual.yhot),
                (old.width, old.height, old.xhot, old.yhot)
            );
            assert_eq!(actual.pixels, old.pixels_rgba);
        }
        data.pop();
        assert!(select(&data, 8).is_none());
        assert!(xcursor::parser::parse_xcursor(&data).is_none());
    }

    #[test]
    #[ignore = "GPU-free cursor selection benchmark"]
    fn benchmark_cursor_selection() {
        use std::{hint::black_box, time::Instant};
        for sizes in [vec![24], vec![48; 64]] {
            let data = fixture(&sizes);
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..12 {
                for path in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    for _ in 0..32 {
                        if path == 0 {
                            let images = xcursor::parser::parse_xcursor(black_box(&data)).unwrap();
                            black_box(images.iter().min_by_key(|i| i.size.abs_diff(32)).unwrap());
                        } else {
                            black_box(select(black_box(&data), 32).unwrap());
                        }
                    }
                    if round >= 2 {
                        times[path].push(start.elapsed().as_nanos() / 32);
                    }
                }
            }
            let [before, after] = times.map(|mut t| {
                t.sort_unstable();
                (t[4] + t[5]) / 2
            });
            let allocated = sizes.iter().map(|s| 8 * s * s).sum::<u32>();
            eprintln!(
                "cursor selection frames={} decoded pixel bytes {allocated}->0, median ns {before}->{after}",
                sizes.len()
            );
        }
    }
}
