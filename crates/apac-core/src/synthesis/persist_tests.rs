//! Saved checkpoints restore exactly the state they were taken from, in a
//! decoder built later from the same cookie; their encoding is canonical;
//! and damaged, foreign, malformed or unsupported input is rejected without
//! panicking.
use crate::config::PositionSyntax;
use crate::frame::{
    DrcSequenceParameters, DrcState, SceneGraphState,
    drc::{DrcConfiguration, DrcNode, DrcParameters},
};
use crate::prelude::*;
use crate::record::{ConfigField, DigestUnit, FieldValue};
use crate::synthesis::{
    Checkpoint, Decoder, StreamKind,
    checkpoint_tests::{pcm, snapshot, streams},
    drc_tests,
};
use sha2::{Digest, Sha256};

fn discrete(decoder: &Decoder) -> bool {
    matches!(
        decoder.info().kind,
        StreamKind::Stereo | StreamKind::Channels
    )
}
/// The checkpoint before every packet and after the last one.
fn checkpoints(decoder: &mut Decoder, packets: &[Vec<u8>]) -> Vec<Checkpoint> {
    let mut out = vec![decoder.checkpoint()];
    for packet in packets {
        // Failing packets leave the state, and so the checkpoint, unchanged.
        let _ = decoder.advance(packet);
        out.push(decoder.checkpoint());
    }
    out
}
fn reject(decoder: &Decoder, saved: &[u8], message: &str) {
    let error = decoder.load_checkpoints(saved).unwrap_err();
    assert_eq!(
        (error.operation, error.message.as_str()),
        ("SQ decoder", message)
    );
}
fn reseal(mut body: Vec<u8>) -> Vec<u8> {
    let trailer = Sha256::digest(&body);
    body.extend_from_slice(&trailer);
    body
}
/// The synthetic DRC stream: in-band declarations, loudness-only headers,
/// embedded prerolls and packets that fail.
fn drc_stream() -> (Vec<u8>, Vec<Vec<u8>>) {
    use drc_tests::packet;
    let active = packet(true, None, None, false);
    let child = packet(true, Some((21, false, 0)), None, false);
    let absent = packet(false, None, None, false);
    let mut missing = packet(false, Some((77, false, 0)), None, false);
    missing.truncate(missing.len() - 2);
    let packets = vec![
        active.clone(),
        packet(true, Some((55, false, 0)), Some(&child), true),
        absent.clone(),
        missing,
        packet(true, Some((55, false, 0)), Some(&child), false),
        packet(true, None, Some(&active), false),
        packet(false, Some((99, true, 0)), None, false),
        absent,
        packet(true, Some((40, false, 0)), None, false),
    ];
    (drc_tests::cookie(), packets)
}

#[test]
fn saved_checkpoints_restore_like_the_originals_in_a_later_decoder() {
    let mut kinds = vec![];
    let mut fixtures = streams();
    let (cookie, packets) = drc_stream();
    fixtures.push(("drc".into(), cookie, packets));
    for (name, cookie, packets) in &fixtures {
        let mut sequential = Decoder::from_cookie(cookie).unwrap();
        let checkpoints = checkpoints(&mut sequential, packets);
        if !discrete(&sequential) {
            assert!(
                sequential.save_checkpoints(&checkpoints).is_none(),
                "{name}"
            );
            continue;
        }
        kinds.push(sequential.info().kind);
        let saved = sequential.save_checkpoints(&checkpoints).unwrap();
        // A decoder built separately from the same cookie, as in a later
        // run, loads them for itself and its clones.
        let later = Decoder::from_cookie(cookie).unwrap();
        let loaded = later.load_checkpoints(&saved).unwrap();
        assert_eq!(loaded.len(), checkpoints.len(), "{name}");
        assert_eq!(later.save_checkpoints(&loaded), Some(saved), "{name}");
        for (k, (original, loaded)) in checkpoints.iter().zip(&loaded).enumerate() {
            assert_eq!(format!("{loaded:?}"), format!("{original:?}"), "{name} {k}");
            let mut expected = sequential.clone();
            expected.restore(original).unwrap();
            let mut restored = later.clone();
            restored.restore(loaded).unwrap();
            assert_eq!(snapshot(&restored), snapshot(&expected), "{name} {k}");
            for (i, packet) in packets.iter().enumerate().skip(k).take(2) {
                let actual = restored.decode_vec(packet).map(pcm);
                assert_eq!(
                    actual,
                    expected.decode_vec(packet).map(pcm),
                    "{name} {k}/{i}"
                );
            }
            for packet in packets.iter().skip(k + 2) {
                assert_eq!(
                    restored.advance(packet),
                    expected.advance(packet),
                    "{name} {k}"
                );
            }
            assert_eq!(snapshot(&restored), snapshot(&expected), "{name} end {k}");
        }
        let error = sequential.clone().restore(&loaded[0]).unwrap_err();
        assert_eq!(error.message, "checkpoint belongs to a different decoder");
    }
    assert!(kinds.contains(&StreamKind::Stereo), "{kinds:?}");
    assert!(kinds.contains(&StreamKind::Channels), "{kinds:?}");
}

#[test]
fn shared_field_lists_and_declarations_are_stored_once() {
    let (cookie, packets) = drc_stream();
    let mut decoder = Decoder::from_cookie(&cookie).unwrap();
    let checkpoints = checkpoints(&mut decoder, &packets);
    assert_eq!(drc_tests::loudness(&decoder), 40);
    let saved = decoder.save_checkpoints(&checkpoints).unwrap();
    let single = decoder.save_checkpoints([&checkpoints[0]]).unwrap();
    assert!(saved.len() < single.len() * checkpoints.len() / 2);
    // A loudness header in every packet changes only where the declaration's
    // loudness came from: each checkpoint then adds that source, not another
    // copy of the declaration's fields.
    let mut large = full_state(decoder.drc.channels);
    let configuration = large.configuration.as_mut().unwrap();
    let fields = configuration.fields.clone();
    for _ in 0..20 {
        configuration.fields.extend(fields.iter().cloned());
    }
    decoder.drc = large.clone();
    let one = decoder
        .save_checkpoints([&decoder.checkpoint()])
        .unwrap()
        .len();
    let checkpoints: Vec<_> = (0..100u32)
        .map(|i| {
            let mut state = large.clone();
            let configuration = state.configuration.as_mut().unwrap();
            configuration.loudness_metadata_source_sha256 = format!("{i:064x}");
            decoder.drc = state;
            decoder.checkpoint()
        })
        .collect();
    let saved = decoder.save_checkpoints(&checkpoints).unwrap();
    assert!(
        one > 5000 && saved.len() < one + 100 * 500,
        "{} {one}",
        saved.len()
    );
    let loaded = decoder.load_checkpoints(&saved).unwrap();
    for (loaded, original) in loaded.iter().zip(&checkpoints) {
        assert_eq!(format!("{loaded:?}"), format!("{original:?}"));
    }
    assert_eq!(decoder.save_checkpoints(&loaded), Some(saved));
}

fn field(name: &str, value: FieldValue) -> ConfigField {
    ConfigField {
        name: name.into(),
        bit_offset: 7,
        bit_length: 9,
        value,
    }
}
/// A state with every encodable value kind and every field present that
/// these streams hold: all but a scene graph.
fn full_state(channels: u64) -> DrcState {
    let parameters = DrcParameters {
        coefficient_location: 1,
        gain_sequences: 2,
        gain_sets: 3,
        bands: 4,
        coding_profile: 5,
        interpolation: "linear".into(),
        full_frame: true,
        time_alignment: false,
        frame_samples: 1024,
        time_delta_min: 32,
    };
    let fields = vec![
        field("bool", FieldValue::Bool(true)),
        field("u64", FieldValue::U64(u64::MAX)),
        field("i64", FieldValue::I64(i64::MIN)),
        // Equal as report values, distinct as state.
        field("five", FieldValue::U64(5)),
        field("five", FieldValue::I64(5)),
        field("text", FieldValue::Str(Cow::Borrowed("text ü"))),
        field("u64s", FieldValue::U64s(vec![0, 1, u64::MAX])),
        field("i64s", FieldValue::I64s(vec![-1, 0, i64::MAX])),
        field(
            "bits",
            FieldValue::Digest {
                unit: DigestUnit::Bits,
                count: 13,
                sha256: "ab".into(),
            },
        ),
        field(
            "bytes",
            FieldValue::Digest {
                unit: DigestUnit::Bytes,
                count: 0,
                sha256: String::new(),
            },
        ),
    ];
    let node = |gain: i32, slope_index| DrcNode {
        gain_eighth_db: gain,
        time: -gain,
        gain_bit_offset: 3,
        gain_bit_length: usize::MAX,
        slope_index,
    };
    DrcState {
        channels,
        configuration: Some(DrcConfiguration {
            parameters: parameters.clone(),
            shared_parameters: Some(vec![DrcSequenceParameters {
                sequence_index: 0,
                gain_set_index: 1,
                parameters,
            }]),
            shared_coefficient_index: Some(2),
            shared_profile: Some("profile".into()),
            shared_format_sha256: Some("format".into()),
            source: "packet".into(),
            source_sha256: "source".into(),
            loudness_metadata_source: "cookie".into(),
            loudness_metadata_source_sha256: "loudness".into(),
            loudness_metadata: fields[..3].to_vec(),
            fields,
        }),
        previous_nodes: vec![node(12, Some(3)), node(-7, None)],
        previous_sequences: vec![vec![], vec![node(1, None)]],
        shared_syntax_used: true,
        scene_graph: None,
    }
}

#[test]
fn saved_drc_time_steps_obey_the_wire_range_in_every_sequence() {
    let mut decoder = Decoder::from_cookie(&drc_tests::cookie()).unwrap();
    for shared in [false, true] {
        for (step, valid) in [(0, false), (1, true), (2048, true), (2049, false)] {
            decoder.drc = full_state(decoder.drc.channels);
            let config = decoder.drc.configuration.as_mut().unwrap();
            let parameters = if shared {
                &mut config.shared_parameters.as_mut().unwrap()[0].parameters
            } else {
                &mut config.parameters
            };
            parameters.time_delta_min = step;
            let saved = decoder.save_checkpoints([&decoder.checkpoint()]).unwrap();
            if valid {
                assert!(decoder.load_checkpoints(&saved).is_ok());
            } else {
                reject(
                    &decoder,
                    &saved,
                    "saved checkpoints are malformed: DRC time step",
                );
            }
        }
    }
}

/// `cookie` declaring a scene graph of one position: static parent and
/// range, zero precisions, the absolute parent, no coordinates, rotation or
/// extensions.
fn with_scene_graph(cookie: &[u8]) -> Vec<u8> {
    let config = crate::config::Config::parse(cookie).unwrap();
    let present = config.ancillary.scene_graph_present.unwrap();
    assert!(!present.value);
    let mut bits: Vec<bool> = (0..cookie.len() * 8)
        .map(|i| (cookie[i / 8] >> (7 - i % 8)) & 1 == 1)
        .collect();
    bits[present.bit_offset] = true;
    let graph = concat!("000001", "00", "0000", "0000", "1", "0000", "000");
    let at = present.bit_offset + 1;
    bits.splice(at..at, graph.bytes().map(|bit| bit == b'1'));
    let mut bytes: Vec<u8> = bits
        .chunks(8)
        .map(|byte| byte.iter().fold(0, |v, &bit| (v << 1) | u8::from(bit)))
        .collect();
    let size = u32::try_from(bytes.len()).unwrap();
    bytes[..4].copy_from_slice(&size.to_be_bytes());
    bytes
}

#[test]
fn saved_scene_graphs_are_malformed_as_discrete_cookies_cannot_declare_one() {
    // Every stereo, mono and multichannel cookie stops decoding once it
    // declares a scene graph, so none of their states holds one...
    let mut cookies = vec![drc_tests::cookie()];
    cookies.extend(
        streams()
            .into_iter()
            .map(|(_, cookie, _)| cookie)
            .filter(|cookie| discrete(&Decoder::from_cookie(cookie).unwrap())),
    );
    let kinds: Vec<_> = cookies
        .iter()
        .map(|cookie| Decoder::from_cookie(cookie).unwrap().info().kind)
        .collect();
    assert!(kinds.contains(&StreamKind::Channels), "{kinds:?}");
    for cookie in &cookies {
        let config = crate::config::Config::parse(&with_scene_graph(cookie)).unwrap();
        assert!(config.is_complete());
        let graph = config.ancillary.scene_graph.as_ref().unwrap();
        assert_eq!(graph.positions, [PositionSyntax::default()]);
        let Err(error) = Decoder::new(&config) else {
            panic!("a declared scene graph decodes");
        };
        assert!(
            error.message.contains("ancillary.scene_graph_present=true"),
            "{}",
            error.message
        );
    }
    // ...and a saved one is malformed, whatever its syntax.
    let mut decoder = Decoder::from_cookie(&cookies[0]).unwrap();
    let initial = decoder.checkpoint();
    for position_precision in [0, usize::MAX] {
        decoder.drc.scene_graph = Some(SceneGraphState {
            positions: vec![PositionSyntax {
                position_precision,
                ..PositionSyntax::default()
            }],
            history_sha256: "0".repeat(64),
        });
        let saved = decoder
            .save_checkpoints([&initial, &decoder.checkpoint()])
            .unwrap();
        reject(
            &decoder,
            &saved,
            "saved checkpoints are malformed: scene graph",
        );
    }
}

#[test]
fn every_state_field_round_trips_and_frame_syntax_values_are_refused() {
    let (cookie, _) = drc_stream();
    let mut decoder = Decoder::from_cookie(&cookie).unwrap();
    let initial = decoder.checkpoint();
    decoder.drc = full_state(decoder.drc.channels);
    let full = decoder.checkpoint();
    let saved = decoder.save_checkpoints([&initial, &full, &full]).unwrap();
    let loaded = decoder.load_checkpoints(&saved).unwrap();
    assert_eq!(format!("{:?}", loaded[0]), format!("{initial:?}"));
    assert_eq!(format!("{:?}", loaded[1]), format!("{full:?}"));
    assert_eq!(format!("{:?}", loaded[2]), format!("{full:?}"));
    assert_eq!(decoder.save_checkpoints(&loaded), Some(saved));
    // Values that only frame syntax records are refused, not dropped.
    for value in [
        FieldValue::Ordering("ordering"),
        FieldValue::Positions(vec![]),
    ] {
        let mut state = full_state(decoder.drc.channels);
        let configuration = state.configuration.as_mut().unwrap();
        configuration.loudness_metadata.push(field("frame", value));
        decoder.drc = state;
        let checkpoint = decoder.checkpoint();
        assert!(decoder.save_checkpoints([&initial, &checkpoint]).is_none());
    }
}

#[test]
fn damaged_foreign_and_malformed_saved_checkpoints_are_rejected() {
    let (cookie, packets) = drc_stream();
    let mut decoder = Decoder::from_cookie(&cookie).unwrap();
    let checkpoints = checkpoints(&mut decoder, &packets);
    let saved = decoder.save_checkpoints(&checkpoints).unwrap();
    let body = &saved[..saved.len() - 32];
    let damaged = "saved checkpoints are damaged";
    for len in 0..saved.len() {
        reject(&decoder, &saved[..len], damaged);
    }
    let stride = saved.len() / 400 + 1;
    for at in (0..96).chain((96..saved.len()).step_by(stride)) {
        let mut bytes = saved.clone();
        bytes[at] ^= 0x10;
        reject(&decoder, &bytes, damaged);
    }
    // Another encoding, other features or another stream, with an intact
    // trailer.
    for (at, message) in [
        (0, "saved checkpoints use another encoding"),
        (8, "saved checkpoints use another encoding"),
        (
            10,
            "saved checkpoints were saved with other cac or bwe2 features",
        ),
        (11, "saved checkpoints belong to another stream"),
        (16, "saved checkpoints belong to another stream"),
    ] {
        let mut bytes = body.to_vec();
        bytes[at] ^= 1;
        reject(&decoder, &reseal(bytes), message);
    }
    for (_, other, _) in streams() {
        let other = Decoder::from_cookie(&other).unwrap();
        if discrete(&other) {
            reject(&other, &saved, "saved checkpoints belong to another stream");
        } else {
            let message = "saved checkpoints cover stereo, mono and multichannel streams only";
            reject(&other, &saved, message);
            assert!(other.save_checkpoints([&other.checkpoint()]).is_none());
        }
    }
    // Bytes this encoder never writes: trailing bytes, no checkpoint, an
    // unknown reference, another channel count, a flag that is not 0 or 1.
    let header = &body[..80];
    let channels = decoder.drc.channels;
    // No field list, declaration or scene graph, then one checkpoint.
    let checkpoint = |channels: u64, configuration: u32, flag: u8, graph: u32| {
        let mut bytes = header.to_vec();
        bytes.extend([0; 12]);
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(channels.to_le_bytes());
        bytes.extend(configuration.to_le_bytes());
        bytes.extend([0; 8]);
        bytes.push(flag);
        bytes.extend(graph.to_le_bytes());
        reseal(bytes)
    };
    let malformed = |what: &str| format!("saved checkpoints are malformed: {what}");
    let mut trailing = body.to_vec();
    trailing.push(0);
    reject(&decoder, &reseal(trailing), &malformed("trailing bytes"));
    let mut empty = header.to_vec();
    empty.extend([0; 16]);
    reject(&decoder, &reseal(empty), &malformed("no checkpoint"));
    // The table count alone rules out this state, even when the body ends there.
    let mut graph_table = header.to_vec();
    graph_table.extend([0; 8]); // empty field lists and configurations
    graph_table.extend(1u32.to_le_bytes());
    reject(&decoder, &reseal(graph_table), &malformed("scene graph"));
    assert_eq!(
        decoder
            .load_checkpoints(&checkpoint(channels, 0, 1, 0))
            .unwrap()
            .len(),
        1
    );
    reject(
        &decoder,
        &checkpoint(channels, 1, 1, 0),
        &malformed("reference"),
    );
    reject(
        &decoder,
        &checkpoint(channels, 0, 1, 1),
        &malformed("reference"),
    );
    reject(
        &decoder,
        &checkpoint(channels + 1, 0, 1, 0),
        &malformed("channel count"),
    );
    reject(&decoder, &checkpoint(channels, 0, 2, 0), &malformed("flag"));
    // Whatever a byte becomes, loading returns rather than panics.
    for at in (0..body.len()).step_by(body.len() / 600 + 1) {
        for value in [0, 1, 0x7f, 0xff] {
            let mut bytes = body.to_vec();
            bytes[at] = value;
            let _ = decoder.load_checkpoints(&reseal(bytes));
        }
    }
    // Nothing to save, or a checkpoint of another decoder.
    assert!(decoder.save_checkpoints(core::iter::empty()).is_none());
    let unrelated = Decoder::from_cookie(&cookie).unwrap().checkpoint();
    assert!(
        decoder
            .save_checkpoints([&checkpoints[0], &unrelated])
            .is_none()
    );
}
