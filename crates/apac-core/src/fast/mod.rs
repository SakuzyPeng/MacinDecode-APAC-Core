//! Fast Float32 decoding path for discrete-channel APAC streams.
//!
//! This module implements [`Precision::Fast`], trading bit-exact reproduction
//! of the frozen Float64 model (`apac-sq-math-v2`) for register-buffered
//! specialized Huffman decoding, Float32 CAC/IMDCT and a Float64 TNS lattice, and
//! packet-level parallelism.
pub(crate) mod bits;
mod decoder;
pub(crate) mod huffman;
pub(crate) mod imdct;

pub use decoder::{FastDecoder, FastPacketWorker, PreparedPacket};

/// Numeric profile identifier reported when [`Precision::Fast`] is active.
pub const FAST_NUMERIC_PROFILE: &str = "apac-sq-fast-f32-v2";

/// Numerical precision mode for APAC decoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Precision {
    /// Frozen IEEE Float64 arithmetic (`apac-sq-math-v2`), bit-reproducible
    /// across all platforms and builds.
    #[default]
    Frozen,
    /// Fast Float32 decoding for discrete-channel streams. Not bit-exact
    /// with [`Precision::Frozen`], targeting audio-grade fidelity (~1e-6 RMS).
    /// Non-discrete streams (HOA / composite) fall back to [`Precision::Frozen`].
    Fast,
}
