//! Discrete-channel and single-ASC HOA fast access in two parts: a
//! [`PacketScanner`] runs the part of [`Decoder::advance`] that reads only
//! the packet and the configuration, ahead and on any thread, and
//! [`Decoder::advance_scanned`] finishes each packet in order.
use crate::prelude::*;
use crate::{
    PacketScanner, ScannedPacket,
    error::{DecodeError, Result},
    synthesis::{AdvanceInfo, Decoder, Engine},
};

impl Decoder {
    /// A scanner that runs the part of [`Decoder::advance`] reading only the
    /// packet and the configuration, ahead of this decoder and on any thread.
    /// Supported for discrete-channel and single-ASC HOA streams; `None` for
    /// composite streams, which advance only in order.
    pub fn packet_scanner(&self) -> Option<PacketScanner> {
        matches!(
            self.engine,
            Engine::Stereo { .. } | Engine::Channels { .. } | Engine::Hoa { .. }
        )
        .then(|| PacketScanner::new(self.access.clone(), Arc::clone(&self.stream)))
    }
    /// [`Decoder::advance`] over a packet that a [`PacketScanner`] of this
    /// decoder, or of one of its clones, scanned ahead; only the part that
    /// depends on the stream state runs here. Apply scans in packet order:
    /// the result, the state afterwards and any error equal those of
    /// `advance` over the same packet. A scan for a decoder of another
    /// construction is rejected without changing state.
    pub fn advance_scanned(&mut self, scanned: ScannedPacket) -> Result<AdvanceInfo> {
        if !Arc::ptr_eq(scanned.stream(), &self.stream) {
            return Err(DecodeError::new(
                "SQ decoder",
                "scanned packet belongs to a different decoder",
            ));
        }
        let hoa_state = match &mut self.engine {
            Engine::Stereo { .. } | Engine::Channels { .. } => None,
            Engine::Hoa { state, .. } => Some(state),
            Engine::Composite { .. } => {
                unreachable!("a scanned packet matches the engine of its decoder");
            }
        };
        match scanned.finish(&self.access, &mut self.drc, hoa_state) {
            Ok((report, present_elements, numeric_elements)) => {
                // Element reports were counted and freed before returning.
                debug_assert!(report.elements.is_empty());
                let mut counts = AdvanceInfo::from_report(&report);
                counts.present_elements += present_elements;
                counts.numeric_elements = numeric_elements;
                self.scan.numeric_elements = numeric_elements;
                self.generation += 1;
                Ok(counts)
            }
            // The packet did not complete: `advance` scans it again in order
            // and reports its first error.
            Err(packet) => self.advance(&packet),
        }
    }
}
