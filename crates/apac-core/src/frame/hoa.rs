//! Qualified HOA configurations with distinct transport, recovery and output domains.
use super::{
    AmbientTransform, ChannelFrameContext, ChannelPacketReport, Parser, StaticAmbientData,
    drc::{DrcContext, DrcState},
    packet_config::{self, PacketConfiguration},
};
use crate::prelude::*;
use crate::{
    config::{self, FieldExt, ParseError},
    model::ChannelLayout,
};

/// Arithmetic profile of the ambient-only HOA path.
pub const NUMERIC_PROFILE: &str = "apac-hoa-ambient-math-v1";
/// State profile of the ambient-only HOA path.
pub const STATE_PROFILE: &str = "apac-hoa-ambient-state-v1";
pub const MIXED_NUMERIC_PROFILE: &str = "apac-hoa-mixed-math-v1";
pub const MIXED_STATE_PROFILE: &str = "apac-hoa-mixed-state-v1";
/// Profile of extended HOA transport layouts.
pub const TRANSPORT_PROFILE: &str = "apac-hoa-transports-v1";
pub const TRANSPORT_STATE_PROFILE: &str = "apac-hoa-transports-state-v1";
/// Profile of HOA streams declaring an explicit (partial) dimension.
pub const PARTIAL_PROFILE: &str = "apac-hoa-partial-domain-v1";
pub const PARTIAL_NUMERIC_PROFILE: &str = "apac-hoa-partial-domain-math-v1";
pub const PARTIAL_STATE_PROFILE: &str = "apac-hoa-partial-domain-state-v1";

/// One salient component's actual descriptor shape, in cookie order.
///
/// This does not describe the overall recovery domain or output layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct SalientComponentConfiguration {
    /// The component's order.
    pub order: u8,
    /// Spatial bands the component's descriptors cover.
    pub subband_count: usize,
    /// Coefficients each descriptor carries.
    pub coefficient_count: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoaPath {
    Ambient,
    Salient,
    Mixed,
}
#[derive(Debug, Clone)]
pub(crate) struct HoaConfiguration {
    pub order: u8,
    pub full_order: bool,
    pub controls: super::HoaSpatialControls,
    pub profile_id: u8,
    pub level_id: u8,
    /// Output ACN coefficients; transport and core dimensions are independent.
    pub channels: u8,
    pub(super) source_layout: Arc<super::hoa_source::SourceLayout>,
    pub static_remapping: Option<Arc<super::HoaStaticRemapping>>,
    pub recovery_slots: u8,
    pub dynamic_method: Option<u8>,
    pub dynamic_subbands: Option<u8>,
    pub transport_channels: u8,
    pub transport_types: Vec<u8>,
    pub core_channels: u8,
    pub salient_components: u8,
    pub quantization_bits: u8,
    pub salient_configurations: Vec<SalientComponentConfiguration>,
    pub salient_partition_method: u8,
    pub ambient_components: u8,
    pub path: HoaPath,
    pub ambient_selection: Vec<u8>,
    pub explicit_ambient_selection: bool,
    pub ambient_transform: AmbientTransform,
    pub static_ambient: bool,
    pub ambient_combination: super::AmbientCombination,
    pub sample_rate_hz: u64,
    pub shared_configuration: bool,
    pub auxiliary: super::auxiliary::AuxiliaryConfiguration,
    pub preroll_bytes: u64,
}
impl HoaConfiguration {
    fn selected(config: &config::Config) -> Self {
        let component = config.component(0);
        let hoa = &component.hoa;
        let controls = super::HoaSpatialControls::from_declaration(hoa);
        // Unsupported values select a bounded diagnostic shape, then fail the
        // exact field checks below. No untrusted dimension is used to allocate.
        let dynamic = hoa.dynamic_selection_config_present.is(true);
        let full_order = hoa.full_order.is(true);
        let partial_count = hoa
            .coefficient_count
            .filter(|&n| (1..=121).contains(&n))
            .unwrap_or(16) as u8;
        let order = if !full_order {
            (partial_count - 1).isqrt()
        } else {
            match hoa.order.get() {
                Some(order @ 0..=10) => order as u8,
                _ => 3,
            }
        };
        let declared_salient = hoa.max_salient_components.get().unwrap_or(0);
        let salient = declared_salient != 0;
        let declared_ambient =
            hoa.ambient_components_encoded.get().unwrap_or(0) + u64::from(!salient);
        let path = if salient && declared_ambient != 0 {
            HoaPath::Mixed
        } else if salient {
            HoaPath::Salient
        } else {
            HoaPath::Ambient
        };
        let recovery_slots = if full_order {
            (order + 1).pow(2)
        } else {
            partial_count
        };
        let source_layout = super::hoa_source::SourceLayout::selected(
            component,
            recovery_slots,
            dynamic,
            controls.parameter_0,
        );
        let channels = source_layout.channels;
        let transport_types: Vec<u8> = hoa
            .tce_types
            .iter()
            .map(|f| f.value.min(255) as u8)
            .collect();
        let transport_channels = transport_types
            .iter()
            .map(|t| match t {
                0 | 3 => 1usize,
                1 => 2,
                _ => 0,
            })
            .sum::<usize>()
            .min(255) as u8;
        // The bound decoder allocates 2048 bytes per declared output channel
        // (ASP Initialize); capacity probes independently verify the new sizes.
        let preroll_bytes = u64::from(channels) * 2048;
        // Keep the diagnostic shape bounded; exact cookie checks reject excess counts.
        let salient_components = declared_salient.min(u64::from(recovery_slots)) as u8;
        let ambient_components = declared_ambient.min(u64::from(recovery_slots)) as u8;
        let explicit_ambient_selection = hoa.ambient_selection_present.is(true);
        let transform_present = hoa.parameter_3_present.is(true);
        let mut ambient_selection: Vec<u8> = (0..recovery_slots).collect();
        if let Some(indices) = &hoa.ambient_selection {
            for (slot, &value) in ambient_selection.iter_mut().zip(indices) {
                *slot = u8::try_from(value).unwrap_or(u8::MAX);
            }
        }
        let ambient_transform = match hoa.parameter_3 {
            Some(value @ 1..=3) => AmbientTransform::Fixed {
                index: (value - 1) as u8,
            },
            Some(4) => AmbientTransform::PerFrame,
            _ => AmbientTransform::Disabled,
        };
        let global = &config.global;
        let ancillary = &config.ancillary;
        Self {
            order,
            full_order,
            controls,
            profile_id: global.profile_id.get().unwrap_or(5) as u8,
            level_id: global.level_id.get().unwrap_or(0) as u8,
            channels,
            source_layout: Arc::new(source_layout),
            static_remapping: super::HoaStaticRemapping::selected(hoa, channels).map(Arc::new),
            recovery_slots,
            dynamic_method: dynamic
                .then(|| hoa.dynamic_selection_parameter.get().unwrap_or(3) as u8),
            dynamic_subbands: dynamic.then(|| {
                (hoa.dynamic_selection_subbands_minus_one
                    .get()
                    .unwrap_or(7)
                    .min(7)
                    + 1) as u8
            }),
            transport_channels,
            transport_types,
            core_channels: salient_components + ambient_components,
            salient_components,
            quantization_bits: hoa.parameter_2_minus_six.get().unwrap_or(0).min(3) as u8 + 6,
            salient_configurations: (0..salient_components)
                .map(|i| {
                    let declared = hoa.salient.get(usize::from(i));
                    let order = match declared.and_then(|s| s.order.get()) {
                        Some(component_order)
                            if salient && (1..=u64::from(order)).contains(&component_order) =>
                        {
                            component_order as u8
                        }
                        _ => order,
                    };
                    SalientComponentConfiguration {
                        order,
                        coefficient_count: if full_order {
                            (usize::from(order) + 1).pow(2)
                        } else {
                            usize::from(recovery_slots)
                        },
                        subband_count: (declared
                            .and_then(|s| s.subbands_minus_one.get())
                            .unwrap_or(3)
                            .min(15)
                            + 1) as usize,
                    }
                })
                .collect(),
            salient_partition_method: match hoa.parameter_1.get() {
                Some(method @ 1..=3) if !salient || method <= 2 => method as u8,
                _ => 0,
            },
            ambient_components,
            path,
            ambient_selection,
            explicit_ambient_selection,
            ambient_transform,
            static_ambient: explicit_ambient_selection
                || transform_present
                || controls.flag_b
                || (!salient && ambient_components != channels),
            ambient_combination: if hoa.flag_d.is(true) {
                super::AmbientCombination::Add
            } else {
                super::AmbientCombination::Replace
            },
            sample_rate_hz: global
                .sample_rate_hz
                .filter(|&rate| super::sfb::index(rate).is_some())
                .unwrap_or(48000),
            shared_configuration: global.sample_rate_hz.is_some_and(super::sfb::extended)
                || global.flag_a.is(true)
                || global.parameter_b.get().is_some_and(|v| v < 2)
                || component.parameter_0.get().is_some_and(|v| v != 0)
                || component.parameter_1.get().is_some_and(|v| v != 0)
                || ancillary.custom_data_present.is(true)
                || ancillary.scene_graph_present.is(true)
                || ancillary.metadata_present.is(true)
                || config.extensions.iter().any(|e| {
                    e.opaque_payload || e.extra_payload || e.padding.is_some_and(|v| v != 0)
                }),
            auxiliary: super::auxiliary::AuxiliaryConfiguration::from_config(config),
            preroll_bytes,
        }
    }
    pub fn numeric_profile(&self) -> &'static str {
        if self.shared_configuration {
            return "apac-hoa-shared-configuration-math-v1";
        }
        if self.source_layout.extended {
            return super::hoa_source::NUMERIC_PROFILE;
        }
        if self.static_remapping.is_some() {
            return super::hoa_remapping::NUMERIC_PROFILE;
        }
        if self.dynamic_domains_extended() {
            return super::hoa_dynamic::DOMAINS_NUMERIC_PROFILE;
        }
        if self.dynamic_method.is_some() {
            return super::hoa_dynamic::NUMERIC_PROFILE;
        }
        self.recovery_numeric_profile()
    }
    pub fn recovery_numeric_profile(&self) -> &'static str {
        if self.controls_extended() {
            return super::hoa_controls::numeric_profile(self.controls);
        }
        if !self.full_order {
            return PARTIAL_NUMERIC_PROFILE;
        }
        if self.expanded_orders() {
            return super::hoa_salient::EXPANDED_NUMERIC_PROFILE;
        }
        if self.quantization_extended() {
            return super::hoa_salient::QUANTIZATION_NUMERIC_PROFILE;
        }
        if self.ambient_count_extended() {
            return super::hoa_ambient::COUNTS_NUMERIC_PROFILE;
        }
        if self.component_count_extended() {
            return super::hoa_salient::COUNTS_NUMERIC_PROFILE;
        }
        if self.component_orders_extended() {
            return super::hoa_salient::COMPONENT_ORDERS_NUMERIC_PROFILE;
        }
        if self.ambient_combination == super::AmbientCombination::Add {
            return super::hoa_additive::NUMERIC_PROFILE;
        }
        if self.static_ambient {
            return super::hoa_ambient::NUMERIC_PROFILE;
        }
        match self.path {
            HoaPath::Ambient => NUMERIC_PROFILE,
            HoaPath::Salient => {
                super::hoa_salient::numeric_profile(usize::from(self.recovery_slots))
            }
            HoaPath::Mixed => MIXED_NUMERIC_PROFILE,
        }
    }
    pub fn state_profile(&self) -> &'static str {
        if self.shared_configuration {
            return "apac-hoa-shared-configuration-state-v1";
        }
        if self.static_remapping.is_some() {
            return super::hoa_remapping::STATE_PROFILE;
        }
        if self.source_layout.extended {
            return super::hoa_source::STATE_PROFILE;
        }
        if self.dynamic_domains_extended() {
            return super::hoa_dynamic::DOMAINS_STATE_PROFILE;
        }
        if self.controls_extended() {
            return super::hoa_controls::state_profile(self.controls);
        }
        if !self.full_order {
            return PARTIAL_STATE_PROFILE;
        }
        if self.transport_extended() {
            return TRANSPORT_STATE_PROFILE;
        }
        if self.expanded_orders() {
            return super::hoa_salient::EXPANDED_STATE_PROFILE;
        }
        if self.quantization_extended() {
            return super::hoa_salient::QUANTIZATION_STATE_PROFILE;
        }
        if self.ambient_count_extended() {
            return super::hoa_ambient::COUNTS_STATE_PROFILE;
        }
        if self.component_count_extended() {
            return super::hoa_salient::COUNTS_STATE_PROFILE;
        }
        if self.component_orders_extended() {
            return super::hoa_salient::COMPONENT_ORDERS_STATE_PROFILE;
        }
        if self.ambient_combination == super::AmbientCombination::Add {
            return super::hoa_additive::STATE_PROFILE;
        }
        if self.dynamic_method.is_some() {
            return super::hoa_dynamic::STATE_PROFILE;
        }
        if self.static_ambient {
            return super::hoa_ambient::STATE_PROFILE;
        }
        match self.path {
            HoaPath::Ambient => STATE_PROFILE,
            HoaPath::Salient => super::hoa_salient::STATE_PROFILE,
            HoaPath::Mixed => MIXED_STATE_PROFILE,
        }
    }
    pub fn mixed_mapping(&self) -> Option<HoaMixedMapping> {
        (self.path == HoaPath::Mixed && self.dynamic_method.is_none()).then(|| HoaMixedMapping {
            ambient_transport_channels: (0..self.ambient_components)
                .map(|slot| self.transport_slot(slot))
                .collect(),
            salient_transport_channels: (self.ambient_components..self.core_channels)
                .map(|slot| self.transport_slot(slot))
                .collect(),
            ambient_output_coefficients: self.ambient_indices().to_vec(),
            unused_transport_channels: self.unused_transport_channels(),
            descriptor_numeric_profile: self.descriptor_numeric_profile().into(),
        })
    }
    pub fn transport_slot(&self, core: u8) -> u8 {
        self.static_remapping
            .as_ref()
            .and_then(|mapping| mapping.core_to_transport.get(usize::from(core)))
            .copied()
            .unwrap_or(core)
    }
    pub fn unused_transport_channels(&self) -> Vec<u8> {
        let mut used = vec![false; usize::from(self.transport_channels)];
        for core in 0..self.core_channels {
            if let Some(slot) = used.get_mut(usize::from(self.transport_slot(core))) {
                *slot = true;
            }
        }
        (0..self.transport_channels)
            .filter(|&slot| !used[usize::from(slot)])
            .collect()
    }
    pub(crate) fn source_layout_spec(&self) -> (bool, u8, u8, u32) {
        (
            self.source_layout.extended,
            self.source_layout.parameter,
            self.source_layout.channels,
            self.source_layout.layout.tag,
        )
    }
    pub fn ambient_indices(&self) -> &[u8] {
        &self.ambient_selection[..usize::from(self.ambient_components)]
    }
    pub fn component_orders_extended(&self) -> bool {
        self.salient_components != 0
            && (!self.full_order
                || self.expanded_orders()
                || self.quantization_extended()
                || self.component_count_extended()
                || self
                    .salient_configurations
                    .iter()
                    .any(|c| c.order != self.order))
    }
    pub fn expanded_orders(&self) -> bool {
        self.order == 0 || self.order > 3
    }
    pub fn controls_extended(&self) -> bool {
        self.controls.extended(self.path == HoaPath::Mixed)
    }
    pub fn dynamic_domains_extended(&self) -> bool {
        self.dynamic_method.is_some()
            && (!self.full_order || self.recovery_slots != 9 || self.channels != 16)
    }
    pub fn quantization_extended(&self) -> bool {
        self.salient_components != 0 && self.quantization_bits != 6
    }
    pub fn ambient_count_extended(&self) -> bool {
        (self.path == HoaPath::Mixed && self.ambient_components != 4)
            || (self.path == HoaPath::Ambient
                && (self.order == 2 || self.ambient_components != self.channels))
    }
    pub fn component_count_extended(&self) -> bool {
        self.salient_components != 0 && self.salient_components != 5
    }
    pub fn transport_extended(&self) -> bool {
        self.transport_channels != self.channels || self.transport_types.iter().any(|&t| t != 0)
    }
    pub fn salient_dimensions(&self) -> Vec<usize> {
        self.salient_configurations
            .iter()
            .map(|c| c.coefficient_count)
            .collect()
    }
    pub fn descriptor_numeric_profile(&self) -> &'static str {
        if self.controls_extended() {
            return super::hoa_controls::numeric_profile(self.controls);
        }
        if !self.full_order {
            return PARTIAL_NUMERIC_PROFILE;
        }
        if self.salient_configurations.iter().any(|c| c.order > 3) {
            return super::hoa_salient::EXPANDED_NUMERIC_PROFILE;
        }
        if self.quantization_extended() {
            return super::hoa_salient::QUANTIZATION_NUMERIC_PROFILE;
        }
        if self.component_orders_extended() {
            super::hoa_salient::COMPONENT_ORDERS_NUMERIC_PROFILE
        } else {
            super::hoa_salient::numeric_profile(usize::from(self.recovery_slots))
        }
    }
    pub fn component_order_info(&self) -> Option<Vec<super::SalientComponentOrderInfo>> {
        // Unsupported cookies remain inspectable without indexing dictionaries
        // that are deliberately absent from the production build.
        (self.component_orders_extended()
            && self.salient_configurations.iter().all(|c| {
                (1..=crate::tables::HOA_MAX_SUPPORTED_ORDER).contains(&usize::from(c.order))
            }))
        .then(|| {
            let orders: Vec<_> = self
                .salient_configurations
                .iter()
                .map(|c| c.order)
                .collect();
            let mut information =
                super::hoa_salient::component_information(&orders, self.quantization_bits);
            if !self.full_order {
                for (info, component) in information.iter_mut().zip(&self.salient_configurations) {
                    info.coefficient_count = component.coefficient_count;
                    info.numeric_profile = PARTIAL_NUMERIC_PROFILE.into();
                }
            }
            if self.controls_extended() {
                for info in &mut information {
                    info.numeric_profile =
                        super::hoa_controls::numeric_profile(self.controls).into();
                }
            }
            information
        })
    }
}

/// Generated from `data/hoa-profile-levels-v1.json` by the build script.
fn profile_channel_limit(profile: u8, level: u8) -> Option<u64> {
    crate::tables::HOA_PROFILE_LIMITS
        .iter()
        .find(|e| e.profile_id == profile)?
        .maximum_output_channels_by_level
        .get(usize::from(level))
        .copied()
}

/// Frame context of a single-ASC HOA stream: the transport layer plus the HOA
/// configuration that recovery reads.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct HoaFrameContext {
    pub(crate) transport: ChannelFrameContext,
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(super) configuration: HoaConfiguration,
}
impl HoaFrameContext {
    /// Parse `cookie` and build the context.
    pub fn from_cookie(cookie: &[u8]) -> Result<Self, ParseError> {
        Ok(Self::from_config(&config::Config::parse(cookie)?))
    }
    /// Build the context from a parsed configuration; check
    /// [`HoaFrameContext::rejection`] before parsing packets.
    pub fn from_config(config: &config::Config) -> Self {
        let mut shape = HoaConfiguration::selected(config);
        let global = &config.global;
        let component = config.component(0);
        let hoa = &component.hoa;
        let salient = shape.salient_components != 0;
        let channels = u64::from(shape.channels);
        let mut rejected = Vec::new();
        let maximum_order = crate::tables::HOA_MAX_SUPPORTED_ORDER;
        let maximum_coefficients = crate::tables::HOA_MAX_SUPPORTED_COEFFICIENTS;
        if usize::from(shape.order) > maximum_order
            || usize::from(shape.recovery_slots) > maximum_coefficients
            || shape.salient_configurations.iter().any(|c| {
                usize::from(c.order) > maximum_order || c.coefficient_count > maximum_coefficients
            })
        {
            rejected.push(format!(
                "HOA implementation supports orders 0..{maximum_order} only (at most {maximum_coefficients} coefficients); requested recovery order {} with {} coefficients",
                shape.order, shape.recovery_slots
            ));
        }
        // Discrete source layouts and combined streams can have more than 121
        // final channels. The bound is on HOA coefficient domains, not a global
        // PCM channel count. Dynamic selection also operates in a coefficient
        // domain even when its final source layout has another tag.
        if (shape.dynamic_method.is_some() || shape.source_layout.normalization().is_some())
            && usize::from(shape.channels) > maximum_coefficients
        {
            rejected.push(format!(
                "HOA output coefficient domain {} exceeds the order-{maximum_order} implementation limit of {maximum_coefficients}",
                shape.channels
            ));
        }
        if shape.source_layout.layout.descriptions.iter().any(|d| {
            matches!(d.label >> 16, 2 | 3) && (d.label & 0xffff) as usize >= maximum_coefficients
        }) {
            rejected.push(format!(
                "HOA ACN source label exceeds the order-{maximum_order} implementation limit"
            ));
        }
        if let Some(reason) = shape
            .source_layout
            .rejection(usize::from(shape.recovery_slots))
        {
            rejected.push(reason);
        }
        if super::sfb::offsets(shape.sample_rate_hz, false).len() != 50
            && ((salient && shape.salient_partition_method == 1) || shape.dynamic_method == Some(1))
        {
            rejected.push("HOA partition method 1 requires the reference 49-band SFB table".into());
        }
        if profile_channel_limit(shape.profile_id, shape.level_id)
            .is_none_or(|maximum| channels > maximum)
        {
            rejected.push(format!(
                "HOA profile {} level {} does not allow {channels} output channels",
                shape.profile_id, shape.level_id
            ));
        }
        if salient && shape.salient_configurations.iter().any(|c| c.order == 0) {
            rejected.push("zero-order salient dictionaries are not qualified".into());
        }

        if shape.core_channels > shape.transport_channels {
            rejected.push("HOA core channels exceed available transport channels".into());
        }
        if shape.transport_channels == 0 || shape.transport_channels > shape.channels {
            rejected.push("HOA requires 1..output-count transport channels".into());
        }
        for (name, field, value) in [
            ("box.version_flags", config.version_flags, 0),
            ("bitstream_version", config.bitstream_version, 0x800),
            (
                "global.profile_id",
                global.profile_id,
                u64::from(shape.profile_id),
            ),
            (
                "global.level_id",
                global.level_id,
                u64::from(shape.level_id),
            ),
            (
                "global.sample_rate_index",
                global.sample_rate_index,
                super::sfb::index(shape.sample_rate_hz).expect("qualified rate") as u64,
            ),
            ("global.frame_size_index", global.frame_size_index, 0),
            ("global.channel_count", global.channel_count, channels),
            (
                "global.parameter_b",
                global.parameter_b,
                global.parameter_b.get().unwrap_or(2).min(2),
            ),
            ("global.component_count", global.component_count, 1),
            (
                "components[0].lowest_channel_index",
                component.lowest_channel_index,
                0,
            ),
            ("components[0].type", component.kind, 2),
            (
                "components[0].hoa.parameter_0",
                hoa.parameter_0,
                u64::from(shape.controls.parameter_0),
            ),
            (
                "components[0].hoa.parameter_1",
                hoa.parameter_1,
                u64::from(shape.salient_partition_method),
            ),
            (
                "components[0].hoa.parameter_2_minus_six",
                hoa.parameter_2_minus_six,
                u64::from(shape.quantization_bits - 6),
            ),
            (
                "components[0].hoa.max_salient_components",
                hoa.max_salient_components,
                u64::from(shape.salient_components),
            ),
            (
                "components[0].hoa.ambient_components_encoded",
                hoa.ambient_components_encoded,
                if salient {
                    u64::from(shape.ambient_components)
                } else {
                    u64::from(shape.ambient_components) - 1
                },
            ),
            (
                "components[0].hoa.tce_count",
                hoa.tce_count,
                shape.transport_types.len() as u64,
            ),
        ] {
            packet_config::check(name, field, value, "cookie", &mut rejected);
        }
        if shape.full_order {
            packet_config::check(
                "components[0].hoa.order",
                hoa.order,
                u64::from(shape.order),
                "cookie",
                &mut rejected,
            );
        } else {
            packet_config::check(
                "components[0].hoa.coefficient_count_minus_one",
                hoa.coefficient_count_minus_one,
                u64::from(shape.recovery_slots - 1),
                "cookie",
                &mut rejected,
            );
        }
        for (name, field) in [
            ("global.flag_c", global.flag_c),
            (
                "global.additional_asc_present",
                global.additional_asc_present,
            ),
        ] {
            packet_config::check(name, field, false, "cookie", &mut rejected);
        }
        packet_config::check(
            "components[0].hoa.flag_d",
            hoa.flag_d,
            shape.controls.flag_d,
            "cookie",
            &mut rejected,
        );
        packet_config::check(
            "components[0].hoa.dynamic_selection_config_present",
            hoa.dynamic_selection_config_present,
            shape.dynamic_method.is_some(),
            "cookie",
            &mut rejected,
        );
        if let Some(method) = shape.dynamic_method {
            if method > 2 {
                let position = hoa.dynamic_selection_parameter.map_or(0, |f| f.bit_offset);
                rejected.push(format!("components[0].hoa.dynamic_selection.parameter={method} at cookie bit {position} (expected 0..2)"));
            }
            // All 1..=8 counts retain eight wire mappings. The new counts and
            // capacities were checked with hash-bound native instances.
            packet_config::check(
                "components[0].hoa.dynamic_selection.subbands_minus_one",
                hoa.dynamic_selection_subbands_minus_one,
                u64::from(shape.dynamic_subbands.expect("dynamic bands") - 1),
                "cookie",
                &mut rejected,
            );
        }
        if salient && shape.full_order {
            for (i, component) in shape.salient_configurations.iter().enumerate() {
                let declared = hoa.salient.get(i);
                for (field, declared, value) in [
                    (
                        "subbands_minus_one",
                        declared.and_then(|s| s.subbands_minus_one),
                        component.subband_count - 1,
                    ),
                    (
                        "order",
                        declared.and_then(|s| s.order),
                        usize::from(component.order),
                    ),
                ] {
                    packet_config::check(
                        format_args!("components[0].hoa.salient[{i}].{field}"),
                        declared,
                        value as u64,
                        "cookie",
                        &mut rejected,
                    );
                }
            }
        }
        if shape.ambient_components == 0 {
            packet_config::check(
                "components[0].hoa.ambient_selection_present",
                hoa.ambient_selection_present,
                false,
                "cookie",
                &mut rejected,
            );
        }
        let indices = shape.ambient_indices();
        let declared = hoa.ambient_selection.as_ref();
        if declared.is_none_or(|v| v.len() != indices.len())
            || indices.iter().any(|&v| v >= shape.recovery_slots)
            || indices.windows(2).any(|w| w[0] >= w[1])
        {
            let position = hoa.ambient_selection_present.map_or(0, |f| f.bit_offset);
            rejected.push(format!("components[0].hoa.ambient_selection={} at cookie bit {position} (expected {} strictly increasing distinct indices below {})", crate::record::FieldValue::from(indices), shape.ambient_components, shape.recovery_slots));
        }
        for (i, &kind) in shape.transport_types.iter().enumerate() {
            if !matches!(kind, 0 | 1 | 3 | 6) {
                rejected.push(format!("components[0].hoa.tce[{i}].type={kind} is not a supported HOA transport element"));
            }
            packet_config::check(
                format_args!("components[0].hoa.tce[{i}].type"),
                hoa.tce_types.get(i).copied(),
                u64::from(kind),
                "cookie",
                &mut rejected,
            );
        }
        let ancillary = &config.ancillary;
        let scene = ancillary.audio_scenes_present.is(true);
        let drc = DrcContext::for_channels(config, channels);
        shape.shared_configuration |= drc
            .configuration
            .as_ref()
            .is_some_and(|c| c.shared_parameters.is_some());
        if scene {
            rejected.extend(packet_config::neutral_scene(
                &ancillary.audio_scenes,
                "cookie",
            ));
        } else {
            packet_config::check(
                "ancillary.audio_scenes_present",
                ancillary.audio_scenes_present,
                false,
                "cookie",
                &mut rejected,
            );
        }
        rejected.extend(config.status_rejection());
        let configuration = PacketConfiguration {
            scene_present: scene,
            rejection: (!rejected.is_empty()).then(|| rejected.join("; ")),
            syntax_rejection: (!rejected.is_empty()).then(|| rejected.join("; ")),
        };
        let transport = ChannelFrameContext::hoa_transport(
            config.cookie_sha256.clone(),
            configuration,
            drc,
            shape.clone(),
        );
        Self {
            transport,
            configuration: shape,
        }
    }
    /// Whether the configuration is supported.
    pub fn is_supported(&self) -> bool {
        self.transport.is_supported()
    }
    /// Why the configuration is not supported, if it is not.
    pub fn rejection(&self) -> Option<&str> {
        self.transport.rejection()
    }
    /// Output channels (HOA coefficients).
    pub fn channel_count(&self) -> u32 {
        u32::from(self.configuration.channels)
    }
    /// Sample rate in Hz.
    pub fn sample_rate_hz(&self) -> u64 {
        self.configuration.sample_rate_hz
    }
    /// The rate whose scale-factor band tables this stream uses.
    pub fn sfb_sample_rate_hz(&self) -> u64 {
        super::sfb::rate(self.sample_rate_hz()).sfb_rate
    }
    /// Whether the cookie uses the shared configuration syntax.
    pub fn shared_configuration_enabled(&self) -> bool {
        self.configuration.shared_configuration
    }
    /// SHA-256 of the cookie.
    pub fn cookie_sha256(&self) -> &str {
        self.transport.cookie_sha256()
    }
    /// The output HOA layout.
    pub fn channel_layout(&self) -> &ChannelLayout {
        self.transport.channel_layout().expect("fixed HOA layout")
    }
    /// Whether a source layout precedes the HOA recovery.
    pub fn source_layout_enabled(&self) -> bool {
        self.configuration.source_layout.extended
    }
    /// The static core-carrier remapping, if declared.
    pub fn static_remapping(&self) -> Option<&super::HoaStaticRemapping> {
        self.configuration.static_remapping.as_deref()
    }
    /// Source normalization when identified by a tagged layout or explicit ACN labels.
    pub fn source_normalization(&self) -> Option<&'static str> {
        self.configuration.source_layout.normalization()
    }
    /// Largest embedded preroll accepted.
    pub fn maximum_preroll_bytes(&self) -> u64 {
        self.transport.maximum_preroll_bytes()
    }
    /// The cookie's profile.
    pub fn profile_id(&self) -> u8 {
        self.configuration.profile_id
    }
    /// The cookie's level.
    pub fn level_id(&self) -> u8 {
        self.configuration.level_id
    }
    /// Whether the overall order is outside 1–3 (expanded-orders profile).
    pub fn expanded_orders(&self) -> bool {
        self.configuration.expanded_orders()
    }
    /// Salient descriptor quantization width.
    pub fn quantization_bits(&self) -> u8 {
        self.configuration.quantization_bits
    }
    /// Whether salient descriptors use a width other than 6 bits.
    pub fn quantization_extended(&self) -> bool {
        self.configuration.quantization_extended()
    }
    /// Number of salient components.
    pub fn salient_components(&self) -> usize {
        usize::from(self.configuration.salient_components)
    }
    /// Whether the ambient component count differs from the qualified default.
    pub fn ambient_count_extended(&self) -> bool {
        self.configuration.ambient_count_extended()
    }
    /// Number of ambient components.
    pub fn ambient_components(&self) -> usize {
        usize::from(self.configuration.ambient_components)
    }
    /// Core (SQ-coded) channels.
    pub fn core_channels(&self) -> usize {
        usize::from(self.configuration.core_channels)
    }
    /// Transport carriers, including extension elements.
    pub fn transport_channels(&self) -> usize {
        usize::from(self.configuration.transport_channels)
    }
    /// Cookie elements in wire order, with each element's carrier range.
    pub fn transport_elements(&self) -> &[super::ElementConfiguration] {
        self.transport.elements()
    }
    /// The declared overall order.
    pub fn order(&self) -> u8 {
        self.configuration.order
    }
    /// Whether the cookie declares a complete order, rather than an explicit dimension.
    pub fn full_order(&self) -> bool {
        self.configuration.full_order
    }
    /// The spatial control flags.
    pub fn spatial_controls(&self) -> super::HoaSpatialControls {
        self.configuration.controls
    }
    /// Whether the spatial controls select the spatial-controls profiles.
    pub fn controls_extended(&self) -> bool {
        self.configuration.controls_extended()
    }
    /// The order of the output layout.
    pub fn output_order(&self) -> u8 {
        (self.configuration.channels - 1).isqrt()
    }
    /// Coefficients in the recovery domain.
    pub fn recovery_slot_count(&self) -> usize {
        usize::from(self.configuration.recovery_slots)
    }
    /// Effective frequency bands; every dynamic frame still carries eight mapping rows.
    pub fn dynamic_subband_count(&self) -> Option<usize> {
        self.configuration.dynamic_subbands.map(usize::from)
    }
    /// Whether frames carry a dynamic selection.
    pub fn dynamic_selection_enabled(&self) -> bool {
        self.configuration.dynamic_method.is_some()
    }
    /// Whether dynamic selection runs in a domain other than the qualified
    /// 16-coefficient full order.
    pub fn dynamic_domains_extended(&self) -> bool {
        self.configuration.dynamic_domains_extended()
    }
    /// Arithmetic profile of the recovery stage.
    pub fn recovery_numeric_profile(&self) -> &'static str {
        self.configuration.recovery_numeric_profile()
    }
    /// Arithmetic profile of the whole HOA path.
    pub fn numeric_profile(&self) -> &'static str {
        self.configuration.numeric_profile()
    }
    /// Whether the ambient selection is static.
    pub fn static_ambient_enabled(&self) -> bool {
        self.configuration.static_ambient
    }
    /// Whether the transport differs from one SQ carrier per output coefficient.
    pub fn transport_extended(&self) -> bool {
        self.configuration.transport_extended()
    }
    /// How ambient contributions combine with salient recovery.
    pub fn ambient_combination(&self) -> super::AmbientCombination {
        self.configuration.ambient_combination
    }
    /// The ambient coefficient indices.
    pub fn ambient_selection(&self) -> &[u8] {
        self.configuration.ambient_indices()
    }
    /// The ambient transform mode.
    pub fn ambient_transform(&self) -> AmbientTransform {
        self.configuration.ambient_transform
    }
    /// Actual-length component configurations; empty only when there is no salient.
    pub fn salient_component_configurations(&self) -> &[SalientComponentConfiguration] {
        &self.configuration.salient_configurations
    }
    /// Legacy five-component view. `None` also means a different component count;
    /// use `salient_component_configurations` to distinguish it from no salient.
    pub fn salient_subband_counts(&self) -> Option<[usize; 5]> {
        let components: &[SalientComponentConfiguration; 5] =
            self.salient_component_configurations().try_into().ok()?;
        Some(components.map(|c| c.subband_count))
    }
    /// Cookie spatial partition, independent of the dynamic selection partition.
    pub fn salient_partition_method(&self) -> Option<u8> {
        (self.configuration.salient_components != 0)
            .then_some(self.configuration.salient_partition_method)
    }
    /// Legacy five-component orders, distinct from the overall/output order.
    /// For other counts use `salient_component_configurations`.
    pub fn salient_component_orders(&self) -> Option<[u8; 5]> {
        let components: &[SalientComponentConfiguration; 5] =
            self.salient_component_configurations().try_into().ok()?;
        Some(components.map(|c| c.order))
    }
    /// Whether salient components use orders, counts or widths beyond the
    /// qualified five order-3 components.
    pub fn component_orders_extended(&self) -> bool {
        self.configuration.component_orders_extended()
    }
    /// Per-component order information, when component orders are extended.
    /// Returns `None` when the cookie needs dictionaries above the supported order.
    pub fn component_order_info(&self) -> Option<Vec<super::SalientComponentOrderInfo>> {
        self.configuration.component_order_info()
    }
    /// Arithmetic profile of salient descriptors, when there are any.
    pub fn descriptor_numeric_profile(&self) -> Option<&'static str> {
        (self.configuration.salient_components != 0)
            .then(|| self.configuration.descriptor_numeric_profile())
    }
    /// State profile of the selected HOA path.
    pub fn state_profile(&self) -> &'static str {
        self.configuration.state_profile()
    }
    /// The DRC state a stream starts from.
    pub fn initial_drc_state(&self) -> DrcState {
        self.transport.initial_state()
    }
}

/// Ambient keeps its global SD mode; salient also retains descriptor history.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct HoaState {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    /// The in-frame configuration in effect, once one was received.
    pub frame_configuration: Option<super::hoa_controls::HoaFrameConfiguration>,
    /// The last frame's global spatial coding mode.
    pub last_global_coding_mode: u8,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    /// Salient descriptor history.
    pub salient: Option<Box<super::hoa_salient::SalientState>>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    /// The last per-frame ambient transform index.
    pub last_ambient_transform: Option<u8>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    /// The last dynamic selection mapping (rows of target coefficients).
    pub last_dynamic_mapping: Option<Vec<Vec<u8>>>,
}

/// One frame's HOA spatial syntax.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct HoaSpatialData {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub controls: Option<super::HoaSpatialControls>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub frame_configuration: Option<super::HoaFrameConfigurationReport>,
    pub start_bit_offset: usize,
    pub end_bit_offset: usize,
    pub single_coding_mode: bool,
    pub coding_mode: Option<u8>,
    pub effective_global_coding_mode: u8,
    pub ambient_indices: Vec<u8>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub salient: Option<super::hoa_salient::SalientSpatialData>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub ambient: Option<StaticAmbientData>,
}
/// One recovered HOA coefficient's spectrum.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct HoaCoefficientSpectrum {
    pub acn_index: u8,
    pub scaled: Vec<f32>,
}
/// One recovery-domain slot's spectrum.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct RecoverySlotSpectrum {
    pub slot_index: u8,
    pub scaled: Vec<f32>,
}
/// Transport and output mapping of a mixed salient/ambient frame.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct HoaMixedMapping {
    pub ambient_transport_channels: Vec<u8>,
    pub salient_transport_channels: Vec<u8>,
    pub ambient_output_coefficients: Vec<u8>,
    pub unused_transport_channels: Vec<u8>,
    pub descriptor_numeric_profile: String,
}
/// The HOA part of a packet report.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct HoaFrameInfo {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub static_remapping: Option<super::HoaStaticRemapping>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub source_layout: Option<super::HoaSourceLayoutData>,
    pub numeric_profile: String,
    pub order: u8,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub full_order: Option<bool>,
    pub channel_order: String,
    pub normalization: String,
    pub coefficient_count: usize,
    pub core_channels: usize,
    pub transport_channels: usize,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub transport_profile: Option<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub transport_format_sha256: Option<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub transport_element_count: Option<usize>,
    pub common_window: Option<u8>,
    pub spatial: Option<HoaSpatialData>,
    pub hoa_complete: bool,
    pub spectral_stage: String,
    pub channels_after_hoa: Vec<HoaCoefficientSpectrum>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub mixed: Option<HoaMixedMapping>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub output_order: Option<u8>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub output_coefficient_count: Option<usize>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub dynamic_selection: Option<super::hoa_dynamic::DynamicSelectionData>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub additive: Option<super::hoa_additive::HoaAdditiveData>,
}
impl Default for HoaFrameInfo {
    fn default() -> Self {
        Self {
            static_remapping: None,
            source_layout: None,
            numeric_profile: NUMERIC_PROFILE.into(),
            order: 3,
            full_order: None,
            channel_order: "ACN".into(),
            normalization: "SN3D".into(),
            coefficient_count: 16,
            core_channels: 16,
            transport_channels: 16,
            transport_profile: None,
            transport_format_sha256: None,
            transport_element_count: None,
            common_window: None,
            spatial: None,
            hoa_complete: false,
            spectral_stage: "hoa_coefficients_before_synthesis".into(),
            channels_after_hoa: vec![],
            mixed: None,
            output_order: None,
            output_coefficient_count: None,
            dynamic_selection: None,
            additive: None,
        }
    }
}
/// The packet report of an HOA packet.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[allow(missing_docs)]
pub struct HoaPacketReport {
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub packet: ChannelPacketReport,
}
impl HoaPacketReport {
    /// The HOA part of the report.
    pub fn hoa(&self) -> &HoaFrameInfo {
        self.packet.hoa.as_ref().expect("HOA parser report")
    }
}

/// Parse one outer packet, including embedded preroll, from initial HOA/DRC
/// state. This is an initial-packet entry point, not random access to differential
/// salient frames. Use `parse-packets --depth hoa` for stateful report sequences
/// and `Decoder` for sequential PCM.
pub fn parse_hoa_packet(
    context: &HoaFrameContext,
    packet: &[u8],
) -> Result<HoaPacketReport, ParseError> {
    parse_hoa_packet_with_state(
        context,
        packet,
        &mut context.initial_drc_state(),
        &mut HoaState::default(),
    )
}
/// Parse one outer packet, continuing and updating the DRC and HOA state (left
/// unchanged on error).
pub fn parse_hoa_packet_with_state(
    context: &HoaFrameContext,
    packet: &[u8],
    drc: &mut DrcState,
    state: &mut HoaState,
) -> Result<HoaPacketReport, ParseError> {
    parse_hoa_packet_with_mode(context, packet, drc, state, super::ParseMode::Report)
}
pub(crate) fn parse_hoa_packet_with_mode(
    context: &HoaFrameContext,
    packet: &[u8],
    drc: &mut DrcState,
    state: &mut HoaState,
    mode: super::ParseMode,
) -> Result<HoaPacketReport, ParseError> {
    super::channels::parse_hoa_transport(&context.transport, packet, drc, state, mode)
        .map(|packet| HoaPacketReport { packet })
}

pub(super) fn spatial(
    parser: &mut Parser<'_>,
    state: &mut HoaState,
    configuration: &HoaConfiguration,
    block: u8,
) -> Result<HoaSpatialData, ParseError> {
    let start = parser.bits.position();
    // Static selection comes from the cookie. A per-frame transform always
    // consumes its selector, even when every transport SCE is absent.
    let ambient = if configuration.static_ambient {
        let (index, source, begin, end) = match configuration.ambient_transform {
            AmbientTransform::Disabled => (3, "disabled", None, None),
            AmbientTransform::Fixed { index } => (index, "cookie", None, None),
            AmbientTransform::PerFrame => {
                let begin = parser.bits.position();
                let index = parser.take("hoa.ambient.transform_index", 2)? as u8;
                (index, "frame", Some(begin), Some(parser.bits.position()))
            }
        };
        state.last_ambient_transform = Some(index);
        Some(StaticAmbientData {
            explicit_selection: configuration.explicit_ambient_selection,
            selection: configuration.ambient_indices().to_vec(),
            transform_config: configuration.ambient_transform,
            effective_index: index,
            index_source: source.into(),
            index_start_bit_offset: begin,
            index_end_bit_offset: end,
            channels_after_transform: vec![],
        })
    } else {
        None
    };
    let single = parser.flag("hoa.spatial.single_coding_mode")?;
    let mode = if single {
        let position = parser.bits.position();
        let mode = parser.take("hoa.spatial.coding_mode", 3)? as u8;
        if mode >= 6 {
            return Err(ParseError::new(
                position,
                "hoa-coding-mode",
                "global spatial coding mode must be 0..5",
            ));
        }
        state.last_global_coding_mode = mode;
        Some(mode)
    } else {
        None
    };
    let descriptors = if configuration.salient_components != 0 {
        Some(super::hoa_salient::read(
            parser,
            mode,
            block,
            state.salient.get_or_insert_with(|| {
                Box::new(super::hoa_salient::SalientState::with_dimensions(
                    configuration.salient_dimensions(),
                    configuration
                        .salient_configurations
                        .iter()
                        .map(|c| c.subband_count)
                        .collect::<Vec<_>>(),
                ))
            }),
            configuration,
        )?)
    } else {
        None
    };
    Ok(HoaSpatialData {
        controls: configuration
            .controls_extended()
            .then_some(configuration.controls),
        frame_configuration: None,
        start_bit_offset: start,
        end_bit_offset: parser.bits.position(),
        single_coding_mode: single,
        coding_mode: mode,
        effective_global_coding_mode: state.last_global_coding_mode,
        ambient_indices: configuration.ambient_indices().to_vec(),
        salient: descriptors,
        ambient,
    })
}

pub(super) fn restore(
    report: &ChannelPacketReport,
    configuration: &HoaConfiguration,
) -> Result<Vec<RecoverySlotSpectrum>, ParseError> {
    // P^-1 I P = I for the qualified identity ambient map, including the
    // native short-window transpose pair. No unverified matrix or extra gain.
    let sources = super::hoa_transport::spectra(report)?;
    let mut result = Vec::with_capacity(usize::from(configuration.recovery_slots));
    for index in 0..usize::from(configuration.recovery_slots) {
        let scaled = if !configuration.static_ambient
            && index < usize::from(configuration.ambient_components)
        {
            sources
                .get(index)
                .expect("qualified ambient carrier")
                .to_vec()
        } else {
            vec![
                if configuration.controls.flag_a {
                    0.
                } else {
                    super::hoa_controls::mean(index) as f32
                };
                1024
            ]
        };
        if scaled.len() != 1024 || scaled.iter().any(|v| !v.is_finite()) {
            return Err(ParseError::new(
                report.frame.stop_bit_offset,
                "hoa-numeric",
                "invalid ambient spectrum",
            ));
        }
        result.push(RecoverySlotSpectrum {
            slot_index: index as u8,
            scaled: scaled
                .into_iter()
                .map(|v| if v == 0. { 0. } else { v })
                .collect(),
        });
    }
    Ok(result)
}

pub(crate) fn salient_state_new(
    dimensions: &[usize],
    counts: &[usize],
) -> super::SalientState {
    super::SalientState::with_dimensions(dimensions, counts)
}
pub(crate) fn salient_history_mut(state: &mut super::SalientState) -> &mut [Vec<Vec<f64>>] {
    &mut state.history
}
pub(crate) fn salient_finish_active(
    state: &mut super::SalientState,
    active: &[SalientComponentConfiguration],
    packet_sha256: &str,
) {
    state.finish_active_components(active, packet_sha256);
}

/// Container/decoder dispatch uses the ASC discriminator, not channel count.
pub enum DecodedFrameContext {
    /// A mono or multichannel stream.
    Channels(ChannelFrameContext),
    /// A single-ASC HOA stream.
    Hoa(HoaFrameContext),
    /// A composite stream.
    Stream(Box<super::StreamFrameContext>),
}
impl DecodedFrameContext {
    /// Parse `cookie` and select the context.
    pub fn from_cookie(cookie: &[u8]) -> Result<Self, ParseError> {
        Self::from_config(&config::Config::parse(cookie)?)
    }
    /// Select the context for a parsed configuration.
    pub fn from_config(config: &config::Config) -> Result<Self, ParseError> {
        if config.is_composite() {
            return super::StreamFrameContext::from_config(config)
                .map(|c| Self::Stream(Box::new(c)));
        }
        if config.component(0).kind.is(2) {
            Ok(Self::Hoa(HoaFrameContext::from_config(config)))
        } else {
            Ok(Self::Channels(ChannelFrameContext::from_config(config)))
        }
    }
    /// Why the configuration is not supported, if it is not.
    pub fn rejection(&self) -> Option<&str> {
        match self {
            Self::Channels(c) => c.rejection(),
            Self::Hoa(c) => c.rejection(),
            Self::Stream(c) => c.rejection(),
        }
    }
    /// Sample rate in Hz.
    pub fn sample_rate_hz(&self) -> u64 {
        match self {
            Self::Channels(c) => c.sample_rate_hz(),
            Self::Hoa(c) => c.sample_rate_hz(),
            Self::Stream(c) => c.sample_rate_hz(),
        }
    }
    /// Output channels.
    pub fn channel_count(&self) -> u32 {
        match self {
            Self::Channels(c) => c.channel_count(),
            Self::Hoa(c) => c.channel_count(),
            Self::Stream(c) => c.channel_count(),
        }
    }
    /// The output layout, for qualified layouts.
    pub fn channel_layout(&self) -> Option<&ChannelLayout> {
        match self {
            Self::Channels(c) => c.channel_layout(),
            Self::Hoa(c) => Some(c.channel_layout()),
            Self::Stream(c) => Some(c.channel_layout()),
        }
    }
}
