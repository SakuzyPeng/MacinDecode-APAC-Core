//! The decoder selected for a reader or playback opened with an explicit precision.
use apac_core::{
    AdvanceInfo, Checkpoint, Decoder, FastDecoder, FrameInfo, StreamInfo, error::Result,
    inspect::MetadataState,
};

/// The live decoder of a precision-selecting reader or playback, including
/// committed metadata and synthesis overlap. Match the variant for
/// backend-specific APIs.
#[derive(Clone)]
pub enum ReaderDecoder {
    /// Frozen arithmetic, including HOA and composite fallbacks.
    Frozen(Box<Decoder>),
    /// Discrete-channel fast arithmetic.
    Fast(Box<FastDecoder>),
}

impl ReaderDecoder {
    /// Output format and layout.
    pub fn info(&self) -> StreamInfo<'_> {
        match self {
            Self::Frozen(d) => d.info(),
            Self::Fast(d) => d.info(),
        }
    }

    /// State after the last prefix scan or synthesized packet.
    pub fn metadata_state(&self) -> MetadataState<'_> {
        match self {
            Self::Frozen(d) => d.metadata_state(),
            Self::Fast(d) => MetadataState {
                drc: d.drc_state(),
                hoa: None,
                components: None,
            },
        }
    }

    /// Continue decoding with this backend and its overlap history.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<FrameInfo> {
        match self {
            Self::Frozen(d) => d.decode(packet, out),
            Self::Fast(d) => d.decode(packet, out),
        }
    }

    /// Advance committed cross-packet metadata without producing PCM.
    pub fn advance(&mut self, packet: &[u8]) -> Result<AdvanceInfo> {
        match self {
            Self::Frozen(d) => d.advance(packet),
            Self::Fast(d) => d.advance(packet),
        }
    }

    /// Save the cross-packet parsing state at the current packet boundary.
    pub fn checkpoint(&self) -> Checkpoint {
        match self {
            Self::Frozen(d) => d.checkpoint(),
            Self::Fast(d) => d.checkpoint(),
        }
    }

    /// Restore a [`Checkpoint`] of this decoder or its clones, clearing overlap.
    pub fn restore(&mut self, checkpoint: &Checkpoint) -> Result<()> {
        match self {
            Self::Frozen(d) => d.restore(checkpoint),
            Self::Fast(d) => d.restore(checkpoint),
        }
    }

    /// Reset committed metadata and synthesis overlap to initial state.
    pub fn reset(&mut self) {
        match self {
            Self::Frozen(d) => d.reset(),
            Self::Fast(d) => d.reset(),
        }
    }
}

pub(super) use sealed::BackendMut;
mod sealed {
    use super::*;
    pub enum BackendMut<'a> {
        Frozen(&'a mut Decoder),
        Fast(&'a mut FastDecoder),
    }
    pub trait Sealed {
        fn backend_mut(&mut self) -> BackendMut<'_>;
        fn fast(&self) -> Option<&FastDecoder>;
        fn scanner_ref(&self) -> &Decoder;
    }
    impl Sealed for Decoder {
        fn backend_mut(&mut self) -> BackendMut<'_> {
            BackendMut::Frozen(self)
        }
        fn fast(&self) -> Option<&FastDecoder> {
            None
        }
        fn scanner_ref(&self) -> &Decoder {
            self
        }
    }
    impl Sealed for ReaderDecoder {
        fn backend_mut(&mut self) -> BackendMut<'_> {
            match self {
                Self::Frozen(d) => BackendMut::Frozen(d),
                Self::Fast(d) => BackendMut::Fast(d),
            }
        }
        fn fast(&self) -> Option<&FastDecoder> {
            match self {
                Self::Fast(d) => Some(d),
                Self::Frozen(_) => None,
            }
        }
        fn scanner_ref(&self) -> &Decoder {
            match self {
                Self::Frozen(d) => d,
                Self::Fast(d) => d.scanner(),
            }
        }
    }
}

/// Backend type returned by [`crate::Reader::decoder`], [`crate::Reader::finish`],
/// and [`crate::Playback::decoder`]. Default constructors retain concrete
/// [`Decoder`]; explicit precision selection returns a [`ReaderDecoder`].
pub trait ReaderBackend: sealed::Sealed {
    /// Output format and layout.
    fn info(&self) -> StreamInfo<'_>;
    /// Metadata committed before the next packet.
    fn metadata_state(&self) -> MetadataState<'_>;
}
impl ReaderBackend for Decoder {
    fn info(&self) -> StreamInfo<'_> {
        self.info()
    }
    fn metadata_state(&self) -> MetadataState<'_> {
        self.metadata_state()
    }
}
impl ReaderBackend for ReaderDecoder {
    fn info(&self) -> StreamInfo<'_> {
        self.info()
    }
    fn metadata_state(&self) -> MetadataState<'_> {
        self.metadata_state()
    }
}
