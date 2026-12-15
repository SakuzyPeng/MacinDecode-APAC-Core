//! Register-buffered MSB-first bit reader for the fast discrete-channel path.
//!
//! Keeps up to 57–64 upcoming bits MSB-aligned in a `u64` register so tight
//! Huffman + sign-bit loops avoid repeated slice indexing and bounds checks.
use crate::config::ParseError;
use crate::prelude::*;

pub(crate) struct FastBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    end_bit: usize,
    buf: u64,
    avail: u32,
}

impl<'a> FastBitReader<'a> {
    #[inline]
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut reader = Self {
            data,
            bit_pos: 0,
            end_bit: data.len().saturating_mul(8),
            buf: 0,
            avail: 0,
        };
        reader.refill();
        reader
    }

    #[inline]
    pub(crate) fn position(&self) -> usize {
        self.bit_pos
    }

    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.end_bit - self.bit_pos
    }

    #[inline]
    pub(crate) fn set_end(&mut self, end_bit: usize) -> Result<(), ParseError> {
        let limit = self.data.len().saturating_mul(8);
        if end_bit < self.bit_pos || end_bit > limit {
            return Err(ParseError::new(
                self.bit_pos,
                "truncated",
                "bit end exceeds input bounds",
            ));
        }
        self.end_bit = end_bit;
        self.avail = self.avail.min((self.end_bit - self.bit_pos).min(64) as u32);
        Ok(())
    }

    #[inline]
    pub(crate) fn avail(&self) -> u32 {
        self.avail
    }

    /// Ensure at least `need` bits (up to 57) are buffered when available in input.
    #[inline(always)]
    pub(crate) fn ensure(&mut self, need: u32) {
        if self.avail < need {
            self.refill();
        }
    }

    #[inline]
    pub(crate) fn refill(&mut self) {
        let rem = self.end_bit - self.bit_pos;
        if rem == 0 {
            self.buf = 0;
            self.avail = 0;
            return;
        }
        let byte = self.bit_pos >> 3;
        let bit_off = (self.bit_pos & 7) as u32;
        if let Some(slice) = self.data.get(byte..byte + 8) {
            let word = u64::from_be_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]);
            self.buf = word << bit_off;
            self.avail = (64 - bit_off).min(rem.min(64) as u32);
        } else {
            self.refill_tail(byte, bit_off, rem);
        }
    }

    #[cold]
    fn refill_tail(&mut self, byte: usize, bit_off: u32, rem: usize) {
        let mut padded = [0u8; 8];
        let tail = &self.data[byte..];
        let copy_len = tail.len().min(8);
        padded[..copy_len].copy_from_slice(&tail[..copy_len]);
        let word = u64::from_be_bytes(padded);
        self.buf = word << bit_off;
        self.avail = (64 - bit_off).min(rem.min(64) as u32);
    }

    /// Peek the top 32 bits of the register; caller must verify `avail() >= 32`.
    #[inline(always)]
    pub(crate) fn peek_u32_unchecked(&self) -> u32 {
        debug_assert!(self.avail >= 32);
        (self.buf >> 32) as u32
    }

    /// Consume `n` bits (`0..=56`) that are known to be in the register.
    #[inline(always)]
    pub(crate) fn consume_unchecked(&mut self, n: u32) {
        debug_assert!(n <= self.avail && n < 64);
        self.buf <<= n;
        self.avail -= n;
        self.bit_pos += n as usize;
    }

    /// Read and consume `n` bits (`1..=32`) known to be in the register.
    #[inline(always)]
    pub(crate) fn read_unchecked(&mut self, n: u32) -> u32 {
        debug_assert!((1..=32).contains(&n) && self.avail >= n);
        let value = (self.buf >> (64 - n)) as u32;
        self.buf <<= n;
        self.avail -= n;
        self.bit_pos += n as usize;
        value
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Result<bool, ParseError> {
        self.ensure(1);
        if self.avail < 1 {
            return Err(self.truncated(1));
        }
        let bit = (self.buf >> 63) != 0;
        self.buf <<= 1;
        self.avail -= 1;
        self.bit_pos += 1;
        Ok(bit)
    }

    #[inline]
    pub(crate) fn read(&mut self, width: usize) -> Result<u64, ParseError> {
        if width == 0 {
            return Ok(0);
        }
        if width <= 57 {
            let w = width as u32;
            self.ensure(w);
            if self.avail < w {
                return Err(self.truncated(width));
            }
            let value = self.buf >> (64 - w);
            self.buf <<= w;
            self.avail -= w;
            self.bit_pos += width;
            return Ok(value);
        }
        if width > 64 {
            return Err(ParseError::new(
                self.bit_pos,
                "invalid-width",
                "bit read exceeds 64 bits",
            ));
        }
        if width > self.remaining() {
            return Err(self.truncated(width));
        }
        let hi = self.read(32)?;
        let lo_w = width - 32;
        let lo = self.read(lo_w)?;
        Ok((hi << lo_w) | lo)
    }

    #[inline]
    pub(crate) fn skip(&mut self, width: usize) -> Result<(), ParseError> {
        if width > self.remaining() {
            return Err(ParseError::new(
                self.bit_pos,
                "truncated",
                "skip exceeds input bounds",
            ));
        }
        self.bit_pos += width;
        if width <= self.avail as usize && width < 64 {
            self.buf <<= width as u32;
            self.avail -= width as u32;
        } else {
            self.avail = 0;
        }
        Ok(())
    }

    #[cold]
    fn truncated(&self, width: usize) -> ParseError {
        ParseError::new(
            self.bit_pos,
            "truncated",
            format!("need {width} bits, only {} remain", self.remaining()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::bits::BitReader;

    fn pseudo_random(len: usize, mut state: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn fast_bit_reader_matches_reference_reader_across_widths_and_offsets() {
        let data = pseudo_random(64, 0x9e37_79b9_7f4a_7c15);
        for len in [0, 1, 2, 7, 8, 9, 15, 16, 33, 64] {
            let slice = &data[..len];
            for width in [1, 2, 3, 4, 5, 7, 8, 11, 16, 24, 32, 41, 57, 64] {
                let mut r_ref = BitReader::new(slice);
                let mut r_fast = FastBitReader::new(slice);
                loop {
                    let a = r_ref.read(width);
                    let b = r_fast.read(width);
                    assert_eq!(a.is_ok(), b.is_ok(), "len={len} width={width}");
                    assert_eq!(r_ref.position(), r_fast.position());
                    match (a, b) {
                        (Ok(va), Ok(vb)) => assert_eq!(va, vb),
                        _ => break,
                    }
                }
            }
        }
    }
}
