//! Decode a CAF or MP4 file the way a player does: open it reading metadata
//! only, optionally build the whole seek index first, seek, then write raw
//! interleaved little-endian `f32` PCM.
//!
//! ```sh
//! cargo run -p apac-container --example playback -- input.m4a output.f32
//! cargo run -p apac-container --example playback -- input.m4a output.f32 --fast --threads 4
//! cargo run -p apac-container --example playback -- input.caf output.f32 --index --start 480000 --frames 8192
//! cargo run -p apac-container --example playback -- input.m4a output.f32 --background
//! cargo run -p apac-container --example playback -- input.caf output.f32 --index --index-threads 8
//! cargo run -p apac-container --example playback -- input.m4a output.f32 --index --index-file input.index
//! ```
//!
//! `--start` and `--frames` select valid-audio frames (priming excluded);
//! `--fast` enables fast discrete-channel Float32 decoding (`Precision::Fast`;
//! HOA and composite streams fall back to frozen precision) and `--threads N`
//! selects worker threads for fast streaming (`1` = calling thread, the
//! default; `0` = auto up to 8).
//! `--index` builds the whole seek index before seeking; `--background`
//! builds it on a second thread with an `Indexer` while decoding, merging
//! its batches between reads. `--index-threads N` lets either scan stereo,
//! mono and multichannel streams on N threads (`extend_index_parallel`,
//! `run_parallel`); the index and the output stay the same.
//! `--index-file PATH` loads a saved index from PATH before seeking, when
//! there is one that fits this input and build (`Indexer::load_index`),
//! and saves the index there at the end when it was built or extended
//! (`Playback::save_index`); HOA and composite streams are not saved.
//! The output file must not exist yet. Without `--fast`, the PCM equals what
//! `mapac decode-sq` and the `decode_file` example write for the same
//! range. Timings and counts go to stderr.
use apac_container::{
    Error, IndexBatch, InputDigest, Media, Playback, PlaybackOptions, Precision, ReadError,
    ReaderDecoder,
};
use std::{
    fs::File,
    io::{self, BufWriter, ErrorKind, Write},
    num::NonZeroUsize,
    path::Path,
    process::ExitCode,
    sync::mpsc,
    thread,
    time::Instant,
};
use tempfile::NamedTempFile;

struct Options {
    input: String,
    output: String,
    precision: Precision,
    threads: usize,
    index: bool,
    background: bool,
    index_threads: NonZeroUsize,
    index_file: Option<String>,
    start: u64,
    frames: Option<u64>,
}

fn options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: playback <input.caf|input.mp4> <output.f32> [--fast] [--threads N] [--index] [--background] [--index-threads N] [--index-file PATH] [--start N] [--frames N]";
    let input = args.next().ok_or(usage)?;
    let output = args.next().ok_or(usage)?;
    let mut options = Options {
        input,
        output,
        precision: Precision::Frozen,
        threads: 1,
        index: false,
        background: false,
        index_threads: NonZeroUsize::MIN,
        index_file: None,
        start: 0,
        frames: None,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(usage);
        let frames = |value: String| -> Result<u64, String> {
            value
                .parse()
                .map_err(|_| format!("{arg}: not a frame count: {value}"))
        };
        match arg.as_str() {
            "--fast" => options.precision = Precision::Fast,
            "--threads" => {
                let value = value()?;
                options.threads = value
                    .parse()
                    .map_err(|_| format!("{arg}: not a thread count: {value}"))?;
            }
            "--index" => options.index = true,
            "--background" => options.background = true,
            "--index-threads" => {
                let value = value()?;
                options.index_threads = value
                    .parse()
                    .map_err(|_| format!("{arg}: not a positive thread count: {value}"))?;
            }
            "--index-file" => options.index_file = Some(value()?),
            "--start" => options.start = frames(value()?)?,
            "--frames" => options.frames = Some(frames(value()?)?),
            _ => return Err(usage.into()),
        }
    }
    Ok(options)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn check_index_path(index: &Path, options: &Options) -> io::Result<()> {
    for audio in [Path::new(&options.input), Path::new(&options.output)] {
        let same = match same_file::is_same_file(index, audio) {
            Ok(same) => same,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // The PCM and index may both be new names in the same directory.
                index.file_name() == audio.file_name()
                    && same_file::is_same_file(parent(index), parent(audio))?
            }
            Err(e) => return Err(e),
        };
        if same {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "index file must differ from the input and PCM output",
            ));
        }
    }
    Ok(())
}

fn write_index(path: &Path, bytes: &[u8], options: &Options) -> io::Result<()> {
    let mut temporary = NamedTempFile::new_in(parent(path))?;
    temporary.write_all(bytes)?;
    // The PCM now exists, including aliases that only resolve after creation.
    check_index_path(path, options)?;
    temporary.persist(path)?;
    Ok(())
}

fn run(options: &Options) -> Result<(), ReadError<Error>> {
    let source = |e: std::io::Error| ReadError::Source(Error::from(e));
    let timer = Instant::now();
    let media =
        Media::open(File::open(&options.input).map_err(source)?).map_err(ReadError::Source)?;
    let mut playback = Playback::open_with_precision(
        media,
        PlaybackOptions::default(),
        options.precision,
        options.threads,
    )?;
    let info = playback.decoder().info();
    let channels = info.channel_count as usize;
    let mode = if playback.fast_active() {
        format!("fast ({} threads)", playback.fast_threads())
    } else {
        "frozen".into()
    };
    eprintln!(
        "{}: {} Hz, {channels} channels, {:?}, {} frames, {mode}; opened in {:.1} ms",
        playback.media().container(),
        info.sample_rate_hz,
        info.kind,
        playback.frames(),
        timer.elapsed().as_secs_f64() * 1e3
    );
    // The input digest, once an indexer has read it.
    let mut digest = None;
    let index_file = options.index_file.as_deref().filter(|_| {
        matches!(
            info.kind,
            apac_core::StreamKind::Stereo | apac_core::StreamKind::Channels
        )
    });
    if let Some(path) = index_file {
        check_index_path(Path::new(path), options).map_err(source)?;
        match std::fs::read(path) {
            Ok(saved) => {
                let timer = Instant::now();
                let mut indexer = playback.indexer(File::open(&options.input).map_err(source)?)?;
                let loaded = indexer.input_digest().and_then(|input| {
                    digest = Some((input, timer.elapsed()));
                    indexer.load_index(&saved)
                });
                match loaded {
                    Ok(complete) => {
                        let batch = indexer.take_batch();
                        let checkpoints = batch.len();
                        playback.merge_index(batch)?;
                        eprintln!(
                            "loaded {checkpoints} checkpoints every {} packets (complete: {complete}) from {path} in {:.1} ms, {:.1} ms of it for the input digest",
                            playback.checkpoint_interval(),
                            timer.elapsed().as_secs_f64() * 1e3,
                            digest.as_ref().map_or(0., |(_, t)| t.as_secs_f64() * 1e3)
                        );
                    }
                    Err(error) => eprintln!("saved index {path} not used: {error}"),
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(source(error)),
        }
    }
    let index_state = |p: &Playback<File, ReaderDecoder>| {
        (p.checkpoints(), p.checkpoint_interval(), p.index_complete())
    };
    let initial_index = index_state(&playback);
    if options.index {
        let timer = Instant::now();
        playback.extend_index_parallel(u64::MAX, options.index_threads)?;
        eprintln!(
            "indexed {} packets in {:.1} ms: {} checkpoints every {} packets",
            playback.stats().indexed_packets,
            timer.elapsed().as_secs_f64() * 1e3,
            playback.checkpoints(),
            playback.checkpoint_interval()
        );
    }
    // The indexer thread scans a second handle to the input and sends what
    // it collected every 256 packets; the batches are merged between reads.
    let mut background = None;
    if options.background && !playback.index_complete() {
        let mut indexer = playback.indexer(File::open(&options.input).map_err(source)?)?;
        let (batches, received) = mpsc::channel::<IndexBatch>();
        let threads = options.index_threads;
        let timer = Instant::now();
        let worker = thread::spawn(move || {
            loop {
                let result = indexer.run_parallel(256, threads);
                if batches.send(indexer.take_batch()).is_err() || !matches!(result, Ok(false)) {
                    return result.map(|_| (indexer.scanned_packets(), timer.elapsed()));
                }
            }
        });
        background = Some((worker, received));
    }
    let merge =
        |playback: &mut Playback<File, ReaderDecoder>, received: &mpsc::Receiver<IndexBatch>| {
            received
                .try_iter()
                .try_for_each(|batch| playback.merge_index(batch).map(|_| ()))
        };
    let file = File::create_new(&options.output).map_err(source)?;
    let mut output = BufWriter::new(file);
    let mut pcm = vec![0f32; 1024 * channels];
    let timer = Instant::now();
    playback.seek(options.start)?;
    let mut left = options.frames.unwrap_or(u64::MAX);
    let mut written = 0;
    let mut first = true;
    while left > 0 {
        if let Some((_, received)) = &background {
            merge(&mut playback, received)?;
        }
        let frames = playback.read(&mut pcm)?;
        if first {
            let stats = playback.stats();
            eprintln!(
                "seek to {} and first read in {:.1} ms: advanced {}, decoded {} packets",
                options.start,
                timer.elapsed().as_secs_f64() * 1e3,
                stats.advanced_packets,
                stats.decoded_packets
            );
            first = false;
        }
        if frames == 0 {
            break;
        }
        let frames = frames.min(usize::try_from(left).unwrap_or(usize::MAX));
        for sample in &pcm[..frames * channels] {
            output.write_all(&sample.to_le_bytes()).map_err(source)?;
        }
        left -= frames as u64;
        written += frames as u64;
    }
    output.flush().map_err(source)?;
    let wrote = timer.elapsed();
    if let Some((worker, received)) = background {
        let (packets, elapsed) = worker.join().expect("indexer thread")?;
        merge(&mut playback, &received)?;
        eprintln!(
            "background indexer scanned {packets} packets in {:.1} ms; index complete: {}, {} checkpoints every {} packets",
            elapsed.as_secs_f64() * 1e3,
            playback.index_complete(),
            playback.checkpoints(),
            playback.checkpoint_interval()
        );
    }
    if let Some(path) = index_file
        && index_state(&playback) != initial_index
    {
        let timer = Instant::now();
        let input: InputDigest = match digest {
            Some((input, _)) => input,
            None => playback
                .indexer(File::open(&options.input).map_err(source)?)?
                .input_digest()?,
        };
        match playback.save_index(&input) {
            Ok(saved) => {
                write_index(Path::new(path), &saved, options).map_err(source)?;
                eprintln!(
                    "saved {} checkpoints every {} packets (complete: {}, {} bytes) to {path} in {:.1} ms",
                    playback.checkpoints(),
                    playback.checkpoint_interval(),
                    playback.index_complete(),
                    saved.len(),
                    timer.elapsed().as_secs_f64() * 1e3
                );
            }
            Err(error) => eprintln!("index not saved: {error}"),
        }
    }
    let stats = playback.stats();
    eprintln!(
        "wrote frames {}..{} in {:.1} ms; advanced {}, decoded {} packets ({} warm-up)",
        options.start,
        options.start + written,
        wrote.as_secs_f64() * 1e3,
        stats.advanced_packets,
        stats.decoded_packets,
        stats.warmup_packets
    );
    Ok(())
}

fn main() -> ExitCode {
    let options = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            match &error {
                ReadError::Decode {
                    packet_index: Some(index),
                    ..
                } => eprintln!("{error} (packet {index})"),
                _ => eprintln!("{error}"),
            }
            ExitCode::FAILURE
        }
    }
}
