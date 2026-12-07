//! The decoder selected for a reader opened with an explicit precision.
use apac_core::{
    Decoder, FastDecoder, FrameInfo, StreamInfo, error::Result, inspect::MetadataState,
};

/// The live decoder of a precision-selecting reader, including committed
/// metadata and synthesis overlap. Match the variant for backend-specific APIs.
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
    }
    impl Sealed for Decoder {
        fn backend_mut(&mut self) -> BackendMut<'_> {
            BackendMut::Frozen(self)
        }
        fn fast(&self) -> Option<&FastDecoder> {
            None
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
    }
}

/// Backend type returned by [`crate::Reader::decoder`] and [`crate::Reader::finish`].
/// [`crate::Reader::open`] retains its concrete [`Decoder`]. Explicit precision
/// selection returns a [`ReaderDecoder`].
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
