//! Fast Float32 HOA decoding kernel and two-stage parallel pipeline primitives.
//!
//! Preserves exact HOA syntax validation, `HoaState`/`DrcState` parity with the
//! frozen [`crate::Decoder`], and atomic error rollback while accelerating:
//! 1. Carrier decoding via register-buffered [`FastBitReader`] + Float32 SQ/CAC
//!    (with Float64 TNS lattice),
//! 2. Spatial recovery via subband-blocked contiguous Float32 multiply-add
//!    (auto-vectorized to NEON/AVX2),
//! 3. Output synthesis via Float32 Radix-4 IMDCT (with Float64 fallback for
//!    extreme high-order TNS cancellation).
use super::bits::FastBitReader;
use super::decoder::{
    map_parse_err, parse_asp_header_with_type, parse_simple_tail, read_and_apply_bwe2,
    read_and_apply_cac, read_and_apply_tns, read_channel_stream, read_escaped, read_ics_with_block,
};
use super::imdct;
use crate::config::ParseError;
use crate::error::{DecodeError, Result};
use crate::frame::{
    AmbientCombination, AmbientTransform, ChannelFrameContext, DrcState, ElementKind,
    HoaFrameConfiguration, HoaState, MAX_PACKET_BUFFER, SalientComponentConfiguration, hoa,
    hoa_controls, hoa_dynamic, hoa_salient_subbands,
};
use crate::prelude::*;
use crate::synthesis::FrameInfo;
use crate::tables;

/// Threshold above which a TNS-filtered output channel falls back to Float64
/// synthesis to prevent precision collapse from large spectral cancellation.
const TNS_F64_SYNTHESIS_THRESHOLD: f32 = 4096.0;

#[derive(Clone)]
pub(super) struct FastHoaWorkspace {
    pub(super) carriers: Vec<[f32; 1024]>,
    pub(super) present: Vec<bool>,
    pub(super) recovery: Vec<[f32; 1024]>,
    pub(super) source_tmp: Vec<[f32; 1024]>,
    pub(super) output: Vec<[f32; 1024]>,
    pub(super) planar: Vec<[f32; 1024]>,
}

impl FastHoaWorkspace {
    pub(super) fn new(context: &ChannelFrameContext) -> Self {
        let shape = context.hoa.as_ref().expect("HOA configuration");
        let transport_channels = usize::from(shape.transport_channels);
        let output_channels = usize::from(context.channel_count);
        let recovery_slots = usize::from(shape.recovery_slots).max(output_channels);
        let (source_extended, _, _, _) = shape.source_layout_spec();
        Self {
            carriers: vec![[0.0f32; 1024]; transport_channels],
            present: vec![false; transport_channels],
            recovery: vec![[0.0f32; 1024]; recovery_slots],
            source_tmp: if source_extended {
                vec![[0.0f32; 1024]; recovery_slots]
            } else {
                Vec::new()
            },
            output: vec![[0.0f32; 1024]; output_channels],
            planar: vec![[0.0f32; 1024]; output_channels],
        }
    }
}

pub(super) struct HoaCarrierOutcome {
    pub(super) common_window: u8,
    pub(super) absent_elements: u64,
    pub(super) cpe_absent: bool,
    pub(super) any_tns: bool,
    pub(super) spatial_start_bit: usize,
}

/// Output of Stage 1 parallel HOA worker: carrier spectra decoded independently
/// of cross-packet HOA/DRC state.
pub struct PreparedHoaCarriers {
    pub(super) stream: Arc<()>,
    pub(super) body: HoaCarriersBody,
}

pub(super) enum HoaCarriersBody {
    Ready {
        packet: Vec<u8>,
        packet_sha256: Option<String>,
        frame_type: u64,
        common_window: u8,
        carriers: Vec<[f32; 1024]>,
        absent_elements: u64,
        cpe_absent: bool,
        any_tns: bool,
        spatial_start_bit: usize,
    },
    /// Embedded preroll or carrier-stage error: run sequentially on main thread.
    Sequential(Vec<u8>),
}

/// Compact per-packet rendering instructions emitted by Stage 2 (serial state
/// commit planner) and executed in parallel by Stage 3 workers.
pub struct HoaRenderJob {
    pub(super) stream: Arc<()>,
    pub(super) carriers: Vec<[f32; 1024]>,
    pub(super) plan: Box<HoaRenderPlan>,
}

/// Result of Stage 2 planning on the main thread.
pub enum HoaPlanOutcome {
    /// Ready to dispatch to a Stage 3 worker for parallel spatial recovery + IMDCT.
    Render(HoaRenderJob),
    /// Pass to [`super::FastDecoder::finish_prepared`] in order, then obtain
    /// a fresh [`super::FastDecoder::hoa_planner`] to resume parallel rendering.
    Sequential(super::PreparedPacket),
}

#[derive(Clone)]
pub(super) struct HoaRenderPlan {
    pub(super) common_window: u8,
    pub(super) recovery_slots: usize,
    pub(super) output_channels: usize,
    pub(super) ambient_components: usize,
    pub(super) salient_components: usize,
    pub(super) static_ambient: bool,
    pub(super) ambient_indices: Vec<u8>,
    pub(super) ambient_transform_index: u8,
    pub(super) ambient_combination: AmbientCombination,
    pub(super) flag_a: bool,
    pub(super) flag_f: bool,
    pub(super) salient_partition_method: u8,
    pub(super) salient_subband_counts: Vec<usize>,
    pub(super) salient_weights: Vec<f32>,
    pub(super) salient_band_ranges: Vec<(usize, usize)>,
    pub(super) salient_offsets: Vec<usize>,
    pub(super) core_to_transport: Option<Vec<u8>>,
    pub(super) source_layout_extended: bool,
    pub(super) source_layout_param: u8,
    pub(super) source_layout_channels: usize,
    pub(super) source_layout_tag: u32,
    pub(super) dynamic_method: Option<u8>,
    pub(super) dynamic_subbands: usize,
    pub(super) dynamic_mapping: Option<Vec<Vec<u8>>>,
    pub(super) any_tns: bool,
    pub(super) frame_info: FrameInfo,
    pub(super) next_hoa: Arc<HoaState>,
    pub(super) next_drc: Option<Arc<DrcState>>,
}

/// Main-thread Stage 2 shadow planner that advances a cloned `HoaState`/`DrcState`
/// in packet order so Stage 3 workers can run spatial recovery + IMDCT in parallel
/// while keeping the decoder's committed state 100% atomic.
#[derive(Clone)]
pub struct FastHoaPlanner {
    pub(super) context: ChannelFrameContext,
    // Only the decoder can supply the history after a sequential packet.
    pub(super) state: Option<(Arc<HoaState>, Arc<DrcState>)>,
    pub(super) stream: Arc<()>,
}

impl FastHoaPlanner {
    /// Whether this planner has encountered a sequential packet and can no
    /// longer predict the metadata for subsequent render jobs.
    pub fn needs_resync(&self) -> bool {
        self.state.is_none()
    }

    fn sequential(&mut self, packet: Vec<u8>) -> HoaPlanOutcome {
        self.state = None;
        HoaPlanOutcome::Sequential(super::PreparedPacket::sequential(
            Arc::clone(&self.stream),
            packet,
        ))
    }

    /// Plan one Stage-1 carrier packet in packet order.
    ///
    /// On syntax error or embedded preroll, returns [`HoaPlanOutcome::Sequential`]
    /// with the original bytes. Subsequent calls also return sequential
    /// packets, so they use the decoder's actual history at commit time.
    /// To resume parallel rendering, commit the queued packets in order and
    /// obtain a new planner from [`super::FastDecoder::hoa_planner`].
    pub fn plan(&mut self, prepared: PreparedHoaCarriers) -> Result<HoaPlanOutcome> {
        if !Arc::ptr_eq(&prepared.stream, &self.stream) {
            return Err(DecodeError::new(
                "Fast HOA decoder",
                "prepared HOA carriers belong to a different decoder",
            ));
        }
        match prepared.body {
            HoaCarriersBody::Sequential(packet) => Ok(self.sequential(packet)),
            HoaCarriersBody::Ready {
                packet,
                packet_sha256,
                frame_type,
                common_window,
                carriers,
                absent_elements,
                cpe_absent,
                any_tns,
                spatial_start_bit,
            } => {
                let Some((hoa, drc)) = &mut self.state else {
                    return Ok(self.sequential(packet));
                };
                let cookie_hoa = self.context.hoa.as_ref().expect("HOA configuration");
                match parse_hoa_spatial_and_tail(
                    &packet,
                    spatial_start_bit,
                    frame_type,
                    common_window,
                    &self.context,
                    cookie_hoa,
                    hoa,
                    drc,
                    packet_sha256.as_deref(),
                    absent_elements,
                    cpe_absent,
                    any_tns,
                ) {
                    Ok(plan) => {
                        *hoa = Arc::clone(&plan.next_hoa);
                        if let Some(next) = &plan.next_drc {
                            *drc = Arc::clone(next);
                        }
                        Ok(HoaPlanOutcome::Render(HoaRenderJob {
                            stream: Arc::clone(&self.stream),
                            carriers,
                            plan: Box::new(plan),
                        }))
                    }
                    Err(_) => Ok(self.sequential(packet)),
                }
            }
        }
    }
}

#[inline]
fn bit_width(count: usize) -> usize {
    usize::BITS as usize - count.saturating_sub(1).leading_zeros() as usize
}

/// Skip an opaque HOA transport extension element while checking all bounds.
fn skip_hoa_extension(bits: &mut FastBitReader<'_>) -> core::result::Result<(), ParseError> {
    let start = bits.position();
    if bits.read_bit()? {
        return Err(ParseError::new(
            start,
            "hoa-extension-format",
            "extension format flag is not supported by the bound format",
        ));
    }
    let bytes = read_escaped(bits, &[7, 8, 16])? as usize;
    let limit = bits.position() + bits.remaining();
    let end = if bytes == 0 {
        bits.position()
    } else {
        let end = start
            .checked_add(bytes.saturating_mul(8))
            .ok_or_else(|| ParseError::new(start, "overflow", "extension length overflow"))?;
        if end < bits.position() {
            return Err(ParseError::new(
                start,
                "hoa-extension-length",
                "extension length is shorter than its header",
            ));
        }
        if end > limit {
            return Err(ParseError::new(
                bits.position(),
                "truncated",
                "extension exceeds its enclosing payload",
            ));
        }
        end
    };
    bits.set_end(end)?;
    if bits.position() < end {
        let _parameter = read_escaped(bits, &[8, 8, 16])?;
        let rem = end - bits.position();
        if !rem.is_multiple_of(8) {
            return Err(ParseError::new(
                bits.position(),
                "truncated",
                "extension payload is not byte-aligned",
            ));
        }
        bits.skip(rem)?;
    }
    bits.set_end(limit)?;
    Ok(())
}

/// Decode `common_window` and all HOA transport carrier elements into `carriers`.
pub(super) fn parse_hoa_carriers(
    bits: &mut FastBitReader<'_>,
    context: &ChannelFrameContext,
    carriers: &mut [[f32; 1024]],
    present: &mut [bool],
) -> core::result::Result<HoaCarrierOutcome, ParseError> {
    let rate = context.sample_rate_hz;
    let common_window = bits.read(2)? as u8;
    let mut absent_elements = 0u64;
    let mut cpe_absent = false;
    let mut any_tns = false;
    let mut expected_slot = 0usize;

    for element in &context.elements {
        let map = element
            .transport_channels
            .as_ref()
            .unwrap_or(&element.output_channels);
        let elem_present = bits.read_bit()?;
        if !elem_present {
            absent_elements += 1;
            if element.kind == ElementKind::Cpe {
                cpe_absent = true;
            }
            for &slot in map {
                let s = usize::from(slot);
                if s != expected_slot || s >= carriers.len() {
                    return Err(ParseError::new(
                        bits.position(),
                        "hoa-transport-map",
                        "carrier mapping is not contiguous",
                    ));
                }
                present[s] = false;
                carriers[s].fill(0.0);
                expected_slot += 1;
            }
            continue;
        }
        if element.kind == ElementKind::Extension {
            skip_hoa_extension(bits)?;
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
        let ch0 = usize::from(map[0]);
        if ch0 != expected_slot || ch0 >= carriers.len() {
            return Err(ParseError::new(
                bits.position(),
                "hoa-transport-map",
                "carrier mapping is not contiguous",
            ));
        }
        expected_slot += 1;
        let left_ics = read_ics_with_block(bits, common_window, rate)?;
        present[ch0] = true;
        read_channel_stream(bits, &left_ics, rate, &mut carriers[ch0])?;

        if is_cpe {
            let ch1 = usize::from(map[1]);
            if ch1 != expected_slot || ch1 >= carriers.len() {
                return Err(ParseError::new(
                    bits.position(),
                    "hoa-transport-map",
                    "carrier mapping is not contiguous",
                ));
            }
            expected_slot += 1;
            let shared = bits.read_bit()?;
            let right_ics = if shared {
                left_ics
            } else {
                read_ics_with_block(bits, common_window, rate)?
            };
            present[ch1] = true;
            read_channel_stream(bits, &right_ics, rate, &mut carriers[ch1])?;

            if shared {
                let (head, tail) = carriers.split_at_mut(ch1);
                read_and_apply_cac(bits, &left_ics, rate, &mut head[ch0], &mut tail[0])?;
            }
            if !is_lfe {
                if read_and_apply_tns(bits, &left_ics, rate, &mut carriers[ch0])? {
                    any_tns = true;
                }
                if read_and_apply_tns(bits, &right_ics, rate, &mut carriers[ch1])? {
                    any_tns = true;
                }
                read_and_apply_bwe2(bits, &[left_ics, right_ics], rate, carriers, &[ch0, ch1])?;
            }
        } else if !is_lfe {
            if read_and_apply_tns(bits, &left_ics, rate, &mut carriers[ch0])? {
                any_tns = true;
            }
            read_and_apply_bwe2(bits, &[left_ics], rate, carriers, &[ch0])?;
        }
    }

    for ch in 0..carriers.len() {
        if present[ch] && !carriers[ch].iter().all(|v| v.is_finite()) {
            return Err(ParseError::new(
                bits.position(),
                "hoa-numeric",
                "invalid transport spectrum",
            ));
        }
    }

    Ok(HoaCarrierOutcome {
        common_window,
        absent_elements,
        cpe_absent,
        any_tns,
        spatial_start_bit: bits.position(),
    })
}

fn salient_constants(coefficients: usize, precision: u8) -> &'static tables::SalientConstants {
    let full = ((coefficients - 1).isqrt() + 1).pow(2);
    let order = full.isqrt() - 1;
    &tables::SALIENT_CONSTANTS[(order - 1) * 4 + usize::from(precision - 6)]
}

fn expanded_direction(azimuth: u16, elevation: u8, coefficients: usize) -> Vec<f64> {
    let order = coefficients.isqrt() - 1;
    let common = &tables::SALIENT_MATH;
    let [radial, z] = common.elevation[usize::from(elevation)];
    let weights = tables::SALIENT_EXPANDED_NORMALIZATIONS[order];
    let mut output = vec![0.0f64; coefficients];
    let mut diagonal = 1.0f64;
    for m in 0..=order {
        if m != 0 {
            diagonal *= (2 * m - 1) as f64 * radial;
        }
        let [cosine, sine] = common.azimuth[(m * usize::from(azimuth)) % 360];
        let mut previous = 0.0f64;
        let mut current = diagonal;
        for degree in m..=order {
            if degree > m {
                let next = ((2 * degree - 1) as f64 * z * current
                    - (degree + m - 1) as f64 * previous)
                    / (degree - m) as f64;
                previous = current;
                current = next;
            }
            let center = degree * (degree + 1);
            let amplitude = current * f64::from_bits(weights[center + m]);
            output[center + m] = amplitude * cosine;
            if m != 0 {
                output[center - m] = -(amplitude * sine);
            }
        }
    }
    output
}

fn direction(azimuth: u16, elevation: u8, coefficients: usize) -> Vec<f64> {
    if coefficients > 16 {
        return expanded_direction(azimuth, elevation, coefficients);
    }
    let c = &tables::SALIENT_MATH;
    let [ca, sa] = c.azimuth[usize::from(azimuth)];
    let [ce, z] = c.elevation[usize::from(elevation)];
    let x = ce * ca;
    let y = -(ce * sa);
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    let [r3, r5, r15, r35_8, r105, r21_8, r7] = c.roots;
    let out = [
        1.0,
        r3 * y,
        r3 * z,
        r3 * x,
        r15 * x * y,
        r15 * y * z,
        (r5 * 0.5) * (3.0 * zz - 1.0),
        r15 * x * z,
        (r15 * 0.5) * (xx - yy),
        r35_8 * y * (3.0 * xx - yy),
        r105 * x * y * z,
        r21_8 * y * (5.0 * zz - 1.0),
        (r7 * 0.5) * z * (5.0 * zz - 3.0),
        r21_8 * x * (5.0 * zz - 1.0),
        (r105 * 0.5) * z * (xx - yy),
        r35_8 * x * (xx - 3.0 * yy),
    ];
    let scale = match coefficients {
        4 => 0.5,
        9 => 1.0 / 3.0,
        16 => 0.25,
        _ => unreachable!("qualified descriptor dimension"),
    };
    if coefficients == 9 {
        out.into_iter().take(9).map(|v| v / 3.0).collect()
    } else {
        out.into_iter()
            .take(coefficients)
            .map(|v| v * scale)
            .collect()
    }
}

fn parse_effective_configuration(
    bits: &mut FastBitReader<'_>,
    state: &mut HoaState,
    cookie: &hoa::HoaConfiguration,
    frame_type: u64,
) -> core::result::Result<hoa::HoaConfiguration, ParseError> {
    let mut shape = cookie.clone();
    if !cookie.controls.flag_b {
        return Ok(shape);
    }
    let mut active = state
        .frame_configuration
        .clone()
        .unwrap_or_else(|| HoaFrameConfiguration {
            salient_components: usize::from(cookie.salient_components),
            component_configurations: cookie.salient_configurations.clone(),
            ambient_indices: cookie.ambient_indices().to_vec(),
            explicit_ambient_selection: cookie.explicit_ambient_selection,
        });
    let start = bits.position();
    let present = bits.read_bit()?;
    if !present && matches!(frame_type, 1 | 2) {
        return Err(ParseError::new(
            start,
            "hoa-frame-configuration",
            "independent frames require a spatial configuration restatement",
        ));
    }
    if present {
        let salient = read_escaped(bits, &[4, 6, 8])? as usize;
        let n = usize::from(cookie.recovery_slots);
        let ambient = bits.read(bit_width(n))? as usize + usize::from(salient == 0);
        if salient > usize::from(cookie.salient_components)
            || ambient > n
            || salient + ambient > usize::from(cookie.transport_channels)
        {
            return Err(ParseError::new(
                bits.position(),
                "hoa-frame-configuration",
                "active components exceed cookie or transport capacity",
            ));
        }
        active.salient_components = salient;
        if cookie.controls.flag_c {
            let maximum = cookie
                .salient_configurations
                .iter()
                .map(|s| s.subband_count)
                .max()
                .unwrap_or(0);
            for c in active.component_configurations.iter_mut().take(salient) {
                let bands = read_escaped(bits, &[4, 6, 8])? as usize + 1;
                let order = if cookie.full_order {
                    bits.read(bit_width(usize::from(cookie.order) + 1))? as u8
                } else {
                    cookie.order
                };
                let coefficients = if cookie.full_order {
                    (usize::from(order) + 1).pow(2)
                } else {
                    n
                };
                if bands > maximum || coefficients > n || coefficients < 2 {
                    return Err(ParseError::new(
                        bits.position(),
                        "hoa-frame-configuration",
                        "active descriptor exceeds cookie dimensions or subband capacity",
                    ));
                }
                *c = SalientComponentConfiguration {
                    order,
                    subband_count: bands,
                    coefficient_count: coefficients,
                };
            }
        }
        active.explicit_ambient_selection = bits.read_bit()?;
        active.ambient_indices = (0..ambient).map(|i| i as u8).collect();
        if active.explicit_ambient_selection {
            let mut limit = n;
            for i in (0..ambient).rev() {
                let value = bits.read(bit_width(limit))? as usize;
                if value >= limit
                    || value < i
                    || (i + 1 < ambient && value >= usize::from(active.ambient_indices[i + 1]))
                {
                    return Err(ParseError::new(
                        bits.position(),
                        "hoa-frame-configuration",
                        "ambient indices must be distinct increasing indices inside the recovery domain",
                    ));
                }
                active.ambient_indices[i] = value as u8;
                if value == i {
                    break;
                }
                limit = value + 1;
            }
        }
    }
    shape.salient_components = active.salient_components as u8;
    shape.salient_configurations =
        active.component_configurations[..active.salient_components].to_vec();
    shape.ambient_components = active.ambient_indices.len() as u8;
    shape.core_channels = shape.salient_components + shape.ambient_components;
    shape.ambient_selection = active.ambient_indices.clone();
    shape.explicit_ambient_selection = active.explicit_ambient_selection;
    shape.path = if shape.salient_components == 0 {
        hoa::HoaPath::Ambient
    } else if shape.ambient_components == 0 {
        hoa::HoaPath::Salient
    } else {
        hoa::HoaPath::Mixed
    };
    shape.static_ambient = true;
    if shape.ambient_components < 4 {
        shape.ambient_transform = AmbientTransform::Disabled;
    }
    state.frame_configuration = Some(active);
    if cookie.salient_components > 0 && state.salient.is_none() {
        let maximum = cookie
            .salient_configurations
            .iter()
            .map(|c| c.subband_count)
            .max()
            .unwrap();
        let count = usize::from(cookie.salient_components);
        state.salient = Some(Box::new(hoa::salient_state_new(
            &vec![usize::from(cookie.recovery_slots); count],
            &vec![maximum; count],
        )));
    }
    Ok(shape)
}

/// Parse HOA spatial descriptors, dynamic mapping, core alignment, and packet
/// tail into a compact [`HoaRenderPlan`]. Does not mutate caller state.
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_hoa_spatial_and_tail(
    packet: &[u8],
    spatial_start_bit: usize,
    frame_type: u64,
    common_window: u8,
    context: &ChannelFrameContext,
    cookie_hoa: &hoa::HoaConfiguration,
    hoa_state: &HoaState,
    drc_state: &DrcState,
    precomputed_sha256: Option<&str>,
    absent_elements: u64,
    cpe_absent: bool,
    any_tns: bool,
) -> core::result::Result<HoaRenderPlan, ParseError> {
    let mut bits = FastBitReader::new(packet);
    bits.skip(spatial_start_bit)?;

    let mut next_hoa = hoa_state.clone();
    let effective =
        parse_effective_configuration(&mut bits, &mut next_hoa, cookie_hoa, frame_type)?;
    let shape = &effective;

    // 1. Static ambient transform selector
    let ambient_transform_index = if shape.static_ambient {
        let index = match shape.ambient_transform {
            AmbientTransform::Disabled => 3u8,
            AmbientTransform::Fixed { index } => index,
            AmbientTransform::PerFrame => bits.read(2)? as u8,
        };
        if (shape.ambient_components < 4 && index != 3) || index > 3 {
            return Err(ParseError::new(
                bits.position(),
                "hoa-ambient-numeric",
                "invalid ambient transform input",
            ));
        }
        next_hoa.last_ambient_transform = Some(index);
        index
    } else {
        3u8
    };

    // 2. Global spatial coding mode
    let single = bits.read_bit()?;
    let global_mode = if single {
        let pos = bits.position();
        let mode = bits.read(3)? as u8;
        if mode >= 6 {
            return Err(ParseError::new(
                pos,
                "hoa-coding-mode",
                "global spatial coding mode must be 0..5",
            ));
        }
        next_hoa.last_global_coding_mode = mode;
        Some(mode)
    } else {
        None
    };

    // 3. Salient descriptors (Float64 history updates, Float32 weights for SIMD recovery)
    let salient_components = usize::from(shape.salient_components);
    let ambient_components = usize::from(shape.ambient_components);
    let mut salient_subband_counts = Vec::with_capacity(salient_components);
    let mut salient_offsets = Vec::with_capacity(salient_components);
    let mut salient_band_ranges = Vec::new();
    let mut salient_weights = Vec::new();

    if salient_components != 0 {
        let dimensions = shape.salient_dimensions();
        for c in &shape.salient_configurations {
            salient_subband_counts.push(c.subband_count);
        }
        let total_desc: usize = salient_subband_counts.iter().sum();
        let total_weights: usize = salient_subband_counts
            .iter()
            .zip(&dimensions)
            .map(|(&b, &d)| b * d)
            .sum();
        salient_band_ranges.reserve(total_desc);
        salient_weights.reserve(total_weights);

        let salient_state = next_hoa.salient.get_or_insert_with(|| {
            Box::new(hoa::salient_state_new(&dimensions, &salient_subband_counts))
        });
        let history_all = hoa::salient_history_mut(salient_state);
        let precision = shape.quantization_bits;
        let denom = f64::from(1u16 << (precision - 1));
        let omitted_for_replace: &[u8] = if shape.path == hoa::HoaPath::Mixed
            && shape.ambient_combination != AmbientCombination::Add
        {
            shape.ambient_indices()
        } else {
            &[]
        };

        let mut offset = 0usize;
        let mut v_buf = [0.0f64; 128];
        let mut mat_in = [0.0f64; 128];
        for (sc, &band_count) in salient_subband_counts.iter().enumerate() {
            salient_offsets.push(offset);
            offset += band_count;
            let coeffs = dimensions[sc];
            let constants = salient_constants(coeffs, precision);

            for (band, history) in history_all[sc][..band_count].iter_mut().enumerate() {
                let start = bits.position();
                let mode = match global_mode {
                    Some(m) => m,
                    None => bits.read(3)? as u8,
                };
                if mode > 5 {
                    return Err(ParseError::new(
                        start,
                        "hoa-coding-mode",
                        "spatial descriptor mode must be 0..5",
                    ));
                }
                if !shape.full_order && mode >= 4 {
                    return Err(ParseError::new(
                        start,
                        "hoa-coding-mode",
                        "matrix and directional descriptions require full_order=true in the bound format",
                    ));
                }
                let omitted = if mode < 4 { omitted_for_replace } else { &[] };
                let v = &mut v_buf[..coeffs];
                if mode == 5 {
                    let az = bits.read(9)? as u16;
                    let el = bits.read(8)? as u8;
                    let dir = direction(az, el, coeffs);
                    v.copy_from_slice(&dir);
                    let explicit = if shape.controls.flag_e { 4 } else { 0 };
                    let trie = &constants.tries[1][0];
                    for slot in v.iter_mut().take(explicit) {
                        let q = trie.read_fast(&mut bits)? as u16;
                        *slot = f64::from(q) / denom - 1.0;
                    }
                } else {
                    v.fill(0.0);
                    match mode {
                        0 => {
                            for (i, dst) in v.iter_mut().enumerate() {
                                if omitted.contains(&(i as u8)) {
                                    continue;
                                }
                                let q = bits.read(usize::from(precision))? as u16;
                                *dst = f64::from(q) / denom - 1.0;
                            }
                        }
                        1..=4 => {
                            let mode_idx = usize::from(mode);
                            let m = &constants.format.modes[mode_idx];
                            let cluster = if mode == 4 {
                                Some(bits.read(2)? as usize)
                            } else {
                                None
                            };
                            for (book, group) in m.groups.iter().enumerate() {
                                if cluster.is_some_and(|c| c != book) {
                                    continue;
                                }
                                let trie = &constants.tries[mode_idx][book];
                                for &i in *group {
                                    if i >= coeffs || omitted.contains(&(i as u8)) {
                                        continue;
                                    }
                                    let q = trie.read_fast(&mut bits)? as u16;
                                    let mag = f64::from(q) / denom;
                                    v[i] = if mode == 3 {
                                        let pos_sign = bits.read_bit()?;
                                        let delta = if pos_sign { mag } else { -mag };
                                        history[i] + delta
                                    } else {
                                        mag - 1.0
                                    };
                                }
                            }
                            if let Some(c) = cluster {
                                let matrix = &m.matrices_f32[c];
                                mat_in[..coeffs].copy_from_slice(v);
                                for (k, result) in v.iter_mut().enumerate() {
                                    let mut acc = 0.0f64;
                                    for (j, &inp) in mat_in[..coeffs].iter().enumerate() {
                                        acc +=
                                            inp * f64::from(f32::from_bits(matrix[j * coeffs + k]));
                                    }
                                    *result = acc;
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }

                let w_start = salient_weights.len();
                for (k, x) in v.iter_mut().enumerate() {
                    if !x.is_finite() {
                        return Err(ParseError::new(
                            bits.position(),
                            "hoa-numeric",
                            format!(
                                "nonfinite descriptor at component {sc}, subband {band}, coefficient {k}"
                            ),
                        ));
                    }
                    if *x == 0.0 {
                        *x = 0.0;
                    }
                    salient_weights.push(*x as f32);
                }
                salient_band_ranges.push((w_start, salient_weights.len()));
                history.fill(0.0);
                history[..coeffs].copy_from_slice(v);
            }
        }
        let sha_owned;
        let sha = match precomputed_sha256 {
            Some(s) => s,
            None => {
                sha_owned = crate::model::sha256(packet);
                &sha_owned
            }
        };
        hoa::salient_finish_active(salient_state, &shape.salient_configurations, sha);
    } else if shape.controls.flag_b
        && let Some(salient_state) = next_hoa.salient.as_mut()
    {
        let sha_owned;
        let sha = match precomputed_sha256 {
            Some(s) => s,
            None => {
                sha_owned = crate::model::sha256(packet);
                &sha_owned
            }
        };
        hoa::salient_finish_active(salient_state, &shape.salient_configurations, sha);
    }

    // 4. Static remapping validation (carrier permutation)
    let core_to_transport = if let Some(mapping) = shape.static_remapping.as_ref() {
        let count = mapping.core_to_transport.len();
        if count > usize::from(shape.transport_channels) {
            return Err(ParseError::new(
                bits.position(),
                "hoa-remapping",
                "remapping exceeds available carriers",
            ));
        }
        let mut seen = vec![false; count];
        for &carrier in &mapping.core_to_transport {
            let c = usize::from(carrier);
            if c >= count || core::mem::replace(&mut seen[c], true) {
                return Err(ParseError::new(
                    bits.position(),
                    "hoa-remapping",
                    "invalid effective carrier permutation",
                ));
            }
        }
        Some(mapping.core_to_transport.clone())
    } else {
        None
    };

    // 5. Dynamic selection mapping bits
    let recovery_slots = usize::from(shape.recovery_slots);
    let output_channels = usize::from(shape.channels);
    let dynamic_subbands = usize::from(shape.dynamic_subbands.unwrap_or(0));
    let dynamic_mapping = if let Some(method) = shape.dynamic_method {
        if !(1..=8).contains(&dynamic_subbands)
            || method > 2
            || !(1..=121).contains(&recovery_slots)
            || !(1..=121).contains(&output_channels)
        {
            return Err(ParseError::new(
                bits.position(),
                "hoa-dynamic-input",
                "requires finite restored slots matching the actual domain and a supported subdivision",
            ));
        }
        let active = recovery_slots < output_channels;
        if active {
            let listed = bits.read_bit()?;
            let width = bit_width(output_channels);
            let mut saved = vec![vec![0u8; recovery_slots]; 8];
            for (band, targets) in saved.iter_mut().enumerate() {
                let begin = bits.position();
                if listed {
                    let mut seen = vec![false; output_channels];
                    for target in targets.iter_mut() {
                        let pos = bits.position();
                        let value = bits.read(width)? as usize;
                        if value >= output_channels {
                            return Err(ParseError::new(
                                pos,
                                "hoa-dynamic-selection",
                                format!(
                                    "target ACN {value} exceeds output dimension {output_channels}"
                                ),
                            ));
                        }
                        if seen[value] {
                            return Err(ParseError::new(
                                pos,
                                "hoa-dynamic-selection",
                                format!("duplicate target ACN {value} in band {band}"),
                            ));
                        }
                        seen[value] = true;
                        *target = value as u8;
                    }
                } else {
                    let mut selected = Vec::with_capacity(recovery_slots);
                    for acn in 0..output_channels {
                        if bits.read_bit()? {
                            selected.push(acn as u8);
                        }
                    }
                    if selected.len() != recovery_slots {
                        return Err(ParseError::new(
                            begin,
                            "hoa-dynamic-selection",
                            format!(
                                "band {band} selects {} coefficients; expected {recovery_slots}",
                                selected.len()
                            ),
                        ));
                    }
                    *targets = selected;
                }
            }
            next_hoa.last_dynamic_mapping = Some(saved.clone());
            Some(saved)
        } else {
            next_hoa.last_dynamic_mapping = None;
            None
        }
    } else {
        None
    };

    // 6. Core byte alignment
    let padding = (8 - bits.position() % 8) % 8;
    if padding != 0 && bits.read(padding)? != 0 {
        return Err(ParseError::new(
            bits.position(),
            "core-alignment",
            "nonzero core alignment is unsupported",
        ));
    }
    let core_end_bit = bits.position();

    // 7. Tail (DRC / scene graph / auxiliary / trimming / alignment / EOF)
    let mut drc_payload_frames = 0u64;
    let mut drc_missing_history_frames = 0u64;
    let next_drc = if context.has_complex_tail() {
        let mut drc = drc_state.clone();
        let (drc_payload, drc_missing) = crate::frame::channels::parse_discrete_tail_fast(
            context,
            packet,
            core_end_bit,
            &mut drc,
        )?;
        drc_payload_frames = u64::from(drc_payload);
        drc_missing_history_frames = u64::from(drc_missing);
        Some(drc)
    } else {
        parse_simple_tail(&mut bits)?;
        None
    };

    let (source_layout_extended, source_layout_param, source_layout_ch, source_layout_tag) =
        shape.source_layout_spec();
    let uses_hoa_render_branch = shape.static_remapping.is_some()
        || source_layout_extended
        || shape.dynamic_method.is_some()
        || salient_components != 0
        || shape.static_ambient;

    let frame_info = FrameInfo {
        cpe_absent: if uses_hoa_render_branch {
            false
        } else {
            cpe_absent
        },
        absent_elements,
        drc_payload_frames,
        drc_missing_history_frames,
        ..FrameInfo::default()
    };

    Ok(HoaRenderPlan {
        common_window,
        recovery_slots,
        output_channels,
        ambient_components,
        salient_components,
        static_ambient: shape.static_ambient,
        ambient_indices: shape.ambient_indices().to_vec(),
        ambient_transform_index,
        ambient_combination: shape.ambient_combination,
        flag_a: shape.controls.flag_a,
        flag_f: shape.controls.flag_f,
        salient_partition_method: shape.salient_partition_method,
        salient_subband_counts,
        salient_weights,
        salient_band_ranges,
        salient_offsets,
        core_to_transport,
        source_layout_extended,
        source_layout_param,
        source_layout_channels: usize::from(source_layout_ch),
        source_layout_tag,
        dynamic_method: shape.dynamic_method,
        dynamic_subbands,
        dynamic_mapping,
        any_tns,
        frame_info,
        next_hoa: Arc::new(next_hoa),
        next_drc: next_drc.map(Arc::new),
    })
}

#[inline]
fn logical_carrier<'a>(
    carriers: &'a [[f32; 1024]],
    map: Option<&[u8]>,
    slot: usize,
) -> &'a [f32; 1024] {
    let physical = map
        .and_then(|m| m.get(slot).copied())
        .map_or(slot, usize::from);
    &carriers[physical]
}

/// Apply 4x4 ambient FOA transform into `dst` (overwrite or add).
fn apply_ambient_4x4(
    carriers: &[[f32; 1024]],
    map: Option<&[u8]>,
    index: u8,
    row: usize,
    dst: &mut [f32; 1024],
    additive: bool,
) {
    let mat = &tables::HOA_AMBIENT_MATRICES[usize::from(index)];
    let m0 = f64::from_bits(mat[row * 4]) as f32;
    let m1 = f64::from_bits(mat[row * 4 + 1]) as f32;
    let m2 = f64::from_bits(mat[row * 4 + 2]) as f32;
    let m3 = f64::from_bits(mat[row * 4 + 3]) as f32;
    let s0 = logical_carrier(carriers, map, 0);
    let s1 = logical_carrier(carriers, map, 1);
    let s2 = logical_carrier(carriers, map, 2);
    let s3 = logical_carrier(carriers, map, 3);
    if additive {
        for i in 0..1024 {
            dst[i] += m0 * s0[i] + m1 * s1[i] + m2 * s2[i] + m3 * s3[i];
        }
    } else {
        for i in 0..1024 {
            dst[i] = m0 * s0[i] + m1 * s1[i] + m2 * s2[i] + m3 * s3[i];
        }
    }
}

/// Reconstruct all final output HOA spectra; returns `Ok(true)` if the result
/// was written to `output`, or `Ok(false)` if it stays zero-copy in `recovery`.
pub(super) fn reconstruct_hoa_spectra(
    carriers: &[[f32; 1024]],
    plan: &HoaRenderPlan,
    recovery: &mut [[f32; 1024]],
    source_tmp: &mut [[f32; 1024]],
    output: &mut [[f32; 1024]],
) -> Result<bool> {
    let map = plan.core_to_transport.as_deref();
    let slots = plan.recovery_slots;
    let short = plan.common_window == 2;
    let additive = plan.ambient_combination == AmbientCombination::Add
        && plan.salient_components != 0
        && plan.ambient_components != 0;

    // Step A: Spatial recovery into `recovery[0..slots]`
    if plan.salient_components == 0 {
        for (slot, dst) in recovery.iter_mut().take(slots).enumerate() {
            if !plan.static_ambient && slot < plan.ambient_components {
                dst.copy_from_slice(logical_carrier(carriers, map, slot));
            } else {
                let init = if plan.flag_a {
                    0.0f32
                } else {
                    hoa_controls::mean(slot) as f32
                };
                dst.fill(init);
            }
        }
        if plan.static_ambient {
            for (row, &acn) in plan.ambient_indices.iter().enumerate() {
                let dst = &mut recovery[usize::from(acn)];
                if row < 4 && plan.ambient_transform_index != 3 {
                    apply_ambient_4x4(carriers, map, plan.ambient_transform_index, row, dst, false);
                } else {
                    dst.copy_from_slice(logical_carrier(carriers, map, row));
                }
            }
        }
    } else {
        // Build mask of slots replaced by ambient in Replace mixed mode.
        let mut replaced = [false; 128];
        if !additive && plan.ambient_components != 0 {
            for &acn in &plan.ambient_indices {
                replaced[usize::from(acn)] = true;
            }
        }

        // Initialize non-replaced recovery slots.
        for (k, dst) in recovery.iter_mut().take(slots).enumerate() {
            if replaced[k] {
                continue;
            }
            let init = if plan.flag_a {
                0.0f32
            } else {
                hoa_controls::mean(k) as f32
            };
            dst.fill(init);
        }

        // Subband-blocked SIMD multiply-add for every salient component.
        for sc in 0..plan.salient_components {
            let src = logical_carrier(carriers, map, plan.ambient_components + sc);
            let band_count = plan.salient_subband_counts[sc];
            let offset = plan.salient_offsets[sc];

            if !short {
                let ends = if plan.flag_f {
                    hoa_salient_subbands::boundaries(
                        band_count,
                        plan.salient_partition_method,
                        false,
                    )
                } else {
                    hoa_controls::boundaries(band_count, usize::from(plan.salient_partition_method))
                };
                let mut start = 0usize;
                for (band, &end) in ends.iter().enumerate() {
                    let (ws, we) = plan.salient_band_ranges[offset + band];
                    let weights = &plan.salient_weights[ws..we];
                    let src_band = &src[start..end];
                    for (k, &w) in weights.iter().enumerate() {
                        if k >= slots || replaced[k] || w == 0.0 {
                            continue;
                        }
                        let dst_band = &mut recovery[k][start..end];
                        for (d, &s) in dst_band.iter_mut().zip(src_band.iter()) {
                            *d += w * s;
                        }
                    }
                    start = end;
                }
            } else if plan.flag_f {
                // Rounded short windows: 8 contiguous windows of 128 lines each.
                let ends = hoa_salient_subbands::boundaries(
                    band_count,
                    plan.salient_partition_method,
                    true,
                );
                for w_idx in 0..8 {
                    let w_base = w_idx * 128;
                    let mut start = 0usize;
                    for (band, &end) in ends.iter().enumerate() {
                        let (ws, we) = plan.salient_band_ranges[offset + band];
                        let weights = &plan.salient_weights[ws..we];
                        let src_band = &src[w_base + start..w_base + end];
                        for (k, &w) in weights.iter().enumerate() {
                            if k >= slots || replaced[k] || w == 0.0 {
                                continue;
                            }
                            let dst_band = &mut recovery[k][w_base + start..w_base + end];
                            for (d, &s) in dst_band.iter_mut().zip(src_band.iter()) {
                                *d += w * s;
                            }
                        }
                        start = end;
                    }
                }
            } else {
                // Unrounded short windows: frequency coordinate = (line % 128) * 8 + line / 128.
                let ends = hoa_controls::boundaries(
                    band_count,
                    usize::from(plan.salient_partition_method),
                );
                for line in 0..1024 {
                    let freq = (line & 127) * 8 + (line >> 7);
                    let band = ends
                        .iter()
                        .position(|&end| freq < end)
                        .expect("covered component frequency");
                    let s = src[line];
                    if s == 0.0 {
                        continue;
                    }
                    let (ws, we) = plan.salient_band_ranges[offset + band];
                    let weights = &plan.salient_weights[ws..we];
                    for (k, &w) in weights.iter().enumerate() {
                        if k >= slots || replaced[k] || w == 0.0 {
                            continue;
                        }
                        recovery[k][line] += w * s;
                    }
                }
            }
        }

        // Apply ambient contributions (replace or add).
        if plan.ambient_components != 0 {
            for (row, &acn) in plan.ambient_indices.iter().enumerate() {
                let dst = &mut recovery[usize::from(acn)];
                if row < 4 && plan.ambient_transform_index != 3 {
                    apply_ambient_4x4(
                        carriers,
                        map,
                        plan.ambient_transform_index,
                        row,
                        dst,
                        additive,
                    );
                } else {
                    let src = logical_carrier(carriers, map, row);
                    if additive {
                        for (d, &s) in dst.iter_mut().zip(src.iter()) {
                            *d += s;
                        }
                    } else {
                        dst.copy_from_slice(src);
                    }
                }
            }
        }
    }

    // Validate finiteness of recovery domain before optional source_layout / dynamic selection.
    for slot in recovery.iter_mut().take(slots) {
        if !slot.iter().all(|v| v.is_finite()) {
            return Err(DecodeError::new(
                "Fast HOA decoder",
                "nonfinite restored HOA spectrum",
            ));
        }
        for v in slot.iter_mut() {
            if *v == 0.0 {
                *v = 0.0;
            }
        }
    }

    // Step B: Source-layout conversion when extended.
    let active_slots = if plan.source_layout_extended {
        let m = slots;
        let n = plan.source_layout_channels;
        let count = m.max(n);
        for buf in source_tmp.iter_mut().take(count) {
            buf.fill(0.0);
        }
        let entry = tables::HOA_SOURCE_LAYOUTS
            .iter()
            .find(|e| e.tag == plan.source_layout_tag);
        if plan.source_layout_param == 0 {
            let entry = entry.ok_or_else(|| {
                DecodeError::new("Fast HOA decoder", "missing HOA source-layout matrix")
            })?;
            let matrix = entry.matrix;
            let mut row = 0usize;
            for (ch, dst) in source_tmp.iter_mut().take(n).enumerate() {
                if entry.lfe_indices.contains(&ch) {
                    continue;
                }
                for (col, src) in recovery.iter().take(m).enumerate() {
                    let w = f32::from_bits(matrix[row * m + col]);
                    if w == 0.0 {
                        continue;
                    }
                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                        *d += w * s;
                    }
                }
                if !dst.iter().all(|v| v.is_finite()) {
                    return Err(DecodeError::new(
                        "Fast HOA decoder",
                        "nonfinite source-layout recovery",
                    ));
                }
                for v in dst.iter_mut() {
                    if *v == 0.0 {
                        *v = 0.0;
                    }
                }
                row += 1;
            }
        } else {
            for (i, src) in recovery.iter().take(m).enumerate() {
                let omitted = plan.source_layout_param == 1
                    && entry.is_some_and(|e| i >= n || e.lfe_indices.contains(&i));
                if !omitted {
                    source_tmp[i].copy_from_slice(src);
                }
            }
        }
        let target_len = if plan.dynamic_method.is_some() {
            slots
        } else {
            plan.output_channels
        };
        for i in 0..target_len {
            recovery[i].copy_from_slice(&source_tmp[i]);
        }
        target_len
    } else {
        slots
    };

    // Step C: Dynamic selection mapping. Returns `true` when output lives in
    // `output`, or `false` when it stays zero-copy in `recovery[0..output_channels]`.
    if let Some(saved) = &plan.dynamic_mapping {
        let method = usize::from(plan.dynamic_method.expect("dynamic method"));
        let count = plan.dynamic_subbands;
        for ch in output.iter_mut().take(plan.output_channels) {
            ch.fill(0.0);
        }
        if !short {
            let ends = if plan.flag_f {
                hoa_dynamic::boundaries(count, method, false)
            } else {
                hoa_controls::boundaries(count, method)
            };
            let mut start = 0usize;
            for (band, &end) in ends.iter().enumerate() {
                let targets = &saved[band];
                for (slot, &target) in targets.iter().enumerate().take(active_slots) {
                    output[usize::from(target)][start..end]
                        .copy_from_slice(&recovery[slot][start..end]);
                }
                start = end;
            }
        } else if plan.flag_f {
            let ends = hoa_dynamic::boundaries(count, method, true);
            for w_idx in 0..8 {
                let w_base = w_idx * 128;
                let mut start = 0usize;
                for (band, &end) in ends.iter().enumerate() {
                    let targets = &saved[band];
                    for (slot, &target) in targets.iter().enumerate().take(active_slots) {
                        output[usize::from(target)][w_base + start..w_base + end]
                            .copy_from_slice(&recovery[slot][w_base + start..w_base + end]);
                    }
                    start = end;
                }
            }
        } else {
            let ends = hoa_controls::boundaries(count, method);
            for line in 0..1024 {
                let pos = (line & 127) * 8 + (line >> 7);
                let band = ends
                    .iter()
                    .position(|&end| pos < end)
                    .expect("complete frequency coverage");
                let targets = &saved[band];
                for (slot, &target) in targets.iter().enumerate().take(active_slots) {
                    output[usize::from(target)][line] = recovery[slot][line];
                }
            }
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

#[inline]
fn needs_f64_synthesis(spectrum: &[f32; 1024], any_tns: bool) -> bool {
    any_tns
        && spectrum
            .iter()
            .any(|v| v.abs() > TNS_F64_SYNTHESIS_THRESHOLD)
}

#[inline]
fn is_all_zero(spectrum: &[f32; 1024]) -> bool {
    spectrum.iter().all(|&v| v == 0.0)
}

/// Synthesize reconstructed HOA output spectra directly into `planar` and update
/// `overlaps` (single-threaded path).
pub(super) fn synthesize_hoa_overlap_add(
    output: &mut [[f32; 1024]],
    common_window: u8,
    any_tns: bool,
    overlaps: &mut [[f32; 1024]],
    planar: &mut [[f32; 1024]],
) -> Result<()> {
    for ch in 0..overlaps.len() {
        if is_all_zero(&output[ch]) {
            planar[ch].copy_from_slice(&overlaps[ch]);
            overlaps[ch].fill(0.0);
        } else if needs_f64_synthesis(&output[ch], any_tns) {
            super::FastDecoder::filtered_halves(&mut output[ch], common_window, &mut planar[ch])?;
            for (dst, prev) in planar[ch].iter_mut().zip(overlaps[ch].iter()) {
                *dst += *prev;
            }
            overlaps[ch].copy_from_slice(&output[ch]);
        } else {
            imdct::synthesize_overlap_add(
                &output[ch],
                common_window,
                &mut overlaps[ch],
                &mut planar[ch],
            );
        }
    }
    Ok(())
}

/// Synthesize reconstructed HOA output spectra into packed windowed halves
/// `[ch0_first(1024), ch0_second(1024), ...]` (Stage 3 parallel worker path).
pub(super) fn synthesize_hoa_windowed(
    output: &mut [[f32; 1024]],
    common_window: u8,
    any_tns: bool,
    windowed: &mut Vec<f32>,
) -> Result<()> {
    let channels = output.len();
    windowed.resize(channels * 2048, 0.0);
    for (ch, spec) in output.iter_mut().enumerate() {
        let base = ch * 2048;
        let (first_slice, second_slice) = windowed[base..base + 2048].split_at_mut(1024);
        let first: &mut [f32; 1024] = first_slice.try_into().expect("1024 samples");
        let second: &mut [f32; 1024] = second_slice.try_into().expect("1024 samples");
        if is_all_zero(spec) {
            first.fill(0.0);
            second.fill(0.0);
        } else if needs_f64_synthesis(spec, any_tns) {
            super::FastDecoder::filtered_halves(spec, common_window, first)?;
            second.copy_from_slice(spec);
        } else {
            imdct::synthesize_windowed(spec, common_window, first, second);
        }
    }
    Ok(())
}

/// Stage 1 worker function: decode HOA carriers independently of cross-packet state.
pub(super) fn worker_prepare_hoa_carriers(
    context: &ChannelFrameContext,
    stream: &Arc<()>,
    packet: Vec<u8>,
    mut carriers: Vec<[f32; 1024]>,
    present: &mut [bool],
) -> PreparedHoaCarriers {
    let transport_channels = usize::from(
        context
            .hoa
            .as_ref()
            .expect("HOA configuration")
            .transport_channels,
    );
    if packet.is_empty() || packet.len() > MAX_PACKET_BUFFER {
        return PreparedHoaCarriers {
            stream: Arc::clone(stream),
            body: HoaCarriersBody::Sequential(packet),
        };
    }
    let mut bits = FastBitReader::new(&packet);
    let Ok((frame_type, preroll)) = parse_asp_header_with_type(&mut bits, context) else {
        return PreparedHoaCarriers {
            stream: Arc::clone(stream),
            body: HoaCarriersBody::Sequential(packet),
        };
    };
    if preroll.is_some() {
        return PreparedHoaCarriers {
            stream: Arc::clone(stream),
            body: HoaCarriersBody::Sequential(packet),
        };
    }
    if carriers.len() != transport_channels {
        carriers.resize(transport_channels, [0.0f32; 1024]);
    }
    let Ok(outcome) = parse_hoa_carriers(&mut bits, context, &mut carriers, present) else {
        return PreparedHoaCarriers {
            stream: Arc::clone(stream),
            body: HoaCarriersBody::Sequential(packet),
        };
    };
    let needs_sha = context
        .hoa
        .as_ref()
        .is_some_and(|h| h.salient_components != 0 || h.controls.flag_b);
    let packet_sha256 = needs_sha.then(|| crate::model::sha256(&packet));
    PreparedHoaCarriers {
        stream: Arc::clone(stream),
        body: HoaCarriersBody::Ready {
            packet,
            packet_sha256,
            frame_type,
            common_window: outcome.common_window,
            carriers,
            absent_elements: outcome.absent_elements,
            cpe_absent: outcome.cpe_absent,
            any_tns: outcome.any_tns,
            spatial_start_bit: outcome.spatial_start_bit,
        },
    }
}

/// Decode one single-frame HOA slice (no nested preroll) into `overlaps` and `ws.planar`.
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_hoa_single(
    packet: &[u8],
    start_bit: usize,
    frame_type: u64,
    context: &ChannelFrameContext,
    hoa_state: &HoaState,
    drc_state: &DrcState,
    ws: &mut FastHoaWorkspace,
    overlaps: &mut [[f32; 1024]],
    stage: &'static str,
    bit_offset_base: usize,
) -> Result<(FrameInfo, HoaState, Option<DrcState>)> {
    let map_err = |mut e: ParseError| {
        e.bit_offset += bit_offset_base;
        map_parse_err(stage, e)
    };
    let cookie_hoa = context.hoa.as_ref().expect("HOA configuration");
    let mut bits = FastBitReader::new(packet);
    bits.skip(start_bit).map_err(map_err)?;
    let carrier = parse_hoa_carriers(&mut bits, context, &mut ws.carriers, &mut ws.present)
        .map_err(map_err)?;
    let plan = parse_hoa_spatial_and_tail(
        packet,
        carrier.spatial_start_bit,
        frame_type,
        carrier.common_window,
        context,
        cookie_hoa,
        hoa_state,
        drc_state,
        None,
        carrier.absent_elements,
        carrier.cpe_absent,
        carrier.any_tns,
    )
    .map_err(map_err)?;
    let use_output = reconstruct_hoa_spectra(
        &ws.carriers,
        &plan,
        &mut ws.recovery,
        &mut ws.source_tmp,
        &mut ws.output,
    )?;
    let spectra = if use_output {
        &mut ws.output[..plan.output_channels]
    } else {
        &mut ws.recovery[..plan.output_channels]
    };
    synthesize_hoa_overlap_add(
        spectra,
        plan.common_window,
        plan.any_tns,
        overlaps,
        &mut ws.planar,
    )?;
    Ok((
        plan.frame_info,
        Arc::unwrap_or_clone(plan.next_hoa),
        plan.next_drc.map(Arc::unwrap_or_clone),
    ))
}
