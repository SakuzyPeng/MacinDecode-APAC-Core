//! Access-mode convergence and transaction tests independent of container seeking.
use super::*;
use serde_json::Value;
fn bytes(v: &Value) -> Vec<u8> {
    let s = v.as_str().unwrap();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}
fn fixtures() -> Vec<Value> {
    [
        include_str!("../../../../data/channel-state-fixtures-v1.json"),
        include_str!("../../../../data/layout-state-fixtures-v1.json"),
        include_str!("../../../../data/surround916-state-fixtures-v1.json"),
    ]
    .into_iter()
    .flat_map(|raw| {
        serde_json::from_str::<Value>(raw).unwrap()["fixtures"]
            .as_array()
            .unwrap()
            .clone()
    })
    .collect()
}
fn pcm(v: Vec<f32>) -> Vec<u32> {
    v.into_iter().map(f32::to_bits).collect()
}
#[test]
fn scanning_preserves_metadata_and_one_predecessor_converges() {
    for row in fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let next = bytes(&row["next"]);
        let mut sequential = Decoder::from_cookie(&cookie).unwrap();
        let mut fast = Decoder::from_cookie(&cookie).unwrap();
        for _ in 0..7 {
            sequential.decode_vec(&first).unwrap();
            let counts = fast.advance(&first).unwrap();
            assert_eq!(counts.numeric_elements, 0);
            assert_eq!(fast.metadata_sha256(), sequential.metadata_sha256());
            assert!(
                fast.channels
                    .iter()
                    .all(|c| c.overlap.iter().all(|x| *x == 0.))
            );
        }
        sequential.decode_vec(&next).unwrap();
        fast.decode_vec(&next).unwrap();
        assert_eq!(
            pcm(sequential.decode_vec(&next).unwrap()),
            pcm(fast.decode_vec(&next).unwrap())
        );
        assert_eq!(fast.metadata_sha256(), sequential.metadata_sha256());
        fast.reset();
        let fresh = Decoder::from_cookie(&cookie).unwrap();
        assert_eq!(fast.metadata_sha256(), fresh.metadata_sha256());
        assert!(
            fast.channels
                .iter()
                .all(|c| c.overlap.iter().all(|x| *x == 0.))
        );
    }
}
#[test]
fn failed_scans_preserve_all_state_and_exact_decoder_error() {
    for row in fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let mut sequential = Decoder::from_cookie(&cookie).unwrap();
        let mut fast = Decoder::from_cookie(&cookie).unwrap();
        sequential.decode_vec(&first).unwrap();
        fast.advance(&first).unwrap();
        let before = fast.metadata_sha256();
        for key in ["last_element_error", "late_drc_error"] {
            let packet = bytes(&row[key]);
            let expected = sequential.decode_vec(&packet).unwrap_err();
            let actual = fast.advance(&packet).err().unwrap();
            assert_eq!(actual, expected);
            assert_eq!(before, fast.metadata_sha256());
            assert!(
                fast.channels
                    .iter()
                    .all(|c| c.overlap.iter().all(|x| *x == 0.))
            );
        }
        for end in 0..first.len() {
            let expected = sequential.decode_vec(&first[..end]).unwrap_err();
            let actual = fast.advance(&first[..end]).err().unwrap();
            assert_eq!(actual, expected);
            assert_eq!(before, fast.metadata_sha256());
        }
    }
}
#[test]
fn bounded_constants_and_extreme_finite_spectra_cannot_overflow_synthesis() {
    let tables = crate::numeric::tables();
    // All inverse/gain entries are nonnegative and monotone (numeric unit test).
    let maximum = (tables.inverse[8191] * tables.gains[511]) as f32;
    assert!(maximum.is_finite());
    assert!(f64::from(maximum) < 2f64.powi(58));
    for n in [128, 1024] {
        let t = tables.transform(n);
        assert!(t.window.iter().all(|v| v.is_finite() && v.abs() <= 1.));
        assert!(
            t.twiddles
                .iter()
                .chain(t.modulation)
                .flatten()
                .all(|v| v.is_finite() && v.abs() <= 1.)
        );
    }
    // A conservative complex-component bound grows by at most 3 per FFT stage.
    // Long: 4*3^9/(1024*32768); short: 2*4*3^6/(128*32768).
    // Include the previous frame and generous rounding slack; both are < 1/128.
    for (n, stages, overlap) in [(1024., 9, 1.), (128., 6, 2.)] {
        assert!(2. * overlap * 4. * 3f64.powi(stages) / (n * 32768.) * 1.0001 < 1. / 128.);
    }
    let mut state = ChannelState::new();
    for block in 0..4 {
        for signs in [false, true] {
            let input: Vec<f32> = (0..1024)
                .map(|i| {
                    if signs && i % 2 == 0 {
                        -f32::MAX
                    } else {
                        f32::MAX
                    }
                })
                .collect();
            let result = state.render(&input, block).unwrap();
            assert!(
                result
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= f32::MAX / 128.)
            );
            assert!(
                state
                    .overlap
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= f64::from(f32::MAX) / 128.)
            );
        }
    }
}
#[test]
fn decoding_into_a_short_buffer_leaves_the_state_unchanged() {
    for row in fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let next = bytes(&row["next"]);
        let mut decoder = Decoder::from_cookie(&cookie).unwrap();
        let mut reference = Decoder::from_cookie(&cookie).unwrap();
        decoder.decode_vec(&first).unwrap();
        reference.decode_vec(&first).unwrap();
        let samples = 1024 * decoder.info().channel_count as usize;
        let before = decoder.metadata_sha256();
        let mut short = vec![0f32; samples - 1];
        assert!(decoder.decode(&next, &mut short).is_err());
        assert_eq!(decoder.metadata_sha256(), before);
        let mut out = vec![f32::NAN; samples + 3];
        let info = decoder.decode(&next, &mut out).unwrap();
        let expected = pcm(reference.decode_vec(&next).unwrap());
        assert_eq!(pcm(out[..samples].to_vec()), expected);
        assert!(out[samples..].iter().all(|v| v.is_nan()));
        assert_eq!(info.embedded_preroll_frames, 0);
    }
}
#[test]
fn stream_info_matches_the_configuration() {
    let mut decoders = 0usize;
    for cookie in crate::config::model_tests::corpus() {
        let Ok(config) = crate::config::Config::parse(&cookie) else {
            continue;
        };
        let Ok(decoder) = Decoder::new(&config) else {
            continue;
        };
        let info = decoder.info();
        assert_eq!(Some(info.sample_rate_hz), config.sample_rate_hz());
        assert_eq!(info.frame_samples, 1024);
        assert_eq!(
            info.kind == StreamKind::Composite,
            decoder.composite().is_some()
        );
        assert_eq!(info.kind == StreamKind::Hoa, decoder.hoa().is_some());
        decoders += 1;
    }
    assert!(decoders > 50, "{decoders} decoders");
}
#[test]
fn a_parsed_packet_is_rejected_after_another_commit_or_reset() {
    for row in fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let next = bytes(&row["next"]);
        let mut decoder = Decoder::from_cookie(&cookie).unwrap();
        let mut out = vec![0f32; 1024 * decoder.info().channel_count as usize];
        let stale = decoder.parse(&first).unwrap();
        decoder.decode_vec(&first).unwrap();
        let before = (decoder.metadata_sha256(), decoder.channels.clone());
        assert!(decoder.synthesize(stale, &mut out).is_err());
        assert_eq!(decoder.metadata_sha256(), before.0);
        assert!(
            decoder
                .channels
                .iter()
                .zip(&before.1)
                .all(|(a, b)| a.overlap == b.overlap)
        );
        let stale = decoder.parse(&next).unwrap();
        decoder.reset();
        assert!(decoder.synthesize(stale, &mut out).is_err());
        let mut reference = Decoder::from_cookie(&cookie).unwrap();
        let parsed = decoder.parse(&first).unwrap();
        decoder.synthesize(parsed, &mut out).unwrap();
        assert_eq!(pcm(out.clone()), pcm(reference.decode_vec(&first).unwrap()));
    }
}

fn ownership_fixtures() -> Vec<Value> {
    let mut rows = fixtures();
    rows.push(
        serde_json::from_str(include_str!("../../../../data/hoa-ambient-state-v1.json")).unwrap(),
    );
    let shared: Value =
        serde_json::from_str(include_str!("../../../../data/hoa-shared-state-v1.json")).unwrap();
    let mut composite = shared["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "stream-pair")
        .unwrap()
        .clone();
    composite["next"] = composite["good"].clone();
    rows.push(composite);
    rows
}

fn reject_foreign_packet(decoder: &mut Decoder, parsed: ParsedPacket) {
    let before = (decoder.metadata_sha256(), decoder.channels.clone());
    let mut out = vec![f32::NAN; 1024 * decoder.info().channel_count as usize];
    let error = decoder.synthesize(parsed, &mut out).unwrap_err();
    assert_eq!(
        error.message,
        "parsed packet belongs to a different decoder"
    );
    assert!(out.iter().all(|v| v.is_nan()));
    assert_eq!(decoder.metadata_sha256(), before.0);
    assert!(
        decoder
            .channels
            .iter()
            .zip(&before.1)
            .all(|(a, b)| a.overlap == b.overlap)
    );
}

#[test]
fn parsed_packets_cannot_cross_decoder_instances() {
    let rows = ownership_fixtures();
    for source in &rows {
        let mut source_decoder = Decoder::from_cookie(&bytes(&source["cookie"])).unwrap();
        source_decoder.decode_vec(&bytes(&source["first"])).unwrap();
        for target in &rows {
            let mut target_decoder = Decoder::from_cookie(&bytes(&target["cookie"])).unwrap();
            target_decoder.decode_vec(&bytes(&target["first"])).unwrap();
            let next = bytes(&target["next"]);
            let own = target_decoder.parse(&next).unwrap();
            let mut reference = target_decoder.clone();
            reject_foreign_packet(
                &mut target_decoder,
                source_decoder.parse(&bytes(&source["next"])).unwrap(),
            );
            // Rejection preserves both the committed state and pending packets.
            let mut out = vec![0.; 1024 * target_decoder.info().channel_count as usize];
            target_decoder.synthesize(own, &mut out).unwrap();
            assert_eq!(pcm(out), pcm(reference.decode_vec(&next).unwrap()));
            assert_eq!(
                target_decoder.metadata_sha256(),
                reference.metadata_sha256()
            );
        }
    }
}

#[test]
fn parsed_packets_cannot_cross_clones_even_at_the_same_generation() {
    for row in ownership_fixtures() {
        let mut original = Decoder::from_cookie(&bytes(&row["cookie"])).unwrap();
        let first = bytes(&row["first"]);
        let next = bytes(&row["next"]);
        original.decode_vec(&first).unwrap();
        let mut cloned = original.clone();
        reject_foreign_packet(&mut cloned, original.parse(&next).unwrap());
        reject_foreign_packet(&mut original, cloned.parse(&next).unwrap());

        original.decode_vec(&next).unwrap();
        cloned.reset();
        // Both advanced once, but only the original retains packet history.
        reject_foreign_packet(&mut cloned, original.parse(&next).unwrap());
        reject_foreign_packet(&mut original, cloned.parse(&first).unwrap());

        let parsed = original.parse(&next).unwrap();
        drop(original);
        reject_foreign_packet(&mut cloned, parsed);
    }
}

#[test]
fn moving_a_decoder_preserves_its_parsed_packets() {
    for row in ownership_fixtures() {
        let decoder = Decoder::from_cookie(&bytes(&row["cookie"])).unwrap();
        let first = bytes(&row["first"]);
        let parsed = decoder.parse(&first).unwrap();
        let mut reference = decoder.clone();
        let mut moved = Box::new(decoder);
        let mut out = vec![0.; 1024 * moved.info().channel_count as usize];
        moved.synthesize(parsed, &mut out).unwrap();
        assert_eq!(pcm(out), pcm(reference.decode_vec(&first).unwrap()));
    }
}

/// `advance` on `reference`; on `decoder`, the same packet scanned by
/// `scanner` and finished by `advance_scanned`. Both must agree on the
/// result and on the state afterwards, overlap included.
fn advance_both(
    reference: &mut Decoder,
    decoder: &mut Decoder,
    scanner: &mut crate::PacketScanner,
    packet: &[u8],
) {
    let expected = reference.advance(packet);
    let actual = decoder.advance_scanned(scanner.scan(packet.to_vec()));
    assert_eq!(actual, expected);
    assert_eq!(decoder.metadata_sha256(), reference.metadata_sha256());
    assert_eq!(decoder.generation, reference.generation);
    assert!(
        decoder
            .channels
            .iter()
            .zip(&reference.channels)
            .all(|(a, b)| a.overlap == b.overlap)
    );
}

#[test]
fn scanned_packets_advance_exactly_like_advance() {
    for row in fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let next = bytes(&row["next"]);
        let mut reference = Decoder::from_cookie(&cookie).unwrap();
        let mut decoder = Decoder::from_cookie(&cookie).unwrap();
        // Decoded history stays as it is, stale, as with `advance`.
        reference.decode_vec(&first).unwrap();
        decoder.decode_vec(&first).unwrap();
        // Scans hold no state: a clone's scanner serves the original.
        let mut scanner = decoder.clone().packet_scanner().unwrap();
        for packet in [&first, &next, &next, &first] {
            advance_both(&mut reference, &mut decoder, &mut scanner, packet);
        }
        for key in ["last_element_error", "late_drc_error"] {
            advance_both(
                &mut reference,
                &mut decoder,
                &mut scanner,
                &bytes(&row[key]),
            );
        }
        for end in 0..first.len() {
            advance_both(&mut reference, &mut decoder, &mut scanner, &first[..end]);
        }
        advance_both(&mut reference, &mut decoder, &mut scanner, &next);
        assert_eq!(
            pcm(decoder.decode_vec(&next).unwrap()),
            pcm(reference.decode_vec(&next).unwrap())
        );
    }
}

#[test]
fn scans_cross_clones_but_not_unrelated_decoders() {
    let (mut discrete, mut ordered) = (0, 0);
    for row in ownership_fixtures() {
        let cookie = bytes(&row["cookie"]);
        let first = bytes(&row["first"]);
        let decoder = Decoder::from_cookie(&cookie).unwrap();
        let Some(mut scanner) = decoder.packet_scanner() else {
            // HOA and composite streams advance only in order.
            assert!(matches!(
                decoder.info().kind,
                StreamKind::Hoa | StreamKind::Composite
            ));
            ordered += 1;
            continue;
        };
        assert!(matches!(
            decoder.info().kind,
            StreamKind::Stereo | StreamKind::Channels
        ));
        discrete += 1;
        let mut unrelated = Decoder::from_cookie(&cookie).unwrap();
        let error = unrelated
            .advance_scanned(scanner.scan(first.clone()))
            .unwrap_err();
        assert_eq!(
            error.message,
            "scanned packet belongs to a different decoder"
        );
        assert_eq!(unrelated.generation, 0);
        assert_eq!(
            unrelated.metadata_sha256(),
            Decoder::from_cookie(&cookie).unwrap().metadata_sha256()
        );
        let mut clone = decoder.clone();
        let mut reference = decoder.clone();
        assert_eq!(
            clone.advance_scanned(scanner.clone().scan(first.clone())),
            reference.advance(&first)
        );
        assert_eq!(clone.metadata_sha256(), reference.metadata_sha256());
    }
    assert_eq!((discrete, ordered), (7, 2));
}

#[test]
fn scanners_and_scanned_packets_move_between_threads() {
    fn send<T: Send + 'static>() {}
    send::<crate::PacketScanner>();
    send::<crate::ScannedPacket>();
}
