//! Playback equals the verified sequential reader from the start and after
//! any seek, bounds the work of a seek once indexed, and stops at a failing
//! packet without guessing.
use super::*;
use crate::{
    Access, CafReader, Mp4Reader, PacketSource, Reader,
    test_source::Shared,
    test_streams::{
        Fenced, LAYOUTS, PRIMING, Stream, caf, grow_caf_chunk, mp4, mp4_with_tables, sample_table,
        streams,
    },
};
use apac_core::StreamKind;

/// All valid PCM through the verified sequential reader, as bits.
fn reference<S: PacketSource<Error = Error>>(source: S) -> Vec<u32> {
    let mut reader = Reader::open(source, None, None, Access::Sequential).unwrap();
    let channels = reader.decoder().info().channel_count as usize;
    let mut pcm = vec![0f32; 1024 * channels];
    let mut out = vec![];
    loop {
        let n = reader.read(&mut pcm).unwrap();
        if n == 0 {
            return out;
        }
        out.extend(pcm[..n * channels].iter().map(|v| v.to_bits()));
    }
}
fn bits(pcm: &[f32]) -> Vec<u32> {
    pcm.iter().map(|v| v.to_bits()).collect()
}
/// Up to `limit` frames from the playback position, as bits.
pub(super) fn take<R: Source, D: ReaderBackend>(
    playback: &mut Playback<R, D>,
    limit: u64,
) -> Vec<u32> {
    let channels = playback.decoder().info().channel_count as usize;
    let mut pcm = vec![0f32; 1024 * channels];
    let mut out = vec![];
    while ((out.len() / channels) as u64) < limit {
        let before = playback.position();
        let n = playback.read(&mut pcm).unwrap();
        if n == 0 {
            assert_eq!(before, playback.frames());
            break;
        }
        assert_eq!(playback.position(), before + n as u64);
        out.extend(bits(&pcm[..n * channels]));
    }
    out.truncate(limit.saturating_mul(channels as u64).min(out.len() as u64) as usize);
    out
}

pub(super) struct Input {
    pub(super) name: String,
    pub(super) kind: StreamKind,
    pub(super) file: Vec<u8>,
    pub(super) channels: usize,
    pub(super) reference: Vec<u32>,
}
impl Input {
    pub(super) fn frames(&self) -> u64 {
        (self.reference.len() / self.channels) as u64
    }
    /// Up to `frames` reference frames from `start`.
    pub(super) fn slice(&self, start: u64, frames: u64) -> Vec<u32> {
        let end = start.saturating_add(frames).min(self.frames());
        self.reference[start as usize * self.channels..end as usize * self.channels].to_vec()
    }
}
/// The stream's first packet followed by its later packets, the last one
/// repeated up to `count` packets; `None` unless the sequence decodes.
fn lengthened(stream: &Stream, count: usize) -> Option<Vec<Vec<u8>>> {
    let packets: Vec<_> = (0..count)
        .map(|i| stream.packets[i.min(stream.packets.len() - 1)].clone())
        .collect();
    let mut decoder = Decoder::from_cookie(&stream.cookie).ok()?;
    packets
        .iter()
        .all(|p| decoder.decode_vec(p).is_ok())
        .then_some(packets)
}
/// Every fixture stream lengthened to `count` packets, as CAF and as MP4
/// (rotating through the layouts), with the verified readers' PCM.
pub(super) fn inputs(count: usize) -> Vec<Input> {
    let mut out = vec![];
    for (i, stream) in streams().iter().enumerate() {
        let Some(packets) = lengthened(stream, count) else {
            continue;
        };
        let channels = Decoder::from_cookie(&stream.cookie)
            .unwrap()
            .info()
            .channel_count as usize;
        let caf = caf(&stream.cookie, &packets).unwrap();
        let layout = LAYOUTS[i % LAYOUTS.len()];
        let mp4 = mp4(&stream.cookie, &packets, layout).unwrap();
        let reference_caf = reference(CafReader::new(Shared::new(&caf)).unwrap());
        let reference_mp4 = reference(Mp4Reader::new(Shared::new(&mp4)).unwrap());
        assert_eq!(reference_caf, reference_mp4, "{}", stream.name);
        for (container, file, reference) in
            [("caf", caf, reference_caf), ("mp4", mp4, reference_mp4)]
        {
            out.push(Input {
                name: format!("{} {container}", stream.name),
                kind: stream.kind,
                file,
                channels,
                reference,
            });
        }
    }
    let kinds: Vec<_> = out.iter().map(|i| i.kind).collect();
    for kind in [StreamKind::Channels, StreamKind::Hoa, StreamKind::Composite] {
        assert!(kinds.contains(&kind), "no {kind:?} input in {kinds:?}");
    }
    out
}
pub(super) fn open(input: &Input, options: PlaybackOptions) -> Playback<Shared> {
    let media = Media::open(Shared::new(&input.file)).unwrap();
    Playback::open_with(media, options).unwrap()
}

#[test]
fn reading_from_the_start_equals_the_sequential_reader() {
    for input in inputs(20) {
        let mut playback = open(&input, PlaybackOptions::default());
        assert_eq!(playback.frames(), input.frames(), "{}", input.name);
        assert_eq!(
            take(&mut playback, u64::MAX),
            input.reference,
            "{}",
            input.name
        );
        let mut pcm = vec![0f32; 1024 * input.channels];
        assert_eq!(playback.read(&mut pcm).unwrap(), 0);
        assert_eq!(playback.position(), playback.frames());
        // The priming fits in the first packet, so nothing is skipped.
        let stats = playback.stats();
        assert_eq!((stats.advanced_packets, stats.warmup_packets), (0, 0));
        assert_eq!(stats.decoded_packets, 20);
    }
}

/// Leave valid audio only in packet zero, keeping the remaining packets as
/// container remainder. Return the audio range after the first packet.
fn trim_after_first_packet(file: &mut [u8], stream: &Stream, is_caf: bool) -> std::ops::Range<u64> {
    let valid = 1024 - PRIMING as u32;
    if is_caf {
        let summary = CafReader::new(Shared::new(file)).unwrap().summary();
        let pakt = summary.chunks[b"pakt"].offset as usize;
        file[pakt + 8..pakt + 16].copy_from_slice(&i64::from(valid).to_be_bytes());
        let remainder = (stream.packets.len() as i32 - 1) * 1024;
        file[pakt + 20..pakt + 24].copy_from_slice(&remainder.to_be_bytes());
        let data = summary.chunks[b"data"];
        data.offset + 4 + stream.packets[0].len() as u64..data.offset + data.bytes
    } else {
        let boxes = Mp4Reader::new(Shared::new(file)).unwrap().summary().boxes;
        for (tag, relative) in [(b"elst", 8), (b"mvhd", 16), (b"tkhd", 20)] {
            let at = boxes[tag].data_offset as usize + relative;
            file[at..at + 4].copy_from_slice(&valid.to_be_bytes());
        }
        let data = file.windows(4).position(|w| w == b"mdat").unwrap() as u64 + 4;
        data + stream.packets[0].len() as u64..data + stream.packets.concat().len() as u64
    }
}

#[test]
fn eof_rejects_inconsistent_packet_tables_with_or_without_trimmed_tail() {
    let stream = &streams()[0];
    for trim in [false, true] {
        let mut caf_file = stream.file.clone();
        let mut mp4_file = mp4(&stream.cookie, &stream.packets, LAYOUTS[0]).unwrap();
        if trim {
            trim_after_first_packet(&mut caf_file, stream, true);
            trim_after_first_packet(&mut mp4_file, stream, false);
        }
        let stts = Mp4Reader::new(Shared::new(&mp4_file))
            .unwrap()
            .summary()
            .boxes[b"stts"];
        let mut bad_mp4 = mp4_file.clone();
        let at = stts.data_offset as usize + 8;
        bad_mp4[at..at + 4].copy_from_slice(&(stream.packets.len() as u32 + 1).to_be_bytes());
        for (bad, is_caf) in [
            (grow_caf_chunk(&caf_file, b"pakt", &[1]), true),
            (grow_caf_chunk(&caf_file, b"data", &[0]), true),
            (bad_mp4, false),
        ] {
            let expected = if is_caf {
                CafReader::new(Shared::new(&bad)).err().unwrap()
            } else {
                Mp4Reader::new(Shared::new(&bad)).err().unwrap()
            };
            let shared = Shared::new(&bad);
            let mut playback = Playback::open(Media::open(shared.clone()).unwrap()).unwrap();
            let channels = playback.decoder().info().channel_count as usize;
            let mut pcm = vec![0.; 1024 * channels];
            let mut first = None;
            while playback.position() < playback.frames() {
                let n = playback.read(&mut pcm).unwrap();
                assert!(n > 0);
                first.get_or_insert_with(|| bits(&pcm[..n * channels]));
            }
            let stats = playback.stats().clone();
            for _ in 0..2 {
                assert_eq!(
                    playback.read(&mut pcm).unwrap_err(),
                    ReadError::Source(expected.clone())
                );
                assert_eq!(playback.position(), playback.frames());
                assert_eq!(*playback.stats(), stats);
            }
            // Returning to earlier audio still works after the EOF failure.
            playback.seek(0).unwrap();
            let n = playback.read(&mut pcm).unwrap();
            assert_eq!(bits(&pcm[..n * channels]), first.unwrap());
            playback.seek(playback.frames()).unwrap();
            assert!(playback.read(&mut pcm).is_err());
        }
    }
}

#[test]
fn eof_table_io_errors_are_retryable() {
    let stream = &streams()[0];
    for (mut file, is_caf) in [
        (stream.file.clone(), true),
        (
            mp4(&stream.cookie, &stream.packets, LAYOUTS[0]).unwrap(),
            false,
        ),
    ] {
        trim_after_first_packet(&mut file, stream, is_caf);
        let shared = Shared::new(&file);
        let mut playback = Playback::open(Media::open(shared.clone()).unwrap()).unwrap();
        let mut pcm = vec![0.; 1024 * playback.decoder().info().channel_count as usize];
        playback.read(&mut pcm).unwrap();
        let position = playback.position();
        let stats = playback.stats().clone();
        shared.truncate(0);
        let error = playback.read(&mut pcm).unwrap_err();
        assert!(matches!(&error, ReadError::Source(e) if e.packet_index == Some(1)));
        assert_eq!(playback.read(&mut pcm).unwrap_err(), error);
        assert_eq!(playback.position(), position);
        shared.replace(file);
        assert_eq!(playback.read(&mut pcm).unwrap(), 0);
        assert_eq!(playback.position(), position);
        assert_eq!(*playback.stats(), stats);
    }
}

#[test]
fn eof_checks_trimmed_tables_without_reading_audio_or_moving_the_decoder() {
    let stream = &streams()[0];
    for (mut file, is_caf) in [
        (stream.file.clone(), true),
        (
            mp4(&stream.cookie, &stream.packets, LAYOUTS[0]).unwrap(),
            false,
        ),
    ] {
        let tail = trim_after_first_packet(&mut file, stream, is_caf);
        let source = Fenced::new(Shared::new(&file), tail);
        let mut playback = Playback::open(Media::open(source).unwrap()).unwrap();
        let channels = playback.decoder().info().channel_count as usize;
        let mut pcm = vec![0.; 1024 * channels];
        let n = playback.read(&mut pcm).unwrap();
        let first = bits(&pcm[..n * channels]);
        assert_eq!(n as u64, playback.frames());
        let stats = playback.stats().clone();
        assert_eq!(playback.read(&mut pcm).unwrap(), 0);
        assert_eq!(playback.read(&mut pcm).unwrap(), 0);
        assert_eq!(*playback.stats(), stats);
        playback.seek(0).unwrap();
        playback.seek(playback.frames()).unwrap();
        assert_eq!(playback.read(&mut pcm).unwrap(), 0);
        playback.seek(0).unwrap();
        let n = playback.read(&mut pcm).unwrap();
        assert_eq!(bits(&pcm[..n * channels]), first);
    }
}

#[test]
fn every_seek_equals_the_sequential_reader_from_its_frame() {
    for input in inputs(20) {
        let frames = input.frames();
        let targets = [
            0,
            1,
            1023,
            1024,
            2047,
            frames / 2,
            frames - 1,
            frames,
            3 * 1024 + 5,
            100,
            frames - 1500,
            7000,
            7000,
            6999,
            0,
        ];
        for options in [
            PlaybackOptions::default(),
            PlaybackOptions {
                checkpoint_interval: 1,
                max_checkpoints: 2,
            },
            PlaybackOptions {
                checkpoint_interval: 3,
                max_checkpoints: 3,
            },
        ] {
            let name = format!("{} {options:?}", input.name);
            let mut playback = open(&input, options);
            assert_eq!(take(&mut playback, 1500), input.slice(0, 1500), "{name}");
            for target in targets {
                playback.seek(target).unwrap();
                assert_eq!(playback.position(), target, "{name}");
                let pcm = take(&mut playback, 2500);
                assert_eq!(pcm, input.slice(target, 2500), "{name} seek {target}");
                // Back into the frames just returned.
                let inside = target + (playback.position() - target) / 2;
                playback.seek(inside).unwrap();
                let pcm = take(&mut playback, 600);
                assert_eq!(pcm, input.slice(inside, 600), "{name} seek {inside}");
            }
            assert!(playback.checkpoints() <= options.max_checkpoints, "{name}");
        }
    }
}

#[test]
fn reading_keeps_checkpoints_and_a_full_index_thins_out() {
    let input = &inputs(20)[0];
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 1024,
    };
    let mut playback = open(input, options);
    assert_eq!(take(&mut playback, u64::MAX), input.reference);
    assert_eq!(
        (playback.checkpoints(), playback.checkpoint_interval()),
        (10, 2)
    );
    // With room for four, the index halves at packets 4, 8 and 16.
    let options = PlaybackOptions {
        checkpoint_interval: 1,
        max_checkpoints: 4,
    };
    let mut playback = open(input, options);
    assert_eq!(take(&mut playback, u64::MAX), input.reference);
    assert_eq!(
        (playback.checkpoints(), playback.checkpoint_interval()),
        (3, 8)
    );
    for target in [input.frames() - 1, 9000, 1] {
        playback.seek(target).unwrap();
        assert_eq!(take(&mut playback, 1500), input.slice(target, 1500));
    }
}

#[test]
fn a_complete_index_bounds_the_work_of_every_seek() {
    let options = PlaybackOptions {
        checkpoint_interval: 4,
        max_checkpoints: 1024,
    };
    for input in inputs(40) {
        let name = &input.name;
        let frames = input.frames();
        let mut playback = open(&input, options);
        // Index ahead in small steps, interleaved with playback, which keeps
        // checkpoints of its own past the index.
        assert!(!playback.index_complete());
        assert!(!playback.extend_index(5).unwrap());
        assert_eq!(playback.stats().indexed_packets, 5);
        assert_eq!(take(&mut playback, 15000), input.slice(0, 15000), "{name}");
        playback.seek(frames / 2).unwrap();
        assert_eq!(
            take(&mut playback, 3000),
            input.slice(frames / 2, 3000),
            "{name}"
        );
        let mut calls = 0;
        while !playback.extend_index(3).unwrap() {
            calls += 1;
            assert!(calls < 100, "{name}");
        }
        assert!(playback.index_complete() && playback.extend_index(10).unwrap());
        assert_eq!(playback.indexed_frames(), frames, "{name}");
        let mut pcm = vec![0f32; 1024 * input.channels];
        for target in (0..frames).step_by(1237).chain([frames - 1, 77, 40000]) {
            let before = playback.stats().clone();
            playback.seek(target).unwrap();
            let n = playback.read(&mut pcm).unwrap();
            let after = playback.stats();
            assert!(
                after.advanced_packets - before.advanced_packets < options.checkpoint_interval,
                "{name} seek {target}"
            );
            assert!(
                after.decoded_packets - before.decoded_packets <= 2,
                "{name} seek {target}"
            );
            assert_eq!(
                bits(&pcm[..n * input.channels]),
                input.slice(target, n as u64),
                "{name} seek {target}"
            );
        }
    }
}

#[test]
fn a_failing_packet_stops_playback_there_and_earlier_positions_stay_reachable() {
    let stream = &streams()[0];
    let mut packets = lengthened(stream, 12).unwrap();
    let good = caf(&stream.cookie, &packets).unwrap();
    let reference = reference(CafReader::new(Shared::new(&good)).unwrap());
    packets[7] = vec![0xff];
    let file = caf(&stream.cookie, &packets).unwrap();
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 64,
    };
    let mut playback =
        Playback::open_with(Media::open(Shared::new(&file)).unwrap(), options).unwrap();
    let channels = playback.decoder().info().channel_count as usize;
    let mut pcm = vec![0f32; 1024 * channels];
    let mut got = vec![];
    let error = loop {
        match playback.read(&mut pcm) {
            Ok(n) => {
                assert!(n > 0);
                got.extend(bits(&pcm[..n * channels]));
            }
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            error,
            ReadError::Decode {
                packet_index: Some(7),
                ..
            }
        ),
        "{error:?}"
    );
    let stopped = 7 * 1024 - PRIMING as u64;
    assert_eq!(playback.position(), stopped);
    assert_eq!(got, reference[..stopped as usize * channels]);
    assert_eq!(playback.read(&mut pcm).unwrap_err(), error);
    assert_eq!(playback.position(), stopped);
    // Earlier positions decode as before; later ones fail at the same packet,
    // whether reached by advancing or by decoding.
    playback.seek(1000).unwrap();
    assert_eq!(
        take(&mut playback, 3000),
        reference[1000 * channels..4000 * channels]
    );
    for target in [9 * 1024, stopped + 1024] {
        playback.seek(target).unwrap();
        let error = playback.read(&mut pcm).unwrap_err();
        assert!(
            matches!(
                error,
                ReadError::Decode {
                    packet_index: Some(7),
                    ..
                }
            ),
            "{error:?}"
        );
    }
    let error = playback.extend_index(u64::MAX).unwrap_err();
    assert!(
        matches!(
            error,
            ReadError::Decode {
                packet_index: Some(7),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(!playback.index_complete());
    playback.seek(5000).unwrap();
    assert_eq!(
        take(&mut playback, 1000),
        reference[5000 * channels..6000 * channels]
    );
}

#[test]
fn a_source_error_keeps_the_position_and_a_retry_continues() {
    for input in inputs(10).iter().take(2) {
        let shared = Shared::new(&input.file);
        let mut playback = Playback::open(Media::open(shared.clone()).unwrap()).unwrap();
        let mut pcm = vec![0f32; 1024 * input.channels];
        let mut got = vec![];
        for _ in 0..2 {
            let n = playback.read(&mut pcm).unwrap();
            got.extend(bits(&pcm[..n * input.channels]));
        }
        shared.truncate(input.file.len() as u64 - input.file.len() as u64 / 4);
        let error = loop {
            match playback.read(&mut pcm) {
                Ok(n) => {
                    assert!(n > 0, "{}", input.name);
                    got.extend(bits(&pcm[..n * input.channels]));
                }
                Err(error) => break error,
            }
        };
        assert!(matches!(error, ReadError::Source(_)), "{error:?}");
        let position = playback.position();
        assert_eq!(playback.read(&mut pcm).unwrap_err(), error);
        assert_eq!(playback.position(), position);
        shared.replace(input.file.clone());
        got.extend(take(&mut playback, u64::MAX));
        assert_eq!(got, input.reference, "{}", input.name);
    }
}

#[test]
fn file_playback_is_send_and_sync_for_both_backends() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Playback<std::fs::File>>();
    send_sync::<Playback<std::fs::File, ReaderDecoder>>();
}

#[test]
fn requests_outside_the_stream_are_rejected() {
    let input = &inputs(6)[0];
    for options in [
        PlaybackOptions {
            checkpoint_interval: 0,
            ..Default::default()
        },
        PlaybackOptions {
            max_checkpoints: 1,
            ..Default::default()
        },
    ] {
        let media = Media::open(Shared::new(&input.file)).unwrap();
        let error = Playback::open_with(media, options).err().unwrap();
        assert!(matches!(
            error,
            ReadError::Invalid {
                operation: "SQ access",
                ..
            }
        ));
    }
    let mut playback = open(input, PlaybackOptions::default());
    let frames = playback.frames();
    let error = playback.seek(frames + 1).unwrap_err();
    assert!(matches!(
        error,
        ReadError::Invalid {
            operation: "SQ access",
            ..
        }
    ));
    assert_eq!(playback.position(), 0);
    let mut short = vec![0f32; 1024 * input.channels - 1];
    let error = playback.read(&mut short).unwrap_err();
    assert!(matches!(
        error,
        ReadError::Invalid {
            operation: "SQ decoder",
            ..
        }
    ));
    playback.seek(frames).unwrap();
    let mut pcm = vec![0f32; 1024 * input.channels];
    assert_eq!(playback.read(&mut pcm).unwrap(), 0);
    playback.seek(0).unwrap();
    assert_eq!(take(&mut playback, u64::MAX), input.reference);
}

/// Run `indexer` to the end in steps of `step` packets, merging each batch.
pub(super) fn index_in_steps<S: Source>(
    playback: &mut Playback<Shared>,
    indexer: &mut Indexer<S>,
    step: u64,
) {
    let mut calls = 0;
    loop {
        let done = indexer.run(step).unwrap();
        let batch = indexer.take_batch();
        assert_eq!(playback.merge_index(batch).unwrap(), done);
        if done {
            break;
        }
        calls += 1;
        assert!(calls < 1000);
    }
}

/// Seeks after a complete index advance less than one interval and decode
/// at most two packets, and return the reference PCM.
pub(super) fn assert_bounded_seeks<R: Source>(
    playback: &mut Playback<R>,
    input: &Input,
    name: &str,
) {
    let frames = input.frames();
    let mut pcm = vec![0f32; 1024 * input.channels];
    for target in (0..frames).step_by(1237).chain([frames - 1, 77, 40000]) {
        let before = playback.stats().clone();
        playback.seek(target).unwrap();
        let n = playback.read(&mut pcm).unwrap();
        let after = playback.stats();
        assert!(
            after.advanced_packets - before.advanced_packets < playback.checkpoint_interval(),
            "{name} seek {target}"
        );
        assert!(
            after.decoded_packets - before.decoded_packets <= 2,
            "{name} seek {target}"
        );
        assert_eq!(
            bits(&pcm[..n * input.channels]),
            input.slice(target, n as u64),
            "{name} seek {target}"
        );
    }
}

#[test]
fn an_indexer_builds_the_index_extend_index_builds() {
    for options in [
        PlaybackOptions {
            checkpoint_interval: 4,
            max_checkpoints: 1024,
        },
        PlaybackOptions {
            checkpoint_interval: 1,
            max_checkpoints: 4,
        },
    ] {
        for input in inputs(40) {
            let name = format!("{} {options:?}", input.name);
            let mut expected = open(&input, options);
            assert!(expected.extend_index(u64::MAX).unwrap());
            // Playback keeps checkpoints of its own before and while the
            // indexer's batches arrive.
            let mut playback = open(&input, options);
            assert_eq!(take(&mut playback, 9000), input.slice(0, 9000), "{name}");
            let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
            assert!(!indexer.run(3).unwrap());
            let batch = indexer.take_batch();
            assert_eq!(batch.packets().end - batch.packets().start, 3, "{name}");
            playback.merge_index(batch).unwrap();
            let at = playback.position();
            assert_eq!(take(&mut playback, 4000), input.slice(at, 4000), "{name}");
            index_in_steps(&mut playback, &mut indexer, 5);
            assert!(indexer.is_complete() && playback.index_complete(), "{name}");
            assert!(indexer.take_batch().is_empty());
            assert_eq!(
                (playback.checkpoints(), playback.checkpoint_interval()),
                (expected.checkpoints(), expected.checkpoint_interval()),
                "{name}"
            );
            assert_eq!(
                playback.indexed_frames(),
                expected.indexed_frames(),
                "{name}"
            );
            assert_eq!(playback.stats().indexed_packets, 0, "{name}");
            assert_bounded_seeks(&mut playback, &input, &name);
        }
    }
}

#[test]
fn an_indexer_on_another_thread_indexes_while_playing() {
    fn send<T: Send>() {}
    send::<Indexer<std::fs::File>>();
    send::<IndexBatch>();
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 8,
    };
    for input in inputs(60) {
        let name = &input.name;
        let source = || std::io::Cursor::new(input.file.clone());
        let mut playback = Playback::open_with(Media::open(source()).unwrap(), options).unwrap();
        let mut indexer = playback.indexer(source()).unwrap();
        let (batches, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            loop {
                let done = indexer.run(3).unwrap();
                batches.send(indexer.take_batch()).unwrap();
                if done {
                    break;
                }
            }
        });
        let mut pcm = vec![0f32; 1024 * input.channels];
        let mut got = vec![];
        loop {
            for batch in received.try_iter() {
                playback.merge_index(batch).unwrap();
            }
            let n = playback.read(&mut pcm).unwrap();
            if n == 0 {
                break;
            }
            got.extend(bits(&pcm[..n * input.channels]));
        }
        assert_eq!(got, input.reference, "{name}");
        worker.join().unwrap();
        for batch in received.try_iter() {
            playback.merge_index(batch).unwrap();
        }
        assert!(playback.index_complete(), "{name}");
        assert!(playback.checkpoints() <= options.max_checkpoints, "{name}");
        assert_bounded_seeks(&mut playback, &input, name);
    }
}

#[test]
fn foreign_out_of_order_and_mismatched_batches_are_rejected() {
    let inputs = inputs(30);
    let (input, other) = (&inputs[0], &inputs[2]);
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 64,
    };
    let rejected = |error: ReadError<Error>, message: &str| {
        assert!(
            matches!(&error, ReadError::Invalid { operation: "SQ access", message: m } if m == message),
            "{error:?}"
        );
    };
    let mut playback = open(input, options);
    let error = playback.indexer(Shared::new(&other.file)).err().unwrap();
    rejected(error, "indexer input differs from the playback input");
    // The same cookie with one more packet.
    let stream = &streams()[0];
    let longer = caf(&stream.cookie, &lengthened(stream, 31).unwrap()).unwrap();
    let error = playback.indexer(Shared::new(&longer)).err().unwrap();
    rejected(error, "indexer input differs from the playback input");
    // A batch of another playback of the same input.
    let twin = open(input, options);
    let mut indexer = twin.indexer(Shared::new(&input.file)).unwrap();
    indexer.run(10).unwrap();
    let error = playback.merge_index(indexer.take_batch()).unwrap_err();
    rejected(error, "index batch belongs to a different playback");
    assert_eq!(playback.checkpoints(), 1);
    // A batch after one that was dropped leaves a gap.
    let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
    indexer.run(10).unwrap();
    // Checkpoints before packets 2, 4, 6 and 8.
    let dropped = indexer.take_batch();
    assert_eq!((dropped.len(), dropped.packets()), (4, 0..10));
    indexer.run(u64::MAX).unwrap();
    let error = playback.merge_index(indexer.take_batch()).unwrap_err();
    rejected(error, "index batch does not continue the index");
    assert_eq!(
        (playback.checkpoints(), playback.index_complete()),
        (1, false)
    );
    // Merged in order, the same batches complete the index.
    playback.merge_index(dropped).unwrap();
    let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
    assert_eq!(indexer.take_batch().packets(), 8..8);
    indexer.run(u64::MAX).unwrap();
    assert!(playback.merge_index(indexer.take_batch()).unwrap());
    assert_eq!(playback.indexed_frames(), input.frames());
    assert_eq!(take(&mut playback, u64::MAX), input.reference);
}

#[test]
fn an_indexer_rejects_reordered_mp4_tables() {
    let stream = &streams()[0];
    let count = stream.packets.len() as u32;
    let optional = [
        sample_table(b"ctts", &[&[count, 0]]),
        sample_table(b"stss", &[&[1], &[count]]),
    ];
    for layout in LAYOUTS {
        let file = mp4_with_tables(&stream.cookie, &stream.packets, layout, &optional).unwrap();
        let reader = Mp4Reader::new(Shared::new(&file)).unwrap();
        let boxes = reader.summary().boxes;
        let expected = reference(reader);
        let playback = Playback::open(Media::open(Shared::new(&file)).unwrap()).unwrap();
        assert!(playback.indexer(Shared::new(&file)).is_ok());
        for (left, right) in [
            (b"stts", b"stsc"),
            (b"stsc", b"stsz"),
            (b"stsz", if layout.co64 { b"co64" } else { b"stco" }),
            (b"ctts", b"stss"),
        ] {
            let (a, b) = (boxes[left], boxes[right]);
            assert_eq!(a.end, b.offset);
            let (start, middle, end) = (a.offset as usize, b.offset as usize, b.end as usize);
            let mut reordered = file.clone();
            reordered[start..end]
                .copy_from_slice(&[&file[middle..end], &file[start..middle]].concat());
            assert_eq!(
                reference(Mp4Reader::new(Shared::new(&reordered)).unwrap()),
                expected
            );
            let error = playback.indexer(Shared::new(&reordered)).err().unwrap();
            assert!(
                matches!(&error, ReadError::Invalid { operation: "SQ access", message }
                    if message == "indexer input differs from the playback input"),
                "{layout:?} {left:?}/{right:?}: {error:?}"
            );
        }
    }
}

#[test]
fn an_indexer_retries_without_repeating_checkpoints_and_can_resume() {
    let stream = &streams()[0];
    let packets = lengthened(stream, 12).unwrap();
    let file = caf(&stream.cookie, &packets).unwrap();
    let reader = CafReader::new(Shared::new(&file)).unwrap();
    let offset = reader.summary().chunks[b"data"].offset
        + 4
        + packets[..8].iter().map(|p| p.len() as u64).sum::<u64>();
    let expected = reference(reader);
    for decode_error in [true, false] {
        let mut playback = Playback::open_with(
            Media::open(Shared::new(&file)).unwrap(),
            PlaybackOptions {
                checkpoint_interval: 2,
                max_checkpoints: 64,
            },
        )
        .unwrap();
        let channels = playback.decoder().info().channel_count as usize;
        let source = Shared::new(&file);
        let mut indexer = playback.indexer(source.clone()).unwrap();
        if decode_error {
            source.change(offset, &[0xff]);
        } else {
            source.truncate(offset);
        }
        for _ in 0..3 {
            let error = indexer.run(u64::MAX).unwrap_err();
            if decode_error {
                assert!(matches!(
                    error,
                    ReadError::Decode {
                        packet_index: Some(8),
                        ..
                    }
                ));
            } else {
                assert!(matches!(
                    error,
                    ReadError::Source(Error {
                        packet_index: Some(8),
                        ..
                    })
                ));
            }
            assert_eq!(indexer.scanned_packets(), 8);
        }
        let batch = indexer.take_batch();
        assert_eq!(batch.packets(), 0..8);
        assert_eq!(
            batch
                .entries
                .iter()
                .map(|(cursor, _)| cursor.packet())
                .collect::<Vec<_>>(),
            vec![2, 4, 6, 8]
        );
        playback.merge_index(batch).unwrap();
        // Taking a batch must not make a failed packet's checkpoint due again.
        assert!(indexer.run(1).is_err());
        let batch = indexer.take_batch();
        assert!(batch.is_empty());
        assert_eq!(batch.packets(), 8..8);
        playback.merge_index(batch).unwrap();
        source.replace(file.clone());
        assert!(indexer.run(u64::MAX).unwrap());
        let batch = indexer.take_batch();
        assert_eq!(
            batch
                .entries
                .iter()
                .map(|(cursor, _)| cursor.packet())
                .collect::<Vec<_>>(),
            vec![10, 12]
        );
        assert!(playback.merge_index(batch).unwrap());
        assert_eq!(indexer.scanned_packets(), 12);
        playback.seek(9000).unwrap();
        assert_eq!(
            take(&mut playback, 1000),
            expected[9000 * channels..10000 * channels]
        );
    }
}

#[test]
fn an_indexer_stops_at_a_failing_packet_and_keeps_the_checkpoints_before_it() {
    let stream = &streams()[0];
    let mut packets = lengthened(stream, 12).unwrap();
    let good = caf(&stream.cookie, &packets).unwrap();
    let reference = reference(CafReader::new(Shared::new(&good)).unwrap());
    packets[7] = vec![0xff];
    let file = caf(&stream.cookie, &packets).unwrap();
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 64,
    };
    let mut playback =
        Playback::open_with(Media::open(Shared::new(&file)).unwrap(), options).unwrap();
    let channels = playback.decoder().info().channel_count as usize;
    let mut indexer = playback.indexer(Shared::new(&file)).unwrap();
    for _ in 0..2 {
        let error = indexer.run(u64::MAX).unwrap_err();
        assert!(
            matches!(
                error,
                ReadError::Decode {
                    packet_index: Some(7),
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(indexer.scanned_packets(), 7);
    }
    let batch = indexer.take_batch();
    assert_eq!((batch.len(), batch.packets()), (3, 0..7));
    assert!(!playback.merge_index(batch).unwrap());
    assert_eq!(playback.checkpoints(), 4);
    playback.seek(5000).unwrap();
    assert_eq!(
        take(&mut playback, 1000),
        reference[5000 * channels..6000 * channels]
    );
}

/// Thread counts for the parallel scans.
const THREADS: [usize; 3] = [2, 3, 4];
fn threads(count: usize) -> NonZeroUsize {
    NonZeroUsize::new(count).unwrap()
}

#[test]
fn scan_workers_are_limited_by_the_request_remaining_packets_and_available_cpus() {
    let decoder = Decoder::from_cookie(&streams()[0].cookie).unwrap();
    let largest = NonZeroUsize::MAX;
    for (threads, budget, remaining) in [
        (NonZeroUsize::MIN, 40, 40),
        (largest, 0, 40),
        (largest, 1, 40),
        (largest, u64::MAX, 0),
        (largest, u64::MAX, 1),
    ] {
        assert!(ScanPlan::new(&decoder, threads, budget, remaining).is_none());
    }
    let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    for (threads, budget, remaining) in [
        (largest, u64::MAX, 3),
        (largest, 2, u64::MAX),
        (threads(2), 40, 40),
    ] {
        let plan = ScanPlan::new(&decoder, threads, budget, remaining);
        let workers = [threads.get() as u64, budget, remaining, cpus as u64]
            .into_iter()
            .min()
            .unwrap() as usize;
        assert_eq!(plan.map(|p| p.workers), (workers > 1).then_some(workers));
    }
}

#[test]
fn scan_ahead_bounds_payload_bytes_until_each_packet_is_taken() {
    let stream = &streams()[0];
    let packets = lengthened(stream, 24).unwrap();
    let budget = packets.iter().map(Vec::len).max().unwrap();
    for file in [
        caf(&stream.cookie, &packets).unwrap(),
        mp4(&stream.cookie, &packets, LAYOUTS[0]).unwrap(),
    ] {
        let mut media = Media::open(Shared::new(&file)).unwrap();
        let mut decoder = Decoder::from_cookie(&stream.cookie).unwrap();
        let plan = ScanPlan::for_workers(&decoder, 2, 8).unwrap();
        let reads = packets.len() as u64 + 1;
        thread::scope(|scope| {
            let mut ahead = ScanAhead::start(scope, plan, media.start(), reads).unwrap();
            // Exercise the full buffer with ordinary packets, including one
            // that takes the entire budget by itself.
            assert_eq!(ahead.free_bytes, READ_AHEAD_BYTES);
            ahead.free_bytes = budget;
            let mut deferred = false;
            for taken in 0..packets.len() {
                ahead.fill(&mut media);
                let loaded = (reads - ahead.reads) as usize;
                let buffered: usize = packets[taken..loaded].iter().map(Vec::len).sum();
                assert!(loaded > taken && buffered <= budget);
                assert_eq!(ahead.free_bytes, budget - buffered);
                if let Some(range) = ahead.pending {
                    assert_eq!(ahead.read.packet(), loaded as u64 + 1);
                    assert_eq!(range.bytes, packets[loaded].len());
                    if range.bytes > ahead.free_bytes {
                        deferred = true;
                    } else {
                        assert_eq!(ahead.jobs.len(), ahead.threads.len() * JOBS_PER_THREAD);
                    }
                }
                let (cursor, packet) = ahead.next(&mut media).unwrap().unwrap();
                assert_eq!(cursor.packet(), taken as u64 + 1);
                decoder.advance_scanned(packet).unwrap();
            }
            assert!(deferred);
            assert!(ahead.next(&mut media).unwrap().is_none());
            assert_eq!(ahead.free_bytes, budget);
        });
    }
}

#[test]
fn hoa_scan_ahead_bounds_carriers_including_preroll_and_ready_packets() {
    use crate::test_streams::hex;
    let data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../data/hoa-expanded-orders-state-v1.json"
    ))
    .unwrap();
    let row = data["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "tenth")
        .unwrap();
    let cookie = hex(&row["cookie"]);
    let mut decoder = Decoder::from_cookie(&cookie).unwrap();
    assert_eq!(decoder.hoa().unwrap().transport_channels(), 121);
    // Even unused carriers must fit if a later packet makes them present.
    let limit = HOA_SPECTRUM_BYTES / (2 * 121 * 1024 * size_of::<f32>());
    let count = limit * 3 + 1;
    let largest = ScanPlan::for_workers(&decoder, usize::MAX, count).unwrap();
    assert_eq!(largest.workers, limit);
    assert_eq!(largest.packets_per_job, 1);
    let plan = ScanPlan::for_workers(&decoder, 2, count).unwrap();
    assert_eq!(plan.packet_limit, limit);
    assert!(plan.packets_per_job > 1);

    let mut packets = vec![hex(&row["good"]); count];
    packets[0] = hex(&row["first"]);
    let file = caf(&cookie, &packets).unwrap();
    let mut media = Media::open(Shared::new(&file)).unwrap();
    let reads = count as u64 + 1;
    thread::scope(|scope| {
        let mut ahead = ScanAhead::start(scope, plan, media.start(), reads).unwrap();
        let mut peak = 0;
        for taken in 0..count {
            let (cursor, packet) = ahead.next(&mut media).unwrap().unwrap();
            let buffered = (reads - ahead.reads) as usize - taken;
            peak = peak.max(buffered);
            assert!(buffered <= limit);
            assert_eq!(ahead.free_packets, limit - buffered + 1);
            assert_eq!(cursor.packet(), taken as u64 + 1);
            let info = decoder.advance_scanned(packet).unwrap();
            assert_eq!(info.frames, if taken == 0 { 1 } else { 2 });
        }
        assert_eq!(peak, limit);
        assert!(ahead.next(&mut media).unwrap().is_none());
        assert_eq!(ahead.free_packets, limit);
        assert_eq!(ahead.free_bytes, READ_AHEAD_BYTES);
    });
}

#[test]
fn scan_ahead_waits_for_space_before_reading_the_next_payload() {
    let stream = &streams()[0];
    let source = Shared::new(&stream.file);
    let reader = CafReader::new(source.clone()).unwrap();
    let first = stream.packets[0].len();
    let second = reader.summary().chunks[b"data"].offset + 4 + first as u64;
    let mut media = Media::open(Fenced::new(source, second..second + 1)).unwrap();
    let decoder = Decoder::from_cookie(&stream.cookie).unwrap();
    let plan = ScanPlan::for_workers(&decoder, 2, 8).unwrap();
    thread::scope(|scope| {
        let mut ahead = ScanAhead::start(scope, plan, media.start(), u64::MAX).unwrap();
        let budget = first.max(stream.packets[1].len());
        ahead.free_bytes = budget;
        ahead.fill(&mut media);
        assert_eq!(ahead.free_bytes, budget - first);
        assert_eq!(ahead.pending.unwrap().bytes, stream.packets[1].len());
        assert!(ahead.stop.is_none());
        assert_eq!(ahead.next(&mut media).unwrap().unwrap().0.packet(), 1);
        assert_eq!(ahead.next(&mut media).err().unwrap().packet_index, Some(1));
    });
}

#[test]
fn parallel_indexing_preserves_the_separate_end_of_table_read() {
    let stream = &streams()[0];
    for file in [
        stream.file.clone(),
        grow_caf_chunk(&stream.file, b"pakt", &[1]),
    ] {
        let source = Shared::new(&file);
        let mut playback = Playback::open(Media::open(source.clone()).unwrap()).unwrap();
        let mut indexer = playback.indexer(source).unwrap();
        let packets = playback.media().track().packet_count;
        let threads = threads(4);
        assert!(!playback.extend_index_parallel(0, threads).unwrap());
        assert!(playback.scanner.is_none());
        assert!(!indexer.run_parallel(0, threads).unwrap());
        for budget in [packets - 1, 1] {
            assert!(!playback.extend_index_parallel(budget, threads).unwrap());
            assert!(!indexer.run_parallel(budget, threads).unwrap());
        }
        assert_eq!(playback.stats().indexed_packets, packets);
        assert_eq!(indexer.scanned_packets(), packets);
        let expected = CafReader::new(Shared::new(&file))
            .map(|_| true)
            .map_err(ReadError::Source);
        for _ in 0..2 {
            assert_eq!(playback.extend_index_parallel(u64::MAX, threads), expected);
            assert_eq!(indexer.run_parallel(u64::MAX, threads), expected);
        }
    }
}

/// The thread counts and budgets to compare for `input`. Composite streams
/// are scanned on the calling thread whatever the count, so one count and
/// one budget cover them. For discrete and HOA streams, budgets of 2 give
/// each thread one packet and 7 leaves a remainder.
fn thread_counts(input: &Input) -> (&'static [usize], &'static [u64]) {
    let scannable = matches!(
        input.kind,
        StreamKind::Stereo | StreamKind::Channels | StreamKind::Hoa
    );
    let scanner = open(input, PlaybackOptions::default())
        .decoder()
        .packet_scanner();
    assert_eq!(scanner.is_some(), scannable, "{}", input.name);
    if scannable {
        (&THREADS, &[u64::MAX, 7, 2])
    } else {
        (&THREADS[2..], &[u64::MAX])
    }
}
/// Everything indexing changes: the checkpoints, where the next scan
/// continues and in which state, and the counts.
pub(super) fn index_state<R: Source>(playback: &Playback<R>) -> String {
    format!(
        "{:?} {} {:?} {:?} {}",
        playback.index.entries,
        playback.index.interval,
        playback
            .scanner
            .as_ref()
            .map(|(decoder, cursor)| (cursor, decoder.checkpoint())),
        playback.stats,
        playback.complete
    )
}

#[test]
fn scanned_packets_advance_like_advance_over_every_fixture_stream() {
    let mut scannable = 0;
    for stream in streams() {
        let mut reference = Decoder::from_cookie(&stream.cookie).unwrap();
        let Some(mut scanner) = reference.packet_scanner() else {
            assert_eq!(stream.kind, StreamKind::Composite);
            continue;
        };
        scannable += 1;
        let mut decoder = reference.clone();
        for packet in &stream.packets {
            assert_eq!(
                decoder.advance_scanned(scanner.scan(packet.clone())),
                reference.advance(packet),
                "{}",
                stream.name
            );
            assert_eq!(
                format!("{:?}", decoder.checkpoint()),
                format!("{:?}", reference.checkpoint())
            );
        }
    }
    assert!(scannable > 0);
}

#[test]
fn parallel_indexing_builds_the_index_extend_index_builds() {
    let inputs = inputs(40);
    for options in [
        PlaybackOptions {
            checkpoint_interval: 4,
            max_checkpoints: 1024,
        },
        PlaybackOptions {
            checkpoint_interval: 1,
            max_checkpoints: 4,
        },
    ] {
        for input in &inputs {
            let (counts, steps) = thread_counts(input);
            for &step in steps {
                for &count in counts {
                    let name = format!("{} {options:?} step {step} threads {count}", input.name);
                    let mut expected = open(input, options);
                    let mut playback = open(input, options);
                    // Playback keeps checkpoints of its own between calls.
                    assert_eq!(take(&mut expected, 3000), input.slice(0, 3000));
                    assert_eq!(take(&mut playback, 3000), input.slice(0, 3000));
                    let mut calls = 0;
                    loop {
                        let done = expected.extend_index(step).unwrap();
                        assert_eq!(
                            playback
                                .extend_index_parallel(step, threads(count))
                                .unwrap(),
                            done,
                            "{name}"
                        );
                        assert_eq!(index_state(&playback), index_state(&expected), "{name}");
                        if done {
                            break;
                        }
                        calls += 1;
                        assert!(calls < 100, "{name}");
                    }
                    assert!(playback.extend_index_parallel(9, threads(count)).unwrap());
                    assert_eq!(index_state(&playback), index_state(&expected), "{name}");
                    assert_eq!(playback.indexed_frames(), expected.indexed_frames());
                }
            }
        }
    }
    // Seeks over an index built in parallel reproduce the reader.
    for input in &inputs {
        let mut playback = open(input, PlaybackOptions::default());
        assert!(
            playback
                .extend_index_parallel(u64::MAX, threads(3))
                .unwrap()
        );
        assert_bounded_seeks(&mut playback, input, &input.name);
    }
}

/// A CAF of the first stream lengthened to 40 packets, with packet 27
/// unreadable as audio, and the PCM of the intact file.
fn failing_input() -> (Vec<u8>, Vec<u32>, usize) {
    let stream = &streams()[0];
    let mut packets = lengthened(stream, 40).unwrap();
    let good = caf(&stream.cookie, &packets).unwrap();
    let reference = reference(CafReader::new(Shared::new(&good)).unwrap());
    let channels = Decoder::from_cookie(&stream.cookie)
        .unwrap()
        .info()
        .channel_count as usize;
    packets[27] = vec![0xff];
    (caf(&stream.cookie, &packets).unwrap(), reference, channels)
}

#[test]
fn parallel_indexing_stops_at_a_failing_packet_as_extend_index_does() {
    let (file, reference, channels) = failing_input();
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 8,
    };
    for count in THREADS {
        for step in [u64::MAX, 4] {
            let open =
                || Playback::open_with(Media::open(Shared::new(&file)).unwrap(), options).unwrap();
            let (mut expected, mut playback) = (open(), open());
            let error = loop {
                let result = expected.extend_index(step);
                assert_eq!(playback.extend_index_parallel(step, threads(count)), result);
                assert_eq!(index_state(&playback), index_state(&expected));
                match result {
                    Ok(done) => assert!(!done),
                    Err(error) => break error,
                }
            };
            assert!(
                matches!(
                    error,
                    ReadError::Decode {
                        packet_index: Some(27),
                        ..
                    }
                ),
                "{error:?}"
            );
            // A retry fails the same way; earlier positions stay reachable.
            for _ in 0..2 {
                assert_eq!(
                    playback.extend_index_parallel(step, threads(count)),
                    Err(error.clone())
                );
                assert_eq!(expected.extend_index(step), Err(error.clone()));
                assert_eq!(index_state(&playback), index_state(&expected));
            }
            playback.seek(20000).unwrap();
            assert_eq!(
                take(&mut playback, 4000),
                reference[20000 * channels..24000 * channels]
            );
        }
    }
}

#[test]
fn parallel_indexing_reports_source_errors_as_extend_index_does() {
    let stream = &streams()[0];
    let packets = lengthened(stream, 40).unwrap();
    let file = caf(&stream.cookie, &packets).unwrap();
    let reader = CafReader::new(Shared::new(&file)).unwrap();
    let offset = reader.summary().chunks[b"data"].offset
        + 4
        + packets[..30].iter().map(|p| p.len() as u64).sum::<u64>();
    let options = PlaybackOptions {
        checkpoint_interval: 3,
        max_checkpoints: 64,
    };
    for count in THREADS {
        for step in [u64::MAX, 6] {
            let sources = [Shared::new(&file), Shared::new(&file)];
            let open = |source: &Shared| {
                Playback::open_with(Media::open(source.clone()).unwrap(), options).unwrap()
            };
            let (mut expected, mut playback) = (open(&sources[0]), open(&sources[1]));
            for source in &sources {
                source.truncate(offset);
            }
            let error = loop {
                let result = expected.extend_index(step);
                assert_eq!(playback.extend_index_parallel(step, threads(count)), result);
                assert_eq!(index_state(&playback), index_state(&expected));
                match result {
                    Ok(done) => assert!(!done),
                    Err(error) => break error,
                }
            };
            assert!(
                matches!(
                    error,
                    ReadError::Source(Error {
                        packet_index: Some(30),
                        ..
                    })
                ),
                "{error:?}"
            );
            // The source recovers and indexing continues where it stopped.
            for source in &sources {
                source.replace(file.clone());
            }
            loop {
                let done = expected.extend_index(step).unwrap();
                assert_eq!(
                    playback
                        .extend_index_parallel(step, threads(count))
                        .unwrap(),
                    done
                );
                assert_eq!(index_state(&playback), index_state(&expected));
                if done {
                    break;
                }
            }
        }
    }
}

/// An indexer's batches, as text: the packets, the checkpoints and whether
/// the end was reached.
fn batch_state(batch: &IndexBatch) -> String {
    format!(
        "{:?} {:?} {}",
        batch.packets(),
        batch.entries,
        batch.is_complete()
    )
}

#[test]
fn a_parallel_indexer_collects_the_batches_run_collects() {
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 8,
    };
    for input in inputs(40) {
        let (counts, steps) = thread_counts(&input);
        for &count in counts {
            for &step in steps {
                let name = format!("{} threads {count} step {step}", input.name);
                let mut expected = open(&input, options);
                let mut playback = open(&input, options);
                let mut sequential = expected.indexer(Shared::new(&input.file)).unwrap();
                let mut parallel = playback.indexer(Shared::new(&input.file)).unwrap();
                loop {
                    let done = sequential.run(step).unwrap();
                    assert_eq!(parallel.run_parallel(step, threads(count)).unwrap(), done);
                    assert_eq!(parallel.scanned_packets(), sequential.scanned_packets());
                    let (a, b) = (parallel.take_batch(), sequential.take_batch());
                    assert_eq!(batch_state(&a), batch_state(&b), "{name}");
                    assert_eq!(playback.merge_index(a).unwrap(), done);
                    assert_eq!(expected.merge_index(b).unwrap(), done);
                    if done {
                        break;
                    }
                }
                assert!(parallel.is_complete() && playback.index_complete());
                assert_eq!(index_state(&playback), index_state(&expected), "{name}");
            }
        }
    }
}

#[test]
fn a_parallel_indexer_stops_at_failing_packets_and_resumes() {
    let (file, reference, channels) = failing_input();
    let options = PlaybackOptions {
        checkpoint_interval: 2,
        max_checkpoints: 64,
    };
    for count in THREADS {
        let source = Shared::new(&file);
        let mut playback =
            Playback::open_with(Media::open(source.clone()).unwrap(), options).unwrap();
        let mut sequential = playback.indexer(source.clone()).unwrap();
        let mut parallel = playback.indexer(source).unwrap();
        for _ in 0..2 {
            let error = sequential.run(u64::MAX).unwrap_err();
            assert_eq!(
                parallel.run_parallel(u64::MAX, threads(count)).unwrap_err(),
                error
            );
            assert!(matches!(
                error,
                ReadError::Decode {
                    packet_index: Some(27),
                    ..
                }
            ));
            assert_eq!(parallel.scanned_packets(), 27);
        }
        let batch = parallel.take_batch();
        assert_eq!(batch_state(&batch), batch_state(&sequential.take_batch()));
        assert_eq!((batch.len(), batch.packets()), (13, 0..27));
        playback.merge_index(batch).unwrap();
        playback.seek(20000).unwrap();
        assert_eq!(
            take(&mut playback, 4000),
            reference[20000 * channels..24000 * channels]
        );
    }
}

#[test]
fn fast_playback_limits_workers_before_allocation_and_after_seeks() {
    let stream = &streams()[0];
    let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    for (count, batches) in [(2, 1), (4, 1), (5, 2), (24, 6)] {
        let packets = lengthened(stream, count).unwrap();
        let file = caf(&stream.cookie, &packets).unwrap();
        let open = |threads| {
            Playback::open_with_precision(
                Media::open(Shared::new(&file)).unwrap(),
                PlaybackOptions::default(),
                Precision::Fast,
                threads,
            )
            .unwrap()
        };
        let expected = take(&mut open(1), u64::MAX);
        let mut playback = open(usize::MAX);
        assert!(playback.fast_active());
        assert_eq!(playback.fast_threads(), cpus.min(batches));

        // The last 1024 frames and their warmup fit in one batch. Check
        // before EOF, which would unconditionally drop the pipeline.
        let channels = playback.decoder().info().channel_count as usize;
        let mut pcm = vec![0.; 1024 * channels];
        let tail = playback.frames() - 1024;
        playback.seek(tail).unwrap();
        let n = playback.read(&mut pcm).unwrap();
        assert!((1..1024).contains(&n));
        let start = tail as usize * channels;
        assert_eq!(
            bits(&pcm[..n * channels]),
            expected[start..start + n * channels]
        );
        assert!(playback.pipeline.is_none());
        assert_eq!(playback.fast_threads(), cpus.min(batches));
        playback.seek(0).unwrap();
        assert_eq!(take(&mut playback, u64::MAX), expected);
    }
}

#[test]
fn fast_playback_matches_fast_reader_and_threads_are_bit_identical() {
    let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    for input in inputs(24) {
        let fast_eligible = matches!(
            input.kind,
            StreamKind::Stereo | StreamKind::Channels | StreamKind::Hoa
        );
        // Reference fast PCM from Reader::open_with_precision (single-threaded).
        let fast_ref = {
            let is_caf = input.file.starts_with(b"caff");
            let mut out = Vec::new();
            let mut pcm = vec![0f32; 1024 * input.channels];
            if is_caf {
                let mut reader = Reader::open_with_precision(
                    CafReader::new(Shared::new(&input.file)).unwrap(),
                    None,
                    None,
                    Access::Sequential,
                    Precision::Fast,
                    1,
                )
                .unwrap();
                assert_eq!(reader.fast_active(), fast_eligible, "{}", input.name);
                while let n @ 1.. = reader.read(&mut pcm).unwrap() {
                    out.extend(bits(&pcm[..n * input.channels]));
                }
            } else {
                let mut reader = Reader::open_with_precision(
                    Mp4Reader::new(Shared::new(&input.file)).unwrap(),
                    None,
                    None,
                    Access::Sequential,
                    Precision::Fast,
                    1,
                )
                .unwrap();
                assert_eq!(reader.fast_active(), fast_eligible, "{}", input.name);
                while let n @ 1.. = reader.read(&mut pcm).unwrap() {
                    out.extend(bits(&pcm[..n * input.channels]));
                }
            }
            out
        };

        for threads in [1, 4, 0] {
            let media = Media::open(Shared::new(&input.file)).unwrap();
            let mut playback = Playback::open_with_precision(
                media,
                PlaybackOptions::default(),
                Precision::Fast,
                threads,
            )
            .unwrap();
            assert_eq!(playback.precision(), Precision::Fast);
            assert_eq!(playback.fast_active(), fast_eligible, "{}", input.name);
            if !fast_eligible {
                assert_eq!(playback.fast_threads(), 1, "{}", input.name);
                assert!(playback.fast_decoder().is_none(), "{}", input.name);
            } else {
                assert!(playback.fast_decoder().is_some(), "{}", input.name);
                let limit = if threads == 0 { 8 } else { threads };
                assert_eq!(
                    playback.fast_threads(),
                    cpus.min(limit).min(6),
                    "{}",
                    input.name
                );
            }

            let got = take(&mut playback, u64::MAX);
            assert_eq!(got, fast_ref, "{} threads={threads}", input.name);
            let mut pcm = vec![0f32; 1024 * input.channels];
            assert_eq!(playback.read(&mut pcm).unwrap(), 0);
            assert_eq!(playback.position(), playback.frames());

            if fast_eligible {
                let max_diff = got
                    .iter()
                    .zip(&input.reference)
                    .map(|(&a, &b)| (f32::from_bits(a) - f32::from_bits(b)).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    max_diff < 1e-4,
                    "{} threads={threads}: max_diff={max_diff}",
                    input.name
                );
            } else {
                assert_eq!(got, input.reference, "{} fallback bit-exact", input.name);
            }
        }
    }
}

#[test]
fn fast_playback_seeks_and_thinning_match_sequential_fast_decode() {
    let options = PlaybackOptions {
        checkpoint_interval: 3,
        max_checkpoints: 4,
    };
    for input in inputs(28) {
        let mut baseline = Playback::open_with_precision(
            Media::open(Shared::new(&input.file)).unwrap(),
            PlaybackOptions::default(),
            Precision::Fast,
            1,
        )
        .unwrap();
        let fast_all = take(&mut baseline, u64::MAX);
        let frames = input.frames();
        let targets = [
            0,
            1,
            777,
            4096,
            frames / 2,
            frames.saturating_sub(3000),
            frames.saturating_sub(1),
            frames,
            2048,
            0,
        ];

        for threads in [1, 4] {
            for preindex in [false, true] {
                let mut playback = Playback::open_with_precision(
                    Media::open(Shared::new(&input.file)).unwrap(),
                    options,
                    Precision::Fast,
                    threads,
                )
                .unwrap();
                if preindex {
                    assert!(
                        playback
                            .extend_index_parallel(u64::MAX, NonZeroUsize::new(4).unwrap())
                            .unwrap()
                    );
                    assert!(playback.index_complete());
                }
                for &target in &targets {
                    playback.seek(target).unwrap();
                    let want_frames = 3500.min(frames - target);
                    let got = take(&mut playback, want_frames);
                    let start = target as usize * input.channels;
                    let end = (target + want_frames) as usize * input.channels;
                    assert_eq!(
                        got,
                        fast_all[start..end],
                        "{} threads={threads} preindex={preindex} target={target}",
                        input.name
                    );
                }
            }
        }
    }
}

#[test]
fn fast_and_frozen_saved_indexes_are_interoperable() {
    let options = PlaybackOptions {
        checkpoint_interval: 4,
        max_checkpoints: 32,
    };
    let discrete_inputs: Vec<_> = inputs(24)
        .into_iter()
        .filter(|i| matches!(i.kind, StreamKind::Stereo | StreamKind::Channels))
        .take(4)
        .collect();
    assert!(!discrete_inputs.is_empty());

    for input in discrete_inputs {
        let mut frozen = open(&input, options);
        let mut fast = Playback::open_with_precision(
            Media::open(Shared::new(&input.file)).unwrap(),
            options,
            Precision::Fast,
            4,
        )
        .unwrap();
        let fast_all = {
            let mut p = Playback::open_with_precision(
                Media::open(Shared::new(&input.file)).unwrap(),
                options,
                Precision::Fast,
                1,
            )
            .unwrap();
            take(&mut p, u64::MAX)
        };

        // Build index via background Indexer on both playbacks and save.
        let mut frozen_indexer = frozen.indexer(Shared::new(&input.file)).unwrap();
        let mut fast_indexer = fast.indexer(Shared::new(&input.file)).unwrap();
        assert!(frozen_indexer.run(u64::MAX).unwrap());
        assert!(
            fast_indexer
                .run_parallel(u64::MAX, NonZeroUsize::new(4).unwrap())
                .unwrap()
        );
        assert!(frozen.merge_index(frozen_indexer.take_batch()).unwrap());
        assert!(fast.merge_index(fast_indexer.take_batch()).unwrap());

        let frozen_digest = frozen_indexer.input_digest().unwrap();
        let fast_digest = fast_indexer.input_digest().unwrap();
        let frozen_bytes = frozen.save_index(&frozen_digest).unwrap();
        let fast_bytes = fast.save_index(&fast_digest).unwrap();
        assert_eq!(frozen_bytes, fast_bytes, "{}", input.name);

        // Load frozen-saved index into a fresh Fast playback (4 threads).
        let mut loaded_fast = Playback::open_with_precision(
            Media::open(Shared::new(&input.file)).unwrap(),
            options,
            Precision::Fast,
            4,
        )
        .unwrap();
        let mut loader = loaded_fast.indexer(Shared::new(&input.file)).unwrap();
        assert!(loader.load_index(&frozen_bytes).unwrap());
        assert!(loaded_fast.merge_index(loader.take_batch()).unwrap());
        assert!(loaded_fast.index_complete());
        let pos = input.frames() / 2;
        loaded_fast.seek(pos).unwrap();
        let want = 4096.min(input.frames() - pos);
        assert_eq!(
            take(&mut loaded_fast, want),
            fast_all[pos as usize * input.channels..(pos + want) as usize * input.channels],
            "{}",
            input.name
        );

        // Load fast-saved index into a fresh Frozen playback.
        let mut loaded_frozen = open(&input, options);
        let mut loader = loaded_frozen.indexer(Shared::new(&input.file)).unwrap();
        assert!(loader.load_index(&fast_bytes).unwrap());
        assert!(loaded_frozen.merge_index(loader.take_batch()).unwrap());
        assert!(loaded_frozen.index_complete());
        loaded_frozen.seek(pos).unwrap();
        assert_eq!(
            take(&mut loaded_frozen, want),
            input.slice(pos, want),
            "{}",
            input.name
        );
    }
}

#[test]
fn fast_playback_stops_at_failing_packet_and_recovers_from_source_error() {
    // 1. Failing decode packet (packet 27) stops cleanly in both 1-thread and 4-thread fast modes.
    let (file, _frozen_ref, channels) = failing_input();
    let mut baseline = Playback::open_with_precision(
        Media::open(Shared::new(&file)).unwrap(),
        PlaybackOptions::default(),
        Precision::Fast,
        1,
    )
    .unwrap();
    let mut pcm = vec![0f32; 1024 * channels];
    let mut fast_prefix = Vec::new();
    let expected_err = loop {
        match baseline.read(&mut pcm) {
            Ok(n) => fast_prefix.extend(bits(&pcm[..n * channels])),
            Err(err) => break err,
        }
    };
    let stopped = 27 * 1024 - PRIMING as u64;
    assert_eq!(baseline.position(), stopped);
    assert!(matches!(
        expected_err,
        ReadError::Decode {
            packet_index: Some(27),
            ..
        }
    ));

    for threads in [1, 4] {
        let mut playback = Playback::open_with_precision(
            Media::open(Shared::new(&file)).unwrap(),
            PlaybackOptions::default(),
            Precision::Fast,
            threads,
        )
        .unwrap();
        let mut got = Vec::new();
        let err = loop {
            match playback.read(&mut pcm) {
                Ok(n) => got.extend(bits(&pcm[..n * channels])),
                Err(err) => break err,
            }
        };
        assert_eq!(playback.position(), stopped, "threads={threads}");
        assert_eq!(got, fast_prefix, "threads={threads}");
        assert!(
            matches!(
                err,
                ReadError::Decode {
                    packet_index: Some(27),
                    ..
                }
            ),
            "threads={threads}: {err:?}"
        );
        // Retrying fails at the same packet without moving position.
        assert_eq!(playback.read(&mut pcm).unwrap_err(), err);
        assert_eq!(playback.position(), stopped);
        // Seeking before the failing packet works normally.
        playback.seek(5000).unwrap();
        assert_eq!(
            take(&mut playback, 4000),
            fast_prefix[5000 * channels..9000 * channels],
            "threads={threads}"
        );
    }

    // 2. Recoverable source error keeps position and finishes bit-identically after recovery.
    // Use enough packets (80) to exceed the 4-worker prefetch window (32 packets) so
    // truncating after two reads hits a real source error during streaming.
    let discrete = inputs(80)
        .into_iter()
        .find(|i| matches!(i.kind, StreamKind::Stereo | StreamKind::Channels))
        .unwrap();
    let fast_all = {
        let mut p = Playback::open_with_precision(
            Media::open(Shared::new(&discrete.file)).unwrap(),
            PlaybackOptions::default(),
            Precision::Fast,
            1,
        )
        .unwrap();
        take(&mut p, u64::MAX)
    };
    for threads in [1, 4] {
        let shared = Shared::new(&discrete.file);
        let mut playback = Playback::open_with_precision(
            Media::open(shared.clone()).unwrap(),
            PlaybackOptions::default(),
            Precision::Fast,
            threads,
        )
        .unwrap();
        let mut pcm = vec![0f32; 1024 * discrete.channels];
        let mut got = Vec::new();
        for _ in 0..2 {
            let n = playback.read(&mut pcm).unwrap();
            got.extend(bits(&pcm[..n * discrete.channels]));
        }
        shared.truncate(discrete.file.len() as u64 - discrete.file.len() as u64 / 4);
        let err = loop {
            match playback.read(&mut pcm) {
                Ok(n) => {
                    assert!(n > 0);
                    got.extend(bits(&pcm[..n * discrete.channels]));
                }
                Err(err) => break err,
            }
        };
        assert!(matches!(err, ReadError::Source(_)), "{err:?}");
        let pos = playback.position();
        assert_eq!(playback.read(&mut pcm).unwrap_err(), err);
        assert_eq!(playback.position(), pos);
        shared.replace(discrete.file.clone());
        got.extend(take(&mut playback, u64::MAX));
        assert_eq!(got, fast_all, "threads={threads}");
    }
}

#[test]
fn fast_hoa_parallel_playback_stops_at_failing_packet_and_recovers_from_source_error() {
    let hoa_stream = streams()
        .into_iter()
        .find(|s| s.kind == StreamKind::Hoa)
        .expect("HOA fixture stream");
    let channels = Decoder::from_cookie(&hoa_stream.cookie)
        .unwrap()
        .info()
        .channel_count as usize;
    let good_packets = lengthened(&hoa_stream, 80).expect("lengthened HOA stream");

    // 1. Corrupt packet 27 mid-stream (inside multi-threaded prefetch) stops atomically.
    let mut failing_packets = good_packets[..40].to_vec();
    failing_packets[27] = vec![0xff; 12];
    let bad_file = caf(&hoa_stream.cookie, &failing_packets).unwrap();
    let mut baseline = Playback::open_with_precision(
        Media::open(Shared::new(&bad_file)).unwrap(),
        PlaybackOptions::default(),
        Precision::Fast,
        1,
    )
    .unwrap();
    assert!(baseline.fast_active());
    let mut pcm = vec![0f32; 1024 * channels];
    let mut fast_prefix = Vec::new();
    let expected_err = loop {
        match baseline.read(&mut pcm) {
            Ok(n) => fast_prefix.extend(bits(&pcm[..n * channels])),
            Err(err) => break err,
        }
    };
    let stopped = 27 * 1024 - PRIMING as u64;
    assert_eq!(baseline.position(), stopped);
    assert!(matches!(
        expected_err,
        ReadError::Decode {
            packet_index: Some(27),
            ..
        }
    ));

    let mut par = Playback::open_with_precision(
        Media::open(Shared::new(&bad_file)).unwrap(),
        PlaybackOptions::default(),
        Precision::Fast,
        4,
    )
    .unwrap();
    let mut got = Vec::new();
    let err = loop {
        match par.read(&mut pcm) {
            Ok(n) => got.extend(bits(&pcm[..n * channels])),
            Err(err) => break err,
        }
    };
    assert_eq!(par.position(), stopped);
    assert_eq!(got, fast_prefix);
    assert_eq!(err, expected_err);
    assert_eq!(par.read(&mut pcm).unwrap_err(), err);
    assert_eq!(par.position(), stopped);
    par.seek(4096).unwrap();
    assert_eq!(
        take(&mut par, 3000),
        fast_prefix[4096 * channels..7096 * channels]
    );

    // 2. Recoverable source truncation on an 80-packet HOA stream (> 32-packet prefetch).
    let good_file = caf(&hoa_stream.cookie, &good_packets).unwrap();
    let fast_all = {
        let mut p = Playback::open_with_precision(
            Media::open(Shared::new(&good_file)).unwrap(),
            PlaybackOptions::default(),
            Precision::Fast,
            1,
        )
        .unwrap();
        take(&mut p, u64::MAX)
    };
    let shared = Shared::new(&good_file);
    let mut par = Playback::open_with_precision(
        Media::open(shared.clone()).unwrap(),
        PlaybackOptions::default(),
        Precision::Fast,
        4,
    )
    .unwrap();
    let mut got = Vec::new();
    for _ in 0..2 {
        let n = par.read(&mut pcm).unwrap();
        got.extend(bits(&pcm[..n * channels]));
    }
    shared.truncate(good_file.len() as u64 - good_file.len() as u64 / 4);
    let err = loop {
        match par.read(&mut pcm) {
            Ok(n) => {
                assert!(n > 0);
                got.extend(bits(&pcm[..n * channels]));
            }
            Err(err) => break err,
        }
    };
    assert!(matches!(err, ReadError::Source(_)), "{err:?}");
    let pos = par.position();
    assert_eq!(par.read(&mut pcm).unwrap_err(), err);
    assert_eq!(par.position(), pos);
    shared.replace(good_file);
    got.extend(take(&mut par, u64::MAX));
    assert_eq!(got, fast_all);
}

/// Benchmark inputs for `examples/realtime.rs`: every fixture stream
/// lengthened to `APAC_BENCH_PACKETS` packets (default 3000, about 64 s at
/// 48 kHz), written as CAF and MP4 into the new directory `APAC_BENCH_DIR`.
///
/// ```sh
/// APAC_BENCH_DIR=bench-streams cargo test --release -p apac-container --lib \
///     write_benchmark_streams -- --ignored
/// ```
#[test]
#[ignore = "writes benchmark files; run explicitly with APAC_BENCH_DIR set"]
fn write_benchmark_streams() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("APAC_BENCH_DIR").expect("set APAC_BENCH_DIR to a new directory"),
    );
    let count = std::env::var("APAC_BENCH_PACKETS").map_or(3000, |v| v.parse().unwrap());
    std::fs::create_dir(&dir).unwrap();
    for (i, stream) in streams().iter().enumerate() {
        let Some(packets) = lengthened(stream, count) else {
            continue;
        };
        let name: String = stream
            .name
            .chars()
            .filter_map(|c| match c {
                '[' => Some('-'),
                ']' => None,
                c => Some(c),
            })
            .collect();
        let caf = caf(&stream.cookie, &packets).unwrap();
        let mp4 = mp4(&stream.cookie, &packets, LAYOUTS[i % LAYOUTS.len()]).unwrap();
        std::fs::write(dir.join(format!("{name}.caf")), caf).unwrap();
        std::fs::write(dir.join(format!("{name}.m4a")), mp4).unwrap();
    }
}
