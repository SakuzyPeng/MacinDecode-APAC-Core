//! Access to the frozen transform for effective TNS filters. Large spectral
//! terms can cancel in the IMDCT even when the final PCM is within unity.
use crate::synthesis::ChannelState;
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
