// XPRESS format and compatibility behavior based on wimlib at
// cd5e231c348c255ae5088873b5a66ee0eb96fa07, src/xpress_decompress.c:
// Copyright (C) 2012-2016 Eric Biggers, LGPL-2.1-or-later.
// This Rust implementation is distributed under LGPL-2.1-or-later.
// The shared bitstream/Huffman behavioral reference has the MIT notice
// preserved in NOTICE.md. No C code or library is linked by this crate.

use crate::DecodeError;
use crate::huffman::{TableEntry, TwoLevelTable};
use alloc::vec::Vec;

const HEADER_BYTES: usize = 256;
const SYMBOLS: usize = 512;
const MAX_CODE_LENGTH: usize = 15;
const LOOKUP_BITS: usize = 11;
const TABLE_SIZE: usize = 2566;

/// Decode one WIM XPRESS Huffman block into the exact-sized `output` slice.
///
/// This follows wimlib's compatibility behavior: missing coding units and
/// embedded length bytes are zero-padded, an empty Huffman code emits zeroes,
/// and decoding stops when output is full without requiring an end marker.
/// WIM callers must check the decompressed resource's digest to detect corrupt
/// input that these permissive rules cannot reject. Trailing input is ignored.
///
/// This function allocates no memory and contains no unsafe code. It places no
/// independent block-size limit on output; the WIM resource layer must enforce
/// its configured chunk size (XPRESS normally uses at most 65536 bytes).
/// On failure the output may contain a partially decoded prefix; its contents
/// are otherwise unspecified. Input and output must be separate slices.
///
/// # Errors
///
/// Returns [`DecodeError`] if the header is missing, a nonempty Huffman code is
/// incomplete/oversubscribed, or a match extends outside the output bounds.
pub fn decompress_xpress(input: &[u8], output: &mut [u8]) -> Result<(), DecodeError> {
    decompress_using::<false>(input, output, &mut HuffmanCode::empty())
}

/// Decode a Windows Compression API XPRESS Huffman chunk.
/// Supports the 32-bit match-length escape used for chunks larger than 64 KiB.
/// The escape is specified by [MS-XCA section 2.2.4](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-xca/26db8e62-bbd8-472c-a09e-623f6de10f0b).
/// The caller must verify the output digest because truncated coding units use
/// the compatibility padding behavior described by [`decompress_xpress`].
pub fn decompress_xpress_windows(input: &[u8], output: &mut [u8]) -> Result<(), DecodeError> {
    decompress_using::<true>(input, output, &mut HuffmanCode::empty())
}

/// Decode an MS-XCA XPRESS Huffman buffer, as used by NT format 4.
///
/// Unlike the WIM decoder, this accepts successive Huffman blocks and rejects
/// truncated coding units. `output` must have the exact decompressed size.
/// Matches may cross the nominal 64 KiB block boundary and refer to previous
/// blocks. No allocation is performed. On error, output may be partially written.
/// Decoding stops when output is full; trailing input and the optional EOF
/// symbol are ignored. An empty output succeeds without reading input.
/// NT callers use `RtlDecompressBufferEx` with a decompression workspace for
/// this format.
///
/// # Errors
/// Returns a Windows buffer codec error for malformed codes, truncated input,
/// invalid offsets, or matches exceeding the supplied output.
pub fn decompress_xpress_huffman_buffer(
    mut input: &[u8],
    output: &mut [u8],
) -> Result<usize, crate::BufferError> {
    use crate::nt_common::Error;
    let mut produced = 0;
    while produced < output.len() {
        let header: &[u8; HEADER_BYTES] = input
            .get(..HEADER_BYTES)
            .and_then(|slice| slice.try_into().ok())
            .ok_or(Error::TruncatedInput)?;
        let code = HuffmanCode::from_header(header).map_err(|_| Error::InvalidData)?;
        if code.table.is_empty() {
            return Err(Error::InvalidData);
        }
        let mut bits = InputBitstream::new(&input[HEADER_BYTES..]);
        bits.ensure_bits(16);
        bits.ensure_bits(32);
        let block_start = produced;
        while produced - block_start < 65536 && produced < output.len() {
            let symbol = code.decode(&mut bits);
            bits.ensure_bits(16);
            if bits.truncated {
                return Err(Error::TruncatedInput);
            }
            if symbol < 256 {
                output[produced] = symbol as u8;
                produced += 1;
                continue;
            }
            let offset_bits = u32::from((symbol >> 4) as u8 & 15);
            let mut length = symbol & 15;
            if length == 15 {
                length += usize::from(bits.read_byte());
                if length == 270 {
                    length = usize::from(bits.read_u16());
                    if length == 0 {
                        length =
                            usize::try_from(bits.read_u32()).map_err(|_| Error::InvalidData)?;
                    }
                    if length < 15 {
                        return Err(Error::InvalidData);
                    }
                }
            }
            let offset = (1usize << offset_bits) | bits.pop_bits(offset_bits) as usize;
            bits.ensure_bits(16);
            if bits.truncated {
                return Err(Error::TruncatedInput);
            }
            let length = length.checked_add(3).ok_or(Error::InvalidData)?;
            crate::nt_common::copy(output, produced, offset, length)?;
            produced += length;
        }
        input = bits.input;
    }
    Ok(produced)
}

#[derive(Debug)]
pub(crate) struct XpressDecoder {
    code: Vec<HuffmanCode>,
}

impl XpressDecoder {
    pub(crate) fn new() -> Result<Self, alloc::collections::TryReserveError> {
        Ok(Self {
            code: crate::memory::filled_vec(1, HuffmanCode::empty())?,
        })
    }

    pub(crate) fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), DecodeError> {
        decompress_using::<false>(input, output, &mut self.code[0])
    }
}

fn decompress_using<const WINDOWS_LENGTHS: bool>(
    input: &[u8],
    output: &mut [u8],
    huffman: &mut HuffmanCode,
) -> Result<(), DecodeError> {
    let header: &[u8; HEADER_BYTES] = input
        .get(..HEADER_BYTES)
        .and_then(|slice| slice.try_into().ok())
        .ok_or(DecodeError::HeaderTooShort)?;
    huffman.rebuild(header)?;
    let bits = InputBitstream::new(&input[HEADER_BYTES..]);
    decode_loop::<WINDOWS_LENGTHS>(huffman, bits, output)
}

fn decode_loop<const WINDOWS_LENGTHS: bool>(
    huffman: &HuffmanCode,
    mut bits: InputBitstream<'_>,
    output: &mut [u8],
) -> Result<(), DecodeError> {
    let mut produced = 0;

    while produced < output.len() {
        let symbol = huffman.decode(&mut bits);
        if symbol < 256 {
            output[produced] = symbol as u8;
            produced += 1;
            continue;
        }

        let log_offset = u32::from((symbol >> 4) as u8 & 15);
        // This prefetch is essential: length bytes are interleaved after the
        // coding words consumed by the bitreader, not at a bit-aligned cursor.
        bits.ensure_bits(16);
        let offset = (1usize << log_offset) | bits.pop_bits(log_offset) as usize;
        let mut length = symbol & 15;
        if length == 15 {
            length += usize::from(bits.read_byte());
            if length == 270 {
                length = usize::from(bits.read_u16());
                if WINDOWS_LENGTHS && length == 0 {
                    length = bits.read_u32() as usize;
                }
            }
        }
        length = length
            .checked_add(3)
            .ok_or(DecodeError::MatchExceedsOutput {
                length,
                remaining: output.len() - produced,
            })?;

        if offset > produced {
            return Err(DecodeError::InvalidMatchOffset { offset, produced });
        }
        let remaining = output.len() - produced;
        if length > remaining {
            return Err(DecodeError::MatchExceedsOutput { length, remaining });
        }
        crate::copy_lz_match_wild(output, produced, offset, length);
        produced += length;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct HuffmanCode {
    table: TwoLevelTable<u16, LOOKUP_BITS, MAX_CODE_LENGTH, TABLE_SIZE>,
}

impl HuffmanCode {
    fn empty() -> Self {
        Self {
            table: TwoLevelTable::empty(),
        }
    }

    fn from_header(header: &[u8; HEADER_BYTES]) -> Result<Self, DecodeError> {
        let mut code = Self::empty();
        code.rebuild(header)?;
        Ok(code)
    }

    fn rebuild(&mut self, header: &[u8; HEADER_BYTES]) -> Result<(), DecodeError> {
        const {
            assert!(SYMBOLS <= u16::MAX_SYMBOLS);
        }
        let mut counts = [0u16; MAX_CODE_LENGTH + 1];
        for &byte in header {
            counts[usize::from(byte & 15)] += 1;
            counts[usize::from(byte >> 4)] += 1;
        }
        let mut offsets = [0u16; MAX_CODE_LENGTH + 1];
        let mut num_used = 0u16;
        let mut remaining = 1i32;
        for length in 1..=MAX_CODE_LENGTH {
            let count = counts[length];
            remaining = (remaining << 1) - i32::from(count);
            if remaining < 0 {
                return Err(DecodeError::InvalidHuffmanCode);
            }
            offsets[length] = num_used;
            num_used += count;
        }
        if num_used == 0 {
            self.table.clear_empty();
            return Ok(());
        }
        if remaining != 0 {
            return Err(DecodeError::InvalidHuffmanCode);
        }
        let mut sorted_syms = [0u16; SYMBOLS];
        for (index, &byte) in header.iter().enumerate() {
            let l0 = usize::from(byte & 15);
            if l0 != 0 {
                sorted_syms[usize::from(offsets[l0])] = (2 * index) as u16;
                offsets[l0] += 1;
            }
            let l1 = usize::from(byte >> 4);
            if l1 != 0 {
                sorted_syms[usize::from(offsets[l1])] = (2 * index + 1) as u16;
                offsets[l1] += 1;
            }
        }
        self.table
            .fill(&mut counts, &sorted_syms[..usize::from(num_used)])
            .map_err(|_| DecodeError::InvalidHuffmanCode)
    }

    #[inline(always)]
    fn decode(&self, bits: &mut InputBitstream<'_>) -> usize {
        bits.ensure_bits(MAX_CODE_LENGTH as u32);
        let entry = self
            .table
            .root_entry(bits.peek_bits(LOOKUP_BITS as u32) as usize);
        if !entry.is_subtable() {
            bits.remove_bits(entry.length() as u32);
            return entry.symbol();
        }
        let (symbol, total_len) = self.table.decode_subtable(entry, bits.buffer);
        bits.remove_bits(total_len as u32);
        symbol
    }
}

// Models wimlib's 32-bit left-aligned bit buffer and 16-bit little-endian
// coding units. Refill positions must agree even if fewer bits would suffice.
struct InputBitstream<'a> {
    input: &'a [u8],
    buffer: u32,
    bits_left: u32,
    truncated: bool,
}

impl<'a> InputBitstream<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            buffer: 0,
            bits_left: 0,
            truncated: false,
        }
    }

    #[inline(always)]
    fn ensure_bits(&mut self, required: u32) {
        if self.bits_left >= required {
            return;
        }
        if let Some((&[b0, b1], rest)) = self.input.split_first_chunk::<2>() {
            self.buffer |= u32::from(u16::from_le_bytes([b0, b1])) << (16 - self.bits_left);
            self.input = rest;
            self.bits_left += 16;
        } else {
            self.mark_truncated();
        }
    }

    // Keep cold truncation markers inline so the hot decode loop preserves
    // bitstream state in registers instead of spilling on call boundaries.
    #[cold]
    #[inline]
    fn mark_truncated(&mut self) {
        self.truncated = true;
        // Padding does not consume a lone remaining input byte; that byte
        // can still be read as a literal match-length extension.
        self.bits_left = 32;
    }

    #[cold]
    #[inline]
    fn mark_truncated_zero(&mut self) -> u32 {
        self.truncated = true;
        0
    }

    #[inline(always)]
    fn peek_bits(&self, count: u32) -> u32 {
        (self.buffer >> 1) >> (31 - count)
    }

    #[inline(always)]
    fn remove_bits(&mut self, count: u32) {
        self.buffer <<= count;
        self.bits_left -= count;
    }

    #[inline(always)]
    fn pop_bits(&mut self, count: u32) -> u32 {
        let value = self.peek_bits(count);
        self.remove_bits(count);
        value
    }

    #[inline(always)]
    fn read_byte(&mut self) -> u8 {
        if let Some((&byte, rest)) = self.input.split_first() {
            self.input = rest;
            byte
        } else {
            self.mark_truncated_zero() as u8
        }
    }

    #[inline]
    fn read_u32(&mut self) -> u32 {
        if let Some((&bytes, rest)) = self.input.split_first_chunk::<4>() {
            self.input = rest;
            u32::from_le_bytes(bytes)
        } else {
            self.mark_truncated_zero()
        }
    }

    #[inline]
    fn read_u16(&mut self) -> u16 {
        if let Some((&bytes, rest)) = self.input.split_first_chunk::<2>() {
            self.input = rest;
            u16::from_le_bytes(bytes)
        } else {
            self.mark_truncated_zero() as u16
        }
    }
}
