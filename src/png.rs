// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal dependency-free PNG writer for `wm-screenshot`.
//!
//! Emits a valid RGBA8 PNG using zlib *stored* (uncompressed) deflate blocks,
//! so no compressor dependency is needed. Files are larger than zopfli/libpng
//! output but decode everywhere; screenshots are throwaway verification
//! artifacts, not archival images.

use std::io::{self, Write};

/// Byte-indexed lookup table for the reflected CRC-32 polynomial
/// (0xEDB88320), built at compile time.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

// Slicing by four computes the contributions of four bytes independently,
// shortening the dependent lookup chain over large IDAT payloads.
const CRC32_SLICES: [[u32; 256]; 4] = {
    let mut table = [CRC32_TABLE; 4];
    let mut slice = 1;
    while slice < 4 {
        let mut i = 0;
        while i < 256 {
            let crc = table[slice - 1][i];
            table[slice][i] = (crc >> 8) ^ CRC32_TABLE[(crc & 255) as usize];
            i += 1;
        }
        slice += 1;
    }
    table
};

fn update_crc(mut crc: u32, data: &[u8]) -> u32 {
    let (words, tail) = data.as_chunks::<4>();
    for word in words {
        let [a, b, c, d] = (u32::from_le_bytes(*word) ^ crc).to_le_bytes();
        crc = CRC32_SLICES[3][a as usize]
            ^ CRC32_SLICES[2][b as usize]
            ^ CRC32_SLICES[1][c as usize]
            ^ CRC32_SLICES[0][d as usize];
    }
    for &byte in tail {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

fn update_adler(previous: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (previous & 0xffff, previous >> 16);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut impl Write, kind: &[u8; 4], payload: &[u8]) -> io::Result<()> {
    out.write_all(&(payload.len() as u32).to_be_bytes())?;
    out.write_all(kind)?;
    out.write_all(payload)?;
    out.write_all(&(!update_crc(update_crc(!0, kind), payload)).to_be_bytes())
}

/// PNG permits at most 2^31-1 bytes per chunk. Multiple IDAT chunks form a
/// single zlib stream, so even a large framebuffer can be emitted in one pass.
struct Idat<'a, W> {
    out: &'a mut W,
    remaining: u64,
    chunk_remaining: usize,
    crc: u32,
}

impl<W: Write> Idat<'_, W> {
    fn emit(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.chunk_remaining == 0 {
                self.chunk_remaining = self.remaining.min(i32::MAX as u64) as usize;
                self.out
                    .write_all(&(self.chunk_remaining as u32).to_be_bytes())?;
                self.out.write_all(b"IDAT")?;
                self.crc = update_crc(!0, b"IDAT");
            }
            let len = self.chunk_remaining.min(bytes.len());
            let (part, rest) = bytes.split_at(len);
            self.out.write_all(part)?;
            self.crc = update_crc(self.crc, part);
            self.chunk_remaining -= len;
            self.remaining -= len as u64;
            if self.chunk_remaining == 0 {
                self.out.write_all(&(!self.crc).to_be_bytes())?;
            }
            bytes = rest;
        }
        Ok(())
    }
}

const BLOCK: usize = u16::MAX as usize;
const TILE: usize = 16 * 1024;

/// Emit filtered scanlines without allocating a scanline or an image-sized
/// intermediate. A stored-block boundary can split a pixel or a filter byte
/// can begin a new block.
pub fn write_bgra(out: &mut impl Write, width: u32, height: u32, bgra: &[u8]) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid PNG image dimensions");
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(invalid());
    }
    let stride = (width as usize).checked_mul(4).ok_or_else(invalid)?;
    let pixels = stride.checked_mul(height as usize).ok_or_else(invalid)?;
    let bgra = bgra.get(..pixels).ok_or_else(invalid)?;
    let mut raw_left = (pixels as u64) + u64::from(height);
    let compressed = raw_left + raw_left.div_ceil(BLOCK as u64) * 5 + 6;
    let mut ihdr = [0u8; 13];
    ihdr[..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8..10].copy_from_slice(&[8, 6]);
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    chunk(out, b"IHDR", &ihdr)?;

    let mut idat = Idat {
        out,
        remaining: compressed,
        chunk_remaining: 0,
        crc: 0,
    };
    idat.emit(&[0x78, 0x01])?;
    let mut block_left = 0;
    let mut adler = 1;
    let mut emit_raw = |mut data: &[u8]| -> io::Result<()> {
        adler = update_adler(adler, data);
        while !data.is_empty() {
            if block_left == 0 {
                block_left = raw_left.min(BLOCK as u64) as usize;
                let len = block_left as u16;
                let [l, h] = len.to_le_bytes();
                idat.emit(&[u8::from(raw_left == block_left as u64), l, h, !l, !h])?;
            }
            let len = block_left.min(data.len());
            idat.emit(&data[..len])?;
            raw_left -= len as u64;
            block_left -= len;
            data = &data[len..];
        }
        Ok(())
    };

    let mut rgba = [0; TILE];
    for row in bgra.chunks_exact(stride) {
        emit_raw(&[0])?;
        for tile in row.chunks(TILE) {
            for (dst, src) in rgba.chunks_exact_mut(4).zip(tile.chunks_exact(4)) {
                dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
            }
            emit_raw(&rgba[..tile.len()])?;
        }
    }
    idat.emit(&adler.to_be_bytes())?;
    debug_assert_eq!(idat.remaining, 0);
    chunk(out, b"IEND", &[])
}

#[cfg(test)]
mod reference {
    use super::*;
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        // The CRC covers type + data; hash them in place instead of copying the
        // payload just to concatenate.
        let start = out.len() - payload.len() - 4;
        let mut crc = !0u32;
        for &byte in &out[start..] {
            crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
    }

    /// zlib stream with stored deflate blocks (max 65535 bytes each).
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
        out.extend_from_slice(&[0x78, 0x01]);
        let mut chunks = data.chunks(65535).peekable();
        // An empty input still needs one final stored block.
        if chunks.peek().is_none() {
            out.extend_from_slice(&[0x01, 0, 0, 0xff, 0xff]);
        }
        while let Some(block) = chunks.next() {
            out.push(if chunks.peek().is_none() { 0x01 } else { 0x00 });
            let len = block.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(block);
        }
        out.extend_from_slice(&update_adler(1, data).to_be_bytes());
        out
    }

    /// Encodes `rgba` (row-major, 4 bytes/pixel) as a complete PNG.
    pub fn encode_rgba(width: u32, height: u32, rgba: &[u8]) -> std::io::Result<Vec<u8>> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| std::io::Error::other("png: pixel buffer size overflow"))?;
        if rgba.len() < expected || width == 0 || height == 0 {
            return Err(std::io::Error::other("png: pixel buffer size mismatch"));
        }

        // Raw scanlines, each prefixed with filter type 0 (None).
        let stride = width as usize * 4;
        let mut raw = Vec::with_capacity(expected + height as usize);
        for row in 0..height as usize {
            raw.push(0);
            raw.extend_from_slice(&rgba[row * stride..row * stride + stride]);
        }

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        // 8-bit, color type 6 (RGBA), deflate, adaptive filtering, no interlace.
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

        let mut out = Vec::with_capacity(raw.len() + 1024);
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &zlib_stored(&raw));
        chunk(&mut out, b"IEND", &[]);

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{hint::black_box, time::Instant};

    fn native_pixels(w: u32, h: u32) -> Vec<u8> {
        (0..w as usize * h as usize * 4)
            .map(|i| ((i ^ (i >> 11)) as u8).wrapping_mul(37))
            .collect()
    }

    fn previous_png(w: u32, h: u32, bgra: &[u8]) -> Vec<u8> {
        let mut rgba = bgra.to_vec();
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        reference::encode_rgba(w, h, &rgba).unwrap()
    }

    #[test]
    fn checksums_match_known_vectors_across_updates() {
        assert_eq!(!update_crc(update_crc(!0, b"1234"), b"56789"), 0xcbf43926);
        assert_eq!(update_adler(update_adler(1, b"Wiki"), b"pedia"), 0x11e60398);
    }

    #[test]
    fn streamed_png_matches_reference_across_rows_and_blocks() {
        // 5 filtered bytes per row times 13107 ends exactly at 65535.
        // Wider images split a pixel, a scanline, and the conversion tile.
        for (w, h) in [
            (1, 1),
            (2, 2),
            (1, 13107),
            (1, 13108),
            (16383, 3),
            (20001, 3),
        ] {
            let pixels = native_pixels(w, h);
            let mut actual = Vec::new();
            write_bgra(&mut actual, w, h, &pixels).unwrap();
            assert_eq!(actual, previous_png(w, h, &pixels));
        }
    }

    #[test]
    fn rejects_invalid_dimensions_before_writing() {
        for (w, h) in [(2, 2), (0, 1), (1, 0), (u32::MAX, u32::MAX)] {
            let mut bytes = Vec::new();
            assert!(write_bgra(&mut bytes, w, h, &[0; 4]).is_err());
            assert!(bytes.is_empty());
        }
    }

    #[derive(Default)]
    struct CountSink(usize);

    impl Write for CountSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += black_box(buf).len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    #[ignore = "GPU-free PNG encoding benchmark"]
    fn benchmark_png() {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let bgra = native_pixels(w, h);
            let mut times = [Vec::new(), Vec::new()];
            let raw = bgra.len() + h as usize;
            let zlib = raw + raw.div_ceil(BLOCK) * 5 + 6;
            for round in 0..8 {
                for path in [round % 2, 1 - round % 2] {
                    let mut sink = CountSink::default();
                    let start = Instant::now();
                    if path == 0 {
                        sink.write_all(&previous_png(w, h, &bgra)).unwrap();
                    } else {
                        let mut out = io::BufWriter::new(&mut sink);
                        write_bgra(&mut out, w, h, &bgra).unwrap();
                        out.flush().unwrap();
                    }
                    let elapsed = start.elapsed();
                    assert_eq!(sink.0, zlib + 57);
                    if round >= 2 {
                        times[path].push(elapsed.as_micros());
                    }
                }
            }
            times.iter_mut().for_each(|t| t.sort_unstable());
            eprintln!(
                "PNG {w}x{h} median us baseline={} streaming={} output={} baseline full payloads (RGBA/raw/zlib/PNG)={}/{}/{}/{} streaming scratch={} + BufWriter",
                (times[0][2] + times[0][3]) / 2,
                (times[1][2] + times[1][3]) / 2,
                zlib + 57,
                bgra.len(),
                raw,
                zlib,
                zlib + 57,
                TILE
            );
        }
    }
}
