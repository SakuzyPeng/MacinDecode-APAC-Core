//! Specialized pre-unpacked spectral Huffman + Float32 dequantization loops.
//!
//! Eliminates runtime `% base` / `/ base`, eliminates the `quantized: Vec<i32>`
//! intermediate buffer, hoists band `gain` out of the spectral line loop, and
//! reads sign bits directly from the `FastBitReader` register.
use super::bits::FastBitReader;
use crate::config::ParseError;
use crate::tables::{self, FastSpectralBook, trie_build};

const FAST_LUT_BITS: u32 = 10;

/// Small unsigned `q^(4/3)` values for magnitudes 0..=16 (68 bytes, stays in L1).
const INV_SMALL: [f32; 17] = [
    0.0,
    1.0,
    2.5198421,
    4.3267488,
    6.349604,
    8.54988,
    10.902723,
    13.390518,
    16.0,
    18.720755,
    21.544348,
    24.463781,
    27.47314,
    30.56735,
    33.741993,
    36.99318,
    40.317474,
];

/// Small signed `sign(q) * |q|^(4/3)` values for `q in -4..=4` (indexed by `q + 4`).
const INV_SIGNED_9: [f32; 9] = [
    -6.349604, -4.3267488, -2.5198421, -1.0, 0.0, 1.0, 2.5198421, 4.3267488, 6.349604,
];

/// Decode one packed symbol from `book` using the 10-bit prefix LUT + trie fallback.
#[inline(always)]
fn read_packed(book: &FastSpectralBook, bits: &mut FastBitReader<'_>) -> Result<u16, ParseError> {
    bits.ensure(32);
    if bits.avail() >= 32 {
        let window = bits.peek_u32_unchecked();
        let entry = book.lookup[(window >> (32 - FAST_LUT_BITS)) as usize];
        if entry & trie_build::LUT_LEAF != 0 {
            let len = (entry >> trie_build::LUT_LENGTH_SHIFT) & trie_build::LUT_LENGTH_MASK;
            bits.consume_unchecked(len);
            return Ok((entry & trie_build::LUT_VALUE_MASK) as u16);
        }
        if entry & trie_build::LUT_NODE != 0 {
            let mut node = (entry & trie_build::LUT_VALUE_MASK) as usize;
            let mut used = FAST_LUT_BITS;
            loop {
                let [zero, one, symbol] = book.nodes[node];
                if symbol != trie_build::NO_SYMBOL {
                    bits.consume_unchecked(used);
                    return Ok(book.packed[usize::from(symbol)]);
                }
                if used == 32 {
                    break;
                }
                let next = if (window >> (31 - used)) & 1 == 0 {
                    zero
                } else {
                    one
                };
                if next == 0 {
                    break;
                }
                node = usize::from(next);
                used += 1;
            }
        }
    }
    read_packed_slow(book, bits)
}

#[cold]
fn read_packed_slow(
    book: &FastSpectralBook,
    bits: &mut FastBitReader<'_>,
) -> Result<u16, ParseError> {
    let start = bits.position();
    let mut node = 0usize;
    loop {
        let [zero, one, symbol] = book.nodes[node];
        if symbol != trie_build::NO_SYMBOL {
            return Ok(book.packed[usize::from(symbol)]);
        }
        let next = if bits.read_bit()? { one } else { zero };
        if next == 0 {
            return Err(ParseError::new(start, "huffman", "invalid Huffman prefix"));
        }
        node = usize::from(next);
    }
}

/// Apply sign bit (`1` -> negative) branchlessly to a non-negative `f32`.
#[inline(always)]
fn apply_sign(mag: f32, neg_bit: u32) -> f32 {
    f32::from_bits(mag.to_bits() | (neg_bit << 31))
}

/// Decode one scale-factor band slice `dst` (length is a multiple of 4 for
/// cb 1..=4, multiple of 2 for cb 5..=11) with a single codebook and gain.
#[inline]
pub(crate) fn decode_band(
    bits: &mut FastBitReader<'_>,
    cb: u8,
    gain: f32,
    dst: &mut [f32],
) -> Result<(), ParseError> {
    let book = &tables::SQ_FAST_BOOKS[usize::from(cb - 1)];
    match cb {
        1 | 2 => {
            // 4-tuple signed in {-1, 0, +1}: packed as 4 x 2-bit values in {0, 1, 2}.
            let lut = [-gain, 0.0f32, gain, 0.0f32];
            for chunk in dst.chunks_exact_mut(4) {
                let p = read_packed(book, bits)? as usize;
                chunk[0] = lut[p & 3];
                chunk[1] = lut[(p >> 2) & 3];
                chunk[2] = lut[(p >> 4) & 3];
                chunk[3] = lut[(p >> 6) & 3];
            }
        }
        3 | 4 => {
            // 4-tuple unsigned in {0, 1, 2} + 0..=4 sign bits.
            let lut = [0.0f32, gain, INV_SMALL[2] * gain, 0.0f32];
            for chunk in dst.chunks_exact_mut(4) {
                let p = read_packed(book, bits)? as usize;
                let nz = (p >> 8) as u32;
                let mut signs = if nz == 0 {
                    0u32
                } else {
                    bits.ensure(nz);
                    if bits.avail() < nz {
                        return Err(ParseError::new(
                            bits.position(),
                            "truncated",
                            "truncated spectral sign bits",
                        ));
                    }
                    bits.read_unchecked(nz)
                };
                let mut rem = nz;
                for i in 0..4 {
                    let q = (p >> (i * 2)) & 3;
                    if q == 0 {
                        chunk[i] = 0.0;
                    } else {
                        rem -= 1;
                        let neg = (signs >> rem) & 1;
                        chunk[i] = apply_sign(lut[q], neg);
                    }
                }
                let _ = &mut signs;
            }
        }
        5 | 6 => {
            // 2-tuple signed in {-4..=4}: packed as 2 x 4-bit biased values in {0..=8}.
            for chunk in dst.chunks_exact_mut(2) {
                let p = read_packed(book, bits)? as usize;
                chunk[0] = INV_SIGNED_9[p & 0xf] * gain;
                chunk[1] = INV_SIGNED_9[(p >> 4) & 0xf] * gain;
            }
        }
        7..=10 => {
            // 2-tuple unsigned in {0..=12} + 0..=2 sign bits.
            for chunk in dst.chunks_exact_mut(2) {
                let p = read_packed(book, bits)? as usize;
                let q0 = p & 0xf;
                let q1 = (p >> 4) & 0xf;
                let nz = (p >> 8) as u32;
                if nz == 0 {
                    chunk[0] = 0.0;
                    chunk[1] = 0.0;
                } else {
                    bits.ensure(nz);
                    if bits.avail() < nz {
                        return Err(ParseError::new(
                            bits.position(),
                            "truncated",
                            "truncated spectral sign bits",
                        ));
                    }
                    let signs = bits.read_unchecked(nz);
                    if nz == 2 {
                        chunk[0] = apply_sign(INV_SMALL[q0] * gain, signs >> 1);
                        chunk[1] = apply_sign(INV_SMALL[q1] * gain, signs & 1);
                    } else if q0 != 0 {
                        chunk[0] = apply_sign(INV_SMALL[q0] * gain, signs);
                        chunk[1] = 0.0;
                    } else {
                        chunk[0] = 0.0;
                        chunk[1] = apply_sign(INV_SMALL[q1] * gain, signs);
                    }
                }
            }
        }
        11 => {
            // 2-tuple unsigned in {0..=16} + 0..=2 sign bits + optional escapes.
            let inv_table = &tables::SQ_INVERSE_F32;
            for chunk in dst.chunks_exact_mut(2) {
                let p = read_packed(book, bits)? as usize;
                let q0 = p & 0x1f;
                let q1 = (p >> 5) & 0x1f;
                let nz = (p >> 10) as u32;
                let (s0, s1) = if nz == 0 {
                    (0u32, 0u32)
                } else {
                    bits.ensure(nz);
                    if bits.avail() < nz {
                        return Err(ParseError::new(
                            bits.position(),
                            "truncated",
                            "truncated spectral sign bits",
                        ));
                    }
                    let signs = bits.read_unchecked(nz);
                    if nz == 2 {
                        (signs >> 1, signs & 1)
                    } else if q0 != 0 {
                        (signs, 0)
                    } else {
                        (0, signs)
                    }
                };
                chunk[0] = decode_escape_val(bits, inv_table, q0, s0, gain)?;
                chunk[1] = decode_escape_val(bits, inv_table, q1, s1, gain)?;
            }
        }
        _ => unreachable!("validated codebook 1..=11"),
    }
    Ok(())
}

#[inline(always)]
fn decode_escape_val(
    bits: &mut FastBitReader<'_>,
    inv_table: &[f32; 8192],
    q: usize,
    neg_bit: u32,
    gain: f32,
) -> Result<f32, ParseError> {
    if q == 0 {
        return Ok(0.0);
    }
    let mag = if q < 16 {
        INV_SMALL[q]
    } else {
        let val = read_escape(bits)?;
        inv_table[val]
    };
    Ok(apply_sign(mag * gain, neg_bit))
}

/// Fast-path escape decoder using `leading_zeros` on the inverted register word.
/// An escape codeword is `k` ones (`0..=8`), one zero, then `4 + k` unsigned bits
/// (total at most `9 + 12 = 21` bits).
#[inline(always)]
fn read_escape(bits: &mut FastBitReader<'_>) -> Result<usize, ParseError> {
    bits.ensure(32);
    if bits.avail() >= 32 {
        let window = bits.peek_u32_unchecked();
        let k = (!window).leading_zeros();
        if k <= 8 {
            let width = 4 + k;
            let total = k + 1 + width;
            let extra = (window << (k + 1)) >> (32 - width);
            bits.consume_unchecked(total);
            return Ok((1usize << width) + extra as usize);
        }
        return Err(ParseError::new(
            bits.position(),
            "escape-range",
            "escape exceeds verified magnitude 8191",
        ));
    }
    read_escape_slow(bits)
}

#[cold]
fn read_escape_slow(bits: &mut FastBitReader<'_>) -> Result<usize, ParseError> {
    let start = bits.position();
    let mut width = 4usize;
    while bits.read_bit()? {
        width += 1;
        if width > 12 {
            return Err(ParseError::new(
                start,
                "escape-range",
                "escape exceeds verified magnitude 8191",
            ));
        }
    }
    let extra = bits.read(width)? as usize;
    Ok((1usize << width) + extra)
}
