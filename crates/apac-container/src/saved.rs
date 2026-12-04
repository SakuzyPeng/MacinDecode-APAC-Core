//! The bytes of a saved seek index, written by
//! [`Playback::save_index`](crate::Playback::save_index) and read by
//! [`Indexer::load_index`](crate::Indexer::load_index):
//!
//! ```text
//! "APACINDX", format (u32)
//! build identity (64 hex digits)
//! input SHA-256 (32 bytes), input bytes, packet count (u64)
//! interval (u64), complete (u8), checkpoints (u32)
//! checkpoint states (u64 length, then apac-core's saved checkpoints)
//! SHA-256 of everything above (32 bytes)
//! ```
//!
//! Integers are little-endian. Checkpoint `i` is the state before packet
//! `i × interval`, so no packet position is stored.
use crate::{Error, ReadError};
use sha2::{Digest, Sha256};

pub(crate) const OPERATION: &str = "SQ access";
const MAGIC: &[u8; 8] = b"APACINDX";
/// Changes with the layout above.
const FORMAT: u32 = 1;
/// SHA-256 over the decoder crates' sources and build scripts, the data,
/// the locked dependencies and the target (see `build.rs`).
pub(crate) const BUILD: &str = env!("APAC_INDEX_BUILD");
const TRAILER: usize = 32;

/// The fields of a saved index.
pub(crate) struct SavedIndex {
    pub(crate) input_sha256: [u8; 32],
    pub(crate) input_bytes: u64,
    pub(crate) packet_count: u64,
    pub(crate) interval: u64,
    pub(crate) complete: bool,
    pub(crate) checkpoints: u32,
    /// [`apac_core::Decoder::save_checkpoints`] of the checkpoints.
    pub(crate) states: Vec<u8>,
}

pub(crate) fn invalid(message: impl Into<String>) -> ReadError<Error> {
    ReadError::Invalid {
        operation: OPERATION,
        message: message.into(),
    }
}
fn damaged() -> ReadError<Error> {
    invalid("saved index is damaged")
}
/// Only bytes with a matching trailer that this format did not write reach
/// these checks.
pub(crate) fn malformed(what: &str) -> ReadError<Error> {
    invalid(format!("saved index is malformed: {what}"))
}

impl SavedIndex {
    /// The saved bytes, for a build with identity `build`.
    pub(crate) fn encode(&self, build: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.states.len() + 200);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT.to_le_bytes());
        out.extend_from_slice(build.as_bytes());
        out.extend_from_slice(&self.input_sha256);
        for value in [self.input_bytes, self.packet_count, self.interval] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.push(u8::from(self.complete));
        out.extend_from_slice(&self.checkpoints.to_le_bytes());
        out.extend_from_slice(&(self.states.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.states);
        let trailer = Sha256::digest(&out);
        out.extend_from_slice(&trailer);
        out
    }
    /// Read saved bytes, checking their integrity, format and build first.
    pub(crate) fn decode(saved: &[u8], build: &str) -> Result<Self, ReadError<Error>> {
        let (body, trailer) = saved
            .split_at_checked(saved.len().saturating_sub(TRAILER))
            .filter(|(_, trailer)| trailer.len() == TRAILER)
            .ok_or_else(damaged)?;
        if Sha256::digest(body).as_slice() != trailer {
            return Err(damaged());
        }
        let mut r = Reader(body);
        if r.take(MAGIC.len())? != MAGIC || r.u32()? != FORMAT {
            return Err(invalid("saved index uses another format"));
        }
        if r.take(build.len())? != build.as_bytes() {
            return Err(invalid("saved index was written by another decoder build"));
        }
        let input_sha256 = r.take(32)?.try_into().map_err(|_| malformed("digest"))?;
        let input_bytes = r.u64()?;
        let packet_count = r.u64()?;
        let interval = r.u64()?;
        let complete = match r.take(1)? {
            [0] => false,
            [1] => true,
            _ => return Err(malformed("flag")),
        };
        let checkpoints = r.u32()?;
        let states = usize::try_from(r.u64()?).map_err(|_| malformed("length"))?;
        let states = r.take(states)?.to_vec();
        if !r.0.is_empty() {
            return Err(malformed("trailing bytes"));
        }
        Ok(Self {
            input_sha256,
            input_bytes,
            packet_count,
            interval,
            complete,
            checkpoints,
            states,
        })
    }
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ReadError<Error>> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| malformed("truncated"))?;
        self.0 = rest;
        Ok(head)
    }
    fn u32(&mut self) -> Result<u32, ReadError<Error>> {
        let bytes = self
            .take(4)?
            .try_into()
            .map_err(|_| malformed("truncated"))?;
        Ok(u32::from_le_bytes(bytes))
    }
    fn u64(&mut self) -> Result<u64, ReadError<Error>> {
        let bytes = self
            .take(8)?
            .try_into()
            .map_err(|_| malformed("truncated"))?;
        Ok(u64::from_le_bytes(bytes))
    }
}
