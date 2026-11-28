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

// Slicing by eight computes the contributions of eight bytes independently,
// shortening the dependent lookup chain over large IDAT payloads.
const CRC32_SLICES: [[u32; 256]; 8] = {
    let mut table = [CRC32_TABLE; 8];
    let mut slice = 1;
    while slice < 8 {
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
    let (words, tail) = data.as_chunks::<8>();
    for word in words {
        let [a, b, c, d] =
            (u32::from_le_bytes([word[0], word[1], word[2], word[3]]) ^ crc).to_le_bytes();
        let [e, f, g, h] = u32::from_le_bytes([word[4], word[5], word[6], word[7]]).to_le_bytes();
        crc = CRC32_SLICES[7][a as usize]
            ^ CRC32_SLICES[6][b as usize]
            ^ CRC32_SLICES[5][c as usize]
            ^ CRC32_SLICES[4][d as usize]
            ^ CRC32_SLICES[3][e as usize]
            ^ CRC32_SLICES[2][f as usize]
            ^ CRC32_SLICES[1][g as usize]
            ^ CRC32_SLICES[0][h as usize];
    }
    for &byte in tail {
        crc = CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

fn update_adler(previous: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (previous & 0xffff, previous >> 16);
    // 5552 bytes is the largest run before u32 overflow; the modulo is deferred
    // to chunk ends. Sixteen-byte blocks carry no dependency between lanes, so
    // the weighted sum vectorises where the byte-wise recurrence cannot.
    for chunk in data.chunks(5552) {
        let (blocks, tail) = chunk.as_chunks::<16>();
        for block in blocks {
            let (mut sum, mut weighted) = (0u32, 0u32);
            for (k, &byte) in block.iter().enumerate() {
                sum += u32::from(byte);
                weighted += (16 - k as u32) * u32::from(byte);
            }
            b += 16 * a + weighted;
            a += sum;
        }
        for &byte in tail {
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
///
/// Tiny screenshots use this stored encoder directly.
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

// Compressed path: deflate with fixed Huffman codes (RFC 1951 3.2.6) and an
// LZ77 tuned for screen content. No dynamic trees: flat UI is dominated by long
// matches, where fixed codes already reach ~1:150 and tree building would cost
// more than it saves.

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Huffman codes go out MSB first, the bit buffer fills LSB first.
const fn reversed(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (32 - len)
}

/// Fixed literal/length codes as `bit-reversed code | length << 16`.
const FIXED_LIT: [u32; 288] = {
    let mut table = [0u32; 288];
    let mut sym = 0u32;
    while sym < 288 {
        let (code, len) = if sym < 144 {
            (0x30 + sym, 8)
        } else if sym < 256 {
            (0x190 + sym - 144, 9)
        } else if sym < 280 {
            (sym - 256, 7)
        } else {
            (0xc0 + sym - 280, 8)
        };
        table[sym as usize] = reversed(code, len) | (len << 16);
        sym += 1;
    }
    table
};

/// Per match length: length code plus extra bits already merged, same packing.
const LEN_CODES: [u32; 259] = {
    let mut table = [0u32; 259];
    let mut sym = 0;
    let mut len = 3;
    while len <= 258 {
        while sym < 28 && LEN_BASE[sym + 1] as usize <= len {
            sym += 1;
        }
        let lit = FIXED_LIT[257 + sym];
        let code_len = lit >> 16;
        let extra = len as u32 - LEN_BASE[sym] as u32;
        let bits = (lit & 0xffff) | (extra << code_len);
        table[len] = bits | ((code_len + LEN_EXTRA[sym] as u32) << 16);
        len += 1;
    }
    table
};

const REV5: [u8; 30] = {
    let mut table = [0u8; 30];
    let mut sym = 0;
    while sym < 30 {
        table[sym] = reversed(sym as u32, 5) as u8;
        sym += 1;
    }
    table
};

/// Fixed distance code (5 bits) plus extra bits for `1 <= dist <= 32768`.
#[inline(always)]
fn dist_code(dist: usize) -> (u32, u32) {
    let d = dist as u32;
    if d <= 4 {
        return (u32::from(REV5[d as usize - 1]), 5);
    }
    let m = d - 1;
    let k = 31 - m.leading_zeros();
    let sym = 2 * k + ((m >> (k - 1)) & 1);
    let extra = m & ((1 << (k - 1)) - 1);
    (u32::from(REV5[sym as usize]) | (extra << 5), 4 + k)
}

const SEG: usize = 32 * 1024;
const WINDOW: usize = 32 * 1024;
const BUF_LEN: usize = 1 << 20;
/// Compressed bytes are buffered until this much is ready for one IDAT chunk;
/// the length of a chunk must be known before its payload is written.
const FLUSH: usize = 128 * 1024;
/// A segment never expands beyond 9/8 (all literals) or SEG + 5 (stored).
const OUT_LEN: usize = FLUSH + 2 * SEG + 64;
const HASH_BITS: u32 = 13;

/// LSB-first bit buffer over a fixed byte buffer. Eight bytes are stored after
/// every put and `pos` only advances past whole bytes, so there is no branch.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    pos: usize,
    acc: u64,
    n: u32,
}

impl Bits {
    #[inline(always)]
    fn put(&mut self, bits: u32, len: u32) {
        self.acc |= u64::from(bits) << self.n;
        self.n += len;
        self.out[self.pos..self.pos + 8].copy_from_slice(&self.acc.to_le_bytes());
        self.pos += (self.n >> 3) as usize;
        self.acc >>= self.n & 56;
        self.n &= 7;
    }

    fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 8 - self.n);
        }
    }

    fn stored(&mut self, data: &[u8], last: bool) {
        self.put(u32::from(last), 3);
        self.align();
        let len = data.len() as u32;
        self.put(len | ((!len & 0xffff) << 16), 32);
        self.out[self.pos..self.pos + data.len()].copy_from_slice(data);
        self.pos += data.len();
    }
}

#[inline(always)]
fn load32(buf: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(buf[i..i + 4].try_into().unwrap())
}

/// Length of the common run of `buf[i..]` and `buf[i - dist..]`, up to `max`.
/// `dist < 8` overlaps, which is exactly deflate's run-length semantics.
#[inline(always)]
fn match_len(buf: &[u8], i: usize, dist: usize, max: usize) -> usize {
    let mut len = 0;
    while len + 8 <= max {
        let a = u64::from_le_bytes(buf[i + len..i + len + 8].try_into().unwrap());
        let b = u64::from_le_bytes(buf[i + len - dist..i + len - dist + 8].try_into().unwrap());
        if a != b {
            return len + ((a ^ b).trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < max && buf[i + len] == buf[i + len - dist] {
        len += 1;
    }
    len
}

/// Uncompressed stream history plus the current segment. Index 0 is the first
/// stream byte, so any distance up to the index is valid; `abs` maps indexes
/// to a wrapping stream position for the hash table.
struct Window<'a> {
    buf: &'a [u8],
    abs: u32,
    /// Distance to the same byte one scanline up (filter byte included).
    row: usize,
}

/// Cheap screen: samples every 32nd position for a pixel repeat (left, or
/// above). Noise hits ~never, flat UI hits most; a quarter is the cut-off.
fn compressible(win: &Window, start: usize, end: usize) -> bool {
    let (mut hits, mut total) = (0, 0);
    let mut i = start.max(4);
    while i + 4 <= end {
        let cur = load32(win.buf, i);
        let left = (cur ^ load32(win.buf, i - 4)) & 0x00ff_ffff == 0;
        let up = win.row <= WINDOW && i >= win.row && cur == load32(win.buf, i - win.row);
        hits += usize::from(left || up);
        total += 1;
        i += 32;
    }
    hits * 4 >= total
}

/// Greedy LZ77, priority: distance 4 (pixel run), one scanline up, then a
/// single-entry hash of 4 bytes for repeated glyphs and icons. The hash is
/// only consulted and updated at literal positions, so long matches cost
/// nothing; a growing step skips ahead through incompressible stretches.
fn encode_block(
    bits: &mut Bits,
    table: &mut [u32; 1 << HASH_BITS],
    win: &Window,
    start: usize,
    end: usize,
) {
    let buf = win.buf;
    let row_ok = win.row <= WINDOW;
    let (mut i, mut misses) = (start, 0usize);
    while i < end {
        let max = (end - i).min(258);
        let cur = load32(buf, i);
        let (mut len, mut dist) = (0, 0);
        if i >= 4 && (cur ^ load32(buf, i - 4)) & 0x00ff_ffff == 0 {
            let l = match_len(buf, i, 4, max);
            if l >= 3 {
                (len, dist) = (l, 4);
            }
        }
        if row_ok && len < 258 && i >= win.row && cur == load32(buf, i - win.row) {
            let l = match_len(buf, i, win.row, max);
            if l >= 4 && (len < 4 || l >= len + 8) {
                (len, dist) = (l, win.row);
            }
        }
        if len < 4 {
            let h = (cur.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize;
            let here = win.abs.wrapping_add(i as u32);
            let d = here.wrapping_sub(table[h]) as usize;
            table[h] = here;
            if (1..=WINDOW.min(i)).contains(&d) {
                let l = match_len(buf, i, d, max);
                if l >= 6 {
                    (len, dist) = (l, d);
                }
            }
        }
        if len >= 3 {
            let lc = LEN_CODES[len];
            let (dbits, dlen) = dist_code(dist);
            let llen = lc >> 16;
            bits.put((lc & 0xffff) | (dbits << llen), llen + dlen);
            i += len;
            misses = 0;
        } else {
            let step = ((misses >> 5).min(7) + 1).min(end - i);
            for &byte in &buf[i..i + step] {
                let lit = FIXED_LIT[byte as usize];
                bits.put(lit & 0xffff, lit >> 16);
            }
            i += step;
            misses += 1;
        }
    }
}

/// Each file-encoding slot retains its buffers across screenshots. All
/// buffers stay empty until the first image large enough for compression.
#[derive(Default)]
pub(crate) struct Encoder {
    bits: Bits,
    window: Vec<u8>,
    table: Option<Box<[u32; 1 << HASH_BITS]>>,
}

impl Encoder {
    /// Same PNG as [`write_bgra`] decodes to, but zlib-compressed: each 32 KiB of
    /// the filtered stream becomes one fixed-Huffman block, or a stored block when
    /// screening or the result shows it would barely shrink. Identical rows
    /// outside the DEFLATE window use the PNG Up filter (all zero differences).
    pub(crate) fn write(
        &mut self,
        out: &mut impl Write,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> io::Result<()> {
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidInput, "invalid PNG image dimensions");
        if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
            return Err(invalid());
        }
        let stride = (width as usize).checked_mul(4).ok_or_else(invalid)?;
        let pixels = stride.checked_mul(height as usize).ok_or_else(invalid)?;
        let bgra = bgra.get(..pixels).ok_or_else(invalid)?;
        if pixels < 64 * 1024 {
            return write_bgra(out, width, height, bgra);
        }
        let mut ihdr = [0u8; 13];
        ihdr[..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8..10].copy_from_slice(&[8, 6]);
        out.write_all(b"\x89PNG\r\n\x1a\n")?;
        chunk(out, b"IHDR", &ihdr)?;

        let bits = &mut self.bits;
        bits.out.resize(OUT_LEN, 0);
        (bits.pos, bits.acc, bits.n) = (0, 0, 0);
        bits.put(0x0178, 16);
        let buf = &mut self.window;
        buf.resize(BUF_LEN + 16, 0);
        let table = self
            .table
            .get_or_insert_with(|| Box::new([0; 1 << HASH_BITS]));
        table.fill(0);
        let (mut head, mut abs, mut adler) = (0usize, 0u32, 1u32);
        let (mut row, mut off) = (0usize, 0usize);
        let mut up = false;
        while row < height as usize {
            if head + SEG + 8 > BUF_LEN {
                // Slide the window: keep only what a match can still reach.
                let keep = head.min(WINDOW);
                buf.copy_within(head - keep..head, 0);
                abs = abs.wrapping_add((head - keep) as u32);
                head = keep;
            }
            // Fill one segment with whole scanline pieces; a piece is cut on a pixel
            // boundary when the scanline does not fit the remaining room.
            let start = head;
            let mut end = start;
            while end - start < SEG && row < height as usize {
                let first = usize::from(off == 0);
                let room = SEG - (end - start);
                let take = if stride - off + first <= room {
                    stride - off
                } else {
                    (room - first) & !3
                };
                if take == 0 {
                    break;
                }
                if first == 1 {
                    up = stride >= WINDOW
                        && row != 0
                        && bgra[row * stride..][..stride] == bgra[(row - 1) * stride..][..stride];
                    buf[end] = if up { 2 } else { 0 };
                    end += 1;
                }
                if up {
                    buf[end..end + take].fill(0);
                } else {
                    let src = &bgra[row * stride + off..][..take];
                    for (dst, px) in buf[end..end + take]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        let p = u32::from_le_bytes(*px);
                        *dst =
                            ((p & 0xff00_ff00) | (p.rotate_left(16) & 0x00ff_00ff)).to_le_bytes();
                    }
                }
                end += take;
                off += take;
                if off == stride {
                    (row, off) = (row + 1, 0);
                }
            }
            let last = row == height as usize;
            adler = update_adler(adler, &buf[start..end]);
            if bits.pos >= FLUSH {
                chunk(out, b"IDAT", &bits.out[..bits.pos])?;
                bits.pos = 0;
            }
            let win = Window {
                buf,
                abs,
                row: stride + 1,
            };
            let saved = (bits.pos, bits.acc, bits.n);
            let mut done = false;
            if compressible(&win, start, end) {
                bits.put(if last { 3 } else { 2 }, 3);
                encode_block(bits, table, &win, start, end);
                bits.put(0, 7);
                // Keep it only if clearly smaller than the stored block.
                done = (bits.pos - saved.0) * 16 <= (end - start) * 15;
                if !done {
                    (bits.pos, bits.acc, bits.n) = saved;
                }
            }
            if !done {
                bits.stored(&buf[start..end], last);
            }
            head = end;
        }
        bits.align();
        bits.put(adler.swap_bytes(), 32);
        chunk(out, b"IDAT", &bits.out[..bits.pos])?;
        chunk(out, b"IEND", &[])
    }
}

#[cfg(test)]
fn write_bgra_compressed(
    out: &mut impl Write,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> io::Result<()> {
    Encoder::default().write(out, width, height, bgra)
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

    // ---- compressed encoder: independent decoder and frame generators ----

    fn crc_bitwise(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn adler_naive(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u64, 0u64);
        for &byte in data {
            a = (a + u64::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        ((b << 16) | a) as u32
    }

    struct BitReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl BitReader<'_> {
        fn bits(&mut self, n: u32) -> u32 {
            let mut value = 0;
            for k in 0..n {
                let byte = self.data[self.pos >> 3];
                value |= u32::from((byte >> (self.pos & 7)) & 1) << k;
                self.pos += 1;
            }
            value
        }

        /// Fixed-Huffman literal/length symbol; codes arrive MSB first.
        fn fixed_symbol(&mut self) -> usize {
            let mut code = 0;
            for len in 1..=9 {
                code = (code << 1) | self.bits(1) as usize;
                match (len, code) {
                    (7, 0..=0x17) => return 256 + code,
                    (8, 0x30..=0xbf) => return code - 0x30,
                    (8, 0xc0..=0xc7) => return 280 + code - 0xc0,
                    (9, 0x190..=0x1ff) => return 144 + code - 0x190,
                    _ => {}
                }
            }
            panic!("invalid fixed Huffman code");
        }
    }

    /// Minimal inflate: stored and fixed-Huffman blocks only. Returns the
    /// output and the number of input bytes consumed.
    fn inflate(data: &[u8]) -> (Vec<u8>, usize) {
        const DIST_BASE: [u32; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025,
            1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
        ];
        const DIST_EXTRA: [u32; 30] = [
            0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12,
            12, 13, 13,
        ];
        let mut out: Vec<u8> = Vec::new();
        let mut r = BitReader { data, pos: 0 };
        loop {
            let last = r.bits(1) == 1;
            match r.bits(2) {
                0 => {
                    r.pos = r.pos.next_multiple_of(8);
                    let (len, nlen) = (r.bits(16), r.bits(16));
                    assert_eq!(nlen, !len & 0xffff, "stored LEN/NLEN mismatch");
                    let at = r.pos >> 3;
                    out.extend_from_slice(&data[at..at + len as usize]);
                    r.pos += len as usize * 8;
                }
                1 => loop {
                    let sym = r.fixed_symbol();
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let i = sym - 257;
                        assert!(i < 29, "bad length symbol");
                        let len = LEN_BASE[i] as usize + r.bits(u32::from(LEN_EXTRA[i])) as usize;
                        let mut d = 0;
                        for _ in 0..5 {
                            d = (d << 1) | r.bits(1) as usize;
                        }
                        assert!(d < 30, "bad distance symbol");
                        let dist = (DIST_BASE[d] + r.bits(DIST_EXTRA[d])) as usize;
                        assert!(dist <= out.len(), "distance before stream start");
                        for _ in 0..len {
                            out.push(out[out.len() - dist]);
                        }
                    }
                },
                kind => panic!("unsupported block type {kind}"),
            }
            if last {
                return (out, r.pos.div_ceil(8));
            }
        }
    }

    struct Decoded {
        width: u32,
        height: u32,
        raw: Vec<u8>,
        idat_sizes: Vec<usize>,
    }

    /// Verifies signature, every chunk CRC, chunk order, zlib header and
    /// Adler-32 trailer, then inflates the concatenated IDAT payloads.
    fn decode_png(png: &[u8]) -> Decoded {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let (mut at, mut idat, mut sizes) = (8, Vec::new(), Vec::new());
        let (mut header, mut seen_end) = (None, false);
        while at < png.len() {
            assert!(!seen_end, "data after IEND");
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = png[at + 4..at + 8].try_into().unwrap();
            let payload = &png[at + 8..at + 8 + len];
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc_bitwise(&png[at + 4..at + 8 + len]), "chunk CRC");
            match &kind {
                b"IHDR" => {
                    assert!(at == 8 && len == 13);
                    assert_eq!(&payload[8..], &[8, 6, 0, 0, 0]);
                    header = Some((
                        u32::from_be_bytes(payload[..4].try_into().unwrap()),
                        u32::from_be_bytes(payload[4..8].try_into().unwrap()),
                    ));
                }
                b"IDAT" => {
                    assert!(header.is_some() && len > 0);
                    idat.extend_from_slice(payload);
                    sizes.push(len);
                }
                b"IEND" => {
                    assert_eq!(len, 0);
                    seen_end = true;
                }
                _ => panic!("unexpected chunk"),
            }
            at += 12 + len;
        }
        assert!(seen_end);
        let (width, height) = header.unwrap();
        assert!(idat[0] == 0x78 && (u32::from(idat[0]) * 256 + u32::from(idat[1])) % 31 == 0);
        let (raw, used) = inflate(&idat[2..]);
        assert_eq!(idat.len(), 2 + used + 4, "trailing bytes after deflate");
        let adler = u32::from_be_bytes(idat[idat.len() - 4..].try_into().unwrap());
        assert_eq!(adler, adler_naive(&raw), "Adler-32");
        Decoded {
            width,
            height,
            raw,
            idat_sizes: sizes,
        }
    }

    fn rng(state: &mut u64) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 32) as u32
    }

    fn solid(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        px.repeat(w as usize * h as usize)
    }

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&[
                    (x * 255 / w) as u8,
                    (y * 255 / h) as u8,
                    (x + y) as u8,
                    255,
                ]);
            }
        }
        v
    }

    fn alpha_frame(w: u32, h: u32) -> Vec<u8> {
        let mut v = gradient(w, h);
        for (i, px) in v.chunks_exact_mut(4).enumerate() {
            px[3] = match (i / w as usize) % 3 {
                0 => 0,
                1 => (i % w as usize) as u8,
                _ => 255,
            };
        }
        v
    }

    fn noise(w: u32, h: u32, seed: u64) -> Vec<u8> {
        let mut s = seed | 1;
        (0..w as usize * h as usize * 4)
            .map(|_| rng(&mut s) as u8)
            .collect()
    }

    fn fill_rect(v: &mut [u8], w: u32, rect: (u32, u32, u32, u32), color: [u8; 4]) {
        let (x0, y0, x1, y1) = rect;
        for y in y0..y1 {
            for x in x0..x1.min(w) {
                let at = (y as usize * w as usize + x as usize) * 4;
                if let Some(px) = v.get_mut(at..at + 4) {
                    px.copy_from_slice(&color);
                }
            }
        }
    }

    /// Desktop-like frame: flat background, panels with borders, a gradient
    /// bar, and a text-like grid of 8x16 cells drawn from 40 repeated glyphs.
    fn ui(w: u32, h: u32) -> Vec<u8> {
        let mut v = solid(w, h, [0x2e, 0x2a, 0x28, 0xff]);
        let panels = [
            (w / 20, h / 12, w * 11 / 20, h * 10 / 12),
            (w * 12 / 20, h / 8, w * 19 / 20, h / 2),
            (w * 12 / 20, h * 11 / 20, w * 19 / 20, h * 11 / 12),
        ];
        for (n, &(x0, y0, x1, y1)) in panels.iter().enumerate() {
            fill_rect(&mut v, w, (x0, y0, x1, y1), [0x50, 0x4c, 0x48, 0xff]);
            fill_rect(
                &mut v,
                w,
                (x0 + 1, y0 + 1, x1.saturating_sub(1), y1.saturating_sub(1)),
                [0x20, 0x20, 0x24, 0xff],
            );
            fill_rect(
                &mut v,
                w,
                (x0 + 1, y0 + 1, x1.saturating_sub(1), y0 + 24),
                [0x38, 0x3a, 0x40, 0xff],
            );
            let mut seed = 0x1234_5678_9abc_def0 ^ n as u64;
            let (mut cell, cols) = (0u32, (x1 - x0).saturating_sub(32) / 8);
            let rows = (y1 - y0).saturating_sub(48) / 16;
            for gy in 0..rows {
                for gx in 0..cols.min(if n == 0 { 90 } else { 40 }) {
                    cell += 1;
                    let glyph = rng(&mut seed) % 56;
                    if glyph >= 40 {
                        continue; // blank cell
                    }
                    for py in 2..14 {
                        for px in 1..7 {
                            let hash =
                                (glyph * 40503 + py * 131 + px * 7919).wrapping_mul(2_654_435_761);
                            if hash >> 29 < 3 {
                                let (x, y) = (x0 + 16 + gx * 8 + px, y0 + 40 + gy * 16 + py);
                                fill_rect(
                                    &mut v,
                                    w,
                                    (x, y, x + 1, y + 1),
                                    [0xdd, 0xdd, 0xd0, 0xff],
                                );
                            }
                        }
                    }
                }
            }
            let _ = cell;
        }
        let bar_y = h * 11 / 12 + 4;
        for y in bar_y..(bar_y + 20).min(h) {
            for x in 0..w {
                let at = (y as usize * w as usize + x as usize) * 4;
                v[at..at + 4].copy_from_slice(&[(x * 255 / w) as u8, 0x60, 0xc0, 0xff]);
            }
        }
        v
    }

    /// A noisy band (think video) inside otherwise flat UI.
    fn mixed(w: u32, h: u32) -> Vec<u8> {
        let mut v = ui(w, h);
        let band = noise(w, h / 8, 7);
        let at = (h / 3) as usize * w as usize * 4;
        v[at..at + band.len()].copy_from_slice(&band);
        v
    }

    fn expected_raw(w: u32, h: u32, bgra: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        for row in bgra.chunks_exact(w as usize * 4).take(h as usize) {
            raw.push(0);
            for px in row.chunks_exact(4) {
                raw.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        raw
    }

    /// Round-trips through the independent decoder, checks the header bytes
    /// against the stored encoder, and returns (compressed, stored) lengths.
    fn check_compressed(w: u32, h: u32, bgra: &[u8]) -> (usize, usize) {
        let mut png = Vec::new();
        write_bgra_compressed(&mut png, w, h, bgra).unwrap();
        let mut stored = Vec::new();
        write_bgra(&mut stored, w, h, bgra).unwrap();
        assert_eq!(png[..33], stored[..33], "signature + IHDR chunk");
        assert_eq!(png[png.len() - 12..], stored[stored.len() - 12..], "IEND");
        let mut decoded = decode_png(&png);
        let row = w as usize * 4 + 1;
        for y in 0..h as usize {
            let start = y * row;
            if decoded.raw[start] == 2 {
                assert!(y > 0);
                decoded.raw[start] = 0;
                for i in start + 1..start + row {
                    decoded.raw[i] = decoded.raw[i].wrapping_add(decoded.raw[i - row]);
                }
            }
        }
        assert_eq!((decoded.width, decoded.height), (w, h));
        assert!(
            decoded.raw == expected_raw(w, h, bgra),
            "{w}x{h} pixels differ"
        );
        assert!(
            png.len() <= stored.len() + stored.len() / 100 + 64,
            "{w}x{h} worse than stored: {} vs {}",
            png.len(),
            stored.len()
        );
        (png.len(), stored.len())
    }

    #[test]
    fn fast_checksums_match_bitwise_reference() {
        let data = noise(129, 33, 99);
        for split in [0, 1, 7, 8, 9, 100, 5552, 5553, data.len()] {
            let split = split.min(data.len());
            let crc = update_crc(update_crc(!0, &data[..split]), &data[split..]);
            assert_eq!(!crc, crc_bitwise(&data), "crc split {split}");
            let adler = update_adler(update_adler(1, &data[..split]), &data[split..]);
            assert_eq!(adler, adler_naive(&data), "adler split {split}");
        }
        let ones = vec![255u8; 40_000];
        assert_eq!(update_adler(1, &ones), adler_naive(&ones));
    }

    #[test]
    fn compressed_png_roundtrips_pixel_identical() {
        for (w, h) in [(1, 1), (1, 2), (3, 7), (17, 5), (64, 48), (200, 150)] {
            let frames = [
                solid(w, h, [10, 20, 30, 255]),
                gradient(w, h),
                ui(w, h),
                noise(w, h, u64::from(w * h)),
                mixed(w, h),
                alpha_frame(w, h),
            ];
            for frame in &frames {
                check_compressed(w, h, frame);
            }
        }
    }

    #[test]
    fn tiny_png_uses_stored_bytes_and_wide_repeated_rows_use_up() {
        let pixels = noise(63, 64, 3);
        let (mut tiny, mut stored) = (Vec::new(), Vec::new());
        let mut encoder = Encoder::default();
        encoder.write(&mut tiny, 63, 64, &pixels).unwrap();
        assert!(
            encoder.window.is_empty() && encoder.bits.out.is_empty() && encoder.table.is_none()
        );
        write_bgra(&mut stored, 63, 64, &pixels).unwrap();
        assert_eq!(tiny, stored);
        let pixels = noise(8192, 1, 7).repeat(16);
        let (compressed, stored) = check_compressed(8192, 16, &pixels);
        assert!(compressed < stored / 10);
    }

    #[test]
    fn compressed_png_handles_wide_and_tall_rows() {
        // Stride 32800 > 32768 disables the row match; 20001 px spans pieces.
        for (w, h) in [(8200, 6), (20001, 3), (1, 13108), (4097, 9)] {
            check_compressed(w, h, &ui(w, h));
            check_compressed(w, h, &solid(w, h, [1, 2, 3, 4]));
            check_compressed(w, h, &noise(w, h, 5));
        }
    }

    #[test]
    fn compressed_png_slides_window_and_bounds_chunks() {
        // 700x400 is 1.1 MB of stream: past the 1 MiB buffer, so the window
        // slides; its noisy twin must split into several bounded IDAT chunks.
        let (w, h) = (700, 400);
        check_compressed(w, h, &mixed(w, h));
        let mut png = Vec::new();
        write_bgra_compressed(&mut png, w, h, &noise(w, h, 3)).unwrap();
        let decoded = decode_png(&png);
        assert!(decoded.idat_sizes.len() >= 4);
        assert!(decoded.idat_sizes.iter().all(|&n| n <= OUT_LEN));
    }

    #[test]
    fn compressed_png_shrinks_flat_and_ui_frames() {
        let (w, h) = (640, 360);
        let (solid_len, stored) = check_compressed(w, h, &solid(w, h, [5, 6, 7, 255]));
        assert!(solid_len * 100 < stored, "solid {solid_len} vs {stored}");
        let (ui_len, stored) = check_compressed(w, h, &ui(w, h));
        assert!(ui_len * 8 < stored, "ui {ui_len} vs {stored}");
        let (mixed_len, stored) = check_compressed(w, h, &mixed(w, h));
        assert!(mixed_len * 3 < stored, "mixed {mixed_len} vs {stored}");
    }

    #[test]
    fn compressed_png_rejects_invalid_dimensions_before_writing() {
        for (w, h) in [(2, 2), (0, 1), (1, 0), (u32::MAX, u32::MAX)] {
            let mut bytes = Vec::new();
            assert!(write_bgra_compressed(&mut bytes, w, h, &[0; 4]).is_err());
            assert!(bytes.is_empty());
        }
    }

    /// On-CPU nanoseconds of this thread (Linux schedstat), immune to the
    /// scheduler noise of a loaded machine; wall clock where unavailable.
    fn thread_ns(wall: Instant) -> u128 {
        std::fs::read_to_string("/proc/thread-self/schedstat")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse().ok())
            .unwrap_or_else(|| wall.elapsed().as_nanos())
    }

    #[test]
    #[ignore = "GPU-free PNG compression benchmark"]
    fn benchmark_png_compressed() {
        let dump = std::env::var_os("PNG_BENCH_OUT").map(std::path::PathBuf::from);
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let frames = [
                ("solid", solid(w, h, [0x30, 0x30, 0x38, 255])),
                ("ui", ui(w, h)),
                ("mixed", mixed(w, h)),
                ("noise", noise(w, h, 11)),
            ];
            for (name, bgra) in &frames {
                let mut times = [Vec::new(), Vec::new()];
                let mut wall_min = [u128::MAX; 2];
                let mut sizes = [0; 2];
                for round in 0..11 {
                    for path in [round % 2, 1 - round % 2] {
                        let mut sink = CountSink::default();
                        let wall = Instant::now();
                        let start = thread_ns(wall);
                        let mut out = io::BufWriter::new(&mut sink);
                        if path == 0 {
                            write_bgra(&mut out, w, h, bgra).unwrap();
                        } else {
                            write_bgra_compressed(&mut out, w, h, bgra).unwrap();
                        }
                        out.flush().unwrap();
                        drop(out);
                        let elapsed = thread_ns(wall) - start;
                        wall_min[path] = wall_min[path].min(wall.elapsed().as_micros());
                        sizes[path] = sink.0;
                        if round >= 2 {
                            times[path].push(elapsed / 1000);
                        }
                    }
                }
                times.iter_mut().for_each(|t| t.sort_unstable());
                let median = |path: usize| times[path][times[path].len() / 2];
                eprintln!(
                    "PNG {w}x{h} {name}: stored {} B {} us (wall min {}), compressed {} B {} us (wall min {}), {:.1}x smaller, {:.2}x cpu",
                    sizes[0],
                    median(0),
                    wall_min[0],
                    sizes[1],
                    median(1),
                    wall_min[1],
                    sizes[0] as f64 / sizes[1] as f64,
                    median(1) as f64 / median(0) as f64,
                );
                if let Some(dir) = &dump {
                    for (tag, path) in [("stored", 0), ("compressed", 1)] {
                        let mut file = Vec::new();
                        if path == 0 {
                            write_bgra(&mut file, w, h, bgra).unwrap();
                        } else {
                            write_bgra_compressed(&mut file, w, h, bgra).unwrap();
                        }
                        std::fs::write(dir.join(format!("{name}_{w}x{h}_{tag}.png")), file)
                            .unwrap();
                    }
                }
            }
        }
    }
}
