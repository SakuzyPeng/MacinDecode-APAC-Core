//! Float32 fast decoder and packet-level parallel worker for discrete-channel
//! and single-ASC HOA APAC streams.
//!
//! Trades bit-exact reproduction of `apac-sq-math-v2` for Float32 transforms,
//! Radix-4 IMDCT, register-buffered specialized Huffman decoding, and optional
//! packet-level parallelism while preserving all configuration/syntax/BWE2
//! boundaries and atomic error rollback semantics.
use super::bits::FastBitReader;
use super::hoa::{self, FastHoaPlanner, FastHoaWorkspace, HoaRenderJob, PreparedHoaCarriers};
use super::{huffman, imdct};
use crate::config::ParseError;
use crate::error::{DecodeError, Result};
use crate::frame::{ChannelFrameContext, DrcState, ElementKind, HoaState, MAX_PACKET_BUFFER, sfb};
use crate::prelude::*;
use crate::synthesis::{FrameInfo, StreamInfo, StreamKind};
use crate::tables;

#[derive(Clone, Copy)]
pub(super) struct FastIcs {
    pub(super) block_type: u8,
    pub(super) max_sfb: usize,
    pub(super) group_count: usize,
    pub(super) group_lens: [u8; 8],
}

#[derive(Clone, Copy, Default)]
struct FastSection {
    group: u8,
    start_band: u8,
    end_band: u8,
    codebook: u8,
}

/// Reusable per-thread working buffers for discrete-channel decoding.
#[derive(Clone)]
struct FastWorkspace {
    spectra: Vec<[f32; 1024]>,
    planar: Vec<[f32; 1024]>,
    block_types: Vec<u8>,
    // These channels already hold windowed halves in planar and spectra.
    filtered: u32,
}

impl FastWorkspace {
    fn new(channels: usize) -> Self {
        Self {
            spectra: vec![[0.0f32; 1024]; channels],
            planar: vec![[0.0f32; 1024]; channels],
            block_types: vec![0u8; channels],
            filtered: 0,
        }
    }
    fn render(&mut self, ch: usize, overlap: &mut [f32; 1024]) {
        if self.filtered & (1 << ch) != 0 {
            for (out, prev) in self.planar[ch].iter_mut().zip(overlap.iter()) {
                *out += *prev;
            }
            overlap.copy_from_slice(&self.spectra[ch]);
        } else {
            imdct::synthesize_overlap_add(
                &self.spectra[ch],
                self.block_types[ch],
                overlap,
                &mut self.planar[ch],
            );
        }
    }
    fn windowed(&self, ch: usize, first: &mut [f32; 1024], second: &mut [f32; 1024]) {
        if self.filtered & (1 << ch) != 0 {
            first.copy_from_slice(&self.planar[ch]);
            second.copy_from_slice(&self.spectra[ch]);
        } else {
            imdct::synthesize_windowed(&self.spectra[ch], self.block_types[ch], first, second);
        }
    }
}

struct CoreOutcome {
    present_mask: u32,
    absent_elements: u64,
    cpe_absent: bool,
    core_end_bit: usize,
}

pub(super) fn map_parse_err(stage: &'static str, err: ParseError) -> DecodeError {
    let mut error = DecodeError::new(stage, err.to_string());
    error.bit_offset = Some(err.bit_offset);
    error
}

pub(super) fn read_escaped(
    bits: &mut FastBitReader<'_>,
    widths: &[usize],
) -> core::result::Result<u64, ParseError> {
    let start = bits.position();
    let mut value = 0u64;
    for &width in widths {
        let part = bits.read(width)?;
        value = value
            .checked_add(part)
            .ok_or_else(|| ParseError::new(start, "overflow", "escaped payload value overflow"))?;
        if part < (1u64 << width) - 1 {
            break;
        }
    }
    Ok(value)
}

/// Parse the ASP header; returns `(frame_type, Some((start_bit, end_bit)))`
/// when an embedded preroll frame is present.
pub(super) fn parse_asp_header_with_type(
    bits: &mut FastBitReader<'_>,
    context: &ChannelFrameContext,
) -> core::result::Result<(u64, Option<(usize, usize)>), ParseError> {
    if !context.asp_header {
        return Ok((0, None));
    }
    let frame_type = bits.read(2)?;
    if frame_type != 2 {
        return Ok((frame_type, None));
    }
    if bits.read_bit()? {
        return Err(ParseError::new(
            bits.position(),
            "asp-reconfig",
            "bound reference codec does not implement ASP reconfiguration",
        ));
    }
    let count_offset = bits.position();
    let count = bits.read(2)?;
    if count > 1 {
        return Err(ParseError::new(
            count_offset,
            "preroll-count",
            "bound reference codec supports at most one embedded preroll frame",
        ));
    }
    if count == 0 {
        return Ok((frame_type, None));
    }
    let size_offset = bits.position();
    let mut bytes = bits.read(16)?;
    if bytes == 65535 {
        bytes += bits.read(16)?;
    }
    if bytes == 0 || bytes > context.maximum_preroll_bytes {
        return Err(ParseError::new(
            size_offset,
            "preroll-size",
            "embedded preroll exceeds the verified layout bound or is empty",
        ));
    }
    let padding = (8 - bits.position() % 8) % 8;
    if padding != 0 {
        let _ = bits.read(padding)?;
    }
    let start = bits.position();
    let preroll_bits = bytes as usize * 8;
    if preroll_bits >= bits.remaining() {
        return Err(ParseError::new(
            start,
            "truncated",
            "embedded preroll leaves no current frame",
        ));
    }
    let embedded_type = bits.read(2)?;
    if embedded_type == 2 {
        return Err(ParseError::new(
            start,
            "nested-preroll",
            "an ASP preroll frame cannot contain another ASP preroll",
        ));
    }
    bits.skip(preroll_bits - 2)?;
    Ok((frame_type, Some((start, start + preroll_bits))))
}

/// Parse the ASP header; returns `Some((start_bit, end_bit))` when an embedded
/// preroll frame is present.
fn parse_asp_header(
    bits: &mut FastBitReader<'_>,
    context: &ChannelFrameContext,
) -> core::result::Result<Option<(usize, usize)>, ParseError> {
    parse_asp_header_with_type(bits, context).map(|(_, preroll)| preroll)
}

#[inline]
fn read_ics(bits: &mut FastBitReader<'_>, rate: u64) -> core::result::Result<FastIcs, ParseError> {
    let block_type = bits.read(2)? as u8;
    read_ics_with_block(bits, block_type, rate)
}

#[inline]
pub(super) fn read_ics_with_block(
    bits: &mut FastBitReader<'_>,
    block_type: u8,
    rate: u64,
) -> core::result::Result<FastIcs, ParseError> {
    let short = block_type == 2;
    let start = bits.position();
    let max_sfb = bits.read(if short { 4 } else { 6 })? as usize;
    if max_sfb >= sfb::offsets(rate, short).len() {
        return Err(ParseError::new(
            start,
            "max-sfb",
            "max_sfb exceeds the confirmed sample-rate table",
        ));
    }
    let mut group_lens = [0u8; 8];
    let mut group_count = 1usize;
    group_lens[0] = 1;
    if short {
        let grouping = bits.read(7)?;
        for shift in (0..7).rev() {
            if grouping & (1 << shift) != 0 {
                group_lens[group_count - 1] += 1;
            } else {
                group_lens[group_count] = 1;
                group_count += 1;
            }
        }
    }
    Ok(FastIcs {
        block_type,
        max_sfb,
        group_count,
        group_lens,
    })
}

/// Decode one channel's sections, scale factors, and dequantized Float32 spectrum
/// directly into `spectrum` (zero heap allocation).
#[inline]
pub(super) fn read_channel_stream(
    bits: &mut FastBitReader<'_>,
    ics: &FastIcs,
    rate: u64,
    spectrum: &mut [f32; 1024],
) -> core::result::Result<(), ParseError> {
    let global_gain = bits.read(8)? as i16;
    let mut sf = global_gain;

    let mut sections = [FastSection::default(); 128];
    let mut section_count = 0usize;
    let mut scale_factors = [0i16; 128];
    let sf_trie = &tables::SQ_TRIES[0];
    let width = if ics.block_type == 2 { 3 } else { 5 };
    let esc_max = (1usize << width) - 1;

    for group in 0..ics.group_count {
        let group_base = group * ics.max_sfb;
        let mut band = 0usize;
        while band < ics.max_sfb {
            let cb_start = bits.position();
            let cb = bits.read(4)? as u8;
            if cb > 11 {
                return Err(ParseError::new(
                    cb_start,
                    "codebook",
                    "SQ permits codebooks 0..11",
                ));
            }
            let len_start = bits.position();
            let mut end = band;
            loop {
                let part = bits.read(width)? as usize;
                end += part;
                if end > ics.max_sfb {
                    return Err(ParseError::new(
                        len_start,
                        "section-length",
                        "section exceeds max_sfb",
                    ));
                }
                if part < esc_max {
                    break;
                }
            }
            if end == band {
                return Err(ParseError::new(
                    len_start,
                    "section-length",
                    "section length must be positive",
                ));
            }
            if cb != 0 {
                for sfb_idx in band..end {
                    let sf_start = bits.position();
                    let delta = sf_trie.read_fast(bits)? as i16 - 60;
                    sf += delta;
                    if !(-256..=255).contains(&sf) {
                        return Err(ParseError::new(
                            sf_start,
                            "scale-factor",
                            "scale factor outside -256..255",
                        ));
                    }
                    scale_factors[group_base + sfb_idx] = sf;
                }
            }
            sections[section_count] = FastSection {
                group: group as u8,
                start_band: band as u8,
                end_band: end as u8,
                codebook: cb,
            };
            section_count += 1;
            band = end;
        }
    }

    // Zero spectrum before writing nonzero sections (most bands above max_sfb or cb=0 stay 0).
    spectrum.fill(0.0);

    let short = ics.block_type == 2;
    let offsets = sfb::offsets(rate, short);
    let window_size = if short { 128 } else { 1024 };
    let gains = &tables::SQ_GAINS_F32;

    // Precompute first window index per group.
    let mut group_first_win = [0usize; 8];
    let mut acc_win = 0usize;
    for (first, &len) in group_first_win
        .iter_mut()
        .zip(&ics.group_lens)
        .take(ics.group_count)
    {
        *first = acc_win;
        acc_win += usize::from(len);
    }

    for section in &sections[..section_count] {
        if section.codebook == 0 {
            continue;
        }
        let g = usize::from(section.group);
        let group_base = g * ics.max_sfb;
        let first_w = group_first_win[g];
        let end_w = first_w + usize::from(ics.group_lens[g]);
        for band in usize::from(section.start_band)..usize::from(section.end_band) {
            let band_sf = scale_factors[group_base + band];
            let gain = gains[(band_sf + 256) as usize];
            let line_start = offsets[band];
            let line_end = offsets[band + 1];
            for w in first_w..end_w {
                let base = w * window_size;
                huffman::decode_band(
                    bits,
                    section.codebook,
                    gain,
                    &mut spectrum[base + line_start..base + line_end],
                )?;
            }
        }
    }
    Ok(())
}

/// Read CAC RLE gain runs and apply Float32 inverse mixing in place.
#[inline]
pub(super) fn read_and_apply_cac(
    bits: &mut FastBitReader<'_>,
    ics: &FastIcs,
    rate: u64,
    left: &mut [f32; 1024],
    right: &mut [f32; 1024],
) -> core::result::Result<(), ParseError> {
    let slots = ics.max_sfb * ics.group_count;
    if slots == 0 {
        return Ok(());
    }
    let mut gain_indices = [0u8; 128];
    let mut filled = 0usize;
    let gain_trie = &tables::CAC_TRIES[0];
    let repeat_trie = &tables::CAC_TRIES[1];
    let mut first_nonzero_bit: Option<(usize, u8)> = None;

    let mut terminated = false;
    for _ in 0..120 {
        let start = bits.position();
        let gain_index = gain_trie.read_fast(bits)? as u8;
        let repeat_start = bits.position();
        let repeat_code = repeat_trie.read_fast(bits)? as u8;
        let remaining = slots - filled;
        let count = if repeat_code == 43 {
            if !(1..=44).contains(&remaining) {
                return Err(ParseError::new(
                    repeat_start,
                    "cac-terminal",
                    "CAC terminal must cover 1..44 remaining slots",
                ));
            }
            remaining
        } else {
            let count = usize::from(repeat_code) + 1;
            if count >= remaining {
                return Err(ParseError::new(
                    repeat_start,
                    "cac-run",
                    "nonterminal CAC run exhausts or exceeds active slots",
                ));
            }
            count
        };
        if gain_index != 0 && first_nonzero_bit.is_none() {
            first_nonzero_bit = Some((start, gain_index));
        }
        gain_indices[filled..filled + count].fill(gain_index);
        filled += count;
        if repeat_code == 43 {
            terminated = true;
            break;
        }
    }
    if !terminated {
        return Err(ParseError::new(
            bits.position(),
            "cac-limit",
            "CAC exceeds 120 run records without a terminal",
        ));
    }

    #[cfg(not(feature = "cac"))]
    {
        if let Some((at, gain_index)) = first_nonzero_bit {
            return Err(ParseError::new(
                at,
                "cac-unavailable",
                format!(
                    "CAC gain index {gain_index} needs the apac-cac inverse mixing; this build has no cac feature"
                ),
            ));
        }
        let _ = (rate, left, right);
        Ok(())
    }

    #[cfg(feature = "cac")]
    {
        if first_nonzero_bit.is_none() {
            return Ok(());
        }
        let short = ics.block_type == 2;
        let (size, offsets) = if short {
            (128usize, sfb::offsets(rate, true))
        } else {
            (1024usize, sfb::offsets(rate, false))
        };
        let mut first_w = 0usize;
        for group in 0..ics.group_count {
            let len_w = usize::from(ics.group_lens[group]);
            let group_base = group * ics.max_sfb;
            for band in 0..ics.max_sfb {
                let gain = gain_indices[group_base + band];
                if gain == 0 {
                    continue;
                }
                let line_start = offsets[band];
                let line_end = offsets[band + 1];
                for w in first_w..first_w + len_w {
                    let base = w * size;
                    apac_cac::rotate_slice_f32(
                        &mut left[base + line_start..base + line_end],
                        &mut right[base + line_start..base + line_end],
                        gain,
                    );
                }
            }
            first_w += len_w;
        }
        Ok(())
    }
}

/// Read TNS syntax and apply the frozen Float64 synthesis lattice in place.
#[inline]
pub(super) fn read_and_apply_tns(
    bits: &mut FastBitReader<'_>,
    ics: &FastIcs,
    rate: u64,
    spectrum: &mut [f32; 1024],
) -> core::result::Result<bool, ParseError> {
    if !bits.read_bit()? {
        return Ok(false);
    }
    let short = ics.block_type == 2;
    let bands = sfb::rate(rate);
    let (size, full, limit, maximum, offsets) = if short {
        let offs = sfb::offsets(rate, true);
        (
            128usize,
            offs.len() - 1,
            bands.tns_short_limit,
            7usize,
            offs,
        )
    } else {
        let offs = sfb::offsets(rate, false);
        (
            1024usize,
            offs.len() - 1,
            bands.tns_long_limit,
            12usize,
            offs,
        )
    };
    let active = ics.max_sfb.min(limit);
    let windows = if short { 8 } else { 1 };

    let mut filtered = false;
    for window_index in 0..windows {
        let count = bits.read(if short { 1 } else { 2 })? as usize;
        if count == 0 {
            continue;
        }
        let resolution = 3 + bits.read(1)? as usize;
        let refl_table: &[u64] = if resolution == 3 {
            &tables::TNS_REFLECTION_3
        } else {
            &tables::TNS_REFLECTION_4
        };
        let bias: i8 = if resolution == 3 { 4 } else { 8 };
        let mut top = full;

        for _ in 0..count {
            let at = bits.position();
            let length = bits.read(if short { 4 } else { 6 })? as usize;
            if length == 0 {
                return Err(ParseError::new(
                    at,
                    "tns-length",
                    "TNS filter length must be positive",
                ));
            }
            let encoded_order = bits.read(if short { 3 } else { 5 })? as usize;
            let order = encoded_order.min(maximum);
            let bottom = top.saturating_sub(length);
            let start_line = window_index * size + offsets[bottom.min(active)];
            let end_line = window_index * size + offsets[top.min(active)];
            top = bottom;

            if order == 0 {
                continue;
            }
            let direction = bits.read_bit()?;
            let compressed = bits.read_bit()?;
            let width = resolution - usize::from(compressed);
            let mut refl = [0.0f64; 12];
            for r in &mut refl[..order] {
                let raw = bits.read(width)? as i8;
                let q = if raw & (1 << (width - 1)) == 0 {
                    raw
                } else {
                    raw - (1 << width)
                };
                *r = f64::from_bits(refl_table[(q + bias) as usize]);
            }
            if start_line >= end_line {
                continue;
            }
            filtered = true;
            // High-order filters feed their backward errors into subsequent
            // lines. Keep coefficients and feedback in f64 until each output.
            let mut state = [0.0f64; 12];
            let mut filter = |line: &mut f32| -> core::result::Result<(), ParseError> {
                let mut forward = f64::from(*line);
                for j in (0..order).rev() {
                    forward -= refl[j] * state[j];
                    if j + 1 < order {
                        state[j + 1] = state[j] + refl[j] * forward;
                    }
                }
                state[0] = forward;
                let value = forward as f32;
                if !value.is_finite() || state[..order].iter().any(|v| !v.is_finite()) {
                    return Err(ParseError::new(
                        bits.position(),
                        "tns-nonfinite",
                        "nonfinite TNS result",
                    ));
                }
                *line = if value == 0.0 { 0.0 } else { value };
                Ok(())
            };
            let lines = &mut spectrum[start_line..end_line];
            if direction {
                lines.iter_mut().rev().try_for_each(filter)?;
            } else {
                lines.iter_mut().try_for_each(&mut filter)?;
            }
        }
    }
    Ok(filtered)
}

/// Read BWE2 control bits and parameters for one non-LFE element, enforcing
/// `bwe2-unavailable` when the `bwe2` feature is disabled.
#[inline]
pub(super) fn read_and_apply_bwe2(
    bits: &mut FastBitReader<'_>,
    ics: &[FastIcs],
    rate: u64,
    spectra: &mut [[f32; 1024]],
    ch_indices: &[usize],
) -> core::result::Result<(), ParseError> {
    let start = bits.position();
    let n = ics.len();
    let mut flags = [false; 2];
    for flag in &mut flags[..n] {
        *flag = bits.read_bit()?;
    }
    let mut active = [false; 2];
    let mut lsf = [[0u16; 2]; 2];
    let mut gains = [[0u8; 8]; 2];
    let mut gain_lens = [0usize; 2];

    for ch in 0..n {
        active[ch] = if n == 1 {
            flags[ch]
        } else {
            ics[ch].max_sfb > 0 && (flags[ch] || (ch == 1 && active[0]))
        };
        if !active[ch] {
            continue;
        }
        if flags[ch] {
            lsf[ch][0] = bits.read(9)? as u16;
            lsf[ch][1] = bits.read(9)? as u16;
            let count = if ics[ch].max_sfb == 0 {
                0
            } else {
                ics[ch].group_count
            };
            gain_lens[ch] = count;
            for g in &mut gains[ch][..count] {
                *g = bits.read(6)? as u8;
            }
        } else {
            if gain_lens[0] < ics[ch].group_count {
                return Err(ParseError::new(
                    start + 1,
                    "bwe2-reuse",
                    "BWE2 left parameters do not define every right window group",
                ));
            }
            lsf[ch] = lsf[0];
            gains[ch] = gains[0];
            gain_lens[ch] = gain_lens[0];
        }
    }

    if !crate::BWE2_ENABLED {
        for (ch, &enabled) in active[..n].iter().enumerate() {
            if enabled {
                return Err(ParseError::new(
                    start + ch,
                    "bwe2-unavailable",
                    format!(
                        "active BWE2 channel {ch} needs apac-bwe2 spectral restoration; this build has no bwe2 feature"
                    ),
                ));
            }
        }
        return Ok(());
    }

    // When built with the explicit `bwe2` feature, apply spectral restoration.
    for ch in 0..n {
        if active[ch] && ics[ch].max_sfb > 0 {
            let short = ics[ch].block_type == 2;
            let (offsets, scale) = if short {
                (sfb::offsets(rate, true), 8usize)
            } else {
                (sfb::offsets(rate, false), 1usize)
            };
            let cutoff = if offsets[ics[ch].max_sfb] * scale < 384 {
                256 / scale
            } else {
                384 / scale
            };
            let groups: [u32; 8] = core::array::from_fn(|i| u32::from(ics[ch].group_lens[i]));
            let dst_idx = ch_indices[ch];
            let (restored, _) = crate::bwe2_math::restore_captured(
                &spectra[dst_idx],
                short,
                cutoff,
                &groups[..ics[ch].group_count],
                lsf[ch],
                &gains[ch][..gain_lens[ch]],
                true,
            )
            .map_err(|s| ParseError::new(bits.position(), "bwe2-numeric", s))?;
            spectra[dst_idx].copy_from_slice(&restored);
        }
    }
    Ok(())
}

/// Parse all discrete channel elements (SQ + CAC + TNS + BWE2) and core
/// byte alignment into `ws.spectra` and `ws.block_types`.
fn parse_core_elements(
    bits: &mut FastBitReader<'_>,
    context: &ChannelFrameContext,
    ws: &mut FastWorkspace,
) -> core::result::Result<CoreOutcome, ParseError> {
    let rate = context.sample_rate_hz;
    let channels = usize::from(context.channel_count);
    let mut present_mask = 0u32;
    ws.filtered = 0;
    let mut absent_elements = 0u64;
    let mut cpe_absent = false;

    for element in &context.elements {
        let present = bits.read_bit()?;
        if !present {
            absent_elements += 1;
            if element.kind == ElementKind::Cpe {
                cpe_absent = true;
            }
            continue;
        }
        let coding = bits.read(1)?;
        if coding != 0 {
            return Err(ParseError::new(
                bits.position(),
                "lrvq-unsupported",
                format!("unsupported LRVQ element {}", element.element_index),
            ));
        }

        let is_cpe = element.kind == ElementKind::Cpe;
        let is_lfe = element.kind == ElementKind::Lfe;
        let ch0 = usize::from(element.output_channels[0]);
        if ch0 >= channels {
            return Err(ParseError::new(
                bits.position(),
                "channel-map",
                "invalid output channel map",
            ));
        }
        let left_ics = read_ics(bits, rate)?;
        ws.block_types[ch0] = left_ics.block_type;
        present_mask |= 1u32 << ch0;
        read_channel_stream(bits, &left_ics, rate, &mut ws.spectra[ch0])?;

        if is_cpe {
            let ch1 = usize::from(element.output_channels[1]);
            if ch1 >= channels || ch1 == ch0 {
                return Err(ParseError::new(
                    bits.position(),
                    "channel-map",
                    "invalid output channel map",
                ));
            }
            let shared = bits.read_bit()?;
            let right_ics = if shared {
                left_ics
            } else {
                read_ics(bits, rate)?
            };
            ws.block_types[ch1] = right_ics.block_type;
            present_mask |= 1u32 << ch1;
            read_channel_stream(bits, &right_ics, rate, &mut ws.spectra[ch1])?;

            if shared {
                // Split borrow `ws.spectra[ch0]` and `ws.spectra[ch1]` safely without unsafe.
                let (lo, hi) = if ch0 < ch1 { (ch0, ch1) } else { (ch1, ch0) };
                let (head, tail) = ws.spectra.split_at_mut(hi);
                let (left_spec, right_spec) = if ch0 < ch1 {
                    (&mut head[lo], &mut tail[0])
                } else {
                    (&mut tail[0], &mut head[lo])
                };
                read_and_apply_cac(bits, &left_ics, rate, left_spec, right_spec)?;
            }

            if !is_lfe {
                if read_and_apply_tns(bits, &left_ics, rate, &mut ws.spectra[ch0])? {
                    ws.filtered |= 1 << ch0;
                }
                if read_and_apply_tns(bits, &right_ics, rate, &mut ws.spectra[ch1])? {
                    ws.filtered |= 1 << ch1;
                }
                read_and_apply_bwe2(
                    bits,
                    &[left_ics, right_ics],
                    rate,
                    &mut ws.spectra,
                    &[ch0, ch1],
                )?;
            }
        } else if !is_lfe {
            if read_and_apply_tns(bits, &left_ics, rate, &mut ws.spectra[ch0])? {
                ws.filtered |= 1 << ch0;
            }
            read_and_apply_bwe2(bits, &[left_ics], rate, &mut ws.spectra, &[ch0])?;
        }
    }

    // Core byte alignment padding
    let padding = (8 - bits.position() % 8) % 8;
    if padding != 0 && bits.read(padding)? != 0 {
        return Err(ParseError::new(
            bits.position(),
            "core-alignment",
            "nonzero core alignment is unsupported",
        ));
    }

    // Batch finiteness check across active spectra (auto-vectorized by LLVM).
    for ch in 0..channels {
        if (present_mask & (1u32 << ch)) != 0 && !ws.spectra[ch].iter().all(|v| v.is_finite()) {
            return Err(ParseError::new(
                bits.position(),
                "nonfinite-spectrum",
                "nonfinite spectral coefficient",
            ));
        }
        if ws.filtered & (1 << ch) != 0 {
            FastDecoder::filtered_halves(
                &mut ws.spectra[ch],
                ws.block_types[ch],
                &mut ws.planar[ch],
            )
            .map_err(|e| ParseError::new(bits.position(), "tns-synthesis", e.message))?;
        }
    }

    Ok(CoreOutcome {
        present_mask,
        absent_elements,
        cpe_absent,
        core_end_bit: bits.position(),
    })
}

/// Fast-path tail validation for streams with no DRC, no scene updates, and no
/// custom auxiliary payloads: optional trimming + byte alignment + EOF check.
#[inline]
pub(super) fn parse_simple_tail(
    bits: &mut FastBitReader<'_>,
) -> core::result::Result<(), ParseError> {
    if bits.read_bit()? {
        let start = bits.position();
        let leading = read_escaped(bits, &[11, 16, 20])?;
        let trailing = read_escaped(bits, &[11, 16, 20])?;
        if leading + trailing > 1024 {
            return Err(ParseError::new(
                start,
                "trimming-range",
                "trimming declarations exceed the 1024-sample codec block",
            ));
        }
    }
    let padding = (8 - bits.position() % 8) % 8;
    if padding != 0 && bits.read(padding)? != 0 {
        return Err(ParseError::new(
            bits.position(),
            "packet-alignment",
            "nonzero packet alignment is unsupported",
        ));
    }
    if bits.remaining() != 0 {
        return Err(ParseError::new(
            bits.position(),
            "trailing-bytes",
            "unparsed trailing bytes",
        ));
    }
    Ok(())
}

/// Fast Float32 decoder for discrete-channel (Mono, Stereo, 5.1, 7.1, 7.1.4,
/// 9.1.6, 22.2) and single-ASC HOA APAC streams.
///
/// Unlike [`crate::Decoder`], `FastDecoder` uses Float32 SQ/CAC/HOA-recovery
/// arithmetic and a Radix-4 IMDCT for unfiltered channels. Effective TNS
/// filters and extreme TNS window transforms use Float64. Output differs from
/// `apac-sq-math-v2` (typically matching within ~1e-6 RMS). All syntax,
/// configuration, BWE2, and error-atomicity guarantees are preserved.
#[derive(Clone)]
pub struct FastDecoder {
    scanner: crate::Decoder,
    overlaps: Vec<[f32; 1024]>,
    workspace: FastWorkspace,
    hoa_workspace: Option<Box<FastHoaWorkspace>>,
    stream: Arc<()>,
}

impl FastDecoder {
    /// Parse `cookie` and construct a fast discrete-channel or HOA decoder.
    pub fn from_cookie(cookie: &[u8]) -> Result<Self> {
        Self::new(&crate::config::Config::parse(cookie)?)
    }

    /// Build a fast decoder for a discrete-channel or single-ASC HOA
    /// [`Config`](crate::Config).
    ///
    /// Returns an error for composite configurations (callers using
    /// [`crate::Precision::Fast`] can fall back to [`crate::Decoder`]).
    pub fn new(config: &crate::config::Config) -> Result<Self> {
        let scanner = crate::Decoder::new(config)?;
        let info = scanner.info();
        if !matches!(
            info.kind,
            StreamKind::Stereo | StreamKind::Channels | StreamKind::Hoa
        ) {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                "fast decoder supports discrete-channel and single-ASC HOA streams only",
            ));
        }
        let channels = info.channel_count as usize;
        let is_hoa = info.kind == StreamKind::Hoa;
        let hoa_workspace = is_hoa.then(|| Box::new(FastHoaWorkspace::new(scanner.transport())));
        Ok(Self {
            scanner,
            overlaps: vec![[0.0f32; 1024]; channels],
            workspace: FastWorkspace::new(if is_hoa { 0 } else { channels }),
            hoa_workspace,
            stream: Arc::new(()),
        })
    }

    /// Whether this decoder handles an HOA stream (requiring the two-stage
    /// parallel worker path when multithreading).
    pub fn is_hoa(&self) -> bool {
        self.hoa_workspace.is_some()
    }

    /// Whether `config` is eligible for [`FastDecoder`].
    pub fn supports_config(config: &crate::config::Config) -> bool {
        Self::new(config).is_ok()
    }

    /// Output stream description, matching [`crate::Decoder::info`].
    pub fn info(&self) -> StreamInfo<'_> {
        self.scanner.info()
    }

    /// Channel transport configuration used for parsing and prefix scans.
    pub fn transport(&self) -> &ChannelFrameContext {
        self.scanner.transport()
    }

    /// Scan one prefix packet, committing its metadata without producing PCM.
    /// Overlap is unchanged. Decode the predecessor of the first output packet
    /// to prime it, as with [`crate::Decoder::advance`].
    pub fn advance(&mut self, packet: &[u8]) -> Result<crate::AdvanceInfo> {
        self.scanner.advance(packet)
    }

    /// Borrow the underlying prefix scanner decoder, which holds the committed
    /// cross-packet metadata state and checkpoint identity.
    pub fn scanner(&self) -> &crate::Decoder {
        &self.scanner
    }

    /// Save the cross-packet parsing state at the current packet boundary
    /// (excluding synthesis overlap), compatible with [`crate::Decoder::checkpoint`].
    pub fn checkpoint(&self) -> crate::Checkpoint {
        self.scanner.checkpoint()
    }

    /// Restore a [`crate::Checkpoint`] of this decoder, its clones, or its
    /// [`FastDecoder::scanner`], clearing synthesis overlap history. On error,
    /// state is unchanged.
    pub fn restore(&mut self, checkpoint: &crate::Checkpoint) -> Result<()> {
        self.scanner.restore(checkpoint)?;
        for overlap in &mut self.overlaps {
            overlap.fill(0.0);
        }
        Ok(())
    }

    /// Stateless packet scanner for parallel prefix indexing, matching
    /// [`crate::Decoder::packet_scanner`].
    pub fn packet_scanner(&self) -> Option<crate::PacketScanner> {
        self.scanner.packet_scanner()
    }

    /// Commit a packet scanned by [`FastDecoder::packet_scanner`] in packet
    /// order, matching [`crate::Decoder::advance_scanned`].
    pub fn advance_scanned(&mut self, packet: crate::ScannedPacket) -> Result<crate::AdvanceInfo> {
        self.scanner.advance_scanned(packet)
    }

    /// Encode checkpoints for a saved seek index, matching
    /// [`crate::Decoder::save_checkpoints`].
    pub fn save_checkpoints<'a>(
        &self,
        checkpoints: impl IntoIterator<Item = &'a crate::Checkpoint>,
    ) -> Option<Vec<u8>> {
        self.scanner.save_checkpoints(checkpoints)
    }

    /// Decode checkpoints saved by [`FastDecoder::save_checkpoints`] or
    /// [`crate::Decoder::save_checkpoints`].
    pub fn load_checkpoints(&self, bytes: &[u8]) -> Result<Vec<crate::Checkpoint>> {
        self.scanner.load_checkpoints(bytes)
    }

    /// Reset overlap and DRC state back to initial construction state.
    pub fn reset(&mut self) {
        self.scanner.reset();
        for overlap in &mut self.overlaps {
            overlap.fill(0.0);
        }
    }

    /// Borrow the committed DRC and scene-graph state carried across packets.
    pub fn drc_state(&self) -> &DrcState {
        self.scanner.metadata_state().drc
    }

    /// Replace the committed DRC state (e.g., after fast prefix scanning with
    /// [`crate::Decoder::advance`]) and clear synthesis overlap history.
    pub fn set_drc_state(&mut self, drc: DrcState) {
        self.scanner.set_fast_drc(drc);
        for overlap in &mut self.overlaps {
            overlap.fill(0.0);
        }
    }

    /// Create a stateless, `Send + Clone` worker that runs the packet-independent
    /// part of decoding on any thread. Finish each [`PreparedPacket`] in packet
    /// order via [`FastDecoder::finish_prepared`].
    pub fn worker(&self) -> FastPacketWorker {
        let is_hoa = self.is_hoa();
        FastPacketWorker {
            context: self.scanner.transport().clone(),
            workspace: FastWorkspace::new(if is_hoa {
                0
            } else {
                usize::from(self.scanner.transport().channel_count)
            }),
            hoa_workspace: is_hoa
                .then(|| Box::new(FastHoaWorkspace::new(self.scanner.transport()))),
            stream: Arc::clone(&self.stream),
        }
    }

    /// Create a shadow Stage-2 planner for two-stage parallel HOA decoding,
    /// cloned from the current committed HOA and DRC state. Returns `None` for
    /// discrete-channel decoders. Obtain a fresh planner after a sequential
    /// packet commits, after an error, or when seeking or resetting the decoder.
    pub fn hoa_planner(&self) -> Option<FastHoaPlanner> {
        let hoa = self.scanner.hoa_state()?.clone();
        Some(FastHoaPlanner {
            context: self.scanner.transport().clone(),
            state: Some((Arc::new(hoa), Arc::new(self.drc_state().clone()))),
            stream: Arc::clone(&self.stream),
        })
    }

    /// Decode one outer packet into `out` (at least `1024 * channel_count`
    /// interleaved Float32 samples). On error, state is unchanged.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<FrameInfo> {
        if self.hoa_workspace.is_some() {
            return self.decode_hoa(packet, out);
        }
        let channels = usize::from(self.scanner.transport().channel_count);
        let needed = 1024 * channels;
        if out.len() < needed {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                format!(
                    "output buffer holds {} samples, {needed} required",
                    out.len()
                ),
            ));
        }
        if packet.is_empty() || packet.len() > MAX_PACKET_BUFFER {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                "packet must contain 1..16 MiB",
            ));
        }

        let mut bits = FastBitReader::new(packet);
        let preroll = parse_asp_header(&mut bits, self.scanner.transport())
            .map_err(|e| map_parse_err("Fast SQ decoder", e))?;

        if let Some((start_bit, end_bit)) = preroll {
            return self.decode_with_preroll(packet, start_bit, end_bit, bits.position(), out);
        }

        let core = parse_core_elements(&mut bits, self.scanner.transport(), &mut self.workspace)
            .map_err(|e| map_parse_err("Fast SQ decoder", e))?;

        let mut counts = FrameInfo {
            cpe_absent: core.cpe_absent,
            absent_elements: if self.scanner.info().kind == StreamKind::Stereo {
                0
            } else {
                core.absent_elements
            },
            ..FrameInfo::default()
        };

        if self.scanner.transport().has_complex_tail() {
            let (drc_payload, drc_missing) = self
                .scanner
                .fast_tail(packet, core.core_end_bit)
                .map_err(|e| map_parse_err("Fast SQ decoder", e))?;
            counts.drc_payload_frames = u64::from(drc_payload);
            counts.drc_missing_history_frames = u64::from(drc_missing);
        } else {
            parse_simple_tail(&mut bits).map_err(|e| map_parse_err("Fast SQ decoder", e))?;
        }

        // All validation passed; synthesize and update overlaps atomically.
        for ch in 0..channels {
            if (core.present_mask & (1u32 << ch)) != 0 {
                self.workspace.render(ch, &mut self.overlaps[ch]);
            } else {
                self.workspace.planar[ch].copy_from_slice(&self.overlaps[ch]);
                self.overlaps[ch].fill(0.0);
            }
        }
        imdct::interleave_planar(&self.workspace.planar, out);
        Ok(counts)
    }

    #[cold]
    fn decode_with_preroll(
        &mut self,
        packet: &[u8],
        preroll_start: usize,
        preroll_end: usize,
        current_start: usize,
        out: &mut [f32],
    ) -> Result<FrameInfo> {
        // Clone state so any error in preroll or current frame leaves self untouched.
        let mut next_drc = self.drc_state().clone();
        let mut next_overlaps = self.overlaps.clone();

        // 1. Decode embedded preroll frame
        let embedded = &packet[preroll_start / 8..preroll_end / 8];
        let inner_error = |mut e: ParseError| {
            e.bit_offset += preroll_start;
            map_parse_err("Fast SQ preroll", e)
        };
        let mut inner_bits = FastBitReader::new(embedded);
        let nested_preroll =
            parse_asp_header(&mut inner_bits, self.scanner.transport()).map_err(inner_error)?;
        if nested_preroll.is_some() {
            return Err(DecodeError::new(
                "Fast SQ preroll",
                "nested embedded preroll is unsupported",
            ));
        }
        let inner_core = parse_core_elements(
            &mut inner_bits,
            self.scanner.transport(),
            &mut self.workspace,
        )
        .map_err(inner_error)?;

        let mut counts = FrameInfo {
            embedded_preroll_frames: 1,
            embedded_cpe_absent: u64::from(inner_core.cpe_absent),
            embedded_absent_elements: if self.scanner.info().kind == StreamKind::Stereo {
                0
            } else {
                inner_core.absent_elements
            },
            ..FrameInfo::default()
        };
        if self.scanner.transport().has_complex_tail() {
            let (drc_payload, drc_missing) = crate::frame::channels::parse_discrete_tail_fast(
                self.scanner.transport(),
                embedded,
                inner_core.core_end_bit,
                &mut next_drc,
            )
            .map_err(inner_error)?;
            counts.drc_payload_frames += u64::from(drc_payload);
            counts.drc_missing_history_frames += u64::from(drc_missing);
        } else {
            parse_simple_tail(&mut inner_bits).map_err(inner_error)?;
        }
        for (ch, overlap) in next_overlaps.iter_mut().enumerate() {
            if (inner_core.present_mask & (1u32 << ch)) != 0 {
                self.workspace.render(ch, overlap);
            } else {
                overlap.fill(0.0);
            }
        }

        // 2. Decode current frame
        let mut bits = FastBitReader::new(packet);
        bits.skip(current_start)
            .map_err(|e| map_parse_err("Fast SQ decoder", e))?;
        let core = parse_core_elements(&mut bits, self.scanner.transport(), &mut self.workspace)
            .map_err(|e| map_parse_err("Fast SQ decoder", e))?;
        counts.cpe_absent = core.cpe_absent;
        counts.absent_elements = if self.scanner.info().kind == StreamKind::Stereo {
            0
        } else {
            core.absent_elements
        };
        if self.scanner.transport().has_complex_tail() {
            let (drc_payload, drc_missing) = crate::frame::channels::parse_discrete_tail_fast(
                self.scanner.transport(),
                packet,
                core.core_end_bit,
                &mut next_drc,
            )
            .map_err(|e| map_parse_err("Fast SQ decoder", e))?;
            counts.drc_payload_frames += u64::from(drc_payload);
            counts.drc_missing_history_frames += u64::from(drc_missing);
        } else {
            parse_simple_tail(&mut bits).map_err(|e| map_parse_err("Fast SQ decoder", e))?;
        }
        for (ch, overlap) in next_overlaps.iter_mut().enumerate() {
            if (core.present_mask & (1u32 << ch)) != 0 {
                self.workspace.render(ch, overlap);
            } else {
                self.workspace.planar[ch].copy_from_slice(overlap);
                overlap.fill(0.0);
            }
        }

        self.scanner.set_fast_drc(next_drc);
        self.overlaps = next_overlaps;
        imdct::interleave_planar(&self.workspace.planar, out);
        Ok(counts)
    }

    fn decode_hoa(&mut self, packet: &[u8], out: &mut [f32]) -> Result<FrameInfo> {
        let channels = usize::from(self.scanner.transport().channel_count);
        let needed = 1024 * channels;
        if out.len() < needed {
            return Err(DecodeError::new(
                "Fast HOA decoder",
                format!(
                    "output buffer holds {} samples, {needed} required",
                    out.len()
                ),
            ));
        }
        if packet.is_empty() || packet.len() > MAX_PACKET_BUFFER {
            return Err(DecodeError::new(
                "Fast HOA decoder",
                "packet must contain 1..16 MiB",
            ));
        }
        let mut bits = FastBitReader::new(packet);
        let (frame_type, preroll) = parse_asp_header_with_type(&mut bits, self.scanner.transport())
            .map_err(|e| map_parse_err("Fast HOA decoder", e))?;
        let current_start = bits.position();
        if let Some((start_bit, end_bit)) = preroll {
            return self.decode_hoa_with_preroll(
                packet,
                start_bit,
                end_bit,
                current_start,
                frame_type,
                out,
            );
        }
        let context = self.scanner.transport();
        let hoa_state = self.scanner.hoa_state().expect("HOA state");
        let drc_state = self.scanner.metadata_state().drc;
        let ws = self.hoa_workspace.as_mut().expect("HOA workspace");
        let (counts, next_hoa, next_drc) = hoa::decode_hoa_single(
            packet,
            current_start,
            frame_type,
            context,
            hoa_state,
            drc_state,
            ws,
            &mut self.overlaps,
            "Fast HOA decoder",
            0,
        )?;
        imdct::interleave_planar(&ws.planar, out);
        self.scanner.set_fast_hoa_state(next_hoa);
        if let Some(drc) = next_drc {
            self.scanner.set_fast_drc(drc);
        }
        Ok(counts)
    }

    #[cold]
    fn decode_hoa_with_preroll(
        &mut self,
        packet: &[u8],
        preroll_start: usize,
        preroll_end: usize,
        current_start: usize,
        frame_type: u64,
        out: &mut [f32],
    ) -> Result<FrameInfo> {
        let embedded = &packet[preroll_start / 8..preroll_end / 8];
        let mut inner_bits = FastBitReader::new(embedded);
        let (inner_type, nested) =
            parse_asp_header_with_type(&mut inner_bits, self.scanner.transport()).map_err(
                |mut e| {
                    e.bit_offset += preroll_start;
                    map_parse_err("Fast HOA preroll", e)
                },
            )?;
        if nested.is_some() {
            return Err(DecodeError::new(
                "Fast HOA preroll",
                "nested embedded preroll is unsupported",
            ));
        }
        let inner_start = inner_bits.position();

        let context = self.scanner.transport();
        let init_hoa = self.scanner.hoa_state().expect("HOA state");
        let mut next_drc = self.scanner.metadata_state().drc.clone();
        let mut next_overlaps = self.overlaps.clone();
        let ws = self.hoa_workspace.as_mut().expect("HOA workspace");

        let (inner_info, mid_hoa, mid_drc) = hoa::decode_hoa_single(
            embedded,
            inner_start,
            inner_type,
            context,
            init_hoa,
            &next_drc,
            ws,
            &mut next_overlaps,
            "Fast HOA preroll",
            preroll_start,
        )?;
        if let Some(drc) = mid_drc {
            next_drc = drc;
        }
        let (cur_info, final_hoa, final_drc) = hoa::decode_hoa_single(
            packet,
            current_start,
            frame_type,
            context,
            &mid_hoa,
            &next_drc,
            ws,
            &mut next_overlaps,
            "Fast HOA decoder",
            0,
        )?;
        if let Some(drc) = final_drc {
            next_drc = drc;
        }

        let counts = FrameInfo {
            embedded_preroll_frames: 1,
            embedded_cpe_absent: u64::from(inner_info.cpe_absent),
            embedded_absent_elements: inner_info.absent_elements,
            cpe_absent: cur_info.cpe_absent,
            absent_elements: cur_info.absent_elements,
            drc_payload_frames: inner_info.drc_payload_frames + cur_info.drc_payload_frames,
            drc_missing_history_frames: inner_info.drc_missing_history_frames
                + cur_info.drc_missing_history_frames,
        };

        self.overlaps = next_overlaps;
        imdct::interleave_planar(&ws.planar, out);
        self.scanner.set_fast_hoa_state(final_hoa);
        self.scanner.set_fast_drc(next_drc);
        Ok(counts)
    }

    /// Finish a [`PreparedPacket`] produced by a [`FastPacketWorker`] of this
    /// decoder in packet order, applying overlap-add and any stateful tail.
    /// Returns the recycled sample buffer for optional reuse by workers.
    pub fn finish_prepared(
        &mut self,
        prepared: PreparedPacket,
        out: &mut [f32],
    ) -> Result<(FrameInfo, Vec<f32>)> {
        if !Arc::ptr_eq(&prepared.stream, &self.stream) {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                "prepared packet belongs to a different decoder",
            ));
        }
        let channels = usize::from(self.scanner.transport().channel_count);
        let needed = 1024 * channels;
        if out.len() < needed {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                format!(
                    "output buffer holds {} samples, {needed} required",
                    out.len()
                ),
            ));
        }

        match prepared.body {
            PreparedBody::Sequential(packet) => {
                let info = self.decode(&packet, out)?;
                Ok((info, Vec::new()))
            }
            PreparedBody::Failed(error) => Err(error),
            PreparedBody::HoaReady {
                windowed,
                frame_info,
                next_hoa,
                next_drc,
            } => {
                let ws = self.hoa_workspace.as_mut().expect("HOA workspace");
                for ch in 0..channels {
                    let overlap = &mut self.overlaps[ch];
                    let dst = &mut ws.planar[ch];
                    let base = ch * 2048;
                    let first = &windowed[base..base + 1024];
                    let second = &windowed[base + 1024..base + 2048];
                    for i in 0..1024 {
                        dst[i] = first[i] + overlap[i];
                    }
                    overlap.copy_from_slice(second);
                }
                imdct::interleave_planar(&ws.planar, out);
                self.scanner
                    .set_fast_hoa_state(Arc::unwrap_or_clone(next_hoa));
                if let Some(drc) = next_drc {
                    self.scanner.set_fast_drc(Arc::unwrap_or_clone(drc));
                }
                Ok((frame_info, windowed))
            }
            PreparedBody::Ready {
                windowed,
                present_mask,
                absent_elements,
                cpe_absent,
                tail_packet,
                core_end_bit,
            } => {
                let mut counts = FrameInfo {
                    cpe_absent,
                    absent_elements: if self.scanner.info().kind == StreamKind::Stereo {
                        0
                    } else {
                        absent_elements
                    },
                    ..FrameInfo::default()
                };
                if let Some(packet) = tail_packet {
                    let (drc_payload, drc_missing) = self
                        .scanner
                        .fast_tail(&packet, core_end_bit)
                        .map_err(|e| map_parse_err("Fast SQ decoder", e))?;
                    counts.drc_payload_frames = u64::from(drc_payload);
                    counts.drc_missing_history_frames = u64::from(drc_missing);
                }

                // Overlap-add each channel from the pre-windowed halves.
                for ch in 0..channels {
                    let overlap = &mut self.overlaps[ch];
                    let dst = &mut self.workspace.planar[ch];
                    if (present_mask & (1u32 << ch)) != 0 {
                        let base = ch * 2048;
                        let first = &windowed[base..base + 1024];
                        let second = &windowed[base + 1024..base + 2048];
                        for i in 0..1024 {
                            dst[i] = first[i] + overlap[i];
                        }
                        overlap.copy_from_slice(second);
                    } else {
                        dst.copy_from_slice(overlap);
                        overlap.fill(0.0);
                    }
                }
                imdct::interleave_planar(&self.workspace.planar, out);
                Ok((counts, windowed))
            }
        }
    }
}

/// Stateless worker that performs packet-independent fast decoding (Huffman,
/// dequantization, CAC, TNS, BWE2 check, and Float32 Radix-4 IMDCT + windowing)
/// on any thread.
#[derive(Clone)]
pub struct FastPacketWorker {
    context: ChannelFrameContext,
    workspace: FastWorkspace,
    hoa_workspace: Option<Box<FastHoaWorkspace>>,
    stream: Arc<()>,
}

/// Pre-decoded packet awaiting sequential overlap-add and tail commit via
/// [`FastDecoder::finish_prepared`].
pub struct PreparedPacket {
    stream: Arc<()>,
    body: PreparedBody,
}

impl PreparedPacket {
    pub(super) fn sequential(stream: Arc<()>, packet: Vec<u8>) -> Self {
        Self {
            stream,
            body: PreparedBody::Sequential(packet),
        }
    }
}

enum PreparedBody {
    Ready {
        /// Packed `[ch0_first(1024), ch0_second(1024), ch1_first(1024), ...]`.
        windowed: Vec<f32>,
        present_mask: u32,
        absent_elements: u64,
        cpe_absent: bool,
        tail_packet: Option<Vec<u8>>,
        core_end_bit: usize,
    },
    HoaReady {
        windowed: Vec<f32>,
        frame_info: FrameInfo,
        next_hoa: Arc<HoaState>,
        next_drc: Option<Arc<DrcState>>,
    },
    Failed(DecodeError),
    Sequential(Vec<u8>),
}

impl FastPacketWorker {
    /// Whether this worker belongs to an HOA [`FastDecoder`].
    pub fn is_hoa(&self) -> bool {
        self.hoa_workspace.is_some()
    }

    /// Stage 1 parallel HOA worker: decode carrier spectra independently of
    /// cross-packet HOA/DRC state, reusing `carriers_buf`.
    pub fn prepare_hoa_carriers(
        &mut self,
        packet: Vec<u8>,
        carriers_buf: Vec<[f32; 1024]>,
    ) -> PreparedHoaCarriers {
        let ws = self
            .hoa_workspace
            .as_mut()
            .expect("prepare_hoa_carriers requires an HOA worker");
        hoa::worker_prepare_hoa_carriers(
            &self.context,
            &self.stream,
            packet,
            carriers_buf,
            &mut ws.present,
        )
    }

    /// Stage 3 parallel HOA worker: execute spatial recovery, source-layout /
    /// dynamic selection, and windowed IMDCT for a planned [`HoaRenderJob`].
    /// Returns the finished [`PreparedPacket`] and the recycled carrier buffer.
    pub fn render_hoa(
        &mut self,
        job: HoaRenderJob,
        mut windowed: Vec<f32>,
    ) -> (PreparedPacket, Vec<[f32; 1024]>) {
        if !Arc::ptr_eq(&job.stream, &self.stream) {
            return (
                PreparedPacket {
                    stream: Arc::clone(&self.stream),
                    body: PreparedBody::Failed(DecodeError::new(
                        "Fast HOA decoder",
                        "HOA render job belongs to a different decoder",
                    )),
                },
                job.carriers,
            );
        }
        let ws = self
            .hoa_workspace
            .as_mut()
            .expect("render_hoa requires an HOA worker");
        let plan = *job.plan;
        let use_output = match hoa::reconstruct_hoa_spectra(
            &job.carriers,
            &plan,
            &mut ws.recovery,
            &mut ws.source_tmp,
            &mut ws.output,
        ) {
            Ok(use_output) => use_output,
            Err(err) => {
                return (
                    PreparedPacket {
                        stream: Arc::clone(&self.stream),
                        body: PreparedBody::Failed(err),
                    },
                    job.carriers,
                );
            }
        };
        let spectra = if use_output {
            &mut ws.output[..plan.output_channels]
        } else {
            &mut ws.recovery[..plan.output_channels]
        };
        if let Err(err) =
            hoa::synthesize_hoa_windowed(spectra, plan.common_window, plan.any_tns, &mut windowed)
        {
            return (
                PreparedPacket {
                    stream: Arc::clone(&self.stream),
                    body: PreparedBody::Failed(err),
                },
                job.carriers,
            );
        }
        (
            PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::HoaReady {
                    windowed,
                    frame_info: plan.frame_info,
                    next_hoa: plan.next_hoa,
                    next_drc: plan.next_drc,
                },
            },
            job.carriers,
        )
    }

    /// Prepare one packet using a newly allocated windowed sample buffer.
    pub fn prepare(&mut self, packet: Vec<u8>) -> PreparedPacket {
        let channels = usize::from(self.context.channel_count);
        self.prepare_with_buffer(packet, Vec::with_capacity(channels * 2048))
    }

    /// Prepare one packet reusing `windowed` to eliminate steady-state heap
    /// allocation across worker threads.
    pub fn prepare_with_buffer(
        &mut self,
        packet: Vec<u8>,
        mut windowed: Vec<f32>,
    ) -> PreparedPacket {
        if self.hoa_workspace.is_some() {
            return PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::Sequential(packet),
            };
        }
        let channels = usize::from(self.context.channel_count);
        if packet.is_empty() || packet.len() > MAX_PACKET_BUFFER {
            return PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::Sequential(packet),
            };
        }

        let mut bits = FastBitReader::new(&packet);
        let Ok(None) = parse_asp_header(&mut bits, &self.context) else {
            return PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::Sequential(packet),
            };
        };

        let Ok(core) = parse_core_elements(&mut bits, &self.context, &mut self.workspace) else {
            return PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::Sequential(packet),
            };
        };

        let complex_tail = self.context.has_complex_tail();
        if !complex_tail && parse_simple_tail(&mut bits).is_err() {
            return PreparedPacket {
                stream: Arc::clone(&self.stream),
                body: PreparedBody::Sequential(packet),
            };
        }

        windowed.resize(channels * 2048, 0.0);
        for ch in 0..channels {
            if (core.present_mask & (1u32 << ch)) != 0 {
                let base = ch * 2048;
                let (first_slice, second_slice) = windowed[base..base + 2048].split_at_mut(1024);
                let first: &mut [f32; 1024] = first_slice.try_into().expect("1024 samples");
                let second: &mut [f32; 1024] = second_slice.try_into().expect("1024 samples");
                self.workspace.windowed(ch, first, second);
            }
        }

        PreparedPacket {
            stream: Arc::clone(&self.stream),
            body: PreparedBody::Ready {
                windowed,
                present_mask: core.present_mask,
                absent_elements: core.absent_elements,
                cpe_absent: core.cpe_absent,
                tail_packet: complex_tail.then_some(packet),
                core_end_bit: core.core_end_bit,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Decoder};

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    // Synthetic stereo packets from packet_vectors.packet, with no ancillary tools.
    const COOKIE: &str = "0000001a646170610000000008007c0180040420001200ca0000";

    #[test]
    fn high_order_tns_matches_the_reference_with_unclipped_pcm() {
        // A long window with 49 bands, gain 104 and 12 alternating 7/-8 coefficients.
        let packet = hex("631681083f185a03f2844178b07878787878780000");
        let cookie = hex(COOKIE);
        let reference = Decoder::from_cookie(&cookie)
            .unwrap()
            .decode_vec(&packet)
            .unwrap();
        assert!(
            (0.68..0.70).contains(&reference.iter().copied().map(f32::abs).fold(0.0, f32::max))
        );
        let mut fast = FastDecoder::from_cookie(&cookie).unwrap();
        for prepared in [false, true] {
            fast.reset();
            let mut out = [0.0; 2048];
            if prepared {
                let prep = fast.worker().prepare(packet.clone());
                fast.finish_prepared(prep, &mut out).unwrap();
            } else {
                fast.decode(&packet, &mut out).unwrap();
            }
            let mut max = 0.0f32;
            let mut squared = 0.0f64;
            for (&a, b) in reference.iter().zip(out) {
                max = max.max((a - b).abs());
                squared += f64::from(a - b).powi(2);
            }
            let rms = (squared / reference.len() as f64).sqrt();
            assert!(max < 1e-5 && rms < 1e-6, "max={max} rms={rms}");
        }
    }

    #[test]
    fn long_stop_silence_has_positive_zero_bits_in_both_paths() {
        let mut fast = FastDecoder::from_cookie(&hex(COOKIE)).unwrap();
        let mut par = fast.clone();
        let mut worker = par.worker();
        for packet in [hex("600a0d000000"), hex("6c0a0d000000")] {
            let (mut a, mut b) = ([0.0; 2048], [0.0; 2048]);
            fast.decode(&packet, &mut a).unwrap();
            par.finish_prepared(worker.prepare(packet), &mut b).unwrap();
            assert!(a.iter().chain(&b).all(|v| v.to_bits() == 0));
        }
    }

    #[cfg(not(feature = "bwe2"))]
    #[test]
    fn embedded_bwe2_error_reports_the_outer_control_bit() {
        let packet = hex("880070614640988442c8148080000800000000");
        let mut fast = FastDecoder::from_cookie(&hex(COOKIE)).unwrap();
        let mut out = [0.0; 2048];
        let err = fast.decode(&packet, &mut out).unwrap_err();
        assert!(err.message.contains("bwe2-unavailable"));
        assert_eq!(err.bit_offset, Some(24 + 72));
        let prep = fast.worker().prepare(packet);
        assert_eq!(fast.finish_prepared(prep, &mut out).unwrap_err(), err);
    }

    #[test]
    fn fast_decoder_matches_frozen_across_all_discrete_state_fixtures_and_rolls_back_errors() {
        let sources = [
            include_str!("../../../../data/channel-state-fixtures-v1.json"),
            include_str!("../../../../data/layout-state-fixtures-v1.json"),
            include_str!("../../../../data/surround916-state-fixtures-v1.json"),
        ];
        let mut tested = 0usize;
        for src in sources {
            let doc: serde_json::Value = serde_json::from_str(src).unwrap();
            for fixture in doc["fixtures"].as_array().unwrap() {
                let cookie = hex(fixture["cookie"].as_str().unwrap());
                let config = Config::parse(&cookie).unwrap();
                let mut frozen = Decoder::new(&config).unwrap();
                let mut fast = FastDecoder::new(&config).unwrap();
                let mut par = FastDecoder::new(&config).unwrap();
                let mut worker = par.worker();
                let ch = frozen.info().channel_count as usize;
                assert_eq!(fast.info().channel_count, frozen.info().channel_count);
                assert_eq!(fast.info().sample_rate_hz, frozen.info().sample_rate_hz);
                assert_eq!(fast.info().kind, frozen.info().kind);

                let first = hex(fixture["first"].as_str().unwrap());
                let next = hex(fixture["next"].as_str().unwrap());
                let mut out_ref = vec![0.0f32; 1024 * ch];
                let mut out_fast = vec![0.0f32; 1024 * ch];
                let mut out_par = vec![0.0f32; 1024 * ch];

                for pkt in [&first, &next] {
                    let info_ref = frozen.decode(pkt, &mut out_ref).unwrap();
                    let info_fast = fast.decode(pkt, &mut out_fast).unwrap();
                    assert_eq!(info_ref, info_fast);

                    let prep = worker.prepare(pkt.clone());
                    let (info_par, _) = par.finish_prepared(prep, &mut out_par).unwrap();
                    assert_eq!(info_ref, info_par);
                    assert_eq!(out_fast, out_par);

                    let max_err = out_ref
                        .iter()
                        .zip(&out_fast)
                        .map(|(&a, &b)| (a - b).abs())
                        .fold(0.0f32, f32::max);
                    assert!(max_err < 1e-5, "ch={ch} max_err={max_err}");
                }

                // Error atomicity: invalid packets must fail without mutating state.
                let before_overlaps = fast.overlaps.clone();
                let before_nodes = fast.drc_state().previous_nodes.len();
                for err_key in ["late_drc_error", "last_element_error"] {
                    if let Some(bad_hex) = fixture.get(err_key).and_then(|v| v.as_str()) {
                        let bad = hex(bad_hex);
                        assert!(fast.decode(&bad, &mut out_fast).is_err());
                        assert_eq!(fast.overlaps, before_overlaps);
                        assert_eq!(fast.drc_state().previous_nodes.len(), before_nodes);
                    }
                }
                tested += 1;
            }
        }
        assert_eq!(tested, 7);
    }

    #[test]
    fn fast_decoder_rejects_composite_and_enforces_bwe2_unavailable() {
        let shared_doc: serde_json::Value =
            serde_json::from_str(include_str!("../../../../data/hoa-shared-state-v1.json"))
                .unwrap();
        let composite_cookie = shared_doc["fixtures"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|f| {
                let c = hex(f["cookie"].as_str()?);
                let cfg = Config::parse(&c).ok()?;
                cfg.is_composite().then_some(cfg)
            })
            .expect("composite cookie in hoa-shared-state-v1");
        assert!(!FastDecoder::supports_config(&composite_cookie));
        assert!(FastDecoder::new(&composite_cookie).is_err());

        // Verify active BWE2 returns bwe2-unavailable when bwe2 feature is disabled.
        if !crate::BWE2_ENABLED {
            let doc: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../data/channel-state-fixtures-v1.json"
            ))
            .unwrap();
            let stereo = doc["fixtures"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["channels"] == 2)
                .unwrap();
            let cookie = hex(stereo["cookie"].as_str().unwrap());
            let mut fast = FastDecoder::from_cookie(&cookie).unwrap();
            let mut out = vec![0.0f32; 2048];
            let mono = doc["fixtures"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["channels"] == 1)
                .unwrap();
            let mono_cookie = hex(mono["cookie"].as_str().unwrap());
            let mut fast_mono = FastDecoder::from_cookie(&mono_cookie).unwrap();
            let mut out_mono = vec![0.0f32; 1024];
            let pkt = [0x20u8, 0x00, 0x04, 0x00, 0x00];
            let err = fast_mono.decode(&pkt, &mut out_mono).unwrap_err();
            assert!(
                err.message.contains("bwe2-unavailable"),
                "unexpected error: {err}"
            );
            let _ = fast.decode(&[], &mut out).unwrap_err();
        }
    }

    #[test]
    fn hoa_planner_keeps_following_packets_sequential_until_preroll_is_committed() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../../../data/hoa-additive-state-v1.json"))
                .unwrap();
        let fixture = &doc["fixtures"][0];
        let bytes = |key: &str| hex(fixture[key].as_str().unwrap());
        let mut decoder = FastDecoder::from_cookie(&bytes("cookie")).unwrap();
        let mut reference = decoder.clone();
        let mut worker = decoder.worker();
        let mut planner = decoder.hoa_planner().unwrap();
        let mut pcm = vec![0.; 1024 * decoder.info().channel_count as usize];
        let mut expected = pcm.clone();
        let mut queue = Vec::new();

        // Queue the history-dependent packet before the embedded frame commits.
        for key in ["first", "embedded_good", "next"] {
            let carriers = worker.prepare_hoa_carriers(bytes(key), Vec::new());
            let planned = planner.plan(carriers).unwrap();
            assert_eq!(planner.needs_resync(), key != "first");
            let prepared = match planned {
                crate::HoaPlanOutcome::Render(job) => worker.render_hoa(job, Vec::new()).0,
                crate::HoaPlanOutcome::Sequential(packet) => packet,
            };
            queue.push((key, prepared));
        }
        for (key, prepared) in queue {
            let info = reference.decode(&bytes(key), &mut expected).unwrap();
            assert_eq!(decoder.finish_prepared(prepared, &mut pcm).unwrap().0, info);
            assert!(
                pcm.iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );
            assert_eq!(
                decoder.scanner().metadata_sha256(),
                reference.scanner().metadata_sha256()
            );
        }

        let mut resumed = decoder.hoa_planner().unwrap();
        let carriers = worker.prepare_hoa_carriers(bytes("next"), Vec::new());
        let crate::HoaPlanOutcome::Render(job) = resumed.plan(carriers).unwrap() else {
            panic!("fresh planner should resume parallel rendering");
        };
        let prepared = worker.render_hoa(job, Vec::new()).0;
        decoder.finish_prepared(prepared, &mut pcm).unwrap();
        reference.decode(&bytes("next"), &mut expected).unwrap();
        assert_eq!(pcm, expected);
        assert_eq!(
            decoder.scanner().metadata_sha256(),
            reference.scanner().metadata_sha256()
        );
    }

    #[test]
    fn fast_decoder_matches_frozen_across_all_hoa_state_fixtures_and_two_stage_pipeline() {
        let fixture_docs: &[(&str, &str)] = &[
            (
                "hoa-ambient",
                include_str!("../../../../data/hoa-ambient-state-v1.json"),
            ),
            (
                "hoa-static-ambient",
                include_str!("../../../../data/hoa-static-ambient-state-v1.json"),
            ),
            (
                "hoa-ambient-counts",
                include_str!("../../../../data/hoa-ambient-counts-state-v1.json"),
            ),
            (
                "hoa-salient",
                include_str!("../../../../data/hoa-salient-state-v1.json"),
            ),
            (
                "hoa-salient-counts",
                include_str!("../../../../data/hoa-salient-counts-state-v1.json"),
            ),
            (
                "hoa-mixed",
                include_str!("../../../../data/hoa-mixed-state-v1.json"),
            ),
            (
                "hoa-additive",
                include_str!("../../../../data/hoa-additive-state-v1.json"),
            ),
            (
                "hoa-dynamic",
                include_str!("../../../../data/hoa-dynamic-state-v1.json"),
            ),
            (
                "hoa-dynamic-domains",
                include_str!("../../../../data/hoa-dynamic-domains-state-v1.json"),
            ),
            (
                "hoa-remapping",
                include_str!("../../../../data/hoa-remapping-state-v1.json"),
            ),
            (
                "hoa-source-layout",
                include_str!("../../../../data/hoa-source-layout-state-v1.json"),
            ),
            (
                "hoa-controls-v1",
                include_str!("../../../../data/hoa-controls-state-v1.json"),
            ),
            (
                "hoa-controls-v2",
                include_str!("../../../../data/hoa-controls-state-v2.json"),
            ),
            (
                "hoa-order1",
                include_str!("../../../../data/hoa-order1-state-v1.json"),
            ),
            (
                "hoa-orders",
                include_str!("../../../../data/hoa-orders-state-v1.json"),
            ),
            (
                "hoa-expanded-orders",
                include_str!("../../../../data/hoa-expanded-orders-state-v1.json"),
            ),
            (
                "hoa-component-orders",
                include_str!("../../../../data/hoa-component-orders-state-v1.json"),
            ),
            (
                "hoa-partial",
                include_str!("../../../../data/hoa-partial-state-v1.json"),
            ),
            (
                "hoa-partition",
                include_str!("../../../../data/hoa-partition-state-v1.json"),
            ),
            (
                "hoa-quantization",
                include_str!("../../../../data/hoa-quantization-state-v1.json"),
            ),
            (
                "hoa-subbands",
                include_str!("../../../../data/hoa-subbands-state-v1.json"),
            ),
            (
                "hoa-spatial-subbands",
                include_str!("../../../../data/hoa-spatial-subbands-state-v1.json"),
            ),
            (
                "hoa-transports",
                include_str!("../../../../data/hoa-transports-state-v1.json"),
            ),
            (
                "hoa-shared",
                include_str!("../../../../data/hoa-shared-state-v1.json"),
            ),
        ];

        let mut tested = 0usize;
        for &(doc_name, raw) in fixture_docs {
            let doc: serde_json::Value = serde_json::from_str(raw).unwrap();
            let entries: Vec<&serde_json::Value> =
                if let Some(arr) = doc.get("fixtures").and_then(|v| v.as_array()) {
                    arr.iter().collect()
                } else {
                    vec![&doc]
                };
            for (idx, fixture) in entries.iter().enumerate() {
                let Some(cookie_hex) = fixture.get("cookie").and_then(|v| v.as_str()) else {
                    continue;
                };
                let cookie = hex(cookie_hex);
                let Ok(cfg) = Config::parse(&cookie) else {
                    continue;
                };
                let Ok(mut frozen) = crate::Decoder::new(&cfg) else {
                    continue;
                };
                if frozen.info().kind != StreamKind::Hoa {
                    continue;
                }
                let mut fast = FastDecoder::new(&cfg).expect("FastDecoder supports single-ASC HOA");
                assert!(fast.is_hoa());
                let mut par = FastDecoder::new(&cfg).unwrap();
                let mut worker = par.worker();
                assert!(worker.is_hoa());
                let mut planner = par.hoa_planner().expect("HOA planner");
                let ch = frozen.info().channel_count as usize;
                let mut out_ref = vec![0.0f32; 1024 * ch];
                let mut out_fast = vec![0.0f32; 1024 * ch];
                let mut out_par = vec![0.0f32; 1024 * ch];
                let mut carriers_buf = Vec::new();
                let mut windowed_buf = Vec::new();

                let mut seq: Vec<Vec<u8>> = Vec::new();
                for key in [
                    "first",
                    "second",
                    "good",
                    "preroll",
                    "embedded_good",
                    "next",
                    "refresh",
                    "update",
                    "third",
                ] {
                    if let Some(p) = fixture.get(key).and_then(|v| v.as_str()) {
                        seq.push(hex(p));
                    }
                }
                if let Some(arr) = fixture.get("packets").and_then(|v| v.as_array()) {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            seq.push(hex(s));
                        }
                    }
                }

                for (p_idx, pkt) in seq.iter().enumerate() {
                    let ref_res = frozen.decode(pkt, &mut out_ref);
                    let fast_res = fast.decode(pkt, &mut out_fast);
                    assert_eq!(
                        ref_res.is_ok(),
                        fast_res.is_ok(),
                        "{doc_name}[{idx}] pkt {p_idx}: ref={ref_res:?}, fast={fast_res:?}"
                    );
                    if let (Ok(info_ref), Ok(info_fast)) = (ref_res, fast_res) {
                        assert_eq!(
                            info_ref, info_fast,
                            "{doc_name}[{idx}] pkt {p_idx}: FrameInfo mismatch"
                        );
                        assert_eq!(
                            frozen.metadata_sha256(),
                            fast.scanner().metadata_sha256(),
                            "{doc_name}[{idx}] pkt {p_idx}: metadata_sha256 mismatch"
                        );
                        let max_err = out_ref
                            .iter()
                            .zip(&out_fast)
                            .map(|(&a, &b)| (a - b).abs())
                            .fold(0.0f32, f32::max);
                        assert!(
                            max_err < 1e-4,
                            "{doc_name}[{idx}] pkt {p_idx}: ch={ch} max_err={max_err}"
                        );

                        // Verify two-stage parallel HOA path is bit-identical to single-thread FastDecoder.
                        let stage1 = worker.prepare_hoa_carriers(pkt.clone(), carriers_buf);
                        let planned = planner.plan(stage1).unwrap();
                        let prepared = match planned {
                            crate::HoaPlanOutcome::Render(job) => {
                                let (prep, rec_carriers) = worker.render_hoa(job, windowed_buf);
                                carriers_buf = rec_carriers;
                                prep
                            }
                            crate::HoaPlanOutcome::Sequential(prep) => {
                                carriers_buf = Vec::new();
                                prep
                            }
                        };
                        let (info_par, rec_win) =
                            par.finish_prepared(prepared, &mut out_par).unwrap();
                        windowed_buf = rec_win;
                        if planner.needs_resync() {
                            // Keep planner synced after Sequential (preroll) packets.
                            planner = par.hoa_planner().unwrap();
                        }
                        assert_eq!(info_fast, info_par, "{doc_name}[{idx}] pkt {p_idx}");
                        assert_eq!(
                            out_fast.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                            out_par.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                            "{doc_name}[{idx}] pkt {p_idx}: single vs parallel bit mismatch"
                        );
                        assert_eq!(
                            fast.scanner().metadata_sha256(),
                            par.scanner().metadata_sha256(),
                            "{doc_name}[{idx}] pkt {p_idx}: parallel metadata_sha256 mismatch"
                        );
                    }
                }

                // Error atomicity: failing packets must leave overlaps and metadata untouched.
                let before_overlaps = fast.overlaps.clone();
                let before_meta = fast.scanner().metadata_sha256();
                for err_key in [
                    "bad",
                    "corrupt",
                    "late_error",
                    "late_drc_error",
                    "invalid",
                    "truncated",
                ] {
                    if let Some(bad_hex) = fixture.get(err_key).and_then(|v| v.as_str()) {
                        let bad = hex(bad_hex);
                        if frozen.decode(&bad, &mut out_ref).is_err() {
                            assert!(
                                fast.decode(&bad, &mut out_fast).is_err(),
                                "{doc_name}[{idx}] {err_key} unexpectedly succeeded"
                            );
                            assert_eq!(fast.overlaps, before_overlaps);
                            assert_eq!(fast.scanner().metadata_sha256(), before_meta);
                        }
                    }
                }
                tested += 1;
            }
        }
        assert!(
            tested >= 30,
            "expected >= 30 HOA state fixtures, got {tested}"
        );
    }
}
