//! Float32 fast decoder and packet-level parallel worker for
//! discrete-channel APAC streams (Mono, Stereo, 5.1, 7.1, 7.1.4, 9.1.6, 22.2).
//!
//! Trades bit-exact reproduction of `apac-sq-math-v2` for Float32 transforms,
//! Radix-4 IMDCT, register-buffered specialized Huffman decoding, and optional
//! packet-level parallelism while preserving all configuration/syntax/BWE2
//! boundaries and atomic error rollback semantics.
use super::bits::FastBitReader;
use super::{huffman, imdct};
use crate::config::ParseError;
use crate::error::{DecodeError, Result};
use crate::frame::{ChannelFrameContext, DrcState, ElementKind, MAX_PACKET_BUFFER, sfb};
use crate::prelude::*;
use crate::synthesis::{FrameInfo, StreamInfo, StreamKind};
use crate::tables;

#[derive(Clone, Copy)]
struct FastIcs {
    block_type: u8,
    max_sfb: usize,
    group_count: usize,
    group_lens: [u8; 8],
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

fn map_parse_err(stage: &'static str, err: ParseError) -> DecodeError {
    let mut error = DecodeError::new(stage, err.to_string());
    error.bit_offset = Some(err.bit_offset);
    error
}

fn read_escaped(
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

/// Parse the ASP header; returns `Some((start_bit, end_bit))` when an embedded
/// preroll frame is present.
fn parse_asp_header(
    bits: &mut FastBitReader<'_>,
    context: &ChannelFrameContext,
) -> core::result::Result<Option<(usize, usize)>, ParseError> {
    if !context.asp_header {
        return Ok(None);
    }
    let frame_type = bits.read(2)?;
    if frame_type != 2 {
        return Ok(None);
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
        return Ok(None);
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
    Ok(Some((start, start + preroll_bits)))
}

#[inline]
fn read_ics(bits: &mut FastBitReader<'_>, rate: u64) -> core::result::Result<FastIcs, ParseError> {
    let block_type = bits.read(2)? as u8;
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
fn read_channel_stream(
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
fn read_and_apply_cac(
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
fn read_and_apply_tns(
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
fn read_and_apply_bwe2(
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
fn parse_simple_tail(bits: &mut FastBitReader<'_>) -> core::result::Result<(), ParseError> {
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

/// Fast Float32 decoder for discrete-channel APAC streams (Mono, Stereo, 5.1,
/// 7.1, 7.1.4, 9.1.6, and 22.2).
///
/// Unlike [`crate::Decoder`], `FastDecoder` uses Float32 SQ/CAC arithmetic and a
/// Radix-4 IMDCT for unfiltered channels. Effective TNS filters and their
/// window transforms use Float64. Output differs from `apac-sq-math-v2`
/// (typically matching within ~1e-6 RMS). All syntax, configuration, BWE2, and
/// error-atomicity guarantees are preserved.
#[derive(Clone)]
pub struct FastDecoder {
    scanner: crate::Decoder,
    overlaps: Vec<[f32; 1024]>,
    workspace: FastWorkspace,
    stream: Arc<()>,
}

impl FastDecoder {
    /// Parse `cookie` and construct a fast discrete-channel decoder.
    pub fn from_cookie(cookie: &[u8]) -> Result<Self> {
        Self::new(&crate::config::Config::parse(cookie)?)
    }

    /// Build a fast decoder for a discrete-channel [`Config`](crate::Config).
    ///
    /// Returns an error for HOA or composite configurations (callers using
    /// [`crate::Precision::Fast`] can fall back to [`crate::Decoder`]).
    pub fn new(config: &crate::config::Config) -> Result<Self> {
        let scanner = crate::Decoder::new(config)?;
        let info = scanner.info();
        if !matches!(info.kind, StreamKind::Stereo | StreamKind::Channels) {
            return Err(DecodeError::new(
                "Fast SQ decoder",
                "fast decoder supports discrete-channel streams only",
            ));
        }
        let channels = info.channel_count as usize;
        Ok(Self {
            scanner,
            overlaps: vec![[0.0f32; 1024]; channels],
            workspace: FastWorkspace::new(channels),
            stream: Arc::new(()),
        })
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
    /// part of decoding (parsing, dequantization, CAC, TNS, BWE2, IMDCT, and
    /// windowing) on any thread. Finish each [`PreparedPacket`] in packet order
    /// via [`FastDecoder::finish_prepared`].
    pub fn worker(&self) -> FastPacketWorker {
        FastPacketWorker {
            context: self.scanner.transport().clone(),
            workspace: FastWorkspace::new(usize::from(self.scanner.transport().channel_count)),
            stream: Arc::clone(&self.stream),
        }
    }

    /// Decode one outer packet into `out` (at least `1024 * channel_count`
    /// interleaved Float32 samples). On error, state is unchanged.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<FrameInfo> {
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
    stream: Arc<()>,
}

/// Pre-decoded packet awaiting sequential overlap-add and tail commit via
/// [`FastDecoder::finish_prepared`].
pub struct PreparedPacket {
    stream: Arc<()>,
    body: PreparedBody,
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
    Sequential(Vec<u8>),
}

impl FastPacketWorker {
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
    fn fast_decoder_rejects_hoa_and_enforces_bwe2_unavailable() {
        let hoa_doc: serde_json::Value =
            serde_json::from_str(include_str!("../../../../data/hoa-ambient-state-v1.json"))
                .unwrap();
        let hoa_cookie = hex(hoa_doc["cookie"].as_str().unwrap());
        let hoa_cfg = Config::parse(&hoa_cookie).unwrap();
        assert!(!FastDecoder::supports_config(&hoa_cfg));
        assert!(FastDecoder::new(&hoa_cfg).is_err());

        // Verify active BWE2 returns bwe2-unavailable when bwe2 feature is disabled.
        if !crate::BWE2_ENABLED {
            // Stereo cookie from channel-state-fixtures (CPE, 48 kHz)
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
            // Craft a minimal Stereo packet: type=0(2b), present=1(1b), coding=0(1b),
            // left_ics: block=0(2b), max_sfb=0(6b), global_gain=0(8b),
            // shared=1(1b), right global_gain=0(8b),
            // tns_l=0(1b), tns_r=0(1b), bwe2 flags = 1, 0 -> wait: max_sfb=0 gates CPE BWE2,
            // so test SCE (Mono) where active = flags[0] even at max_sfb=0!
            let mono = doc["fixtures"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["channels"] == 1)
                .unwrap();
            let mono_cookie = hex(mono["cookie"].as_str().unwrap());
            let mut fast_mono = FastDecoder::from_cookie(&mono_cookie).unwrap();
            let mut out_mono = vec![0.0f32; 1024];
            // Mono packet bits:
            // frame_type=0 (2b), present=1 (1b), coding=0 (1b),
            // block=0 (2b), max_sfb=0 (6b), global_gain=0 (8b),
            // tns_present=0 (1b), bwe2_flag=1 (1b), lsf0=0 (9b), lsf1=0 (9b), padding...
            // Total = 40 bits = 5 bytes:
            // 00_1_0_00_00 = 0x20
            // 0000_0000 = 0x00
            // 0000_0_1_00 = 0x04
            // 00000000 = 0x00
            // 00000000 = 0x00
            let pkt = [0x20u8, 0x00, 0x04, 0x00, 0x00];
            let err = fast_mono.decode(&pkt, &mut out_mono).unwrap_err();
            assert!(
                err.message.contains("bwe2-unavailable"),
                "unexpected error: {err}"
            );
            let _ = fast.decode(&[], &mut out).unwrap_err();
        }
    }
}
