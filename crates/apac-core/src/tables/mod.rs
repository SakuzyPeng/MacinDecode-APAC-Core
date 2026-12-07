//! Format and numeric tables generated at build time from `data/*.json`.
//!
//! `build/main.rs` validates every source file with the checks the runtime
//! loaders used to perform, applies their derivations and writes the result
//! as `static` data. Floating-point values are emitted from their exact bit
//! patterns, so nothing is parsed or computed when the decoder starts.
use crate::config::{ParseError, bits::BitReader};

#[cfg(test)]
mod legacy_tests;
#[cfg(test)]
pub mod packed;
pub mod trie_build;

/// MSB-first Huffman decoding trie; see [`trie_build`] for the node layout.
///
/// An optional lookup table holds the walk of every [`trie_build::LUT_BITS`]-bit
/// prefix, so most codewords decode with one table read instead of one node
/// per bit. Decoding through the table returns the same symbols and positions
/// as the bit-by-bit walk, which still handles every case that can fail.
pub struct Trie {
    nodes: &'static [trie_build::Node],
    lookup: Option<&'static [u32; 1 << trie_build::LUT_BITS]>,
}

impl Trie {
    pub const fn from_static(nodes: &'static [trie_build::Node]) -> Self {
        Self {
            nodes,
            lookup: None,
        }
    }
    /// `lookup` must be [`trie_build::lookup`] of `nodes`.
    pub const fn with_lookup(
        nodes: &'static [trie_build::Node],
        lookup: &'static [u32; 1 << trie_build::LUT_BITS],
    ) -> Self {
        Self {
            nodes,
            lookup: Some(lookup),
        }
    }
    #[cfg(test)]
    pub fn nodes(&self) -> &[trie_build::Node] {
        self.nodes
    }
    #[cfg(test)]
    pub fn lookup(&self) -> Option<&[u32]> {
        self.lookup.map(|table| table.as_slice())
    }
    pub fn read(&self, bits: &mut BitReader<'_>) -> Result<usize, ParseError> {
        if let Some(symbol) = self.read_window(bits) {
            return Ok(symbol);
        }
        let start = bits.position();
        let mut node = 0;
        loop {
            let [zero, one, symbol] = self.nodes[node];
            if symbol != trie_build::NO_SYMBOL {
                return Ok(usize::from(symbol));
            }
            let next = if bits.read(1)? == 0 { zero } else { one };
            if next == 0 {
                return Err(ParseError::new(start, "huffman", "invalid Huffman prefix"));
            }
            node = usize::from(next);
        }
    }
    /// The symbol of a complete codeword within the next 32 bits, consuming
    /// exactly its length. Nothing is consumed otherwise: fewer than 32 bits
    /// left, an invalid prefix or a longer codeword fall back to the walk in
    /// [`Self::read`], which reports any error from the original position.
    fn read_window(&self, bits: &mut BitReader<'_>) -> Option<usize> {
        use trie_build::{
            LUT_BITS, LUT_LEAF, LUT_LENGTH_MASK, LUT_LENGTH_SHIFT, LUT_NODE, LUT_VALUE_MASK,
            NO_SYMBOL,
        };
        let lookup = self.lookup?;
        let window = bits.peek32()?;
        let entry = lookup[(window >> (32 - LUT_BITS)) as usize];
        if entry & LUT_LEAF != 0 {
            bits.advance(((entry >> LUT_LENGTH_SHIFT) & LUT_LENGTH_MASK) as usize);
            return Some((entry & LUT_VALUE_MASK) as usize);
        }
        if entry & LUT_NODE == 0 {
            return None;
        }
        let mut node = (entry & LUT_VALUE_MASK) as usize;
        let mut used = LUT_BITS;
        loop {
            let [zero, one, symbol] = self.nodes[node];
            if symbol != NO_SYMBOL {
                bits.advance(used);
                return Some(usize::from(symbol));
            }
            if used == 32 {
                return None;
            }
            let next = if (window >> (31 - used)) & 1 == 0 {
                zero
            } else {
                one
            };
            if next == 0 {
                return None;
            }
            node = usize::from(next);
            used += 1;
        }
    }
    /// Decode one symbol using the register-buffered [`FastBitReader`].
    #[inline]
    pub(crate) fn read_fast(
        &self,
        bits: &mut crate::fast::bits::FastBitReader<'_>,
    ) -> Result<usize, ParseError> {
        use trie_build::{
            LUT_BITS, LUT_LEAF, LUT_LENGTH_MASK, LUT_LENGTH_SHIFT, LUT_NODE, LUT_VALUE_MASK,
            NO_SYMBOL,
        };
        if let Some(lookup) = self.lookup {
            bits.ensure(32);
            if bits.avail() >= 32 {
                let window = bits.peek_u32_unchecked();
                let entry = lookup[(window >> (32 - LUT_BITS)) as usize];
                if entry & LUT_LEAF != 0 {
                    let len = (entry >> LUT_LENGTH_SHIFT) & LUT_LENGTH_MASK;
                    bits.consume_unchecked(len);
                    return Ok((entry & LUT_VALUE_MASK) as usize);
                }
                if entry & LUT_NODE != 0 {
                    let mut node = (entry & LUT_VALUE_MASK) as usize;
                    let mut used = LUT_BITS as u32;
                    loop {
                        let [zero, one, symbol] = self.nodes[node];
                        if symbol != NO_SYMBOL {
                            bits.consume_unchecked(used);
                            return Ok(usize::from(symbol));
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
        }
        let start = bits.position();
        let mut node = 0;
        loop {
            let [zero, one, symbol] = self.nodes[node];
            if symbol != NO_SYMBOL {
                return Ok(usize::from(symbol));
            }
            let next = if bits.read(1)? == 0 { zero } else { one };
            if next == 0 {
                return Err(ParseError::new(start, "huffman", "invalid Huffman prefix"));
            }
            node = usize::from(next);
        }
    }
}

/// Pre-unpacked 10-bit prefix lookup table for fast spectral Huffman decoding.
pub struct FastSpectralBook {
    pub nodes: &'static [trie_build::Node],
    pub lookup: &'static [u32; 1 << 10],
    pub packed: &'static [u16],
}

/// Codewords and their lengths, retained where decoding or tests read them.
pub struct Codebook {
    #[cfg_attr(not(test), allow(dead_code))]
    pub codes: &'static [u32],
    pub bits: &'static [usize],
}

/// One explicit sampling rate: its SFB/TNS table bucket and band offsets.
pub struct SfbRate {
    pub sample_rate: u64,
    pub sfb_rate: u64,
    pub long: &'static [usize],
    pub short: &'static [usize],
    pub tns_long_limit: usize,
    pub tns_short_limit: usize,
}
/// Channel limit for one ASC type at one profile level.
pub struct SfbLimit {
    pub kind: u8,
    pub maximum_channels: u64,
}
pub struct SfbProfile {
    pub profile: u8,
    pub levels: &'static [&'static [SfbLimit]],
    pub layout_tags: &'static [u32],
}

/// Shared DRC Huffman entry: codeword width, codeword and decoded value.
pub struct DrcCode {
    pub width: usize,
    pub code: u16,
    pub value: i32,
}

pub struct HoaProfileLimit {
    pub profile_id: u8,
    pub maximum_output_channels_by_level: &'static [u64],
}

/// Spatial-control grid `method * 16 + subbands - 1`: long-window band ends.
pub struct HoaControlGrid {
    pub long_ends: &'static [usize],
}

/// Subband ends of one grid for long and short windows.
pub struct HoaSubbandGrid {
    pub long_ends: &'static [usize],
    pub short_ends: &'static [usize],
}
/// Effective dynamic-selection subbands for each of the three methods.
pub struct HoaDynamicSubbands {
    pub long_ends: [&'static [usize]; 3],
    pub short_ends: [&'static [usize]; 3],
}

/// One accepted source layout and its bounded matrix (Float32 bit patterns).
pub struct HoaSourceLayout {
    pub tag: u32,
    pub channel_labels: &'static [u32],
    pub lfe_indices: &'static [usize],
    pub matrix_id: &'static str,
    pub matrix: &'static [u32],
    pub matrix_columns: usize,
    pub matrix_available: bool,
}

/// One salient coding mode: coefficient groups, sign flag and cluster matrices
/// (Float32 bit patterns). Groups and matrices are shared by every
/// quantization width of the same order.
pub struct SalientMode {
    pub groups: &'static [&'static [usize]],
    pub signs: bool,
    pub matrices_f32: &'static [&'static [u32]],
}
pub struct SalientFormat {
    pub tables_sha256: &'static str,
    pub modes: &'static [SalientMode],
}
/// Dictionary for one (coefficient count, quantization width); `tries[mode]`
/// holds one Huffman trie per codebook of that mode.
pub struct SalientConstants {
    pub coefficients: usize,
    pub precision: u8,
    pub format: SalientFormat,
    pub tries: &'static [&'static [Trie]],
}
/// Shared angle and root constants of the salient descriptors.
pub struct SalientMath {
    pub math_sha: &'static str,
    pub azimuth: &'static [[f64; 2]],
    pub elevation: &'static [[f64; 2]],
    pub roots: [f64; 7],
}

include!(concat!(env!("OUT_DIR"), "/tables.rs"));
