//! Access to the frozen transform for effective TNS filters. Large spectral
//! terms can cancel in the IMDCT even when the final PCM is within unity.
use crate::synthesis::{ChannelState, Engine};
use crate::{FastDecoder, error::Result};

impl FastDecoder {
    pub(crate) fn filtered_halves(
        spectrum: &mut [f32; 1024],
        block: u8,
        first: &mut [f32; 1024],
    ) -> Result<()> {
        let mut channel = ChannelState::new();
        first.copy_from_slice(&channel.render(spectrum, block)?);
        for (dst, value) in spectrum.iter_mut().zip(channel.overlap) {
            *dst = value as f32;
        }
        Ok(())
    }
}

// The prefix scanner owns the committed DRC and HOA state. Both kinds of fast
// synthesis commit their validated state to that same scanner.
impl crate::Decoder {
    pub(crate) fn fast_tail(
        &mut self,
        packet: &[u8],
        start: usize,
    ) -> core::result::Result<(bool, bool), crate::ParseError> {
        crate::frame::channels::parse_discrete_tail_fast(&self.access, packet, start, &mut self.drc)
    }

    pub(crate) fn set_fast_drc(&mut self, state: crate::inspect::DrcState) {
        self.drc = state;
    }

    pub(crate) fn hoa_state(&self) -> Option<&crate::frame::HoaState> {
        match &self.engine {
            Engine::Hoa { state, .. } => Some(state),
            _ => None,
        }
    }

    pub(crate) fn set_fast_hoa_state(&mut self, next: crate::frame::HoaState) {
        if let Engine::Hoa { state, .. } = &mut self.engine {
            *state = next;
        }
    }
}
