//! Qualified discrete layouts; not a channel-count-derived generic mapping.
pub(crate) const EXTENDED_PROFILE: &str = "apac-channel-layout-v2";
pub(crate) const SURROUND916_PROFILE: &str = "apac-channel-layout-v3";

pub struct Layout {
    pub family: u64,
    pub level: u64,
    pub types: &'static [u8],
    pub labels: &'static [&'static str],
    pub name: &'static str,
    pub preroll_bytes: u64,
}

/// The canonical discrete layout for a channel count, keyed by its default
/// layout family. Used where only the channel count is known.
pub fn layout(channels: u64) -> Option<Layout> {
    let default_family = match channels {
        1 => 100,
        2 => 101,
        6 => 121,
        8 => 128,
        12 => 192,
        16 => 193,
        24 => 204,
        _ => return None,
    };
    layout_tagged(default_family, channels)
}

/// A discrete layout by its declared CoreAudio layout family and channel count.
///
/// The family is the high 16 bits of the channel-layout tag the cookie's
/// GlobalConfig declares (`components[0].layout_family`). One channel count can
/// name several families with different channel orders: MPEG_5_1_A (121,
/// `L R C LFE Ls Rs`) versus MPEG_5_1_D (124, `C L R Ls Rs LFE`), and 7.1 (128)
/// versus Atmos 5.1.2 (194, height channels instead of rear surrounds).
///
/// Capacities of the count-default families were read after AudioCodecs 7.0
/// ASP initialization at both rates.
/// Component SHA-256: 826948774145d657788f3101cf36ad1103c230e9bb3712cb65bc56763fd297dd.
/// The 124 and 194 rows are not measured that way; see their comments.
pub fn layout_tagged(family: u64, channels: u64) -> Option<Layout> {
    let (level, types, labels, name, preroll_bytes): (u64, &[u8], &[&str], &str, u64) =
        match (family, channels) {
            (100, 1) => (0, &[0], &["Mono"], "Mono", 2048),
            (101, 2) => (0, &[1], &["L", "R"], "Stereo", 4096),
            (121, 6) => (
                1,
                &[1, 0, 3, 1],
                &["L", "R", "C", "LFE", "Ls", "Rs"],
                "Surround51",
                12288,
            ),
            // MPEG_5_1_D. Unverified: the element grouping (SCE CPE CPE LFE) and
            // labels follow the tag's channel order C L R Ls Rs LFE, not a
            // decoded stream; level and capacity are copied from MPEG_5_1_A.
            // A cookie with other elements fails the tce checks instead of
            // decoding in this order.
            (124, 6) => (
                1,
                &[0, 1, 1, 3],
                &["C", "L", "R", "Ls", "Rs", "LFE"],
                "Surround51D",
                12288,
            ),
            (128, 8) => (
                2,
                &[1, 0, 3, 1, 1],
                &["L", "R", "C", "LFE", "Ls", "Rs", "Rls", "Rrs"],
                "Surround71",
                16384,
            ),
            // Atmos_5_1_2: the two extra channels are front height, not rear
            // surround. Elements and level 2 match a CarPlay cookie (APAC index
            // 66); the capacity is copied from 7.1, not measured.
            (194, 8) => (
                2,
                &[1, 0, 3, 1, 1],
                &["L", "R", "C", "LFE", "Ls", "Rs", "Vhl", "Vhr"],
                "Surround512",
                16384,
            ),
            (192, 12) => (
                3,
                &[1, 0, 3, 1, 1, 1, 1],
                &[
                    "L", "R", "C", "LFE", "Ls", "Rs", "Rls", "Rrs", "Vhl", "Vhr", "Ltr", "Rtr",
                ],
                "Surround714",
                24576,
            ),
            (193, 16) => (
                4,
                &[1, 0, 3, 1, 1, 1, 1, 1, 1],
                &[
                    "L", "R", "C", "LFE", "Ls", "Rs", "Rls", "Rrs", "Lw", "Rw", "Vhl", "Vhr",
                    "Ltm", "Rtm", "Ltr", "Rtr",
                ],
                "Surround916",
                32768,
            ),
            // Public ChannelLayoutForTag returns labels 35/36 (Lw/Rw), despite
            // the SDK's CICP_13 comment saying Lc/Rc. Preserve the tagged order.
            (204, 24) => (
                4,
                &[1, 0, 3, 1, 1, 0, 3, 1, 1, 0, 0, 1, 1, 0, 0, 1],
                &[
                    "Lw", "Rw", "C", "LFE2", "Rls", "Rrs", "L", "R", "Cs", "LFE3", "Lss", "Rss",
                    "Vhl", "Vhr", "Vhc", "Ts", "Ltr", "Rtr", "Ltm", "Rtm", "Ctr", "Cb", "Lb", "Rb",
                ],
                "Surround222",
                49152,
            ),
            _ => return None,
        };
    Some(Layout {
        family,
        level,
        types,
        labels,
        name,
        preroll_bytes,
    })
}

pub(crate) fn profile(layout_tag: u32) -> Option<&'static str> {
    match (layout_tag >> 16, layout_tag & 0xffff) {
        (192, 12) | (204, 24) => Some(EXTENDED_PROFILE),
        (193, 16) => Some(SURROUND916_PROFILE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_families_distinguish_same_channel_counts() {
        // 5.1: MPEG_5_1_A (L R C LFE Ls Rs) vs MPEG_5_1_D (C L R Ls Rs LFE).
        let a = layout_tagged(121, 6).unwrap();
        let d = layout_tagged(124, 6).unwrap();
        assert_eq!(a.family, 121);
        assert_eq!(d.family, 124);
        assert_eq!(a.labels, &["L", "R", "C", "LFE", "Ls", "Rs"]);
        assert_eq!(d.labels, &["C", "L", "R", "Ls", "Rs", "LFE"]);
        assert_eq!(a.types.iter().map(|&t| if t == 1 { 2 } else { 1 }).sum::<u64>(), 6);
        assert_eq!(d.types.iter().map(|&t| if t == 1 { 2 } else { 1 }).sum::<u64>(), 6);

        // 8 channels: 7.1 (rear surrounds) vs Atmos 5.1.2 (height).
        let surround71 = layout_tagged(128, 8).unwrap();
        let atmos512 = layout_tagged(194, 8).unwrap();
        assert_eq!(surround71.family, 128);
        assert_eq!(atmos512.family, 194);
        assert_eq!(surround71.labels, &["L", "R", "C", "LFE", "Ls", "Rs", "Rls", "Rrs"]);
        assert_eq!(atmos512.labels, &["L", "R", "C", "LFE", "Ls", "Rs", "Vhl", "Vhr"]);
        // Same element grouping; only the semantic position of the last pair differs.
        assert_eq!(atmos512.types, surround71.types);

        // The count-based default still names the canonical family per count.
        assert_eq!(layout(6).unwrap().family, 121);
        assert_eq!(layout(8).unwrap().family, 128);
        // A family with the wrong count is no layout.
        assert!(layout_tagged(194, 6).is_none());
        assert!(layout_tagged(124, 8).is_none());
    }

    /// The magic cookie of a CarPlay APAC stream (APAP field 18, offer index
    /// 66), captured from an iPhone: it declares family 194 at bit 187.
    const CARPLAY_512_COOKIE: [u8; 34] = [
        0x00, 0x00, 0x00, 0x22, 0x64, 0x61, 0x70, 0x61, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x7c,
        0x81, 0x80, 0x10, 0x04, 0x20, 0x00, 0x52, 0x19, 0x20, 0x18, 0x40, 0x01, 0x34, 0x03, 0x20,
        0xe0, 0x06, 0x46, 0x00,
    ];

    #[test]
    fn a_carplay_512_cookie_opens_as_atmos_512() {
        let config = crate::Config::parse(&CARPLAY_512_COOKIE).unwrap();
        let context = crate::frame::ChannelFrameContext::from_config(&config);
        assert_eq!(context.rejection(), None);
        assert_eq!(context.channel_labels(), ["L", "R", "C", "LFE", "Ls", "Rs", "Vhl", "Vhr"]);
        assert_eq!(context.channel_layout().unwrap().tag, (194 << 16) | 8);
        let decoder = crate::Decoder::new(&config).unwrap();
        assert_eq!(decoder.info().channel_count, 8);
        assert_eq!(decoder.info().sample_rate_hz, 48000);
    }
}
