use super::ParseError;
use crate::prelude::*;

/// MSB-first bounded reader; positions always refer to the original input.
pub struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
    end: usize,
}
impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            end: data.len().saturating_mul(8),
        }
    }
    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }
    /// The position and end, for [`Self::resume`].
    pub(crate) fn bounds(&self) -> (usize, usize) {
        (self.position, self.end)
    }
    /// A reader over `data` continuing at the bounds [`Self::bounds`] returned
    /// for a reader over the same data.
    pub(crate) fn resume(data: &'a [u8], (position, end): (usize, usize)) -> Self {
        debug_assert!(position <= end && end <= data.len().saturating_mul(8));
        Self {
            data,
            position,
            end,
        }
    }
    pub fn position(&self) -> usize {
        self.position
    }
    pub fn remaining(&self) -> usize {
        self.end - self.position
    }
    pub fn skip(&mut self, width: usize) -> Result<(), ParseError> {
        if width > self.remaining() {
            return Err(ParseError::new(
                self.position,
                "truncated",
                "skip exceeds input bounds",
            ));
        }
        self.position += width;
        Ok(())
    }
    pub fn read(&mut self, width: usize) -> Result<u64, ParseError> {
        if width > 64 {
            return Err(ParseError::new(
                self.position,
                "invalid-width",
                "bit read exceeds 64 bits",
            ));
        }
        if width > self.remaining() {
            return Err(ParseError::new(
                self.position,
                "truncated",
                format!("need {width} bits, only {} remain", self.remaining()),
            ));
        }
        if width == 0 {
            return Ok(0);
        }
        let byte = self.position / 8;
        // One big-endian load covers up to 57 bits at any bit phase. The
        // bits past the read are discarded, so they may lie beyond `end`.
        if width <= 57
            && let Some(word) = self.data.get(byte..byte + 8)
        {
            let word = u64::from_be_bytes(word.try_into().expect("eight bytes"));
            let value = (word << (self.position % 8)) >> (64 - width);
            self.position += width;
            return Ok(value);
        }
        let mut value = 0u64;
        let mut left = width;
        while left > 0 {
            let available = 8 - self.position % 8;
            let take = available.min(left);
            let bits =
                (u64::from(self.data[self.position / 8]) >> (available - take)) & ((1 << take) - 1);
            value = (value << take) | bits;
            self.position += take;
            left -= take;
        }
        Ok(value)
    }
    /// The next 32 bits without consuming them, or `None` when fewer remain.
    pub(crate) fn peek32(&self) -> Option<u32> {
        if self.remaining() < 32 {
            return None;
        }
        let byte = self.position / 8;
        let word = match self.data.get(byte..byte + 8) {
            Some(word) => u64::from_be_bytes(word.try_into().expect("eight bytes")),
            None => {
                // Near the end of the data: the 32 bits are present, the
                // padding only fills the unused low bits of the load.
                let mut padded = [0; 8];
                let tail = &self.data[byte..];
                padded[..tail.len()].copy_from_slice(tail);
                u64::from_be_bytes(padded)
            }
        };
        Some(((word << (self.position % 8)) >> 32) as u32)
    }
    /// Consume `width` bits that [`Self::peek32`] returned.
    pub(crate) fn advance(&mut self, width: usize) {
        debug_assert!(width <= 32 && width <= self.remaining());
        self.position += width;
    }
    pub fn set_end(&mut self, end: usize) -> Result<usize, ParseError> {
        if end < self.position || end > self.data.len().saturating_mul(8) {
            return Err(ParseError::new(
                self.position,
                "truncated",
                "substructure exceeds input bounds",
            ));
        }
        let previous = self.end;
        self.end = end;
        Ok(previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cross_byte_and_full_width_reads() {
        let mut r = BitReader::new(&[0b10110110, 0b01101001, 0xff]);
        assert_eq!(r.read(3).unwrap(), 5);
        assert_eq!(r.read(9).unwrap(), 0b101100110);
        assert_eq!(r.read(12).unwrap(), 0x9ff);
        let before = r.position();
        assert!(r.read(1).is_err());
        assert_eq!(before, r.position());
        assert!(r.skip(usize::MAX).is_err());
        assert_eq!(before, r.position());
        r.skip(0).unwrap();
        assert_eq!(BitReader::new(&[0xff; 8]).read(64).unwrap(), u64::MAX);
        assert!(BitReader::new(&[0; 16]).read(65).is_err());
    }

    /// The former bit-by-bit `read` as a free function: the reference for the
    /// word and byte paths.
    fn reference_read(
        data: &[u8],
        position: &mut usize,
        end: usize,
        width: usize,
    ) -> Result<u64, ParseError> {
        if width > 64 {
            return Err(ParseError::new(
                *position,
                "invalid-width",
                "bit read exceeds 64 bits",
            ));
        }
        if width > end - *position {
            return Err(ParseError::new(
                *position,
                "truncated",
                format!("need {width} bits, only {} remain", end - *position),
            ));
        }
        let mut value = 0u64;
        for _ in 0..width {
            value = (value << 1) | u64::from((data[*position / 8] >> (7 - *position % 8)) & 1);
            *position += 1;
        }
        Ok(value)
    }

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
    fn word_reads_and_peeks_match_the_bit_by_bit_reader() {
        let random = pseudo_random(24, 0x9e37_79b9_7f4a_7c15);
        let mut reads = 0;
        for len in [0, 1, 3, 4, 5, 7, 8, 9, 12, 15, 16, 17, 24] {
            let data = &random[..len];
            let bits = len * 8;
            let mut ends = vec![
                bits,
                bits / 2,
                bits.saturating_sub(1),
                bits.saturating_sub(31),
            ];
            ends.sort_unstable();
            ends.dedup();
            for end in ends {
                for start in 0..=end {
                    let mut reader = BitReader::new(data);
                    reader.set_end(end).unwrap();
                    reader.skip(start).unwrap();
                    let mut position = start;
                    let peek = (end - start >= 32)
                        .then(|| reference_read(data, &mut position, end, 32).unwrap() as u32);
                    assert_eq!(reader.peek32(), peek, "peek {len} {end} {start}");
                    for width in 0..=66 {
                        let mut actual = BitReader::new(data);
                        actual.set_end(end).unwrap();
                        actual.skip(start).unwrap();
                        let mut position = start;
                        let expected = reference_read(data, &mut position, end, width);
                        let result = actual.read(width);
                        assert_eq!(
                            format!("{result:?}"),
                            format!("{expected:?}"),
                            "read {len} {end} {start} {width}"
                        );
                        let after = if result.is_ok() { position } else { start };
                        assert_eq!(actual.position(), after);
                        reads += 1;
                    }
                }
            }
        }
        assert_eq!(reads, 206_561);
    }
}
