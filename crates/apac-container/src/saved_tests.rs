//! A saved index loads into a later playback of the same input exactly as
//! scanning builds the index, continues from a partial save, takes its
//! interval into other options, and is rejected without any change when
//! damaged, written by another build, saved for another input or for a
//! stream whose state cannot be saved.
use super::tests::{Input, assert_bounded_seeks, index_in_steps, index_state, inputs, open, take};
use super::*;
use crate::test_source::Shared;
use sha2::{Digest, Sha256};

const OPTIONS: [PlaybackOptions; 2] = [
    PlaybackOptions {
        checkpoint_interval: 4,
        max_checkpoints: 1024,
    },
    PlaybackOptions {
        checkpoint_interval: 1,
        max_checkpoints: 4,
    },
];

fn discrete(input: &&Input) -> bool {
    matches!(input.kind, StreamKind::Stereo | StreamKind::Channels)
}
/// A playback of `input` with a complete index, saved.
fn indexed(input: &Input, options: PlaybackOptions) -> (Playback<Shared>, Vec<u8>) {
    let mut playback = open(input, options);
    assert!(playback.extend_index(u64::MAX).unwrap());
    let saved = save(&mut playback, input);
    (playback, saved)
}
fn save(playback: &mut Playback<Shared>, input: &Input) -> Vec<u8> {
    let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
    playback
        .save_index(&indexer.input_digest().unwrap())
        .unwrap()
}
/// A new playback of `input` with `saved` loaded by its indexer and merged.
fn load(
    input: &Input,
    options: PlaybackOptions,
    saved: &[u8],
) -> (Playback<Shared>, Indexer<Shared>, bool) {
    let mut playback = open(input, options);
    let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
    let complete = indexer.load_index(saved).unwrap();
    assert_eq!(
        playback.merge_index(indexer.take_batch()).unwrap(),
        complete
    );
    (playback, indexer, complete)
}
fn same_index<R: Source>(actual: &Playback<R>, expected: &Playback<R>, name: &str) {
    assert_eq!(
        format!("{:?}", actual.index.entries),
        format!("{:?}", expected.index.entries),
        "{name}"
    );
    assert_eq!(actual.index.interval, expected.index.interval, "{name}");
    assert_eq!(actual.complete, expected.complete, "{name}");
    assert_eq!(actual.indexed_frames(), expected.indexed_frames(), "{name}");
}
/// What loading may change: the indexer's position, state and batch.
fn indexer_state<S>(indexer: &Indexer<S>) -> String {
    let batch = &indexer.batch;
    format!(
        "{:?} {} {} {} {} {:?} {} {} {:?} {} {:?}",
        indexer.cursor,
        indexer.last_checkpoint,
        indexer.interval,
        indexer.complete,
        indexer.scanned_packets,
        indexer.decoder.checkpoint(),
        batch.start,
        batch.end,
        batch.entries,
        batch.complete,
        batch.loaded,
    )
}
fn rejected<T: std::fmt::Debug>(result: Result<T, ReadError<Error>>) -> String {
    match result.unwrap_err() {
        ReadError::Invalid { operation, message } => {
            assert_eq!(operation, "SQ access");
            message
        }
        other => panic!("{other}"),
    }
}
fn reseal(mut body: Vec<u8>) -> Vec<u8> {
    let trailer = Sha256::digest(&body);
    body.extend_from_slice(&trailer);
    body
}

#[test]
fn a_saved_index_loads_as_scanning_builds_it_and_bounds_every_seek() {
    for options in OPTIONS {
        for input in inputs(40).iter().filter(discrete) {
            let name = format!("{} {options:?}", input.name);
            let (expected, saved) = indexed(input, options);
            // The index decides the bytes, not how it was built.
            let mut playback = open(input, options);
            let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
            index_in_steps(&mut playback, &mut indexer, 7);
            let digest = indexer.input_digest().unwrap();
            assert_eq!(
                digest.sha256(),
                <[u8; 32]>::from(Sha256::digest(&input.file))
            );
            assert_eq!(digest.bytes(), input.file.len() as u64);
            assert_eq!(playback.save_index(&digest).unwrap(), saved, "{name}");
            let mut parallel = open(input, options);
            assert!(
                parallel
                    .extend_index_parallel(u64::MAX, NonZeroUsize::new(3).unwrap())
                    .unwrap()
            );
            assert_eq!(save(&mut parallel, input), saved, "{name}");

            let (mut loaded, mut indexer, complete) = load(input, options, &saved);
            assert!(complete, "{name}");
            same_index(&loaded, &expected, &name);
            assert_eq!(loaded.stats().indexed_packets, 0, "{name}");
            assert!(indexer.run(u64::MAX).unwrap());
            assert!(indexer.take_batch().is_empty());
            assert_eq!(indexer.scanned_packets(), 0, "{name}");
            assert_bounded_seeks(&mut loaded, input, &name);
        }
    }
}

#[test]
fn a_partial_saved_index_continues_to_the_index_scanning_builds() {
    let options = OPTIONS[0];
    for input in inputs(40).iter().filter(discrete) {
        let name = &input.name;
        let (expected, _) = indexed(input, options);
        let mut partial = open(input, options);
        assert!(!partial.extend_index(13).unwrap());
        let saved = save(&mut partial, input);
        // The indexer that loaded it continues from its last checkpoint...
        let (mut playback, mut indexer, complete) = load(input, options, &saved);
        assert!(!complete, "{name}");
        assert_eq!(playback.checkpoints(), partial.checkpoints(), "{name}");
        assert_eq!(indexer.cursor.packet(), 12, "{name}");
        index_in_steps(&mut playback, &mut indexer, 5);
        assert_eq!(indexer.scanned_packets(), 28, "{name}");
        // ... and so does the playback.
        let (mut extended, _, _) = load(input, options, &saved);
        assert!(extended.extend_index(u64::MAX).unwrap());
        assert_eq!(extended.stats().indexed_packets, 28, "{name}");
        for playback in [&mut playback, &mut extended] {
            same_index(playback, &expected, name);
            assert_bounded_seeks(playback, input, name);
        }
    }
}

#[test]
fn a_saved_index_keeps_its_interval_and_thins_to_the_playback_limit() {
    let every = PlaybackOptions {
        checkpoint_interval: 1,
        max_checkpoints: 1024,
    };
    for input in inputs(40).iter().filter(discrete).take(6) {
        let name = &input.name;
        let (_, saved) = indexed(input, every);
        // A smaller limit thins it as scanning thins.
        let (expected, _) = indexed(input, OPTIONS[1]);
        let (mut playback, _, _) = load(input, OPTIONS[1], &saved);
        same_index(&playback, &expected, name);
        assert_bounded_seeks(&mut playback, input, name);
        // Another first interval gives way to the saved one.
        let (mut playback, _, _) = load(input, PlaybackOptions::default(), &saved);
        assert_eq!(
            (playback.checkpoints(), playback.checkpoint_interval()),
            (41, 1),
            "{name}"
        );
        assert_bounded_seeks(&mut playback, input, name);
    }
}

#[test]
fn a_loaded_index_replaces_an_incomplete_index_but_never_a_complete_one() {
    let options = OPTIONS[0];
    let inputs = inputs(40);
    let input = inputs.iter().find(discrete).unwrap();
    let (mut complete, saved) = indexed(input, options);
    let before = index_state(&complete);
    let mut indexer = complete.indexer(Shared::new(&input.file)).unwrap();
    assert!(indexer.load_index(&saved).unwrap());
    assert!(complete.merge_index(indexer.take_batch()).unwrap());
    assert_eq!(index_state(&complete), before);

    let mut partial = open(input, options);
    assert!(!partial.extend_index(5).unwrap());
    let short = save(&mut partial, input);
    assert!(!partial.extend_index(16).unwrap());
    let longer = save(&mut partial, input);
    // Reading keeps checkpoints at packets 0, 4 and 8, where the indexer
    // starts: a saved index that ends before is left alone, unread.
    let mut playback = open(input, options);
    assert_eq!(take(&mut playback, 9000), input.slice(0, 9000));
    assert_eq!(playback.checkpoints(), 3);
    let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
    let state = indexer_state(&indexer);
    assert!(!indexer.load_index(&short).unwrap());
    assert_eq!(indexer_state(&indexer), state);
    assert!(indexer.digest.is_none());
    // One that ends after replaces the index, and later batches follow it.
    assert!(!indexer.load_index(&longer).unwrap());
    assert!(!playback.merge_index(indexer.take_batch()).unwrap());
    assert_eq!(playback.checkpoints(), 6);
    index_in_steps(&mut playback, &mut indexer, 3);
    assert_eq!(indexer.scanned_packets(), 20);
    same_index(&playback, &complete, &input.name);
    let at = playback.position();
    assert_eq!(take(&mut playback, 5000), input.slice(at, 5000));
    assert_bounded_seeks(&mut playback, input, &input.name);
}

#[test]
fn older_workers_must_cover_the_interval_of_a_loaded_index() {
    let options = OPTIONS[0];
    let inputs = inputs(40);
    let input = inputs.iter().find(discrete).unwrap();
    let mut partial = open(input, options);
    assert!(!partial.extend_index(9).unwrap());
    let saved = save(&mut partial, input);
    for old_interval in [16, 3, 2] {
        let mut playback = open(
            input,
            PlaybackOptions {
                checkpoint_interval: old_interval,
                ..options
            },
        );
        let mut older = playback.indexer(Shared::new(&input.file)).unwrap();
        assert!(older.run(u64::MAX).unwrap());
        let mut loader = playback.indexer(Shared::new(&input.file)).unwrap();
        assert!(!loader.load_index(&saved).unwrap());
        assert!(!playback.merge_index(loader.take_batch()).unwrap());
        let before = index_state(&playback);
        let merged = playback.merge_index(older.take_batch());
        if old_interval == 2 {
            assert!(merged.unwrap());
        } else {
            assert_eq!(rejected(merged), "index batch does not continue the index");
            assert_eq!(index_state(&playback), before);
            index_in_steps(&mut playback, &mut loader, 7);
        }
        assert!(playback.index_complete());
        assert_bounded_seeks(&mut playback, input, &input.name);
    }
}

#[test]
fn digest_reuse_rechecks_length_revision_and_unversioned_content() {
    let stream = crate::test_streams::streams()
        .into_iter()
        .find(|s| matches!(s.kind, StreamKind::Stereo | StreamKind::Channels))
        .unwrap();
    for (source, grow) in [
        (Shared::new(&stream.file), true),
        (Shared::new(&stream.file), false),
        (Shared::new(&stream.file).without_revision(), false),
    ] {
        let mut playback =
            Playback::open_with(Media::open(source.clone()).unwrap(), OPTIONS[0]).unwrap();
        let mut indexer = playback.indexer(source.clone()).unwrap();
        let digest = indexer.input_digest().unwrap();
        assert!(playback.extend_index(u64::MAX).unwrap());
        let saved = playback.save_index(&digest).unwrap();
        let has_revision = playback.media().track().revision.is_some();
        if grow {
            source.change_quietly(digest.bytes(), &[0]);
        } else {
            source.change(digest.bytes() - 1, &[stream.file.last().unwrap() ^ 1]);
        }
        let before = indexer_state(&indexer);
        if has_revision {
            assert!(matches!(indexer.input_digest(), Err(ReadError::Source(_))));
            assert!(matches!(
                indexer.load_index(&saved),
                Err(ReadError::Source(_))
            ));
            assert!(matches!(
                playback.save_index(&digest),
                Err(ReadError::Source(_))
            ));
        } else {
            assert_ne!(indexer.input_digest().unwrap().sha256(), digest.sha256());
            assert_eq!(rejected(indexer.load_index(&saved)), OTHER_INPUT);
            assert_eq!(rejected(playback.save_index(&digest)), OTHER_INPUT);
        }
        assert_eq!(indexer_state(&indexer), before);
    }
}

#[test]
fn damaged_foreign_and_stale_saved_indexes_are_rejected_without_change() {
    let options = OPTIONS[0];
    let inputs = inputs(40);
    let input = inputs
        .iter()
        .filter(discrete)
        .find(|i| i.name.ends_with("caf"))
        .unwrap();
    let (mut playback, saved) = indexed(input, options);
    let new_indexer = |source: Shared| {
        let playback = open(input, options);
        playback.indexer(source).unwrap()
    };
    let mut indexer = new_indexer(Shared::new(&input.file));
    let state = indexer_state(&indexer);
    let mut check = |bytes: &[u8], message: &str| {
        assert_eq!(rejected(indexer.load_index(bytes)), message);
        assert_eq!(indexer_state(&indexer), state);
    };
    for len in 0..saved.len() {
        check(&saved[..len], "saved index is damaged");
    }
    for at in (0..saved.len()).step_by(saved.len() / 300 + 1) {
        let mut bytes = saved.clone();
        bytes[at] ^= 4;
        check(&bytes, "saved index is damaged");
    }
    // Another format or build, with an intact trailer.
    let body = saved[..saved.len() - 32].to_vec();
    let mut format = body.clone();
    format[8] ^= 1;
    check(&reseal(format), "saved index uses another format");
    let index = || SavedIndex::decode(&saved, saved::BUILD).unwrap();
    let other_build = index().encode(&"0".repeat(64));
    check(
        &other_build,
        "saved index was written by another decoder build",
    );
    // Positions, counts and states this format never writes.
    let malformed = |what: &str| format!("saved index is malformed: {what}");
    let mut trailing = body.clone();
    trailing.push(0);
    check(&reseal(trailing), &malformed("trailing bytes"));
    for (interval, checkpoints) in [(0, 11), (4, 0), (4, 12), (1000, 2)] {
        let mut changed = index();
        (changed.interval, changed.checkpoints) = (interval, checkpoints);
        check(
            &changed.encode(saved::BUILD),
            &malformed("checkpoint positions"),
        );
    }
    let mut changed = index();
    changed.checkpoints -= 1;
    check(
        &changed.encode(saved::BUILD),
        &malformed("checkpoint count"),
    );
    // The first checkpoint must be the initial state.
    let entries = &playback.index.entries;
    let changed_at = entries
        .iter()
        .position(|e| format!("{:?}", e.1) != format!("{:?}", entries[0].1))
        .expect("the state changes along the stream");
    let mut rotated = index();
    let states = entries[changed_at..].iter().chain(&entries[..changed_at]);
    rotated.states = playback
        .decoder
        .save_checkpoints(states.map(|e| &e.1))
        .unwrap();
    check(
        &rotated.encode(saved::BUILD),
        &malformed("first checkpoint"),
    );
    let mut changed = index();
    changed.states = playback.decoder.save_checkpoints([&entries[0].1]).unwrap();
    changed.states[12] ^= 1;
    let reason = "saved checkpoints are damaged";
    check(&changed.encode(saved::BUILD), reason);

    // Another input: the same metadata with the last packet changed, which
    // only the digest sees, or another length, which needs no digest.
    let changed = Shared::new(&input.file);
    let last = input.file.len() as u64 - 1;
    changed.change_quietly(last, &[input.file[last as usize] ^ 1]);
    let mut indexer = new_indexer(changed);
    let state = indexer_state(&indexer);
    assert_eq!(rejected(indexer.load_index(&saved)), OTHER_INPUT);
    assert_eq!(indexer_state(&indexer), state);
    assert_ne!(
        indexer.input_digest().unwrap().sha256(),
        index().input_sha256
    );
    let other = inputs
        .iter()
        .filter(discrete)
        .find(|i| i.file.len() != input.file.len())
        .unwrap();
    let mut indexer = open(other, options)
        .indexer(Shared::new(&other.file))
        .unwrap();
    assert_eq!(rejected(indexer.load_index(&saved)), OTHER_INPUT);
    assert!(indexer.digest.is_none());
    // The digest of another playback, even of the same input.
    let digest = indexer.input_digest().unwrap();
    let message = "input digest belongs to a different playback";
    assert_eq!(rejected(playback.save_index(&digest)), message);
    let digest = new_indexer(Shared::new(&input.file))
        .input_digest()
        .unwrap();
    assert_eq!(rejected(playback.save_index(&digest)), message);

    // An input that changes while its digest is read; nothing is kept.
    let source = Shared::new(&input.file);
    let mut indexer = new_indexer(source.clone());
    source.change(0, &input.file[..1]);
    for _ in 0..2 {
        let error = indexer.load_index(&saved).unwrap_err();
        let ReadError::Source(error) = error else {
            panic!("{error}");
        };
        assert_eq!(
            (error.operation, error.message.as_str()),
            ("input digest", "input changed during reading")
        );
        assert!(indexer.digest.is_none());
    }

    // HOA and composite streams.
    for input in inputs.iter().filter(|i| !discrete(i)).take(4) {
        let mut playback = open(input, options);
        assert!(playback.extend_index(u64::MAX).unwrap());
        let mut indexer = playback.indexer(Shared::new(&input.file)).unwrap();
        let digest = indexer.input_digest().unwrap();
        assert_eq!(rejected(playback.save_index(&digest)), UNSAVED_KIND);
        assert_eq!(rejected(indexer.load_index(&saved)), UNSAVED_KIND);
    }
}
