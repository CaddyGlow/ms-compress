// SPDX-License-Identifier: LGPL-2.1-or-later
// Native safe Rust port of WIM LZX behavior from wimlib
// cd5e231c348c255ae5088873b5a66ee0eb96fa07: src/lzx_decompress.c and
// src/lzx_common.c, Copyright (C) 2012-2016 Eric Biggers, LGPL-2.1-or-later.
// See LICENSE-LGPL-2.1 and NOTICE.md in this directory. The MIT notice for
// the shared bitstream/canonical-code behavioral reference is also retained.

//! Native WIM LZX block decoding.

use crate::huffman::{InvalidCode, TableEntry, TwoLevelTable};
use alloc::vec::Vec;
mod cabinet;
mod delta;
pub use cabinet::{CabinetLzxDecoder, CabinetLzxError};
pub use delta::{LzxDeltaDecoder, LzxDeltaError, decompress_lzxd};

/// A malformed LZX block or unsupported configured block capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzxError {
    /// Maximum block size is zero or exceeds 2 MiB.
    InvalidMaxBlockSize,
    /// Output exceeds the configured maximum block size.
    OutputExceedsLimit,
    /// A block type is not verbatim, aligned, or uncompressed.
    InvalidBlockType,
    /// A block has zero length or exceeds the remaining output.
    InvalidBlockSize,
    /// Codeword lengths cannot describe a complete or empty canonical code.
    InvalidHuffmanCode,
    /// A repeated codeword-length run uses an invalid precode symbol.
    InvalidLengthRun,
    /// An uncompressed block initializes a recent offset to zero.
    InvalidRecentOffset,
    /// Uncompressed literal bytes extend past the available input.
    TruncatedUncompressedBlock,
    /// A match source or destination lies outside the block's output bounds.
    InvalidMatch,
}

impl From<InvalidCode> for LzxError {
    fn from(_: InvalidCode) -> Self {
        Self::InvalidHuffmanCode
    }
}

impl core::fmt::Display for LzxError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidMaxBlockSize => "invalid LZX maximum block size",
            Self::OutputExceedsLimit => "LZX output exceeds configured capacity",
            Self::InvalidBlockType => "invalid LZX block type",
            Self::InvalidBlockSize => "invalid LZX block size",
            Self::InvalidHuffmanCode => "invalid LZX canonical code lengths",
            Self::InvalidLengthRun => "invalid LZX codeword-length run",
            Self::InvalidRecentOffset => "zero LZX recent match offset",
            Self::TruncatedUncompressedBlock => "truncated LZX uncompressed block",
            Self::InvalidMatch => "LZX match exceeds output bounds",
        })
    }
}

impl core::error::Error for LzxError {}

const MAIN_SYMBOLS: usize = 656;
const LENGTH_SYMBOLS: usize = 249;
const PRE_SYMBOLS: usize = 20;
const LENS_OVERRUN: usize = 50;
const OFFSET_BASE: [usize; 50] = [
    0, 0, 0, 1, 2, 4, 6, 10, 14, 22, 30, 46, 62, 94, 126, 190, 254, 382, 510, 766, 1022, 1534,
    2046, 3070, 4094, 6142, 8190, 12286, 16382, 24574, 32766, 49150, 65534, 98302, 131070, 196606,
    262142, 393214, 524286, 655358, 786430, 917502, 1048574, 1179646, 1310718, 1441790, 1572862,
    1703934, 1835006, 1966078,
];
const EXTRA_BITS: [usize; 50] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17,
];
const EXTRA_BITS_ALIGNED: [usize; 50] = [
    0, 0, 0, 0, 1, 1, 2, 2, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11,
    11, 12, 12, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14,
];

/// Decode a complete WIM LZX chunk into the caller's exact-sized output.
///
/// `max_block_size` configures the same window as wimlib: it must be between
/// 1 and 2097152 inclusive, and is rounded up to a power of two with a minimum
/// window of 32768. WIMGAPI interoperability normally requires that minimum
/// window. This implements the WIM variant, including the fixed-size inverse
/// E8 transform, not cabinet framing or LZX DELTA extensions.
///
/// Coding bits and embedded integers have wimlib's zero-padding behavior;
/// uncompressed literal bytes require real input. Empty canonical codes emit
/// symbol zero. Up to 50 overrun codeword lengths are retained in scratch
/// storage, matching upstream delta-length decoding semantics for malformed
/// blocks. Resource checksums must detect otherwise accepted corruption.
///
/// The decoder allocates no memory and uses only safe Rust. On error, output
/// may contain a decoded prefix and must not be considered a valid resource.
/// Trailing compressed input is ignored after the requested output is full.
///
/// # Errors
///
/// Returns [`LzxError`] for invalid capacity, block type/size, Huffman codes,
/// recent offsets, repeated length runs, missing uncompressed bytes, or a
/// match that crosses output bounds. Match sources can reference earlier
/// blocks in the same chunk, but match destinations cannot cross block ends.
pub fn decompress_lzx(
    input: &[u8],
    output: &mut [u8],
    max_block_size: usize,
) -> Result<(), LzxError> {
    decompress_using(input, output, max_block_size, &mut Workspace::empty())
}

#[derive(Clone, Copy, Debug)]
struct Workspace {
    main_lengths: [u8; MAIN_SYMBOLS + LENS_OVERRUN],
    length_lengths: [u8; LENGTH_SYMBOLS + LENS_OVERRUN],
    main: TwoLevelTable<u16, 11, 16, 2726>,
    lengths: TwoLevelTable<u16, 9, 16, 878>,
    aligned: TwoLevelTable<u16, 7, 7, 128>,
    pre: TwoLevelTable<u16, 7, 15, 390>,
}

impl Workspace {
    fn empty() -> Self {
        Self {
            main_lengths: [0; MAIN_SYMBOLS + LENS_OVERRUN],
            length_lengths: [0; LENGTH_SYMBOLS + LENS_OVERRUN],
            main: TwoLevelTable::empty(),
            lengths: TwoLevelTable::empty(),
            aligned: TwoLevelTable::empty(),
            pre: TwoLevelTable::empty(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct LzxDecoder {
    workspace: Vec<Workspace>,
}

impl LzxDecoder {
    pub(crate) fn new() -> Result<Self, alloc::collections::TryReserveError> {
        Ok(Self {
            workspace: crate::memory::filled_vec(1, Workspace::empty())?,
        })
    }

    pub(crate) fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        maximum: usize,
    ) -> Result<(), LzxError> {
        decompress_using(input, output, maximum, &mut self.workspace[0])
    }
}

fn decompress_using(
    input: &[u8],
    output: &mut [u8],
    max_block_size: usize,
    workspace: &mut Workspace,
) -> Result<(), LzxError> {
    if max_block_size == 0 || max_block_size > (1 << 21) {
        return Err(LzxError::InvalidMaxBlockSize);
    }
    if output.len() > max_block_size {
        return Err(LzxError::OutputExceedsLimit);
    }
    let window_order = (usize::BITS - (max_block_size - 1).leading_zeros()).max(15) as usize;
    let max_offset = (1usize << window_order) - 3;
    let mut offset_slots = 30;
    while offset_slots < OFFSET_BASE.len() && max_offset >= OFFSET_BASE[offset_slots] {
        offset_slots += 1;
    }
    let num_main_symbols = 256 + offset_slots * 8;
    workspace.main_lengths.fill(0);
    workspace.length_lengths.fill(0);
    let mut recent_offsets = [1usize; 3];
    let mut bits = Bits::new(input);
    let mut produced = 0;
    let mut may_have_e8 = false;

    while produced < output.len() {
        bits.ensure(4);
        let block_type = bits.pop(3);
        let default_size = bits.pop(1) != 0;
        let block_size = if default_size {
            32768
        } else {
            let mut size = bits.read(16) as usize;
            if window_order >= 16 {
                size = (size << 8) | bits.read(8) as usize;
            }
            size
        };
        let mut aligned_lengths = [0u8; 8];
        match block_type {
            1 | 2 => {
                if block_type == 2 {
                    for length in &mut aligned_lengths {
                        *length = bits.read(3) as u8;
                    }
                }
                read_lengths(
                    &mut bits,
                    &mut workspace.pre,
                    &mut workspace.main_lengths,
                    256,
                )?;
                read_lengths(
                    &mut bits,
                    &mut workspace.pre,
                    &mut workspace.main_lengths[256..],
                    num_main_symbols - 256,
                )?;
                read_lengths(
                    &mut bits,
                    &mut workspace.pre,
                    &mut workspace.length_lengths,
                    LENGTH_SYMBOLS,
                )?;
            }
            3 => {
                // If already aligned, align_uncompressed consumes a whole extra unit;
                // this seemingly redundant discard is part of the format.
                bits.align_uncompressed();
                for offset in &mut recent_offsets {
                    *offset = bits.literal_u32() as usize;
                }
                if recent_offsets.contains(&0) {
                    return Err(LzxError::InvalidRecentOffset);
                }
            }
            _ => return Err(LzxError::InvalidBlockType),
        }
        if block_size == 0 || block_size > output.len() - produced {
            return Err(LzxError::InvalidBlockSize);
        }
        let block_end = produced + block_size;
        if block_type == 3 {
            output[produced..block_end].copy_from_slice(bits.literal_bytes(block_size)?);
            if block_size & 1 != 0 {
                bits.literal_byte();
            }
            produced = block_end;
            may_have_e8 = true;
            continue;
        }

        workspace
            .main
            .rebuild::<MAIN_SYMBOLS>(&workspace.main_lengths[..num_main_symbols])?;
        workspace
            .lengths
            .rebuild::<LENGTH_SYMBOLS>(&workspace.length_lengths[..LENGTH_SYMBOLS])?;
        (bits, produced) = if block_type == 2 {
            workspace.aligned.rebuild::<8>(&aligned_lengths)?;
            decode_block::<true>(
                bits,
                workspace,
                output,
                produced,
                block_end,
                &mut recent_offsets,
            )?
        } else {
            decode_block::<false>(
                bits,
                workspace,
                output,
                produced,
                block_end,
                &mut recent_offsets,
            )?
        };
        may_have_e8 |= workspace.main_lengths[0xe8] != 0;
    }
    if may_have_e8 {
        inverse_e8(output, 0, 12_000_000);
    }
    Ok(())
}

fn decode_block<'a, const ALIGNED: bool>(
    mut bits: Bits<'a>,
    workspace: &Workspace,
    output: &mut [u8],
    mut produced: usize,
    block_end: usize,
    recent_offsets: &mut [usize; 3],
) -> Result<(Bits<'a>, usize), LzxError> {
    while produced < block_end {
        let symbol = decode_huffman(&workspace.main, &mut bits);
        if symbol < 256 {
            output[produced] = symbol as u8;
            produced += 1;
            continue;
        }
        let mut length = symbol & 7;
        let slot = (symbol - 256) >> 3;
        if length == 7 {
            length += decode_huffman(&workspace.lengths, &mut bits);
        }
        length += 2;
        let offset = if slot < 3 {
            let offset = recent_offsets[slot];
            // R2 does not demote R1: this deliberately is not true LRU.
            recent_offsets[slot] = recent_offsets[0];
            offset
        } else {
            let offset = if ALIGNED && slot >= 8 {
                let extra_high = bits.read(EXTRA_BITS_ALIGNED[slot]) as usize;
                let extra_low = decode_huffman(&workspace.aligned, &mut bits);
                OFFSET_BASE[slot] + ((extra_high << 3) | extra_low)
            } else {
                let extra = bits.read(EXTRA_BITS[slot]) as usize;
                OFFSET_BASE[slot] + extra
            };
            recent_offsets[2] = recent_offsets[1];
            recent_offsets[1] = recent_offsets[0];
            offset
        };
        recent_offsets[0] = offset;
        if offset == 0 || offset > produced || length > block_end - produced {
            return Err(LzxError::InvalidMatch);
        }
        crate::copy_lz_match_wild(output, produced, offset, length);
        produced += length;
    }
    Ok((bits, produced))
}

fn read_lengths(
    bits: &mut impl HuffmanBits,
    pre: &mut TwoLevelTable<u16, 7, 15, 390>,
    lengths: &mut [u8],
    count: usize,
) -> Result<(), LzxError> {
    let mut pre_lengths = [0u8; PRE_SYMBOLS];
    for length in &mut pre_lengths {
        *length = bits.read(4) as u8;
    }
    pre.rebuild::<PRE_SYMBOLS>(&pre_lengths)?;
    let mut position = 0;
    while position < count {
        let symbol = decode_huffman(pre, bits);
        let (run, length) = match symbol {
            0..=16 => (1, delta_length(lengths[position], symbol)),
            17 => (4 + bits.read(4) as usize, 0),
            18 => (20 + bits.read(5) as usize, 0),
            _ => {
                let run = 4 + bits.read(1) as usize;
                let delta = decode_huffman(pre, bits);
                if delta > 17 {
                    return Err(LzxError::InvalidLengthRun);
                }
                (run, delta_length(lengths[position], delta))
            }
        };
        let end = position + run;
        let slice = lengths
            .get_mut(position..end)
            .ok_or(LzxError::InvalidLengthRun)?;
        slice.fill(length);
        position = end;
    }
    Ok(())
}

fn delta_length(previous: u8, delta: usize) -> u8 {
    let value = i16::from(previous) - delta as i16;
    (if value < 0 { value + 17 } else { value }) as u8
}

fn inverse_e8(output: &mut [u8], frame_start: u64, file_size: i32) {
    let limit = output.len().saturating_sub(10);
    let mut position = 0;
    while position < limit {
        // Probe eight bytes at once for 0xe8 and jump directly to the lowest matching lane.
        let word = u64::from_le_bytes(output[position..position + 8].try_into().unwrap())
            ^ 0xe8e8_e8e8_e8e8_e8e8;
        let mask = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
        if mask == 0 {
            position += 8;
            continue;
        }
        position += (mask.trailing_zeros() >> 3) as usize;
        if position >= limit {
            break;
        }
        let bytes = &mut output[position + 1..position + 5];
        let absolute = i32::from_le_bytes(bytes.try_into().unwrap());
        let current = (frame_start + position as u64) as i32;
        if absolute >= -current && absolute < file_size {
            let relative = if absolute >= 0 {
                absolute.wrapping_sub(current)
            } else {
                absolute.wrapping_add(file_size)
            };
            bytes.copy_from_slice(&relative.to_le_bytes());
        }
        position += 5;
    }
}

#[inline(always)]
fn decode_huffman<E: TableEntry, const B: usize, const L: usize, const S: usize>(
    code: &TwoLevelTable<E, B, L, S>,
    bits: &mut impl HuffmanBits,
) -> usize {
    bits.ensure(L);
    let entry = code.root_entry(bits.peek(B) as usize);
    if L > B && entry.is_subtable() {
        let (sym, total_len) = code.decode_subtable(entry, bits.peek(L) << (32 - L));
        bits.remove(total_len);
        return sym;
    }
    bits.remove(entry.length());
    entry.symbol()
}

// CAB and WIM share canonical codes, but CAB requires strict input bounds.
trait HuffmanBits {
    fn ensure(&mut self, count: usize);
    fn peek(&self, count: usize) -> u32;
    fn remove(&mut self, count: usize);

    fn read(&mut self, count: usize) -> u32 {
        self.ensure(count);
        let value = self.peek(count);
        self.remove(count);
        value
    }
}

#[derive(Clone, Copy)]
struct Bits<'a> {
    input: &'a [u8],
    next: usize,
    buffer: u64,
    remaining: usize,
    padded_bits: usize,
}

impl HuffmanBits for Bits<'_> {
    #[inline(always)]
    fn ensure(&mut self, count: usize) {
        self.ensure(count);
    }

    #[inline(always)]
    fn peek(&self, count: usize) -> u32 {
        self.peek(count)
    }

    #[inline(always)]
    fn remove(&mut self, count: usize) {
        self.remove(count);
    }
}

impl<'a> Bits<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            next: 0,
            buffer: 0,
            remaining: 0,
            padded_bits: 0,
        }
    }

    #[inline(always)]
    fn ensure(&mut self, count: usize) {
        if self.remaining >= count {
            return;
        }
        if let Some(bytes) = self.input[self.next..].get(..4) {
            let words =
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).rotate_left(16);
            self.buffer |= u64::from(words) << (32 - self.remaining);
            self.next += 4;
            self.remaining += 32;
        } else {
            let (next, buffer, remaining, padded_bits) = Self::ensure_slow_vals(
                self.input,
                self.next,
                self.buffer,
                self.remaining,
                self.padded_bits,
                count,
            );
            self.next = next;
            self.buffer = buffer;
            self.remaining = remaining;
            self.padded_bits = padded_bits;
        }
    }

    // Pass fields by value so the hot decode loop keeps `Bits` in registers
    // rather than spilling it to a stack slot for a `&mut self` call.
    #[cold]
    #[inline(never)]
    fn ensure_slow_vals(
        input: &[u8],
        mut next: usize,
        mut buffer: u64,
        mut remaining: usize,
        mut padded_bits: usize,
        count: usize,
    ) -> (usize, u64, usize, usize) {
        while remaining < count {
            if let Some(word) = input[next..].get(..2) {
                buffer |= u64::from(u16::from_le_bytes([word[0], word[1]])) << (48 - remaining);
                next += 2;
                remaining += 16;
            } else {
                padded_bits += 16;
                remaining += 16;
            }
        }
        (next, buffer, remaining, padded_bits)
    }

    #[inline(always)]
    fn peek(&self, count: usize) -> u32 {
        ((self.buffer >> 1) >> (63 - count)) as u32
    }

    #[inline(always)]
    fn remove(&mut self, count: usize) {
        self.buffer <<= count;
        self.remaining -= count;
    }

    #[inline(always)]
    fn pop(&mut self, count: usize) -> u32 {
        let value = self.peek(count);
        self.remove(count);
        value
    }

    #[inline(always)]
    fn read(&mut self, count: usize) -> u32 {
        self.ensure(count);
        self.pop(count)
    }

    #[cold]
    fn align_uncompressed(&mut self) {
        let discard = if self.remaining & 15 == 0 {
            16
        } else {
            self.remaining & 15
        };
        self.ensure(discard);
        self.remove(discard);
        // Real word loads stop permanently once EOF zero-padding begins, so
        // `remaining.saturating_sub(padded_bits)` yields exact unread real bits.
        let real_unread = self.remaining.saturating_sub(self.padded_bits);
        self.next -= (real_unread / 16) * 2;
        self.buffer = 0;
        self.remaining = 0;
        self.padded_bits = 0;
    }

    fn literal_byte(&mut self) -> u8 {
        if let Some(&byte) = self.input.get(self.next) {
            self.next += 1;
            byte
        } else {
            0
        }
    }

    fn literal_u32(&mut self) -> u32 {
        if let Some(bytes) = self.input[self.next..].get(..4) {
            self.next += 4;
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            0
        }
    }

    fn literal_bytes(&mut self, count: usize) -> Result<&'a [u8], LzxError> {
        let bytes = self.input[self.next..]
            .get(..count)
            .ok_or(LzxError::TruncatedUncompressedBlock)?;
        self.next += count;
        Ok(bytes)
    }
}

#[cfg(test)]
mod lookup_regression {
    use super::*;
    use alloc::vec::Vec;

    struct Codeword {
        bits: u32,
        remaining: usize,
    }

    impl HuffmanBits for Codeword {
        fn ensure(&mut self, _: usize) {}
        fn peek(&self, count: usize) -> u32 {
            (self.bits >> 1) >> (31 - count)
        }
        fn remove(&mut self, count: usize) {
            self.bits <<= count;
            self.remaining -= count;
        }
    }

    #[test]
    fn short_lookup_replicates_every_unused_suffix_without_consuming_it() {
        let mut fast = TwoLevelTable::<u16, 11, 16, 2726>::empty();
        fast.rebuild::<2>(&[1, 1]).unwrap();
        for symbol in 0..2 {
            for suffix in 0..1 << 10 {
                let mut bits = Codeword {
                    bits: ((symbol as u32) << 31) | ((suffix as u32) << 21),
                    remaining: 1,
                };
                assert_eq!(decode_huffman(&fast, &mut bits), symbol);
                assert_eq!(bits.remaining, 0);
            }
        }
    }

    #[test]
    fn fast_and_long_canonical_codewords_consume_exact_lengths() {
        // Complete canonical tree with one code at each length 1..15 and
        // two at length 16. This crosses the lookup/subtable boundary and
        // has independently known codewords: 0, 10, 110, ..., 111...110/1.
        let lengths: Vec<u8> = (1..=16).chain([16]).collect();
        let mut fast = TwoLevelTable::<u16, 11, 16, 2726>::empty();
        fast.rebuild::<17>(&lengths).unwrap();
        let mut wide = TwoLevelTable::<u32, 11, 16, 4648>::empty();
        wide.rebuild::<17>(&lengths).unwrap();
        for (symbol, &length) in lengths.iter().enumerate() {
            let length = usize::from(length);
            let word = if symbol == 16 {
                65535
            } else {
                (1u32 << length) - 2
            };
            let mut bits = Codeword {
                bits: word << (32 - length),
                remaining: 16,
            };
            assert_eq!(decode_huffman(&fast, &mut bits), symbol);
            assert_eq!(bits.remaining, 16 - length);
            let mut wide_bits = Codeword {
                bits: word << (32 - length),
                remaining: 16,
            };
            assert_eq!(decode_huffman(&wide, &mut wide_bits), symbol);
            assert_eq!(wide_bits.remaining, 16 - length);
        }
    }
}
