//! Layout types and identities shared by the decoder and its reports.
use crate::prelude::*;
use sha2::{Digest, Sha256};

/// `schema_version` of every JSON/JSONL record the tools write.
pub const SCHEMA_VERSION: u32 = 1;

/// Lowercase hexadecimal SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
/// One channel of a described layout, as Core Audio's
/// `AudioChannelDescription`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChannelDescription {
    /// The channel label.
    pub label: u32,
    /// Coordinate flags.
    pub flags: u32,
    /// Coordinates, interpreted per `flags`.
    pub coordinates: [f32; 3],
}
/// The output channel layout, as Core Audio's `AudioChannelLayout` plus
/// ambisonic properties for HOA layouts.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChannelLayout {
    /// Layout tag: the family in the high 16 bits, the channel count in the low.
    pub tag: u32,
    /// Channel bitmap (zero for tagged layouts).
    pub bitmap: u32,
    /// Channel descriptions (empty for tagged layouts).
    pub descriptions: Vec<ChannelDescription>,
    /// Presentation name; not part of [`ChannelLayout::equivalent`].
    pub name: Option<String>,
    /// Ambisonic order of a full-sphere HOA layout.
    pub ambisonic_order: Option<u32>,
    /// Ambisonic channel ordering (`"ACN"`) of an HOA layout.
    pub ambisonic_channel_order: Option<String>,
    /// Ambisonic normalization (`"SN3D"` or `"N3D"`) of an HOA layout.
    pub ambisonic_normalization: Option<String>,
}
impl ChannelLayout {
    /// Names are presentation strings; numerical layout semantics determine equality.
    pub fn equivalent(&self, other: &Self) -> bool {
        self.tag == other.tag
            && self.bitmap == other.bitmap
            && self.descriptions == other.descriptions
            && self.ambisonic_order == other.ambisonic_order
            && self.ambisonic_channel_order == other.ambisonic_channel_order
            && self.ambisonic_normalization == other.ambisonic_normalization
    }
    /// A tagged layout; HOA families (190 SN3D, 191 N3D) also get their
    /// ambisonic properties.
    pub fn tagged(tag: u32, channels: u32, name: Option<String>) -> Self {
        let hoa = tag >> 16 == 190 || tag >> 16 == 191;
        let root = channels.isqrt();
        Self {
            tag,
            bitmap: 0,
            descriptions: vec![],
            name,
            ambisonic_order: (hoa && root > 0 && root * root == channels).then(|| root - 1),
            ambisonic_channel_order: hoa.then(|| "ACN".into()),
            ambisonic_normalization: hoa
                .then(|| if tag >> 16 == 190 { "SN3D" } else { "N3D" }.into()),
        }
    }
    /// The qualified discrete layout for a channel count (Mono, Stereo, 5.1,
    /// 7.1, 7.1.4, 9.1.6 and 22.2), tagged with its layout family; `None` for any
    /// other count, which only a qualified HOA configuration can carry.
    pub fn discrete(channels: u32) -> Option<Self> {
        let layout = crate::channel_layout::layout(u64::from(channels))?;
        Some(Self::tagged(
            ((layout.family as u32) << 16) | channels,
            channels,
            Some(layout.name.into()),
        ))
    }
    /// The qualified discrete layout for a layout family and channel count,
    /// including the families that share a count with the default
    /// (MPEG_5_1_D 124, Atmos 5.1.2 194); `None` for any other pair.
    pub fn discrete_tagged(family: u32, channels: u32) -> Option<Self> {
        let layout =
            crate::channel_layout::layout_tagged(u64::from(family), u64::from(channels))?;
        Some(Self::tagged(
            (family << 16) | channels,
            channels,
            Some(layout.name.into()),
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn integer_square_root_matches_the_former_float_root() {
        let former = |n: u32| (f64::from(n)).sqrt() as u32;
        let squares = (1..=u32::from(u16::MAX)).flat_map(|k| [k * k - 1, k * k, k * k + 1]);
        for n in (0..=1 << 20).chain(squares).chain([u32::MAX]) {
            assert_eq!(n.isqrt(), former(n), "{n}");
        }
    }
    #[test]
    fn discrete_layouts_match_the_tagged_family_layouts() {
        use super::ChannelLayout;
        for channels in 0..=256u32 {
            let former = crate::channel_layout::layout(u64::from(channels)).map(|layout| {
                ChannelLayout::tagged(
                    ((layout.family as u32) << 16) | channels,
                    channels,
                    Some(layout.name.into()),
                )
            });
            assert_eq!(ChannelLayout::discrete(channels), former, "{channels}");
        }
        assert_eq!(ChannelLayout::discrete(2).unwrap().tag, (101 << 16) | 2);
    }

    #[test]
    fn sixteen_discrete_channels_are_distinct_from_third_order_hoa() {
        use super::ChannelLayout;
        let discrete = ChannelLayout::discrete(16).unwrap();
        let hoa = ChannelLayout::tagged((190 << 16) | 16, 16, None);
        assert_eq!(discrete.tag, (193 << 16) | 16);
        assert_eq!(discrete.ambisonic_order, None);
        assert_eq!(discrete.ambisonic_channel_order, None);
        assert_eq!(discrete.ambisonic_normalization, None);
        assert_eq!(hoa.ambisonic_order, Some(3));
        assert!(!discrete.equivalent(&hoa));
    }
}
