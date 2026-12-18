//! ODB++ v8.1 archive codec and read-back parser for verification.
//!
//! Written independently from the public ODB++ v8.1 format specification,
//! POSIX ustar tar specification, RFC 1952 (GZIP) and RFC 1951 (DEFLATE).
//! No other tool's reader or writer was consulted.
//!
//! Every function is bounded, deterministic and panic-free.
use crate::drills::{DrillHit, Feature as DrillFeature};
use crate::outline::{Contour as OutlineContour, Edge as OutlineEdge};
use crate::polygons::{self, Ring, Shapes};
use crate::{Fallible, Point};
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use std::collections::BTreeMap;

/// Maximum uncompressed tar bytes accepted by [`unpack_tgz`].
pub const MAX_TAR_BYTES: usize = 256 * 1024 * 1024;
/// Maximum number of entries in an ODB++ archive.
pub const MAX_ARCHIVE_ENTRIES: usize = 4096;
/// Maximum features parsed from one ODB++ layer file.
pub const MAX_FEATURES: usize = 500_000;

/// Pack a deterministic, POSIX ustar `.tar.gz` (`.tgz`) archive from sorted
/// `(path, bytes)` entries (`mtime = 0`, `uid = 0`, `gid = 0`, `mode = 0o644`,
/// fixed gzip header). Identical maps always produce byte-identical output.
pub fn pack_tgz(entries: &BTreeMap<String, Vec<u8>>) -> Fallible<Vec<u8>> {
    let tar = encode_tar(entries)?;
    Ok(gzip_compress(&tar))
}

/// Unpack a `.tar.gz` (`.tgz`) archive into a sorted `(path, bytes)` map,
/// verifying gzip CRC32/ISIZE, DEFLATE stream validity, ustar header checksums,
/// and path safety.
pub fn unpack_tgz(bytes: &[u8]) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let tar = gzip_decompress(bytes)?;
    decode_tar(&tar)
}

// ---------------------------------------------------------------------------
// Deterministic POSIX ustar tar codec
// ---------------------------------------------------------------------------

fn encode_tar(entries: &BTreeMap<String, Vec<u8>>) -> Fallible<Vec<u8>> {
    if entries.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!("odb tar: more than {MAX_ARCHIVE_ENTRIES} entries").into());
    }
    let mut out = Vec::new();
    for (path, data) in entries {
        validate_tar_path(path)?;
        let header = build_ustar_header(path, data.len())?;
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
        if out.len() > MAX_TAR_BYTES {
            return Err("odb tar: archive exceeds size bound".into());
        }
    }
    // Two 512-byte zero blocks terminate a POSIX tar archive.
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn validate_tar_path(path: &str) -> Fallible<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.bytes().any(|b| b == 0)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!("odb tar: invalid archive path '{path}'").into());
    }
    Ok(())
}

fn build_ustar_header(path: &str, size: usize) -> Fallible<[u8; 512]> {
    let (prefix, name) = split_ustar_path(path)?;
    let mut h = [0u8; 512];
    copy_bytes(&mut h[0..100], name.as_bytes());
    write_octal(&mut h[100..108], 0o644);
    write_octal(&mut h[108..116], 0); // uid
    write_octal(&mut h[116..124], 0); // gid
    write_octal(&mut h[124..136], size as u64);
    write_octal(&mut h[136..148], 0); // mtime = 0 (deterministic)
    for b in &mut h[148..156] {
        *b = b' ';
    }
    h[156] = b'0'; // regular file
    copy_bytes(&mut h[257..263], b"ustar\0");
    copy_bytes(&mut h[263..265], b"00");
    copy_bytes(&mut h[345..500], prefix.as_bytes());

    let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
    // Standard 6-digit octal checksum + NUL + space.
    let cksum = format!("{sum:06o}\0 ");
    copy_bytes(&mut h[148..156], cksum.as_bytes());
    Ok(h)
}

fn split_ustar_path(path: &str) -> Fallible<(&str, &str)> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    // Split at a '/' so prefix <= 155 and name <= 100.
    for (idx, b) in path.bytes().enumerate() {
        if b == b'/' {
            let prefix = &path[..idx];
            let name = &path[idx + 1..];
            if prefix.len() <= 155 && name.len() <= 100 && !name.is_empty() {
                return Ok((prefix, name));
            }
        }
    }
    Err(format!("odb tar: path too long for ustar header: '{path}'").into())
}

fn copy_bytes(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
}

fn write_octal(dst: &mut [u8], value: u64) {
    let width = dst.len().saturating_sub(1);
    let formatted = format!("{value:0width$o}");
    let bytes = formatted.as_bytes();
    let start = bytes.len().saturating_sub(width);
    copy_bytes(&mut dst[..width], &bytes[start..]);
    if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

fn decode_tar(tar: &[u8]) -> Fallible<BTreeMap<String, Vec<u8>>> {
    if tar.len() > MAX_TAR_BYTES {
        return Err("odb tar: uncompressed archive exceeds bound".into());
    }
    let mut entries = BTreeMap::new();
    let mut pos = 0usize;
    while let Some(header_end) = pos.checked_add(512).filter(|&end| end <= tar.len()) {
        let header = &tar[pos..header_end];
        pos = header_end;
        if header.iter().all(|b| *b == 0) {
            break;
        }
        verify_tar_checksum(header)?;
        let name = read_nul_str(&header[0..100])?;
        let prefix = read_nul_str(&header[345..500])?;
        let full_path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let raw_size = parse_octal(&header[124..136])?;
        let size = usize::try_from(raw_size).map_err(|_| "odb tar: size overflow")?;
        let typeflag = header[156];
        let padded = size.checked_add(511).ok_or("odb tar: size overflow")? & !511;
        let data_end = pos.checked_add(size).ok_or("odb tar: size overflow")?;
        if data_end > tar.len() {
            return Err("odb tar: truncated entry payload".into());
        }
        if typeflag == 0 || typeflag == b'0' {
            validate_tar_path(&full_path)?;
            if entries.len() >= MAX_ARCHIVE_ENTRIES {
                return Err(format!("odb tar: more than {MAX_ARCHIVE_ENTRIES} entries").into());
            }
            if entries
                .insert(full_path.clone(), tar[pos..data_end].to_vec())
                .is_some()
            {
                return Err(format!("odb tar: duplicate entry '{full_path}'").into());
            }
        }
        pos = pos.checked_add(padded).ok_or("odb tar: offset overflow")?;
    }
    Ok(entries)
}

fn verify_tar_checksum(header: &[u8]) -> Fallible<()> {
    let expected = parse_octal(&header[148..156])?;
    let mut sum = 0u64;
    for (i, b) in header.iter().enumerate() {
        if (148..156).contains(&i) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(*b);
        }
    }
    if sum != expected {
        return Err(
            format!("odb tar: bad header checksum (got {sum}, expected {expected})").into(),
        );
    }
    Ok(())
}

fn read_nul_str(field: &[u8]) -> Fallible<&str> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|e| format!("odb tar: non-UTF8 path: {e}").into())
}

fn parse_octal(field: &[u8]) -> Fallible<u64> {
    let s = read_nul_str(field)?.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|e| format!("odb tar: invalid octal '{s}': {e}").into())
}

// ---------------------------------------------------------------------------
// Deterministic RFC 1952 GZIP + RFC 1951 DEFLATE (encode & decode)
// ---------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Deterministic GZIP compressor (RFC 1952) with RFC 1951 fixed-Huffman LZ77.
fn gzip_compress(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 3 + 32);
    // RFC 1952 header: ID1, ID2, CM=deflate, FLG=0, MTIME=0, XFL=0, OS=Unix(3)
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03]);
    deflate_fixed(input, &mut out);
    out.extend_from_slice(&crc32(input).to_le_bytes());
    out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    out
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: u64,
    bits: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            buf: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, val: u32, count: u32) {
        self.buf |= u64::from(val) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.out.push((self.buf & 0xFF) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn write_huff_msb(&mut self, code: u32, len: u32) {
        // DEFLATE Huffman codes are written MSB-first (reversed into LSB bit stream).
        let mut rev = 0u32;
        for i in 0..len {
            if (code >> (len - 1 - i)) & 1 != 0 {
                rev |= 1 << i;
            }
        }
        self.write_bits(rev, len);
    }

    fn finish(self) {
        if self.bits > 0 {
            self.out.push((self.buf & 0xFF) as u8);
        }
    }
}

fn write_fixed_litlen(bw: &mut BitWriter<'_>, sym: u32) {
    if sym <= 143 {
        bw.write_huff_msb(0x30 + sym, 8);
    } else if sym <= 255 {
        bw.write_huff_msb(0x190 + (sym - 144), 9);
    } else if sym <= 279 {
        bw.write_huff_msb(sym - 256, 7);
    } else {
        bw.write_huff_msb(0xC0 + (sym - 280), 8);
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn encode_length_code(len: usize) -> (u32, u32, u32) {
    if len == 258 {
        return (285, 0, 0);
    }
    let mut idx = 0usize;
    while idx + 1 < 28 && usize::from(LEN_BASE[idx + 1]) <= len {
        idx += 1;
    }
    (
        257 + idx as u32,
        (len - usize::from(LEN_BASE[idx])) as u32,
        u32::from(LEN_EXTRA[idx]),
    )
}

fn encode_dist_code(dist: usize) -> (u32, u32, u32) {
    let mut idx = 0usize;
    while idx + 1 < 30 && usize::from(DIST_BASE[idx + 1]) <= dist {
        idx += 1;
    }
    (
        idx as u32,
        (dist - usize::from(DIST_BASE[idx])) as u32,
        u32::from(DIST_EXTRA[idx]),
    )
}

fn deflate_fixed(input: &[u8], out: &mut Vec<u8>) {
    let mut bw = BitWriter::new(out);
    // BFINAL=1, BTYPE=01 (fixed Huffman)
    bw.write_bits(1, 1);
    bw.write_bits(1, 2);

    const HASH_SIZE: usize = 1 << 14;
    const HASH_MASK: usize = HASH_SIZE - 1;
    let mut head = vec![u32::MAX; HASH_SIZE];

    let hash3 = |s: &[u8], i: usize| -> usize {
        let v = (usize::from(s[i]) << 10) ^ (usize::from(s[i + 1]) << 5) ^ usize::from(s[i + 2]);
        (v.wrapping_mul(2654435761) >> 18) & HASH_MASK
    };

    let mut i = 0usize;
    while i < input.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + 3 <= input.len() {
            let h = hash3(input, i);
            let prev = head[h];
            head[h] = i as u32;
            if prev != u32::MAX {
                let p = prev as usize;
                let dist = i - p;
                if dist > 0 && dist <= 32768 {
                    let max_len = (input.len() - i).min(258);
                    let mut l = 0usize;
                    while l < max_len && input[p + l] == input[i + l] {
                        l += 1;
                    }
                    if l >= 3 {
                        best_len = l;
                        best_dist = dist;
                    }
                }
            }
        }
        if best_len >= 3 {
            let (lcode, lextra, lbits) = encode_length_code(best_len);
            write_fixed_litlen(&mut bw, lcode);
            if lbits > 0 {
                bw.write_bits(lextra, lbits);
            }
            let (dcode, dextra, dbits) = encode_dist_code(best_dist);
            bw.write_huff_msb(dcode, 5);
            if dbits > 0 {
                bw.write_bits(dextra, dbits);
            }
            // Populate hash table for intermediate positions.
            let end = (i + best_len).min(input.len().saturating_sub(2));
            for pos in (i + 1)..end {
                head[hash3(input, pos)] = pos as u32;
            }
            i += best_len;
        } else {
            write_fixed_litlen(&mut bw, u32::from(input[i]));
            i += 1;
        }
    }
    write_fixed_litlen(&mut bw, 256); // end of block
    bw.finish();
}

/// Full RFC 1952 + RFC 1951 GZIP decompressor (supports stored, fixed, and
/// dynamic Huffman blocks).
fn gzip_decompress(data: &[u8]) -> Fallible<Vec<u8>> {
    if data.len() < 18 {
        return Err("odb gzip: input too short".into());
    }
    if data[0] != 0x1f || data[1] != 0x8b || data[2] != 0x08 {
        return Err("odb gzip: invalid gzip magic or compression method".into());
    }
    let flags = data[3];
    if flags & 0xE0 != 0 {
        return Err("odb gzip: reserved header flags set".into());
    }
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        // FEXTRA
        let xlen_end = pos.checked_add(2).ok_or("odb gzip: header overflow")?;
        if xlen_end > data.len() {
            return Err("odb gzip: truncated FEXTRA".into());
        }
        let xlen = usize::from(u16::from_le_bytes([data[pos], data[pos + 1]]));
        pos = xlen_end
            .checked_add(xlen)
            .ok_or("odb gzip: header overflow")?;
        if pos > data.len() {
            return Err("odb gzip: truncated FEXTRA".into());
        }
    }
    if flags & 0x08 != 0 {
        // FNAME
        pos = skip_cstr(data, pos)?;
    }
    if flags & 0x10 != 0 {
        // FCOMMENT
        pos = skip_cstr(data, pos)?;
    }
    if flags & 0x02 != 0 {
        // FHCRC
        pos = pos.checked_add(2).ok_or("odb gzip: header overflow")?;
    }
    let trailer_start = data
        .len()
        .checked_sub(8)
        .ok_or("odb gzip: input too short")?;
    if pos > trailer_start {
        return Err("odb gzip: truncated header".into());
    }
    let mut br = BitReader::new(&data[pos..trailer_start]);
    let mut out = Vec::new();
    inflate(&mut br, &mut out)?;
    let trailer = &data[data.len() - 8..];
    let expected_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let expected_isize = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
    let actual_crc = crc32(&out);
    if actual_crc != expected_crc {
        return Err(format!(
            "odb gzip: CRC32 mismatch (got {actual_crc:#010x}, expected {expected_crc:#010x})"
        )
        .into());
    }
    if (out.len() as u32) != expected_isize {
        return Err("odb gzip: ISIZE mismatch".into());
    }
    Ok(out)
}

fn skip_cstr(data: &[u8], mut pos: usize) -> Fallible<usize> {
    while pos < data.len() {
        let b = data[pos];
        pos += 1;
        if b == 0 {
            return Ok(pos);
        }
    }
    Err("odb gzip: unterminated header string".into())
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn fill(&mut self, needed: u32) -> Fallible<()> {
        while self.bits < needed {
            if self.pos >= self.data.len() {
                return Err("odb deflate: unexpected end of stream".into());
            }
            self.buf |= u64::from(self.data[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, count: u32) -> Fallible<u32> {
        if count == 0 {
            return Ok(0);
        }
        if count > 32 {
            return Err("odb deflate: invalid bit read width".into());
        }
        self.fill(count)?;
        let val = (self.buf & ((1u64 << count) - 1)) as u32;
        self.buf >>= count;
        self.bits -= count;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bits % 8;
        self.buf >>= drop;
        self.bits -= drop;
    }

    fn read_u16_le(&mut self) -> Fallible<u16> {
        let lo = self.read_bits(8)? as u8;
        let hi = self.read_bits(8)? as u8;
        Ok(u16::from_le_bytes([lo, hi]))
    }
}

struct HuffTable {
    max_bits: u32,
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Fallible<Self> {
        if lengths.len() > usize::from(u16::MAX) {
            return Err("odb deflate: Huffman table too large".into());
        }
        let mut counts = [0u16; 16];
        let mut max_bits = 0u32;
        for &len in lengths {
            let len_idx = usize::from(len);
            if len_idx >= 16 {
                return Err("odb deflate: invalid Huffman bit length".into());
            }
            if len > 0 {
                counts[len_idx] = counts[len_idx]
                    .checked_add(1)
                    .ok_or("odb deflate: Huffman count overflow")?;
                max_bits = max_bits.max(u32::from(len));
            }
        }
        // Enforce Kraft inequality (RFC 1951 §3.2.2): sum(counts[b] * 2^-b) <= 1.
        // Reject oversubscribed trees and incomplete trees with max_bits > 1
        // (matching zlib inftrees.c: empty and 1-symbol length-1 tables remain valid).
        if max_bits > 0 {
            let max_bits_usize =
                usize::try_from(max_bits).map_err(|_| "odb deflate: invalid Huffman bit length")?;
            let mut left = 1u32;
            for &c in &counts[1..=max_bits_usize] {
                left <<= 1;
                let count = u32::from(c);
                if count > left {
                    return Err("odb deflate: oversubscribed Huffman tree".into());
                }
                left -= count;
            }
            if left > 0 && max_bits > 1 {
                return Err("odb deflate: incomplete Huffman tree".into());
            }
        }
        let mut offsets = [0usize; 16];
        let mut total = 0usize;
        for bits in 1..16 {
            offsets[bits] = total;
            total = total
                .checked_add(usize::from(counts[bits]))
                .ok_or("odb deflate: Huffman table size overflow")?;
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let slot = offsets[usize::from(len)];
                symbols[slot] =
                    u16::try_from(sym).map_err(|_| "odb deflate: Huffman symbol overflow")?;
                offsets[usize::from(len)] += 1;
            }
        }
        Ok(Self {
            max_bits,
            counts,
            symbols,
        })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Fallible<u16> {
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for bits in 1..=self.max_bits {
            let bits_idx =
                usize::try_from(bits).map_err(|_| "odb deflate: invalid Huffman bit length")?;
            code = (code << 1) | br.read_bits(1)?;
            let count = u32::from(self.counts[bits_idx]);
            if let Some(offset) = code.checked_sub(first)
                && offset < count
            {
                let offset_usize =
                    usize::try_from(offset).map_err(|_| "odb deflate: Huffman slot overflow")?;
                let slot = index
                    .checked_add(offset_usize)
                    .ok_or("odb deflate: Huffman slot overflow")?;
                return self
                    .symbols
                    .get(slot)
                    .copied()
                    .ok_or_else(|| "odb deflate: invalid Huffman symbol".into());
            }
            index = index
                .checked_add(usize::from(self.counts[bits_idx]))
                .ok_or("odb deflate: Huffman index overflow")?;
            first = first
                .checked_add(count)
                .and_then(|v| v.checked_shl(1))
                .ok_or("odb deflate: Huffman code overflow")?;
        }
        Err("odb deflate: Huffman code not found".into())
    }
}

fn inflate(br: &mut BitReader<'_>, out: &mut Vec<u8>) -> Fallible<()> {
    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_byte();
                let len = br.read_u16_le()?;
                let nlen = br.read_u16_le()?;
                if len != !nlen {
                    return Err("odb deflate: stored block length mismatch".into());
                }
                if out
                    .len()
                    .checked_add(usize::from(len))
                    .is_none_or(|n| n > MAX_TAR_BYTES)
                {
                    return Err("odb deflate: output exceeds bound".into());
                }
                for _ in 0..len {
                    out.push(br.read_bits(8)? as u8);
                }
            }
            1 => {
                let mut lit_lens = [0u8; 288];
                lit_lens[..144].fill(8);
                lit_lens[144..256].fill(9);
                lit_lens[256..280].fill(7);
                lit_lens[280..288].fill(8);
                let dist_lens = [5u8; 32];
                let lit_tbl = HuffTable::build(&lit_lens)?;
                let dist_tbl = HuffTable::build(&dist_lens)?;
                inflate_huffman(br, &lit_tbl, &dist_tbl, out)?;
            }
            2 => {
                let hlit = usize::try_from(br.read_bits(5)?)
                    .map_err(|_| "odb deflate: header overflow")?
                    .checked_add(257)
                    .ok_or("odb deflate: header overflow")?;
                let hdist = usize::try_from(br.read_bits(5)?)
                    .map_err(|_| "odb deflate: header overflow")?
                    .checked_add(1)
                    .ok_or("odb deflate: header overflow")?;
                let hclen = usize::try_from(br.read_bits(4)?)
                    .map_err(|_| "odb deflate: header overflow")?
                    .checked_add(4)
                    .ok_or("odb deflate: header overflow")?;
                const CL_ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl_lens = [0u8; 19];
                for &idx in CL_ORDER.iter().take(hclen) {
                    cl_lens[idx] = br.read_bits(3)? as u8;
                }
                let cl_tbl = HuffTable::build(&cl_lens)?;
                let total = hlit
                    .checked_add(hdist)
                    .ok_or("odb deflate: header overflow")?;
                let mut lens = Vec::with_capacity(total);
                while lens.len() < total {
                    let sym = cl_tbl.decode(br)?;
                    match sym {
                        0..=15 => lens.push(sym as u8),
                        16 => {
                            let prev = *lens
                                .last()
                                .ok_or("odb deflate: repeat length with no previous")?;
                            let rep = usize::try_from(br.read_bits(2)?)
                                .map_err(|_| "odb deflate: repeat overflow")?
                                .checked_add(3)
                                .ok_or("odb deflate: repeat overflow")?;
                            if lens.len().checked_add(rep).is_none_or(|n| n > total) {
                                return Err("odb deflate: code lengths overran table".into());
                            }
                            lens.extend(std::iter::repeat_n(prev, rep));
                        }
                        17 => {
                            let rep = usize::try_from(br.read_bits(3)?)
                                .map_err(|_| "odb deflate: repeat overflow")?
                                .checked_add(3)
                                .ok_or("odb deflate: repeat overflow")?;
                            if lens.len().checked_add(rep).is_none_or(|n| n > total) {
                                return Err("odb deflate: code lengths overran table".into());
                            }
                            lens.extend(std::iter::repeat_n(0u8, rep));
                        }
                        18 => {
                            let rep = usize::try_from(br.read_bits(7)?)
                                .map_err(|_| "odb deflate: repeat overflow")?
                                .checked_add(11)
                                .ok_or("odb deflate: repeat overflow")?;
                            if lens.len().checked_add(rep).is_none_or(|n| n > total) {
                                return Err("odb deflate: code lengths overran table".into());
                            }
                            lens.extend(std::iter::repeat_n(0u8, rep));
                        }
                        _ => return Err("odb deflate: invalid code length symbol".into()),
                    }
                }
                let lit_tbl = HuffTable::build(&lens[..hlit])?;
                let dist_tbl = HuffTable::build(&lens[hlit..])?;
                inflate_huffman(br, &lit_tbl, &dist_tbl, out)?;
            }
            _ => return Err("odb deflate: invalid block type".into()),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(())
}

fn inflate_huffman(
    br: &mut BitReader<'_>,
    lit_tbl: &HuffTable,
    dist_tbl: &HuffTable,
    out: &mut Vec<u8>,
) -> Fallible<()> {
    loop {
        let sym = lit_tbl.decode(br)?;
        if sym < 256 {
            if out.len() >= MAX_TAR_BYTES {
                return Err("odb deflate: output exceeds bound".into());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let lidx = usize::from(sym - 257);
            let extra_len = usize::try_from(br.read_bits(u32::from(LEN_EXTRA[lidx]))?)
                .map_err(|_| "odb deflate: length overflow")?;
            let length = usize::from(LEN_BASE[lidx])
                .checked_add(extra_len)
                .ok_or("odb deflate: length overflow")?;
            let dsym = dist_tbl.decode(br)?;
            if dsym >= 30 {
                return Err("odb deflate: invalid distance symbol".into());
            }
            let didx = usize::from(dsym);
            let extra_dist = usize::try_from(br.read_bits(u32::from(DIST_EXTRA[didx]))?)
                .map_err(|_| "odb deflate: distance overflow")?;
            let dist = usize::from(DIST_BASE[didx])
                .checked_add(extra_dist)
                .ok_or("odb deflate: distance overflow")?;
            if dist == 0 || dist > out.len() {
                return Err("odb deflate: distance past start of output".into());
            }
            if out
                .len()
                .checked_add(length)
                .is_none_or(|n| n > MAX_TAR_BYTES)
            {
                return Err("odb deflate: output exceeds bound".into());
            }
            for _ in 0..length {
                let b = out[out.len() - dist];
                out.push(b);
            }
        } else {
            return Err("odb deflate: invalid literal/length symbol".into());
        }
    }
}

// ---------------------------------------------------------------------------
// ODB++ v8.1 parsed document model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbArchive {
    pub root: String,
    pub info: OdbInfo,
    pub attrlist: BTreeMap<String, String>,
    pub matrix: OdbMatrix,
    pub steps: BTreeMap<String, OdbStep>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OdbInfo {
    pub units: String,
    pub version_major: u32,
    pub version_minor: u32,
    pub source: String,
    pub creation_date: String,
    pub save_date: String,
    pub project_name: String,
    pub project_guid: String,
    pub project_revision: String,
    pub fields: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OdbMatrix {
    pub steps: Vec<MatrixStep>,
    pub layers: Vec<MatrixLayer>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatrixStep {
    pub col: u32,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatrixLayer {
    pub row: u32,
    pub context: String,
    pub layer_type: String,
    pub name: String,
    pub polarity: String,
    pub start_name: String,
    pub end_name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbStep {
    pub name: String,
    pub header: StepHeader,
    pub profile: Vec<OdbSurface>,
    pub layers: BTreeMap<String, OdbLayer>,
    pub components_top: Vec<OdbComponent>,
    pub components_bot: Vec<OdbComponent>,
    pub eda: Option<OdbEda>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepHeader {
    pub units: String,
    pub x_datum: f64,
    pub y_datum: f64,
    pub x_origin: f64,
    pub y_origin: f64,
    pub step_repeats: Vec<StepRepeat>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepRepeat {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub dx: f64,
    pub dy: f64,
    pub nx: u32,
    pub ny: u32,
    pub angle: f64,
    pub mirror: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbLayer {
    pub name: String,
    pub units: String,
    pub symbols: BTreeMap<u32, String>,
    pub attr_names: BTreeMap<u32, String>,
    pub attr_texts: BTreeMap<u32, String>,
    pub features: Vec<OdbFeature>,
    pub tools: Vec<OdbTool>,
    pub attrlist: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbTool {
    pub num: u32,
    pub tool_type: String,
    pub finish_size: f64,
    pub drill_size: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarity {
    Positive,
    Negative,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OdbFeature {
    Line {
        from: Point,
        to: Point,
        sym: u32,
        polarity: Polarity,
        attrs: BTreeMap<String, String>,
    },
    Pad {
        at: Point,
        sym: u32,
        polarity: Polarity,
        orient: u8,
        angle_deg: f64,
        mirror: bool,
        attrs: BTreeMap<String, String>,
    },
    Arc {
        from: Point,
        to: Point,
        center: Point,
        sym: u32,
        polarity: Polarity,
        clockwise: bool,
        attrs: BTreeMap<String, String>,
    },
    Surface {
        surface: OdbSurface,
        polarity: Polarity,
        attrs: BTreeMap<String, String>,
    },
}

impl OdbFeature {
    /// Feature attribute map (`@` attribute names -> `&` values).
    pub fn attrs(&self) -> &BTreeMap<String, String> {
        match self {
            Self::Line { attrs, .. }
            | Self::Pad { attrs, .. }
            | Self::Arc { attrs, .. }
            | Self::Surface { attrs, .. } => attrs,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbSurface {
    pub contours: Vec<OdbContour>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OdbContour {
    pub is_island: bool,
    pub start: Point,
    pub segments: Vec<OdbContourSeg>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OdbContourSeg {
    Line(Point),
    Arc {
        end: Point,
        center: Point,
        clockwise: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbComponent {
    pub pkg_ref: u32,
    pub x: f64,
    pub y: f64,
    pub rotation: f64,
    pub mirror: bool,
    pub name: String,
    pub part_name: String,
    pub properties: BTreeMap<String, String>,
    pub pins: Vec<OdbComponentPin>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbComponentPin {
    pub index: u32,
    pub x: f64,
    pub y: f64,
    pub rotation: f64,
    pub mirror: bool,
    pub net_num: u32,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbEda {
    pub units: String,
    pub layers: Vec<String>,
    pub nets: Vec<OdbNet>,
    pub packages: Vec<OdbPackage>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OdbNet {
    pub name: String,
    pub subnet_count: usize,
    pub feature_links: usize,
    /// `(eda_layer_idx, feature_idx)` pairs from `FID C <lyr> <fid>` records.
    pub feature_refs: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OdbPackage {
    pub name: String,
    pub pins: Vec<String>,
}

/// Unpack and parse an ODB++ v8.1 `.tgz` archive.
pub fn parse_tgz(bytes: &[u8]) -> Fallible<OdbArchive> {
    let tree = unpack_tgz(bytes)?;
    parse_tree(&tree)
}

/// Parse an ODB++ v8.1 file tree (`path -> bytes`).
pub fn parse_tree(files: &BTreeMap<String, Vec<u8>>) -> Fallible<OdbArchive> {
    if files.is_empty() {
        return Err("odb: archive is empty".into());
    }
    // Detect optional single top-level root folder (e.g. `stem/matrix/matrix`).
    let root = detect_root(files);
    let get = |rel: &str| -> Option<&[u8]> {
        let key = if root.is_empty() {
            rel.to_owned()
        } else {
            format!("{root}/{rel}")
        };
        files.get(&key).map(Vec::as_slice)
    };
    let get_str = |rel: &str| -> Fallible<&str> {
        let bytes = get(rel).ok_or_else(|| format!("odb: missing required file '{rel}'"))?;
        std::str::from_utf8(bytes).map_err(|e| format!("odb: non-UTF8 '{rel}': {e}").into())
    };

    let info = parse_info(get_str("misc/info")?)?;
    let attrlist = match get("misc/attrlist") {
        Some(bytes) => parse_attrlist(std::str::from_utf8(bytes)?)?,
        None => BTreeMap::new(),
    };
    let matrix = parse_matrix(get_str("matrix/matrix")?)?;

    let mut steps = BTreeMap::new();
    for ms in &matrix.steps {
        let prefix = format!("steps/{}", ms.name);
        let header = parse_stephdr(get_str(&format!("{prefix}/stephdr"))?)?;
        let profile = parse_profile(get_str(&format!("{prefix}/profile"))?)?;
        let mut layers = BTreeMap::new();
        for ml in &matrix.layers {
            if ml.layer_type.eq_ignore_ascii_case("COMPONENT") {
                continue;
            }
            let feat_rel = format!("{prefix}/layers/{}/features", ml.name);
            let Some(feat_bytes) = get(&feat_rel) else {
                continue;
            };
            let feat_text = std::str::from_utf8(feat_bytes)?;
            let mut layer = parse_features(&ml.name, feat_text)?;
            if let Some(tools_bytes) = get(&format!("{prefix}/layers/{}/tools", ml.name)) {
                layer.tools = parse_tools(std::str::from_utf8(tools_bytes)?)?;
            }
            if let Some(attr_bytes) = get(&format!("{prefix}/layers/{}/attrlist", ml.name)) {
                layer.attrlist = parse_attrlist(std::str::from_utf8(attr_bytes)?)?;
            }
            layers.insert(ml.name.clone(), layer);
        }
        let components_top = match get(&format!("{prefix}/layers/comp_+_top/components")) {
            Some(bytes) => parse_components(std::str::from_utf8(bytes)?)?,
            None => Vec::new(),
        };
        let components_bot = match get(&format!("{prefix}/layers/comp_+_bot/components")) {
            Some(bytes) => parse_components(std::str::from_utf8(bytes)?)?,
            None => Vec::new(),
        };
        let eda = match get(&format!("{prefix}/eda/data")) {
            Some(bytes) => Some(parse_eda(std::str::from_utf8(bytes)?)?),
            None => None,
        };
        steps.insert(
            ms.name.clone(),
            OdbStep {
                name: ms.name.clone(),
                header,
                profile,
                layers,
                components_top,
                components_bot,
                eda,
            },
        );
    }

    Ok(OdbArchive {
        root,
        info,
        attrlist,
        matrix,
        steps,
    })
}

fn detect_root(files: &BTreeMap<String, Vec<u8>>) -> String {
    if files.contains_key("matrix/matrix") {
        return String::new();
    }
    let Some(first) = files.keys().next() else {
        return String::new();
    };
    let Some((prefix, _)) = first.split_once('/') else {
        return String::new();
    };
    let expected = format!("{prefix}/");
    if files.keys().all(|k| k.starts_with(&expected)) {
        prefix.to_owned()
    } else {
        String::new()
    }
}

fn parse_info(text: &str) -> Fallible<OdbInfo> {
    let mut info = OdbInfo::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            info.fields.insert(k.to_owned(), v.to_owned());
            match k {
                "UNITS" => info.units = v.to_owned(),
                "ODB_VERSION_MAJOR" => info.version_major = v.parse().unwrap_or(0),
                "ODB_VERSION_MINOR" => info.version_minor = v.parse().unwrap_or(0),
                "ODB_SOURCE" => info.source = v.to_owned(),
                "CREATION_DATE" => info.creation_date = v.to_owned(),
                "SAVE_DATE" => info.save_date = v.to_owned(),
                "PROJECT_NAME" => info.project_name = v.to_owned(),
                "PROJECT_GUID" => info.project_guid = v.to_owned(),
                "PROJECT_REVISION" => info.project_revision = v.to_owned(),
                _ => {}
            }
        }
    }
    Ok(info)
}

fn parse_attrlist(text: &str) -> Fallible<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    Ok(out)
}

fn parse_matrix(text: &str) -> Fallible<OdbMatrix> {
    let mut matrix = OdbMatrix::default();
    let mut block: Option<&str> = None;
    let mut step = MatrixStep::default();
    let mut layer = MatrixLayer::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("STEP") && line.contains('{') {
            block = Some("STEP");
            step = MatrixStep::default();
            continue;
        }
        if line.starts_with("LAYER") && line.contains('{') {
            block = Some("LAYER");
            layer = MatrixLayer::default();
            continue;
        }
        if line == "}" {
            match block.take() {
                Some("STEP") => matrix.steps.push(std::mem::take(&mut step)),
                Some("LAYER") => matrix.layers.push(std::mem::take(&mut layer)),
                _ => {}
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            match block {
                Some("STEP") => match k {
                    "COL" => step.col = v.parse().unwrap_or(0),
                    "NAME" => step.name = v.to_owned(),
                    _ => {}
                },
                Some("LAYER") => match k {
                    "ROW" => layer.row = v.parse().unwrap_or(0),
                    "CONTEXT" => layer.context = v.to_owned(),
                    "TYPE" => layer.layer_type = v.to_owned(),
                    "NAME" => layer.name = v.to_owned(),
                    "POLARITY" => layer.polarity = v.to_owned(),
                    "START_NAME" => layer.start_name = v.to_owned(),
                    "END_NAME" => layer.end_name = v.to_owned(),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(matrix)
}

fn parse_stephdr(text: &str) -> Fallible<StepHeader> {
    let mut hdr = StepHeader::default();
    let mut in_sr = false;
    let mut sr = StepRepeat::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("STEP-REPEAT") && line.contains('{') {
            in_sr = true;
            sr = StepRepeat::default();
            continue;
        }
        if in_sr && line == "}" {
            in_sr = false;
            hdr.step_repeats.push(std::mem::take(&mut sr));
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            if in_sr {
                match k {
                    "NAME" => sr.name = v.to_owned(),
                    "X" => sr.x = parse_f64(v)?,
                    "Y" => sr.y = parse_f64(v)?,
                    "DX" => sr.dx = parse_f64(v)?,
                    "DY" => sr.dy = parse_f64(v)?,
                    "NX" => sr.nx = v.parse()?,
                    "NY" => sr.ny = v.parse()?,
                    "ANGLE" => sr.angle = parse_f64(v)?,
                    "MIRROR" => sr.mirror = v.eq_ignore_ascii_case("YES"),
                    _ => {}
                }
            } else {
                match k {
                    "UNITS" => hdr.units = v.to_owned(),
                    "X_DATUM" => hdr.x_datum = parse_f64(v)?,
                    "Y_DATUM" => hdr.y_datum = parse_f64(v)?,
                    "X_ORIGIN" => hdr.x_origin = parse_f64(v)?,
                    "Y_ORIGIN" => hdr.y_origin = parse_f64(v)?,
                    _ => {}
                }
            }
        }
    }
    Ok(hdr)
}

fn parse_profile(text: &str) -> Fallible<Vec<OdbSurface>> {
    let layer = parse_features("profile", text)?;
    let mut out = Vec::new();
    for feat in layer.features {
        if let OdbFeature::Surface { surface, .. } = feat {
            out.push(surface);
        }
    }
    Ok(out)
}

fn parse_tools(text: &str) -> Fallible<Vec<OdbTool>> {
    let mut tools = Vec::new();
    let mut in_tool = false;
    let mut cur = OdbTool::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("TOOLS") && line.contains('{') {
            in_tool = true;
            cur = OdbTool::default();
            continue;
        }
        if in_tool && line == "}" {
            in_tool = false;
            tools.push(std::mem::take(&mut cur));
            continue;
        }
        if in_tool && let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            match k {
                "NUM" => cur.num = v.parse().unwrap_or(0),
                "TYPE" => cur.tool_type = v.to_owned(),
                "FINISH_SIZE" => cur.finish_size = parse_f64(v)?,
                "DRILL_SIZE" => cur.drill_size = parse_f64(v)?,
                _ => {}
            }
        }
    }
    Ok(tools)
}

fn parse_features(name: &str, text: &str) -> Fallible<OdbLayer> {
    let mut layer = OdbLayer {
        name: name.to_owned(),
        ..OdbLayer::default()
    };
    let mut in_surface: Option<(Polarity, BTreeMap<String, String>, Vec<OdbContour>)> = None;
    let mut cur_contour: Option<OdbContour> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(val) = line.strip_prefix("UNITS=") {
            layer.units = val.trim().to_owned();
            continue;
        }
        if let Some(rest) = line.strip_prefix('$') {
            if let Some((num, sym)) = rest.split_once(' ') {
                layer.symbols.insert(num.parse()?, sym.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('@') {
            if let Some((num, aname)) = rest.split_once(' ') {
                layer
                    .attr_names
                    .insert(num.parse()?, aname.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('&') {
            if let Some((num, val)) = rest.split_once(' ') {
                layer.attr_texts.insert(num.parse()?, val.trim().to_owned());
            }
            continue;
        }

        if let Some((pol, attrs, contours)) = &mut in_surface {
            if line == "SE" {
                if let Some(c) = cur_contour.take() {
                    contours.push(c);
                }
                let surface = OdbSurface {
                    contours: std::mem::take(contours),
                };
                let polarity = *pol;
                let attrs = std::mem::take(attrs);
                in_surface = None;
                push_feature(
                    &mut layer.features,
                    OdbFeature::Surface {
                        surface,
                        polarity,
                        attrs,
                    },
                )?;
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.first().copied() {
                Some("OB") if parts.len() >= 4 => {
                    cur_contour = Some(OdbContour {
                        is_island: parts[3] != "H",
                        start: [parse_f64(parts[1])?, parse_f64(parts[2])?],
                        segments: Vec::new(),
                    });
                }
                Some("OS") if parts.len() >= 3 => {
                    if let Some(c) = &mut cur_contour {
                        c.segments.push(OdbContourSeg::Line([
                            parse_f64(parts[1])?,
                            parse_f64(parts[2])?,
                        ]));
                    }
                }
                Some("OC") if parts.len() >= 6 => {
                    if let Some(c) = &mut cur_contour {
                        c.segments.push(OdbContourSeg::Arc {
                            end: [parse_f64(parts[1])?, parse_f64(parts[2])?],
                            center: [parse_f64(parts[3])?, parse_f64(parts[4])?],
                            clockwise: parts[5] == "Y",
                        });
                    }
                }
                Some("OE") => {
                    if let Some(c) = cur_contour.take() {
                        contours.push(c);
                    }
                }
                _ => {}
            }
            continue;
        }

        let (body, attr_part) = match line.split_once(';') {
            Some((b, a)) => (b.trim(), Some(a.trim())),
            None => (line, None),
        };
        // Strip optional trailing `;ID=...` or separate attributes
        let attrs = parse_feature_attrs(attr_part, &layer.attr_names, &layer.attr_texts);
        let parts: Vec<&str> = body.split_whitespace().collect();
        match parts.first().copied() {
            Some("L") if parts.len() >= 8 => {
                push_feature(
                    &mut layer.features,
                    OdbFeature::Line {
                        from: [parse_f64(parts[1])?, parse_f64(parts[2])?],
                        to: [parse_f64(parts[3])?, parse_f64(parts[4])?],
                        sym: parts[5].parse()?,
                        polarity: parse_polarity(parts[6])?,
                        attrs,
                    },
                )?;
            }
            Some("P") if parts.len() >= 7 => {
                let orient: u8 = parts[6].parse()?;
                let (angle_deg, mirror) = match orient {
                    0 => (0.0, false),
                    1 => (270.0, false),
                    2 => (180.0, false),
                    3 => (90.0, false),
                    4 => (0.0, true),
                    5 => (270.0, true),
                    6 => (180.0, true),
                    7 => (90.0, true),
                    8 => {
                        let cw = parts
                            .get(7)
                            .map(|s| parse_f64(s))
                            .transpose()?
                            .unwrap_or(0.0);
                        ((-cw).rem_euclid(360.0), false)
                    }
                    9 => {
                        let cw = parts
                            .get(7)
                            .map(|s| parse_f64(s))
                            .transpose()?
                            .unwrap_or(0.0);
                        ((-cw).rem_euclid(360.0), true)
                    }
                    _ => (0.0, false),
                };
                push_feature(
                    &mut layer.features,
                    OdbFeature::Pad {
                        at: [parse_f64(parts[1])?, parse_f64(parts[2])?],
                        sym: parts[3].parse()?,
                        polarity: parse_polarity(parts[4])?,
                        orient,
                        angle_deg,
                        mirror,
                        attrs,
                    },
                )?;
            }
            Some("A") if parts.len() >= 11 => {
                push_feature(
                    &mut layer.features,
                    OdbFeature::Arc {
                        from: [parse_f64(parts[1])?, parse_f64(parts[2])?],
                        to: [parse_f64(parts[3])?, parse_f64(parts[4])?],
                        center: [parse_f64(parts[5])?, parse_f64(parts[6])?],
                        sym: parts[7].parse()?,
                        polarity: parse_polarity(parts[8])?,
                        clockwise: parts[10] == "Y",
                        attrs,
                    },
                )?;
            }
            Some("S") if parts.len() >= 3 => {
                in_surface = Some((parse_polarity(parts[1])?, attrs, Vec::new()));
            }
            _ => {}
        }
    }

    Ok(layer)
}

fn push_feature(list: &mut Vec<OdbFeature>, feat: OdbFeature) -> Fallible<()> {
    if list.len() >= MAX_FEATURES {
        return Err(format!("odb: layer exceeds {MAX_FEATURES} features").into());
    }
    list.push(feat);
    Ok(())
}

fn parse_polarity(s: &str) -> Fallible<Polarity> {
    match s {
        "P" => Ok(Polarity::Positive),
        "N" => Ok(Polarity::Negative),
        _ => Err(format!("odb: invalid polarity '{s}'").into()),
    }
}

fn parse_feature_attrs(
    attr_part: Option<&str>,
    names: &BTreeMap<u32, String>,
    texts: &BTreeMap<u32, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(part) = attr_part else {
        return out;
    };
    // Drop optional trailing `;ID=...`
    let attr_str = part.split(';').next().unwrap_or("");
    for item in attr_str.split(',').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = item.split_once('=') {
            if let Ok(ki) = k.parse::<u32>()
                && let Some(aname) = names.get(&ki)
            {
                let aval = v
                    .parse::<u32>()
                    .ok()
                    .and_then(|vi| texts.get(&vi))
                    .cloned()
                    .unwrap_or_else(|| v.to_owned());
                out.insert(aname.clone(), aval);
            }
        } else if let Ok(ki) = item.parse::<u32>()
            && let Some(aname) = names.get(&ki)
        {
            out.insert(aname.clone(), String::new());
        }
    }
    out
}

fn parse_components(text: &str) -> Fallible<Vec<OdbComponent>> {
    let mut out: Vec<OdbComponent> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("UNITS=") {
            continue;
        }
        let body = line.split(';').next().unwrap_or("").trim();
        let parts: Vec<&str> = body.split_whitespace().collect();
        match parts.first().copied() {
            Some("CMP") if parts.len() >= 8 => {
                out.push(OdbComponent {
                    pkg_ref: parts[1].parse().unwrap_or(0),
                    x: parse_f64(parts[2])?,
                    y: parse_f64(parts[3])?,
                    rotation: parse_f64(parts[4])?,
                    mirror: parts[5] == "M",
                    name: parts[6].to_owned(),
                    part_name: parts[7].to_owned(),
                    properties: BTreeMap::new(),
                    pins: Vec::new(),
                });
            }
            Some("PRP") if parts.len() >= 2 => {
                if let Some(cmp) = out.last_mut() {
                    let key = parts[1].to_owned();
                    let val = body
                        .split_once(parts[1])
                        .map(|(_, rest)| rest.trim().trim_matches('\'').to_owned())
                        .unwrap_or_default();
                    cmp.properties.insert(key, val);
                }
            }
            Some("TOP") if parts.len() >= 9 => {
                if let Some(cmp) = out.last_mut() {
                    cmp.pins.push(OdbComponentPin {
                        index: parts[1].parse().unwrap_or(0),
                        x: parse_f64(parts[2])?,
                        y: parse_f64(parts[3])?,
                        rotation: parse_f64(parts[4])?,
                        mirror: parts[5] == "M",
                        net_num: parts[6].parse().unwrap_or(0),
                        name: parts[8].to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_eda(text: &str) -> Fallible<OdbEda> {
    let mut eda = OdbEda::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(u) = line.strip_prefix("UNITS=") {
            eda.units = u.trim().to_owned();
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.first().copied() {
            Some("LYR") => {
                eda.layers = parts[1..].iter().map(|s| (*s).to_owned()).collect();
            }
            Some("NET") if parts.len() >= 2 => {
                eda.nets.push(OdbNet {
                    name: parts[1].to_owned(),
                    subnet_count: 0,
                    feature_links: 0,
                    feature_refs: Vec::new(),
                });
            }
            Some("SNT") => {
                if let Some(net) = eda.nets.last_mut() {
                    net.subnet_count += 1;
                }
            }
            Some("FID") => {
                if let Some(net) = eda.nets.last_mut() {
                    net.feature_links += 1;
                    if parts.len() >= 4
                        && parts[1] == "C"
                        && let (Ok(lyr), Ok(fid)) =
                            (parts[2].parse::<usize>(), parts[3].parse::<usize>())
                    {
                        net.feature_refs.push((lyr, fid));
                    }
                }
            }
            Some("PKG") if parts.len() >= 2 => {
                eda.packages.push(OdbPackage {
                    name: parts[1].to_owned(),
                    pins: Vec::new(),
                });
            }
            Some("PIN") if parts.len() >= 2 => {
                if let Some(pkg) = eda.packages.last_mut() {
                    pkg.pins.push(parts[1].to_owned());
                }
            }
            _ => {}
        }
    }
    Ok(eda)
}

fn parse_f64(s: &str) -> Fallible<f64> {
    let v: f64 = s.parse()?;
    if !v.is_finite() {
        return Err(format!("odb: non-finite number '{s}'").into());
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// ODB++ -> fabcheck geometry conversions (polygons, contours, drill hits)
// ---------------------------------------------------------------------------

/// Standard ODB++ symbol diameter in mm (for `r<um>` round symbols).
pub fn symbol_round_mm(sym: &str) -> Option<f64> {
    let rest = sym.strip_prefix('r')?;
    if rest.starts_with("ect") {
        return None;
    }
    let um: f64 = rest.parse().ok()?;
    (um.is_finite() && um > 0.0).then_some(um / 1000.0)
}

/// Extract drill hits from an ODB++ drill layer (`drill_pth` / `drill_npth`).
pub fn drill_hits(layer: &OdbLayer) -> Fallible<Vec<DrillHit>> {
    let mut out = Vec::new();
    for feat in &layer.features {
        match feat {
            OdbFeature::Pad { at, sym, .. } => {
                let name = layer
                    .symbols
                    .get(sym)
                    .ok_or_else(|| format!("odb drill: undefined symbol ${sym}"))?;
                let diameter = symbol_round_mm(name)
                    .ok_or_else(|| format!("odb drill: non-round symbol '{name}'"))?;
                out.push(DrillHit {
                    feature: DrillFeature::Round { at: *at },
                    diameter,
                });
            }
            OdbFeature::Line { from, to, sym, .. } => {
                let name = layer
                    .symbols
                    .get(sym)
                    .ok_or_else(|| format!("odb drill: undefined symbol ${sym}"))?;
                let diameter = symbol_round_mm(name)
                    .ok_or_else(|| format!("odb drill: non-round slot symbol '{name}'"))?;
                out.push(DrillHit {
                    feature: DrillFeature::Slot {
                        from: *from,
                        to: *to,
                    },
                    diameter,
                });
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Convert an ODB++ step's `profile` surfaces into `fabcheck::outline::Contour`s
/// for exact comparison with `outline::compare`.
pub fn profile_contours(step: &OdbStep) -> Vec<OutlineContour> {
    let mut out = Vec::new();
    for surf in &step.profile {
        for c in &surf.contours {
            let mut edges = Vec::with_capacity(c.segments.len());
            let mut cur = c.start;
            for seg in &c.segments {
                match *seg {
                    OdbContourSeg::Line(to) => {
                        if (to[0] - cur[0]).hypot(to[1] - cur[1]) > 1e-9 {
                            edges.push(OutlineEdge::Line { from: cur, to });
                        }
                        cur = to;
                    }
                    OdbContourSeg::Arc {
                        end,
                        center,
                        clockwise,
                    } => {
                        let at = |p: Point| (p[1] - center[1]).atan2(p[0] - center[0]);
                        let tau = std::f64::consts::TAU;
                        let turn = if clockwise {
                            at(cur) - at(end)
                        } else {
                            at(end) - at(cur)
                        }
                        .rem_euclid(tau);
                        let turn = if (end[0] - cur[0]).hypot(end[1] - cur[1]) < 1e-9 {
                            tau
                        } else {
                            turn
                        };
                        edges.push(OutlineEdge::Arc {
                            from: cur,
                            to: end,
                            center,
                            sweep: if clockwise { -turn } else { turn },
                        });
                        cur = end;
                    }
                }
            }
            if !edges.is_empty() {
                out.push(OutlineContour { edges });
            }
        }
    }
    out
}

/// Render an ODB++ layer into exact `i_overlay` integer-nanometre polygons
/// (`fabcheck::polygons::Shapes`), respecting feature polarity order.
pub fn render_layer_polygons(layer: &OdbLayer) -> Fallible<Shapes> {
    let mut image = Shapes::new();
    let mut batch: Vec<Ring> = Vec::new();
    let mut batch_pol = Polarity::Positive;

    let flush = |image: &mut Shapes, batch: &mut Vec<Ring>, pol: Polarity| {
        if batch.is_empty() {
            return;
        }
        let norm = polygons::normalise(batch, FillRule::NonZero);
        batch.clear();
        if norm.is_empty() {
            return;
        }
        *image = match pol {
            Polarity::Positive if image.is_empty() => norm,
            Polarity::Positive => polygons::boolean(image, &norm, OverlayRule::Union),
            Polarity::Negative => polygons::boolean(image, &norm, OverlayRule::Difference),
        };
    };

    for feat in &layer.features {
        let pol = match feat {
            OdbFeature::Line { polarity, .. }
            | OdbFeature::Pad { polarity, .. }
            | OdbFeature::Arc { polarity, .. }
            | OdbFeature::Surface { polarity, .. } => *polarity,
        };
        if pol != batch_pol {
            flush(&mut image, &mut batch, batch_pol);
            batch_pol = pol;
        }
        match feat {
            OdbFeature::Line { from, to, sym, .. } => {
                let name = layer
                    .symbols
                    .get(sym)
                    .ok_or_else(|| format!("odb: undefined symbol ${sym}"))?;
                let d = symbol_round_mm(name)
                    .ok_or_else(|| format!("odb: line uses non-round symbol '{name}'"))?;
                let pts = capsule_pts(*from, *to, d / 2.0);
                batch.push(to_ring(&pts)?);
            }
            OdbFeature::Arc {
                from,
                to,
                center,
                sym,
                clockwise,
                ..
            } => {
                let name = layer
                    .symbols
                    .get(sym)
                    .ok_or_else(|| format!("odb: undefined symbol ${sym}"))?;
                let d = symbol_round_mm(name)
                    .ok_or_else(|| format!("odb: arc uses non-round symbol '{name}'"))?;
                let r = d / 2.0;
                let pts = arc_pts(*from, *to, *center, *clockwise);
                for win in pts.windows(2) {
                    batch.push(to_ring(&capsule_pts(win[0], win[1], r))?);
                }
                if let Some(&last) = pts.last()
                    && (last[0] - to[0]).hypot(last[1] - to[1]) > 1e-9
                {
                    batch.push(to_ring(&capsule_pts(last, *to, r))?);
                }
            }
            OdbFeature::Pad {
                at,
                sym,
                angle_deg,
                mirror,
                ..
            } => {
                let name = layer
                    .symbols
                    .get(sym)
                    .ok_or_else(|| format!("odb: undefined symbol ${sym}"))?;
                let pts = symbol_polygon(name, *at, *angle_deg, *mirror)?;
                batch.push(to_ring(&pts)?);
            }
            OdbFeature::Surface { surface, .. } => {
                // Flush pending batch first when a surface has holes, so holes
                // only carve their own surface and never erase prior copper.
                let has_holes = surface.contours.iter().any(|c| !c.is_island);
                if has_holes {
                    flush(&mut image, &mut batch, batch_pol);
                    let mut islands = Vec::new();
                    let mut holes = Vec::new();
                    for c in &surface.contours {
                        let pts = contour_points(c);
                        if pts.len() < 3 {
                            continue;
                        }
                        let r = to_ring(&pts)?;
                        if c.is_island {
                            islands.push(r);
                        } else {
                            holes.push(r);
                        }
                    }
                    if !islands.is_empty() {
                        let mut surf_shapes = polygons::normalise(&islands, FillRule::NonZero);
                        if !holes.is_empty() {
                            let hole_shapes = polygons::normalise(&holes, FillRule::NonZero);
                            surf_shapes = polygons::boolean(
                                &surf_shapes,
                                &hole_shapes,
                                OverlayRule::Difference,
                            );
                        }
                        image = match pol {
                            Polarity::Positive if image.is_empty() => surf_shapes,
                            Polarity::Positive => {
                                polygons::boolean(&image, &surf_shapes, OverlayRule::Union)
                            }
                            Polarity::Negative => {
                                polygons::boolean(&image, &surf_shapes, OverlayRule::Difference)
                            }
                        };
                    }
                } else {
                    for c in &surface.contours {
                        let pts = contour_points(c);
                        if pts.len() >= 3 {
                            batch.push(to_ring(&pts)?);
                        }
                    }
                }
            }
        }
    }
    flush(&mut image, &mut batch, batch_pol);
    Ok(image)
}

fn to_ring(pts: &[Point]) -> Fallible<Ring> {
    let mut ring: Ring = pts
        .iter()
        .map(|p| polygons::nm(*p))
        .collect::<Fallible<_>>()?;
    if polygons::area2(&ring) < 0 {
        ring.reverse();
    }
    Ok(ring)
}

fn contour_points(c: &OdbContour) -> Vec<Point> {
    let mut pts = Vec::new();
    let mut cur = c.start;
    for seg in &c.segments {
        match *seg {
            OdbContourSeg::Line(to) => {
                pts.push(cur);
                cur = to;
            }
            OdbContourSeg::Arc {
                end,
                center,
                clockwise,
            } => {
                pts.extend(arc_pts(cur, end, center, clockwise));
                cur = end;
            }
        }
    }
    pts
}

fn arc_steps(radius_mm: f64, sweep_rad: f64) -> usize {
    let r_nm = radius_mm * 1e6;
    let step = if r_nm > polygons::ARC_TOLERANCE_NM {
        2.0 * (1.0 - polygons::ARC_TOLERANCE_NM / r_nm).acos()
    } else {
        std::f64::consts::FRAC_PI_2
    };
    (sweep_rad.abs() / step).ceil().clamp(1.0, 100_000.0) as usize
}

fn circle_pts(c: Point, r: f64) -> Vec<Point> {
    let n = arc_steps(r, std::f64::consts::TAU).max(8);
    (0..n)
        .map(|k| {
            let a = std::f64::consts::TAU * k as f64 / n as f64;
            [c[0] + r * a.cos(), c[1] + r * a.sin()]
        })
        .collect()
}

fn arc_pts(from: Point, to: Point, center: Point, clockwise: bool) -> Vec<Point> {
    let r = (from[0] - center[0]).hypot(from[1] - center[1]);
    let a0 = (from[1] - center[1]).atan2(from[0] - center[0]);
    let a1 = (to[1] - center[1]).atan2(to[0] - center[0]);
    let tau = std::f64::consts::TAU;
    let same = (from[0] - to[0]).hypot(from[1] - to[1]) < 1e-9;
    let mut sweep = if clockwise { a0 - a1 } else { a1 - a0 }.rem_euclid(tau);
    if same {
        sweep = tau;
    }
    let n = arc_steps(r, sweep);
    let sign = if clockwise { -1.0 } else { 1.0 };
    let mut out = vec![from];
    out.extend((1..n).map(|k| {
        let a = a0 + sign * sweep * k as f64 / n as f64;
        [center[0] + r * a.cos(), center[1] + r * a.sin()]
    }));
    out
}

fn capsule_pts(a: Point, b: Point, r: f64) -> Vec<Point> {
    let d = [b[0] - a[0], b[1] - a[1]];
    if d[0].hypot(d[1]) < 1e-9 {
        return circle_pts(a, r);
    }
    let heading = d[1].atan2(d[0]);
    let half = std::f64::consts::PI;
    let n = arc_steps(r, half).max(2);
    let cap = |c: Point, start: f64| {
        (0..=n).map(move |k| {
            let t = start + half * k as f64 / n as f64;
            [c[0] + r * t.cos(), c[1] + r * t.sin()]
        })
    };
    let q = std::f64::consts::FRAC_PI_2;
    cap(b, heading - q).chain(cap(a, heading + q)).collect()
}

/// Convert standard ODB++ symbol name (in µm for `UNITS=MM`) to a polygon
/// placed at `at`, rotated `angle_deg` CCW (mirrored across X if `mirror`).
fn symbol_polygon(sym: &str, at: Point, angle_deg: f64, mirror: bool) -> Fallible<Vec<Point>> {
    let local: Vec<Point> = if let Some(d) = symbol_round_mm(sym) {
        return Ok(circle_pts(at, d / 2.0));
    } else if let Some(rest) = sym.strip_prefix('s') {
        let side = parse_f64(rest)? / 1000.0;
        let h = side / 2.0;
        vec![[-h, -h], [h, -h], [h, h], [-h, h]]
    } else if let Some(rest) = sym.strip_prefix("rect") {
        // rect<w>x<h> or rect<w>x<h>xr<r>
        let parts: Vec<&str> = rest.split('x').collect();
        if parts.len() == 2 {
            let w = parse_f64(parts[0])? / 1000.0;
            let h = parse_f64(parts[1])? / 1000.0;
            vec![
                [-w / 2.0, -h / 2.0],
                [w / 2.0, -h / 2.0],
                [w / 2.0, h / 2.0],
                [-w / 2.0, h / 2.0],
            ]
        } else if parts.len() == 3 && parts[2].starts_with('r') {
            let w = parse_f64(parts[0])? / 1000.0;
            let h = parse_f64(parts[1])? / 1000.0;
            let r = parse_f64(parts[2].trim_start_matches('r'))? / 1000.0;
            rounded_rect_pts(w, h, r)
        } else {
            return Err(format!("odb: unsupported rect symbol '{sym}'").into());
        }
    } else if let Some(rest) = sym.strip_prefix("oval") {
        let (ws, hs) = rest
            .split_once('x')
            .ok_or_else(|| format!("odb: invalid oval symbol '{sym}'"))?;
        let w = parse_f64(ws)? / 1000.0;
        let h = parse_f64(hs)? / 1000.0;
        if w >= h {
            let off = (w - h) / 2.0;
            capsule_pts([-off, 0.0], [off, 0.0], h / 2.0)
        } else {
            let off = (h - w) / 2.0;
            capsule_pts([0.0, -off], [0.0, off], w / 2.0)
        }
    } else {
        return Err(format!("odb: unsupported symbol '{sym}'").into());
    };
    let (s, c) = angle_deg.to_radians().sin_cos();
    Ok(local
        .into_iter()
        .map(|[x, y]| {
            let mx = if mirror { -x } else { x };
            [at[0] + c * mx - s * y, at[1] + s * mx + c * y]
        })
        .collect())
}

fn rounded_rect_pts(w: f64, h: f64, r: f64) -> Vec<Point> {
    let r = r.min(w / 2.0).min(h / 2.0);
    if r <= 1e-9 {
        return vec![
            [-w / 2.0, -h / 2.0],
            [w / 2.0, -h / 2.0],
            [w / 2.0, h / 2.0],
            [-w / 2.0, h / 2.0],
        ];
    }
    let hx = w / 2.0 - r;
    let hy = h / 2.0 - r;
    let corners = [
        ([hx, -hy], -std::f64::consts::FRAC_PI_2, 0.0),
        ([hx, hy], 0.0, std::f64::consts::FRAC_PI_2),
        ([-hx, hy], std::f64::consts::FRAC_PI_2, std::f64::consts::PI),
        (
            [-hx, -hy],
            std::f64::consts::PI,
            3.0 * std::f64::consts::FRAC_PI_2,
        ),
    ];
    let n = arc_steps(r, std::f64::consts::FRAC_PI_2).max(2);
    let mut pts = Vec::with_capacity(4 * (n + 1));
    for (center, a0, a1) in corners {
        for k in 0..=n {
            let a = a0 + (a1 - a0) * k as f64 / n as f64;
            pts.push([center[0] + r * a.cos(), center[1] + r * a.sin()]);
        }
    }
    pts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tgz_roundtrip_is_deterministic_and_valid() -> Fallible<()> {
        let mut entries = BTreeMap::new();
        entries.insert(
            "board/misc/info".into(),
            b"UNITS=MM\nODB_VERSION_MAJOR=8\nODB_VERSION_MINOR=1\n".to_vec(),
        );
        entries.insert(
            "board/matrix/matrix".into(),
            b"STEP {\n  COL=1\n  NAME=pcb\n}\n".to_vec(),
        );
        // Repeated text exercises LZ77 back-references.
        let mut long_feat = String::from("UNITS=MM\n$0 r200\n");
        for i in 0..200 {
            long_feat.push_str(&format!("P {i}.000000 1.000000 0 P 0 0\n"));
        }
        entries.insert(
            "board/steps/pcb/layers/l1_top/features".into(),
            long_feat.into_bytes(),
        );

        let a = pack_tgz(&entries)?;
        let b = pack_tgz(&entries)?;
        assert_eq!(a, b, "two pack_tgz calls must be byte-identical");
        assert!(a.len() < 4096, "DEFLATE should compress repetitive text");

        let back = unpack_tgz(&a)?;
        assert_eq!(back, entries);
        Ok(())
    }

    /// Build a raw 512-byte ustar header with an arbitrary raw octal size field
    /// (bypassing `encode_tar` bounds) and a valid header checksum.
    fn raw_tar_header(name: &str, octal_size: &str, typeflag: u8) -> [u8; 512] {
        let mut h = [0u8; 512];
        copy_bytes(&mut h[0..100], name.as_bytes());
        write_octal(&mut h[100..108], 0o644);
        write_octal(&mut h[108..116], 0);
        write_octal(&mut h[116..124], 0);
        copy_bytes(&mut h[124..136], octal_size.as_bytes());
        write_octal(&mut h[136..148], 0);
        for b in &mut h[148..156] {
            *b = b' ';
        }
        h[156] = typeflag;
        copy_bytes(&mut h[257..263], b"ustar\0");
        copy_bytes(&mut h[263..265], b"00");
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        let cksum = format!("{sum:06o}\0 ");
        copy_bytes(&mut h[148..156], cksum.as_bytes());
        h
    }

    #[test]
    fn huff_table_rejects_oversubscribed_and_incomplete_trees() -> Fallible<()> {
        // Oversubscribed trees violate Kraft inequality and must return Err, never panic.
        for bad in [
            &[1u8, 1, 1][..],
            &[1, 2, 2, 2][..],
            &[2, 2, 2, 2, 2][..],
            &[1, 1, 2][..],
            &[16][..],
            &[255][..],
        ] {
            assert!(
                HuffTable::build(bad).is_err(),
                "expected oversubscribed/invalid lengths {bad:?} to fail"
            );
        }

        // Incomplete trees with max_bits > 1 are also rejected.
        assert!(HuffTable::build(&[2, 0, 0]).is_err());
        assert!(HuffTable::build(&[2, 2, 0]).is_err());

        // Complete tree builds and decodes cleanly.
        let complete = HuffTable::build(&[1, 1])?;
        let mut br = BitReader::new(&[0b0000_0010]);
        assert_eq!(complete.decode(&mut br)?, 0);
        assert_eq!(complete.decode(&mut br)?, 1);

        // Single-symbol length-1 tree is valid (e.g. single distance code),
        // and decoding the unused bit '1' returns Err rather than panicking.
        let single = HuffTable::build(&[1])?;
        let mut br_one = BitReader::new(&[0b0000_0001]);
        assert!(single.decode(&mut br_one).is_err());

        // Empty tree is valid (e.g. unused distance table); decoding returns Err.
        let empty = HuffTable::build(&[0, 0])?;
        let mut br_empty = BitReader::new(&[0x00]);
        assert!(empty.decode(&mut br_empty).is_err());
        Ok(())
    }

    #[test]
    fn deflate_dynamic_oversubscribed_huffman_returns_err_not_panic() {
        // Construct a gzip stream with a dynamic Huffman block (BFINAL=1, BTYPE=2)
        // whose code-length table has 4 symbols all of bit length 1 (oversubscribed!).
        let mut deflate = Vec::new();
        {
            let mut bw = BitWriter::new(&mut deflate);
            bw.write_bits(1, 1); // BFINAL = 1
            bw.write_bits(2, 2); // BTYPE = 2 (dynamic Huffman)
            bw.write_bits(0, 5); // HLIT = 257
            bw.write_bits(0, 5); // HDIST = 1
            bw.write_bits(0, 4); // HCLEN = 4
            // 4 code-length symbols all assigned length 1 -> Kraft sum = 4 * 0.5 = 2 > 1.
            for _ in 0..4 {
                bw.write_bits(1, 3);
            }
            bw.write_bits(0, 16); // trailing payload bits
            bw.finish();
        }
        let mut gz = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03];
        gz.extend_from_slice(&deflate);
        gz.extend_from_slice(&[0u8; 8]); // dummy trailer
        let err = unpack_tgz(&gz).err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("oversubscribed")),
            "expected oversubscribed error, got {err:?}"
        );

        // Also test a valid code-length table that emits an oversubscribed lit/len table
        // (257 literals all assigned length 1).
        let mut deflate2 = Vec::new();
        {
            let mut bw = BitWriter::new(&mut deflate2);
            bw.write_bits(1, 1); // BFINAL = 1
            bw.write_bits(2, 2); // BTYPE = 2
            bw.write_bits(0, 5); // HLIT = 257
            bw.write_bits(0, 5); // HDIST = 1
            bw.write_bits(15, 4); // HCLEN = 19
            // CL_ORDER: [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15]
            // Assign bit length 1 to symbol 16 (idx 0) and symbol 1 (idx 17) -> complete 2-sym tree:
            // symbol 1 -> code 0, symbol 16 -> code 1 (Wait: canonical orders by symbol value:
            // symbol 1 < symbol 16, so symbol 1 gets code 0 and symbol 16 gets code 1).
            for order_pos in 0..19 {
                let len = if order_pos == 0 || order_pos == 17 {
                    1
                } else {
                    0
                };
                bw.write_bits(len, 3);
            }
            // Emit symbol 1 (code 0) once, then repeat with symbol 16 (code 1) + 2 extra bits (3..6 reps).
            // 258 total entries: 1 + 42*6 + 5 = 258 (all length 1 -> massively oversubscribed!).
            bw.write_bits(0, 1); // lit len[0] = 1
            for _ in 0..42 {
                bw.write_bits(1, 1); // sym 16
                bw.write_bits(3, 2); // repeat 6 times
            }
            bw.write_bits(1, 1); // sym 16
            bw.write_bits(2, 2); // repeat 5 times -> total = 1 + 252 + 5 = 258
            bw.finish();
        }
        let mut gz2 = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03];
        gz2.extend_from_slice(&deflate2);
        gz2.extend_from_slice(&[0u8; 8]);
        let err2 = unpack_tgz(&gz2).err();
        assert!(
            err2.as_ref()
                .is_some_and(|e| e.to_string().contains("oversubscribed")),
            "expected oversubscribed lit table error, got {err2:?}"
        );
    }

    #[test]
    fn tar_rejects_extreme_sizes_and_boundary_offsets() {
        // 1. Maximum 11-digit octal size (0o77777777777 = 8 GiB - 1), regular file & directory.
        for typeflag in [b'0', b'5', b'x'] {
            let mut tar = Vec::new();
            tar.extend_from_slice(&raw_tar_header("a/b", "77777777777", typeflag));
            tar.extend_from_slice(&[0u8; 1024]);
            assert!(
                decode_tar(&tar).is_err(),
                "typeflag {typeflag} with 8 GiB size must fail cleanly"
            );
        }

        // 2. 12-digit octal size exceeding u64::MAX / usize::MAX-512 boundaries.
        for octal in [
            "177777777777", // 64 GiB - 1 (overflows 32-bit usize)
            "777777777777", // 68 GiB - 1
            "1777777777777777777777",
        ] {
            let mut tar = Vec::new();
            tar.extend_from_slice(&raw_tar_header("a/b", octal, b'0'));
            tar.extend_from_slice(&[0u8; 1024]);
            assert!(
                decode_tar(&tar).is_err(),
                "extreme octal size {octal} must fail cleanly"
            );
        }

        // 3. Exact boundary: 512-byte header with size = 1, but 0 payload bytes following.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&raw_tar_header("a/b", "00000000001", b'0'));
        assert!(decode_tar(&truncated).is_err());

        // 4. Exact boundary: 512-byte header + 1 byte payload (unpadded trailing entry) succeeds
        // without panicking on next loop iteration.
        let mut unpadded = Vec::new();
        unpadded.extend_from_slice(&raw_tar_header("a/b", "00000000001", b'0'));
        unpadded.push(b'Z');
        let parsed = decode_tar(&unpadded);
        assert!(parsed.is_ok(), "unpadded 1-byte entry: {parsed:?}");
        if let Ok(map) = parsed {
            assert_eq!(map.get("a/b").map(Vec::as_slice), Some(&b"Z"[..]));
        }

        // 5. Trailing garbage shorter than 512 bytes does not panic.
        let mut trailing = Vec::new();
        trailing.extend_from_slice(&raw_tar_header("a/b", "00000000000", b'0'));
        trailing.extend_from_slice(&[0xAA; 100]);
        assert!(decode_tar(&trailing).is_ok());
    }

    #[test]
    fn malformed_gzip_and_fuzz_mutations_never_panic() -> Fallible<()> {
        // FEXTRA with xlen = u16::MAX on a tiny buffer.
        let mut bad_fextra = vec![0x1f, 0x8b, 0x08, 0x04, 0, 0, 0, 0, 0, 3];
        bad_fextra.extend_from_slice(&u16::MAX.to_le_bytes());
        bad_fextra.extend_from_slice(&[0u8; 8]);
        assert!(unpack_tgz(&bad_fextra).is_err());

        // FHCRC pushing pos into trailer.
        let mut bad_fhcrc = vec![0x1f, 0x8b, 0x08, 0x02, 0, 0, 0, 0, 0, 3];
        bad_fhcrc.extend_from_slice(&[0u8; 9]);
        assert!(unpack_tgz(&bad_fhcrc).is_err());

        // Deterministic byte-flip and truncation fuzzing over a real tgz.
        let mut entries = BTreeMap::new();
        entries.insert("board/misc/info".into(), b"UNITS=MM\n".to_vec());
        let valid = pack_tgz(&entries)?;

        // Truncate at every prefix length.
        for len in 0..valid.len() {
            let _ = unpack_tgz(&valid[..len]);
        }
        // Flip every byte to 0xFF and 0x00 and XOR with 0x55.
        for i in 0..valid.len() {
            for replacement in [0x00u8, 0xFF, valid[i] ^ 0x55] {
                let mut mutated = valid.clone();
                mutated[i] = replacement;
                let _ = unpack_tgz(&mutated);
            }
        }
        Ok(())
    }
}
