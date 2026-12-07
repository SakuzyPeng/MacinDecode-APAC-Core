use crate::{
    error::{Error, Result},
    model::*,
    output::pcm_bytes,
};
use crate::{implementation, input::Input, packets::ReplayRange};
pub use apac_container::PcmFormat;
use apac_container::{Access, PacketSource, PcmSpec, Reader};
use apac_core::{Decoder, Precision};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Instant};

#[path = "decode_output.rs"]
mod destination;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum SqAccessMode {
    #[default]
    Sequential,
    Fast,
}

#[derive(Debug, Clone, Copy)]
pub struct SqDecodeOptions {
    /// Absolute valid-audio coordinate; omitted starts at the input target window.
    pub start_frame: Option<u64>,
    /// Omitted exports the remaining target window (whole valid audio for CAF/MP4). Zero is rejected.
    pub frames: Option<u64>,
    /// Numerical precision mode (`Precision::Frozen` by default).
    pub precision: Precision,
    /// Worker threads for `Precision::Fast` (`1` = calling thread, `0` = auto).
    pub threads: usize,
}
impl Default for SqDecodeOptions {
    fn default() -> Self {
        Self {
            start_frame: None,
            frames: None,
            precision: Precision::Frozen,
            threads: 1,
        }
    }
}

/// Parse a named expected CAF input layout. HOA names default to ACN/SN3D;
/// the `-n3d` suffix requests ACN/N3D. This never modifies an APAC cookie.
pub fn parse_input_layout(value: &str) -> Result<ChannelLayout> {
    let value = value.to_ascii_lowercase();
    let channels = match value.as_str() {
        "mono" => Some(1),
        "stereo" => Some(2),
        "5.1" | "surround51" => Some(6),
        "7.1" | "surround71" => Some(8),
        "7.1.4" | "surround714" => Some(12),
        "9.1.6" | "surround916" => Some(16),
        "22.2" | "surround222" => Some(24),
        _ => None,
    };
    if let Some(channels) = channels {
        return Ok(ChannelLayout::discrete(channels).expect("named discrete layout"));
    }
    let (name, family) = value
        .strip_suffix("-n3d")
        .map_or((value.as_str(), 190), |name| (name, 191));
    if let Some(order) = name
        .strip_prefix("hoa")
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|&n| n <= 3)
    {
        let channels = (order + 1).pow(2);
        return Ok(ChannelLayout::tagged(
            (family << 16) | channels,
            channels,
            None,
        ));
    }
    Err(Error::new(
        "input layout",
        "choose mono, stereo, 5.1, 7.1, 7.1.4, 9.1.6, 22.2 or hoa0..hoa3 (optional -n3d suffix)",
    ))
}

fn drc_metadata_sha256(drc: &apac_core::inspect::DrcState) -> String {
    let mut value = json!({"channels":drc.channels,"configuration":drc.configuration,"previous_nodes":drc.previous_nodes});
    if !drc.previous_sequences.is_empty() {
        value["previous_sequences"] = json!(drc.previous_sequences);
    }
    if drc.shared_syntax_used {
        value["shared_drc_syntax_profile"] = json!(crate::identity::HOA_SHARED_DRC_PROFILE);
    }
    if let Some(graph) = &drc.scene_graph {
        value["scene_graph"] = json!(graph);
    }
    sha256(&serde_json::to_vec(&value).expect("finite metadata"))
}

/// `metadata_after_processing_sha256`: the SHA-256 of the committed DRC, scene
/// graph and composite/HOA state as a key-sorted JSON object.
pub(crate) fn metadata_sha256(decoder: &Decoder) -> String {
    let state = decoder.metadata_state();
    let drc = state.drc;
    let mut value = json!({"channels":drc.channels,"configuration":drc.configuration,"previous_nodes":drc.previous_nodes});
    if !drc.previous_sequences.is_empty() {
        value["previous_sequences"] = json!(drc.previous_sequences);
    }
    if drc.shared_syntax_used {
        value["shared_drc_syntax_profile"] = json!(crate::identity::HOA_SHARED_DRC_PROFILE);
    }
    if let Some(graph) = &drc.scene_graph {
        value["scene_graph"] = json!(graph);
    }
    if let Some(components) = state.components {
        value["components"] = json!(components);
    } else if let Some(hoa) = state.hoa {
        value["hoa"] = json!(hoa);
    }
    sha256(&serde_json::to_vec(&value).expect("finite metadata"))
}
pub fn decode_sq(input: &Path, destination: &Path, limit: u64) -> Result<Value> {
    decode_sq_with_options(input, destination, SqDecodeOptions::default(), limit)
}

pub fn decode_sq_with_options(
    input: &Path,
    destination: &Path,
    options: SqDecodeOptions,
    limit: u64,
) -> Result<Value> {
    decode_with_access(input, destination, options, None, limit, None, None)
}

/// Explicit container access policy. Existing entry points retain sequential access.
pub fn decode_sq_with_access(
    input: &Path,
    destination: &Path,
    options: SqDecodeOptions,
    access: SqAccessMode,
    limit: u64,
) -> Result<Value> {
    decode_with_access(input, destination, options, Some(access), limit, None, None)
}

/// Stream Float32 PCM to a new WAV/RF64/CAF file and return its JSON report.
/// `limit=None` has no total-size quota. The destination is committed without
/// replacing existing files only after decoding and full input verification.
pub fn decode_sq_to_file(
    input: &Path,
    destination: &Path,
    options: SqDecodeOptions,
    access: Option<SqAccessMode>,
    format: PcmFormat,
    limit: Option<u64>,
) -> Result<Value> {
    decode_with_access(
        input,
        destination,
        options,
        access,
        limit.unwrap_or(u64::MAX),
        Some(format),
        None,
    )
}

/// Decode with an explicit correction of a CAF container's layout metadata.
/// The expected layout must match the APAC cookie. `format=None` writes a
/// research directory (default limit 128 MiB); otherwise it writes a PCM file
/// (default unlimited). An explicit limit is always in bytes.
pub fn decode_sq_with_input_layout(
    input: &Path,
    destination: &Path,
    options: SqDecodeOptions,
    access: Option<SqAccessMode>,
    format: Option<PcmFormat>,
    layout: &ChannelLayout,
    limit: Option<u64>,
) -> Result<Value> {
    decode_with_access(
        input,
        destination,
        options,
        access,
        limit.unwrap_or(if format.is_some() {
            u64::MAX
        } else {
            128 * 1024 * 1024
        }),
        format,
        Some(layout),
    )
}

fn decode_with_access(
    input: &Path,
    destination: &Path,
    options: SqDecodeOptions,
    access: Option<SqAccessMode>,
    limit: u64,
    format: Option<PcmFormat>,
    input_layout: Option<&ChannelLayout>,
) -> Result<Value> {
    let total_timer = Instant::now();
    let fast = access == Some(SqAccessMode::Fast);
    if fast && input.is_dir() {
        return Err(Error::new(
            "SQ access",
            "fast access requires a CAF/MP4 file",
        ));
    }
    let bundle = if input_layout.is_some() {
        Input::open_with_layout(input, input_layout)?
    } else {
        Input::open(input)?
    };
    let preparation_seconds = total_timer.elapsed().as_secs_f64();
    let info = bundle.info().clone();
    let mut reader = Reader::open_with_precision(
        bundle,
        options.start_frame,
        options.frames,
        if fast {
            Access::Fast
        } else {
            Access::Sequential
        },
        options.precision,
        options.threads,
    )?;
    let fast_active = reader.fast_active();
    let fast_threads = reader.fast_threads();
    let table = info
        .packet_table
        .value
        .clone()
        .expect("checked by the reader");
    let range = ReplayRange::from(*reader.range());
    let channels = reader.decoder().info().channel_count;
    let backend = implementation::backend(reader.decoder());
    let state_profile = implementation::state_profile(reader.decoder());
    let support_scope = implementation::support_scope(reader.decoder());
    let spec = PcmSpec {
        sample_rate: u32::try_from(reader.decoder().info().sample_rate_hz)
            .map_err(|_| Error::new("PCM output", "sample rate exceeds container range"))?,
        channels,
        frames: range.frames,
        layout: reader.decoder().info().layout.clone(),
    };
    let mut output = destination::Export::create(destination, spec, format, limit)?;
    let mut state_before_output = None;
    let mut samples = vec![0f32; 1024 * channels as usize];
    loop {
        let frames = reader.read_with(&mut samples, |decoder| {
            if access.is_some() {
                state_before_output = Some(metadata_sha256(decoder));
            }
        })?;
        if frames == 0 {
            break;
        }
        output.write_samples(&samples[..frames * channels as usize])?;
    }
    let fast_drc = reader.fast_decoder().map(|f| f.drc_state().clone());
    let (bundle, decoder, stats) = reader.finish()?;
    let numeric_profile = if fast_active {
        apac_core::FAST_NUMERIC_PROFILE
    } else {
        crate::identity::NUMERIC_PROFILE
    };
    let drc_shared_used = fast_drc
        .as_ref()
        .map_or(decoder.metadata_state().drc.shared_syntax_used, |d| {
            d.shared_syntax_used
        });
    let final_metadata_sha256 = || {
        fast_drc
            .as_ref()
            .map_or_else(|| metadata_sha256(&decoder), drc_metadata_sha256)
    };
    let saved = stats.saved_frames;
    if saved != range.frames {
        return Err(Error::new("SQ decoder", "incomplete PCM frame range"));
    }
    let output = output.finish()?;
    let seconds = |d: std::time::Duration| d.as_secs_f64();
    let timings = stats.timings;
    let (read_seconds, scan_seconds, synthesis_seconds) = (
        seconds(timings.read),
        seconds(timings.scan),
        seconds(timings.packet),
    );
    let (full_parse_seconds, render_seconds) =
        (seconds(timings.parse), seconds(timings.synthesize));
    let (drc_frames, drc_missing_history) =
        (stats.drc_payload_frames, stats.drc_missing_history_frames);
    let (decoded_packets, warmup_packets, absent_packets, embedded_frames, embedded_absent) = (
        stats.decoded_packets,
        stats.warmup_packets,
        stats.cpe_absent_packets,
        stats.embedded_preroll_frames,
        stats.embedded_cpe_absent_frames,
    );
    let (absent_elements, embedded_absent_elements) =
        (stats.absent_elements, stats.embedded_absent_elements);
    let (prefix_packets, prefix_frames) = (stats.prefix_packets, stats.prefix_frames);
    let (numeric_prefix_packets, numeric_prefix_elements, bounded_prefix_elements) = (
        stats.prefix_numeric_packets,
        stats.prefix_numeric_elements,
        stats.prefix_bounded_elements,
    );
    let first_synthesis_packet = stats.first_synthesis_packet;
    let mut pcm = PcmInfo {
        schema_version: SCHEMA_VERSION,
        complete: true,
        pcm_file: "pcm.f32le".into(),
        encoding: "f32le".into(),
        interleaved: true,
        sample_rate: info.format.sample_rate,
        channels,
        layout: if decoder.composite().is_some()
            || decoder
                .hoa()
                .is_some_and(|c| c.shared_configuration_enabled())
        {
            Property::known(decoder.info().layout.clone())
        } else {
            info.layout
        },
        start_frame: range.start_frame,
        requested_frames: range.requested_frames,
        frames: saved,
        bytes: pcm_bytes(saved, channels)?,
        sha256: output.pcm_sha256().into(),
        source: None,
        source_cookie_sha256: Some(crate::model::sha256(bundle.cookie())),
        source_packet_table: Some(table),
        environment: Environment::current(),
        decoder_settings: BTreeMap::from([(
            "implementation".into(),
            Property::known(json!({
                "backend":backend,
                "packet_state_profile":state_profile,
                "support_scope":support_scope,
                "drc_processing":"off", "loudness_normalization":"off",
                "drc_rules_version":crate::identity::DRC_RULES_VERSION,
                "drc_codebook_sha256":crate::identity::drc_codebook_sha256(),
                "drc_payloads_complete":true,
                "numeric_profile":numeric_profile,
                "cac_numeric_profile":crate::identity::CAC_NUMERIC_PROFILE,
                "cac_tables_sha256":crate::identity::cac_math_sha256(),
                "tns_numeric_profile":crate::identity::TNS_NUMERIC_PROFILE,
                "tns_tables_sha256":crate::identity::tns_math_sha256(),
                "bwe2_numeric_profile":crate::identity::BWE2_NUMERIC_PROFILE,
                "bwe2_format_sha256":crate::identity::bwe2_format_sha256(),
                "bwe2_tables_sha256":crate::identity::bwe2_math_sha256(),
                "qualification":implementation::QUALIFICATION,
                "compiler":env!("APAC_BUILD_RUSTC"),
                "debug_assertions":cfg!(debug_assertions),
                "tables_sha256":crate::identity::numeric_tables_sha256()
            })),
        )]),
        all_finite: true,
    };
    if let Some(profile) = implementation::channel_layout_profile(&decoder) {
        pcm.decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap()["channel_layout_profile"] = json!(profile);
    }
    if let Some(profile) = implementation::hoa_numeric_profile(&decoder) {
        pcm.decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap()["hoa_numeric_profile"] = json!(profile);
    }
    if let Some(components) = decoder.components() {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_multiple_asc_profile"] = json!(crate::identity::STREAM_PROFILE);
        value["components"] = json!(components);
        value["hoa_shared_config_format_sha256"] =
            json!(crate::identity::hoa_shared_config_format_sha256());
        if let Some(context) = decoder.composite()
            && !context.additional_components().is_empty()
        {
            value["additional_components"] = json!(context.additional_components());
        }
    }
    if fast_active {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["precision"] = json!("fast");
        value["fast_threads"] = json!(fast_threads);
    }
    if drc_shared_used {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["shared_drc_syntax_profile"] = json!(crate::identity::HOA_SHARED_DRC_PROFILE);
        value["shared_drc_format_sha256"] = json!(crate::identity::hoa_shared_drc_format_sha256());
    }
    if let Some(context) = decoder.hoa() {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        if context.shared_configuration_enabled() {
            value["hoa_shared_config_profile"] = json!(crate::identity::HOA_SHARED_CONFIG_PROFILE);
            value["hoa_shared_config_format_sha256"] =
                json!(crate::identity::hoa_shared_config_format_sha256());
            value["hoa_sfb_sample_rate_hz"] = json!(context.sfb_sample_rate_hz());
        }
        if let Some(mapping) = context.static_remapping() {
            value["hoa_static_remapping"] = json!(mapping);
        }
        if context.source_layout_enabled() {
            value["hoa_source_layout_profile"] = json!(crate::identity::HOA_SOURCE_LAYOUT_PROFILE);
            value["hoa_source_layout_format_sha256"] =
                json!(crate::identity::hoa_source_layout_format_sha256());
            value["hoa_source_layout"] = json!(context.channel_layout());
            value["hoa_source_channel_count"] = json!(context.channel_count());
            if let Some(normalization) = context.source_normalization() {
                value["hoa_source_normalization"] = json!(normalization);
            }
        }
        if context.controls_extended() {
            value["hoa_spatial_controls_profile"] =
                json!(crate::identity::HOA_SPATIAL_CONTROLS_PROFILE);
            value["hoa_spatial_controls_format_sha256"] =
                json!(crate::identity::hoa_spatial_controls_format_sha256());
            value["hoa_spatial_controls"] = json!(context.spatial_controls());
            if context.spatial_controls().flag_b {
                value["hoa_frame_configuration_state_sha256"] =
                    json!(crate::identity::hoa_frame_configuration_state_sha256());
            }
        }
        if context.dynamic_domains_extended() {
            value["hoa_dynamic_domains_profile"] =
                json!(crate::identity::HOA_DYNAMIC_DOMAINS_PROFILE);
            value["hoa_dynamic_domains_format_sha256"] =
                json!(crate::identity::hoa_dynamic_domains_format_sha256());
        }
        if !context.full_order() {
            value["hoa_partial_domain_profile"] = json!(crate::identity::HOA_PARTIAL_PROFILE);
            value["hoa_full_order"] = json!(false);
            value["hoa_recovery_slot_count"] = json!(context.recovery_slot_count());
            value["hoa_output_coefficient_count"] = json!(context.channel_count());
        }
        if context.expanded_orders() {
            value["hoa_expanded_orders_profile"] =
                json!(crate::identity::HOA_EXPANDED_ORDERS_PROFILE);
            value["hoa_expanded_math_sha256"] = json!(crate::identity::hoa_expanded_math_sha256());
        }
        if context.transport_extended() {
            value["hoa_transport_profile"] = json!(crate::identity::HOA_TRANSPORT_PROFILE);
            value["hoa_transport_format_sha256"] =
                json!(crate::identity::hoa_transport_format_sha256());
            value["hoa_transport_channels"] = json!(context.transport_channels());
            value["hoa_core_channels"] = json!(context.core_channels());
            value["hoa_recovery_slot_count"] = json!(context.recovery_slot_count());
            value["hoa_output_coefficient_count"] = json!(context.channel_count());
            value["hoa_transport_elements"] = json!(context.transport_elements());
        }
        if context.profile_id() != 5 || context.level_id() != 0 {
            value["hoa_profile_id"] = json!(context.profile_id());
            value["hoa_level_id"] = json!(context.level_id());
        }
    }
    if let Some(context) = decoder.hoa()
        && context.ambient_count_extended()
    {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_ambient_component_count"] = json!(context.ambient_components());
        value["hoa_ambient_count_profile"] = json!("apac-hoa-ambient-counts-v1");
    }
    if decoder.hoa().is_some_and(|c| c.salient_components() != 0) {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        let context = decoder.hoa().unwrap();
        if context.quantization_extended() {
            value["hoa_salient_quantization_bits"] = json!(context.quantization_bits());
            value["hoa_salient_quantization_profile"] = json!("apac-hoa-salient-quantization-v1");
        }
        if context.component_orders_extended() {
            value["hoa_salient_component_orders"] = json!(
                context
                    .salient_component_configurations()
                    .iter()
                    .map(|c| c.order)
                    .collect::<Vec<_>>()
            );
            if context.salient_components() != 5 {
                value["hoa_salient_component_count"] = json!(context.salient_components());
                value["hoa_salient_count_profile"] = json!("apac-hoa-salient-counts-v1");
            }
            value["hoa_salient_components"] = json!(context.component_order_info());
            value["hoa_descriptor_numeric_profile"] = json!(context.descriptor_numeric_profile());
            if context
                .salient_component_configurations()
                .iter()
                .any(|c| c.order == 1)
            {
                value["hoa_salient_order1_profile"] =
                    json!(crate::identity::HOA_SALIENT_ORDER1_PROFILE);
            }
        } else {
            value["hoa_format_sha256"] = json!(crate::identity::hoa_salient_format_sha256(
                context.recovery_slot_count()
            ));
        }
        value["hoa_tables_sha256"] = json!(crate::identity::hoa_salient_math_sha256());
        if let Some(context) = decoder.hoa()
            && (context.ambient_components() != 0 || context.dynamic_selection_enabled())
        {
            value["hoa_descriptor_numeric_profile"] = json!(context.descriptor_numeric_profile());
        }
    }
    if decoder.hoa().is_some_and(|c| c.static_ambient_enabled()) {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_ambient_format_sha256"] = json!(crate::identity::hoa_ambient_format_sha256());
        value["hoa_ambient_tables_sha256"] = json!(crate::identity::hoa_ambient_math_sha256());
    }
    if let Some(context) = decoder.hoa()
        && context.dynamic_selection_enabled()
    {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_recovery_numeric_profile"] = json!(context.recovery_numeric_profile());
        value["hoa_dynamic_format_sha256"] = json!(if context.dynamic_domains_extended() {
            crate::identity::hoa_dynamic_domains_format_sha256()
        } else if context.spatial_controls().flag_f {
            crate::identity::hoa_dynamic_format_sha256(
                context.dynamic_subband_count().expect("dynamic bands"),
            )
        } else {
            crate::identity::hoa_spatial_controls_format_sha256()
        });
        value["hoa_internal_order"] = json!(context.order());
        if let Some(order) = context.channel_layout().ambisonic_order {
            value["hoa_output_order"] = json!(order);
        } else if !context.source_layout_enabled() {
            value["hoa_output_containing_order"] = json!(context.output_order());
        }
        if context.dynamic_domains_extended() {
            value["hoa_output_coefficient_count"] = json!(context.channel_count());
        }
        value["hoa_recovery_slot_count"] = json!(context.recovery_slot_count());
        if let Some(count) = context.dynamic_subband_count().filter(|&n| n < 8) {
            value["hoa_dynamic_subband_count"] = json!(count);
            value["hoa_dynamic_subband_profile"] =
                json!(crate::identity::HOA_DYNAMIC_SUBBAND_PROFILE);
        }
    }
    if let Some(context) = decoder.hoa()
        && context.ambient_combination() == crate::inspect::AmbientCombination::Add
    {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_ambient_combination"] = json!(context.ambient_combination());
        value["hoa_recovery_numeric_profile"] = json!(context.recovery_numeric_profile());
    }
    if let Some((counts, method)) = decoder
        .hoa()
        .and_then(|c| {
            Some((
                c.salient_component_configurations()
                    .iter()
                    .map(|s| s.subband_count)
                    .collect::<Vec<_>>(),
                c.salient_partition_method()?,
            ))
        })
        .filter(|(counts, method)| {
            *counts != [4; 5] || *method != 0 || !decoder.hoa().unwrap().spatial_controls().flag_f
        })
    {
        let value = pcm
            .decoder_settings
            .get_mut("implementation")
            .unwrap()
            .value
            .as_mut()
            .unwrap();
        value["hoa_salient_subband_counts"] = json!(counts);
        value["hoa_salient_subband_profile"] = json!(crate::identity::HOA_SALIENT_SUBBAND_PROFILE);
        value["hoa_salient_subband_format_sha256"] =
            json!(if decoder.hoa().unwrap().spatial_controls().flag_f {
                crate::identity::hoa_salient_subbands_format_sha256(method)
            } else {
                crate::identity::hoa_spatial_controls_format_sha256()
            });
        if method != 0 {
            value["hoa_salient_partition_method"] = json!(method);
            value["hoa_salient_partition_profile"] =
                json!(crate::identity::HOA_SALIENT_PARTITION_PROFILE);
        }
    }
    let mut report = json!({"schema_version":SCHEMA_VERSION,"complete":true,"numeric_profile":numeric_profile,"cac_numeric_profile":crate::identity::CAC_NUMERIC_PROFILE,"tns_numeric_profile":crate::identity::TNS_NUMERIC_PROFILE,"tns_tables_sha256":crate::identity::tns_math_sha256(),"bwe2_numeric_profile":crate::identity::BWE2_NUMERIC_PROFILE,"bwe2_format_sha256":crate::identity::bwe2_format_sha256(),"bwe2_tables_sha256":crate::identity::bwe2_math_sha256(),"numerical_qualification":implementation::QUALIFICATION,"backend":backend,"native_apis_used":false,
        "packet_state_profile":state_profile,
        "drc_processing":"off","loudness_normalization":"off",
        "drc_rules_version":crate::identity::DRC_RULES_VERSION,
        "drc_payloads_complete":true,"drc_payload_frames":drc_frames,
        "drc_frames_without_prior_gain_node":drc_missing_history,
        "packets":decoded_packets,"integrity_checked_packets":bundle.consumed_packets(),
        "warmup_packets":warmup_packets,"cpe_absent_packets":absent_packets,
        "embedded_preroll_frames":embedded_frames,"embedded_cpe_absent_frames":embedded_absent,
        "raw_frames_decoded":decoded_packets*1024,
        "input":bundle.report(),"range":range,"saved_frames":saved,"tail_policy":"no implicit flush or added frames"});
    if let Some(profile) = implementation::channel_layout_profile(&decoder) {
        report["channel_layout_profile"] = json!(profile);
    }
    if channels != 2 || decoder.composite().is_some() {
        report["channel_count"] = json!(channels);
        report["channel_layout"] = json!(decoder.info().layout);
        report["absent_elements"] = json!(absent_elements);
        report["embedded_absent_elements"] = json!(embedded_absent_elements);
    }
    if let Some(profile) = implementation::hoa_numeric_profile(&decoder) {
        report["hoa_numeric_profile"] = json!(profile);
    }
    if fast_active {
        report["precision"] = json!("fast");
        report["fast_threads"] = json!(fast_threads);
    }
    if let Some(mode) = access {
        let profile = if implementation::hoa_numeric_profile(&decoder).is_some() {
            implementation::HOA_ACCESS_PROFILE
        } else {
            implementation::ACCESS_PROFILE
        };
        report["access"] = json!({"profile":profile,"mode":mode,
            "verification_scope":"full_input","prefix_scanned_packets":prefix_packets,
            "prefix_scanned_frames":prefix_frames,"prefix_numeric_packets":numeric_prefix_packets,
            "prefix_numeric_elements":numeric_prefix_elements,"prefix_bounded_elements":bounded_prefix_elements,
            "synthesized_packets":decoded_packets,"synthesis_start_packet":first_synthesis_packet,
            "external_warmup_packets":warmup_packets,"metadata_before_output_sha256":state_before_output,
            "metadata_after_processing_sha256":final_metadata_sha256(),
            "timings_seconds":{"initial_verification":preparation_seconds,"read_and_final_verification":read_seconds,
                "prefix_scan":scan_seconds,"full_decode_parse":full_parse_seconds,"synthesis":render_seconds,
                "packet_decode_and_synthesis":synthesis_seconds,"total":total_timer.elapsed().as_secs_f64()}});
    }
    output.complete(&mut report, &pcm)?;
    Ok(report)
}

#[cfg(test)]
#[path = "hoa_media_tests.rs"]
mod hoa_media_tests;
