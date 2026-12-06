// SPDX-License-Identifier: LGPL-2.1-or-later
// Two-level canonical Huffman decode table following wimlib's
// `make_huffman_decode_table()` behavioral reference (see NOTICE.md).

/// Error returned when codeword lengths do not form a valid canonical table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidCode;

/// Packed entry encoding a two-level Huffman root or subtable slot.
pub(crate) trait TableEntry: Copy {
    const MAX_SYMBOLS: usize;
    const MAX_TABLE_SIZE: usize;
    const MAX_SUBTABLE_BITS: usize;
    #[cfg(any(feature = "xpress", feature = "lzx"))]
    const ZERO: Self;

    fn leaf(symbol: usize, len: usize) -> Self;
    fn subtable(pos: usize, bits: usize) -> Self;
    fn is_subtable(self) -> bool;
    fn symbol(self) -> usize;
    fn length(self) -> usize;
    fn subtable_pos(self) -> usize;
    fn subtable_bits(self) -> usize;
}

impl TableEntry for u16 {
    // Bit 15 distinguishes subtable pointers from leaves; leaves pack 11-bit symbol + 4-bit len,
    // and subtable pointers pack 12-bit offset (<= 4095) + 3-bit `(subtable_bits - 1)` (<= 7).
    const MAX_SYMBOLS: usize = 2048;
    const MAX_TABLE_SIZE: usize = 4096;
    const MAX_SUBTABLE_BITS: usize = 8;
    #[cfg(any(feature = "xpress", feature = "lzx"))]
    const ZERO: Self = 0;

    #[inline(always)]
    fn leaf(symbol: usize, len: usize) -> Self {
        ((symbol as u16) << 4) | (len as u16)
    }

    #[inline(always)]
    fn subtable(pos: usize, bits: usize) -> Self {
        0x8000 | ((pos as u16) << 3) | ((bits - 1) as u16)
    }

    #[inline(always)]
    fn is_subtable(self) -> bool {
        (self as i16) < 0
    }

    #[inline(always)]
    fn symbol(self) -> usize {
        (self >> 4) as usize
    }

    #[inline(always)]
    fn length(self) -> usize {
        (self & 0xf) as usize
    }

    #[inline(always)]
    fn subtable_pos(self) -> usize {
        ((self as usize) >> 3) & 0xfff
    }

    #[inline(always)]
    fn subtable_bits(self) -> usize {
        ((self & 7) + 1) as usize
    }
}

#[cfg(feature = "lzx")]
impl TableEntry for u32 {
    // Bit 31 distinguishes subtable pointers from leaves; leaves pack symbol + 4-bit len
    // (capped at 16-bit symbol indices to match `sorted_syms: &[u16]`),
    // and subtable pointers pack offset + 4-bit `(subtable_bits - 1)` (<= 14).
    const MAX_SYMBOLS: usize = 1 << 16;
    const MAX_TABLE_SIZE: usize = 1 << 24;
    const MAX_SUBTABLE_BITS: usize = 15;
    const ZERO: Self = 0;

    #[inline(always)]
    fn leaf(symbol: usize, len: usize) -> Self {
        ((symbol as u32) << 4) | (len as u32)
    }

    #[inline(always)]
    fn subtable(pos: usize, bits: usize) -> Self {
        0x8000_0000 | ((pos as u32) << 4) | ((bits - 1) as u32)
    }

    #[inline(always)]
    fn is_subtable(self) -> bool {
        (self as i32) < 0
    }

    #[inline(always)]
    fn symbol(self) -> usize {
        (self >> 4) as usize
    }

    #[inline(always)]
    fn length(self) -> usize {
        (self & 0xf) as usize
    }

    #[inline(always)]
    fn subtable_pos(self) -> usize {
        ((self & 0x7fff_ffff) >> 4) as usize
    }

    #[inline(always)]
    fn subtable_bits(self) -> usize {
        ((self & 0xf) + 1) as usize
    }
}

/// Populate a two-level canonical decode table from `len_counts[1..=MAX_LEN]` and
/// `sorted_syms` ordered by ascending `(codeword_len, symbol)`.
pub(crate) fn fill_two_level_table<E: TableEntry, const TABLE_BITS: usize, const MAX_LEN: usize>(
    table: &mut [E],
    len_counts: &mut [u16],
    sorted_syms: &[u16],
) -> Result<(), InvalidCode> {
    const {
        assert!(matches!(TABLE_BITS, 1..=15));
        assert!(matches!(MAX_LEN, 1..=16));
        assert!(MAX_LEN <= TABLE_BITS || MAX_LEN - TABLE_BITS <= E::MAX_SUBTABLE_BITS);
    }
    if len_counts.len() <= MAX_LEN || table.len() < (1usize << TABLE_BITS) {
        return Err(InvalidCode);
    }

    let mut sym_idx = 0usize;
    let mut entry_pos = 0usize;
    let root_max = TABLE_BITS.min(MAX_LEN);
    for (len, &count) in (1..=root_max).zip(&len_counts[1..=root_max]) {
        let repeat = 1usize << (TABLE_BITS - len);
        let count = usize::from(count);
        for &sym in &sorted_syms[sym_idx..sym_idx + count] {
            let entry = E::leaf(usize::from(sym), len);
            table[entry_pos..entry_pos + repeat].fill(entry);
            entry_pos += repeat;
        }
        sym_idx += count;
    }

    if sym_idx < sorted_syms.len() {
        if MAX_LEN <= TABLE_BITS {
            return Err(InvalidCode);
        }
        let mut codeword = entry_pos << 1;
        let mut codeword_len = TABLE_BITS + 1;
        let mut subtable_pos = 1usize << TABLE_BITS;
        let mut subtable_bits = 0usize;
        let mut subtable_prefix = usize::MAX;

        while sym_idx < sorted_syms.len() {
            while len_counts[codeword_len] == 0 {
                codeword_len += 1;
                codeword <<= 1;
                if codeword_len > MAX_LEN {
                    return Err(InvalidCode);
                }
            }
            let rem_len = codeword_len - TABLE_BITS;
            let prefix = codeword >> rem_len;
            if prefix != subtable_prefix {
                subtable_prefix = prefix;
                subtable_bits = rem_len;
                let mut rem = (1isize << rem_len) - len_counts[codeword_len] as isize;
                while rem > 0 {
                    subtable_bits += 1;
                    if TABLE_BITS + subtable_bits > MAX_LEN {
                        return Err(InvalidCode);
                    }
                    rem = (rem << 1) - len_counts[TABLE_BITS + subtable_bits] as isize;
                }
                let size = 1usize << subtable_bits;
                if subtable_pos + size > table.len() || table.len() > E::MAX_TABLE_SIZE {
                    return Err(InvalidCode);
                }
                table[subtable_prefix] = E::subtable(subtable_pos, subtable_bits);
            }

            let entry = E::leaf(usize::from(sorted_syms[sym_idx]), rem_len);
            let count = 1usize << (subtable_bits - rem_len);
            table[subtable_pos..subtable_pos + count].fill(entry);
            subtable_pos += count;
            len_counts[codeword_len] -= 1;
            codeword += 1;
            sym_idx += 1;
        }
    }
    Ok(())
}

/// Resolve a second-level lookup from left-aligned bits (`buffer`),
/// shifting past `TABLE_BITS` inside the cold path to keep hot loops lean.
#[inline(always)]
fn decode_subtable_inner<E: TableEntry, const TABLE_BITS: usize>(
    table: &[E],
    entry: E,
    buffer: u32,
) -> (usize, usize) {
    let sub_pos = entry.subtable_pos();
    let sub_bits = entry.subtable_bits();
    let sub_idx = ((buffer << TABLE_BITS) >> (32 - sub_bits)) as usize;
    let sub_entry = table[sub_pos + sub_idx];
    (sub_entry.symbol(), TABLE_BITS + sub_entry.length())
}

/// Slice-backed cold second-level lookup for dynamically sized tables (LZMS).
#[cfg(feature = "lzms")]
#[cold]
#[inline(never)]
pub(crate) fn decode_subtable_slice<E: TableEntry, const TABLE_BITS: usize>(
    table: &[E],
    entry: E,
    buffer: u32,
) -> (usize, usize) {
    decode_subtable_inner::<E, TABLE_BITS>(table, entry, buffer)
}

/// Fixed-capacity two-level canonical Huffman decode table.
#[cfg(any(feature = "xpress", feature = "lzx"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct TwoLevelTable<
    E: TableEntry,
    const TABLE_BITS: usize,
    const MAX_LEN: usize,
    const TABLE_SIZE: usize,
> {
    table: [E; TABLE_SIZE],
    empty: bool,
}

#[cfg(any(feature = "xpress", feature = "lzx"))]
impl<E: TableEntry, const TABLE_BITS: usize, const MAX_LEN: usize, const TABLE_SIZE: usize>
    TwoLevelTable<E, TABLE_BITS, MAX_LEN, TABLE_SIZE>
{
    pub(crate) fn empty() -> Self {
        const {
            assert!(matches!(TABLE_BITS, 1..=15));
            assert!(matches!(MAX_LEN, 1..=16));
            assert!(TABLE_SIZE >= (1usize << TABLE_BITS));
            assert!(TABLE_SIZE <= E::MAX_TABLE_SIZE);
            assert!(MAX_LEN <= TABLE_BITS || MAX_LEN - TABLE_BITS <= E::MAX_SUBTABLE_BITS);
        }
        Self {
            table: [E::ZERO; TABLE_SIZE],
            empty: true,
        }
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.empty
    }

    #[inline(always)]
    pub(crate) fn root_entry(&self, index: usize) -> E {
        self.table[index]
    }

    pub(crate) fn clear_empty(&mut self) {
        self.empty = true;
        self.table[..1usize << TABLE_BITS].fill(E::ZERO);
    }

    pub(crate) fn fill(
        &mut self,
        len_counts: &mut [u16],
        sorted_syms: &[u16],
    ) -> Result<(), InvalidCode> {
        self.empty = false;
        fill_two_level_table::<E, TABLE_BITS, MAX_LEN>(&mut self.table, len_counts, sorted_syms)
    }

    #[cfg(feature = "lzx")]
    pub(crate) fn rebuild<const MAX_SYMBOLS: usize>(
        &mut self,
        lengths: &[u8],
    ) -> Result<(), InvalidCode> {
        const {
            assert!(MAX_SYMBOLS <= E::MAX_SYMBOLS);
        }
        if lengths.len() > MAX_SYMBOLS {
            return Err(InvalidCode);
        }
        let mut counts = [0u16; 17];
        for &length in lengths {
            let len = usize::from(length);
            if len > MAX_LEN {
                return Err(InvalidCode);
            }
            counts[len] += 1;
        }
        let mut offsets = [0usize; 17];
        let mut num_used = 0usize;
        let mut remaining = 1i32;
        for len in 1..=MAX_LEN {
            let count = counts[len];
            remaining = (remaining << 1) - i32::from(count);
            if remaining < 0 {
                return Err(InvalidCode);
            }
            offsets[len] = num_used;
            num_used += usize::from(count);
        }
        if num_used == 0 {
            self.clear_empty();
            return Ok(());
        }
        if remaining != 0 {
            return Err(InvalidCode);
        }
        let mut sorted_syms = [0u16; MAX_SYMBOLS];
        for (sym, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let l = usize::from(length);
                sorted_syms[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }
        self.fill(&mut counts, &sorted_syms[..num_used])
    }

    /// Resolve a second-level lookup from left-aligned bits (`buffer`),
    /// shifting past `TABLE_BITS` inside the cold path to keep hot loops lean.
    #[cold]
    #[inline(never)]
    pub(crate) fn decode_subtable(&self, entry: E, buffer: u32) -> (usize, usize) {
        decode_subtable_inner::<E, TABLE_BITS>(&self.table, entry, buffer)
    }
}
