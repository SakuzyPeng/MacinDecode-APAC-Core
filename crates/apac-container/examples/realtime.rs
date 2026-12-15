//! Measure how much faster than real time `Playback` decodes CAF or MP4
//! files, and how long single reads take against the audio they produce.
//!
//! ```sh
//! cargo run --release -p apac-container --example realtime -- a.caf b.m4a
//! cargo run --release -p apac-container --example realtime -- --fast --threads 1 a.caf b.m4a
//! cargo run --release -p apac-container --example realtime -- --fast --threads 8 a.caf b.m4a
//! cargo run --release -p apac-container --example realtime -- --repeat 5 *.caf
//! cargo run --release -p apac-container --example realtime -- --repeat 0 --index-threads 8 *.caf
//! ```
//!
//! Each file is opened, decoded from start to end `--repeat` times (default
//! 3; 0 measures indexing alone) and indexed once on a fresh `Playback`, with
//! `Playback::extend_index_parallel` on `--index-threads` threads (default 1,
//! which is `Playback::extend_index`). `--fast` selects `Precision::Fast`
//! (discrete-channel Float32 decoding; HOA and composite streams fall back to
//! frozen precision), and `--threads N` limits fast decoding worker threads
//! (`1` = calling thread, the default; `0` = auto up to 8). The speed is the
//! audio duration over the decoding or indexing time; the median decoding pass
//! is reported. Read times cover one `Playback::read` call (at most one packet,
//! 1024 frames) over all passes and are compared with the 1024-frame budget at
//! the stream's sample rate, which a decoder feeding an audio callback has to
//! meet. One line per file goes to stdout, errors to stderr. Files with no
//! valid audio frames report an error and do not stop the remaining files from
//! being measured.
use apac_container::{
    Error, Media, Playback, PlaybackOptions, Precision, ReadError, ReaderBackend, ReaderDecoder,
    Source,
};
use std::{fs::File, num::NonZeroUsize, process::ExitCode, time::Instant};

struct Row {
    kind: String,
    channels: usize,
    rate: u64,
    seconds: f64,
    open_ms: f64,
    index_speed: f64,
    speeds: Vec<f64>,
    reads_ms: Vec<f64>,
}

fn open(
    path: &str,
    precision: Precision,
    threads: usize,
) -> Result<Playback<File, ReaderDecoder>, ReadError<Error>> {
    let file = File::open(path).map_err(|e| ReadError::Source(Error::from(e)))?;
    Playback::open_with_precision(
        Media::open(file).map_err(ReadError::Source)?,
        PlaybackOptions::default(),
        precision,
        threads,
    )
}

fn measure<R: Source, D: ReaderBackend>(
    mut open_input: impl FnMut() -> Result<Playback<R, D>, ReadError<Error>>,
    repeat: usize,
    index_threads: NonZeroUsize,
) -> Result<Row, ReadError<Error>> {
    let timer = Instant::now();
    let mut playback = open_input()?;
    let open_ms = timer.elapsed().as_secs_f64() * 1e3;
    if playback.frames() == 0 {
        return Err(ReadError::Invalid {
            operation: "playback benchmark",
            message: "input has no valid audio frames".into(),
        });
    }
    let info = playback.decoder().info();
    let (channels, rate) = (info.channel_count as usize, info.sample_rate_hz);
    let kind = format!("{:?}", info.kind);
    let seconds = playback.frames() as f64 / rate as f64;
    let mut pcm = vec![0f32; 1024 * channels];
    let mut speeds = vec![];
    let mut reads_ms = vec![];
    for _ in 0..repeat {
        playback.seek(0)?;
        let pass = Instant::now();
        loop {
            let read = Instant::now();
            let frames = playback.read(&mut pcm)?;
            if frames == 0 {
                break;
            }
            reads_ms.push(read.elapsed().as_secs_f64() * 1e3);
        }
        speeds.push(seconds / pass.elapsed().as_secs_f64());
    }
    let mut fresh = open_input()?;
    let timer = Instant::now();
    fresh.extend_index_parallel(u64::MAX, index_threads)?;
    let index_speed = seconds / timer.elapsed().as_secs_f64();
    Ok(Row {
        kind,
        channels,
        rate,
        seconds,
        open_ms,
        index_speed,
        speeds,
        reads_ms,
    })
}

/// The value at quantile `q` of sorted `values`.
fn quantile(values: &[f64], q: f64) -> f64 {
    values[((values.len() - 1) as f64 * q).round() as usize]
}

fn main() -> ExitCode {
    let mut repeat = 3;
    let mut index_threads = NonZeroUsize::MIN;
    let mut precision = Precision::Frozen;
    let mut threads = 1usize;
    let mut paths = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--fast" {
            precision = Precision::Fast;
        } else if arg == "--repeat" || arg == "--index-threads" || arg == "--threads" {
            let Some(n) = args.next().and_then(|v| v.parse().ok()) else {
                eprintln!("{arg}: expected a count");
                return ExitCode::from(2);
            };
            if arg == "--repeat" {
                repeat = n;
            } else if arg == "--threads" {
                threads = n;
            } else if let Some(n) = NonZeroUsize::new(n) {
                index_threads = n;
            } else {
                eprintln!("{arg}: expected a positive count");
                return ExitCode::from(2);
            }
        } else {
            paths.push(arg);
        }
    }
    if paths.is_empty() {
        eprintln!(
            "usage: realtime [--fast] [--threads N] [--repeat N] [--index-threads N] <input.caf|input.mp4>..."
        );
        return ExitCode::from(2);
    }
    println!(
        "| file | kind | ch | Hz | audio s | open ms | index ×RT | decode ×RT (min–max) | \
         read p50 / p99 / max ms | budget ms | max / budget |"
    );
    println!("|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|");
    let mut failed = false;
    for path in &paths {
        let mut row = match measure(|| open(path, precision, threads), repeat, index_threads) {
            Ok(row) => row,
            Err(error) => {
                eprintln!("{path}: {error}");
                failed = true;
                continue;
            }
        };
        row.speeds.sort_by(f64::total_cmp);
        row.reads_ms.sort_by(f64::total_cmp);
        let budget_ms = 1024e3 / row.rate as f64;
        let name = std::path::Path::new(path)
            .file_name()
            .map_or(path.clone(), |n| n.to_string_lossy().into_owned());
        // Without decoding passes, only the index column is measured.
        let (decode, reads, share) = match (row.speeds.first(), row.reads_ms.last()) {
            (Some(min), Some(&max_ms)) => (
                format!(
                    "{:.1} ({min:.1}–{:.1})",
                    quantile(&row.speeds, 0.5),
                    row.speeds[row.speeds.len() - 1]
                ),
                format!(
                    "{:.3} / {:.3} / {max_ms:.3}",
                    quantile(&row.reads_ms, 0.5),
                    quantile(&row.reads_ms, 0.99)
                ),
                format!("{:.1}%", 100.0 * max_ms / budget_ms),
            ),
            _ => ("-".into(), "-".into(), "-".into()),
        };
        println!(
            "| {name} | {} | {} | {} | {:.1} | {:.2} | {:.0} | {decode} | {reads} | \
             {budget_ms:.2} | {share} |",
            row.kind, row.channels, row.rate, row.seconds, row.open_ms, row.index_speed,
        );
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The first frozen channel packet in a CAF, optionally wholly trimmed.
    fn input(trimmed: bool) -> Vec<u8> {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../../data/channel-state-fixtures-v1.json"))
                .unwrap();
        let fixture = &fixtures["fixtures"][0];
        let hex = |key: &str| {
            let text = fixture[key].as_str().unwrap();
            (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
                .collect::<Vec<_>>()
        };
        let (cookie, packet) = (hex("cookie"), hex("first"));
        let config = apac_core::Config::parse(&cookie).unwrap();
        let mut desc = (config.sample_rate_hz().unwrap() as f64)
            .to_be_bytes()
            .to_vec();
        for value in [
            u32::from_be_bytes(*b"apac"),
            0,
            0,
            1024,
            config.channels().unwrap() as u32,
            0,
        ] {
            desc.extend(value.to_be_bytes());
        }
        let valid = if trimmed { 0i64 } else { 524 };
        let mut pakt = 1i64.to_be_bytes().to_vec();
        pakt.extend(valid.to_be_bytes());
        pakt.extend(300i32.to_be_bytes());
        pakt.extend((724 - valid as i32).to_be_bytes());
        assert!(packet.len() < 128);
        pakt.push(packet.len() as u8);
        let mut data = vec![0; 4];
        data.extend(packet);
        let mut file = b"caff\0\x01\0\0".to_vec();
        for (tag, bytes) in [
            (b"desc", desc),
            (b"kuki", cookie),
            (b"pakt", pakt),
            (b"data", data),
        ] {
            file.extend(tag);
            file.extend((bytes.len() as i64).to_be_bytes());
            file.extend(bytes);
        }
        file
    }

    #[test]
    fn zero_audio_frames_return_an_error_and_later_inputs_can_be_measured() {
        for (trimmed, repeat, threads) in
            [(true, 2, 1), (false, 2, 1), (false, 2, 4), (false, 0, 2)]
        {
            let file = input(trimmed);
            // A wholly trimmed file is valid; only the benchmark rejects it.
            apac_container::CafReader::new(Cursor::new(&file)).unwrap();
            let result = measure(
                || Playback::open(Media::open(Cursor::new(&file)).unwrap()),
                repeat,
                NonZeroUsize::new(threads).unwrap(),
            );
            if trimmed {
                assert!(matches!(result, Err(ReadError::Invalid {
                    operation: "playback benchmark", message,
                }) if message == "input has no valid audio frames"));
            } else {
                let row = result.unwrap();
                assert!(row.seconds > 0.0 && row.index_speed > 0.0);
                assert_eq!(row.speeds.len(), repeat);
                assert_eq!(row.reads_ms.len(), repeat);
            }
        }
        let file = input(false);
        for threads in [1, 4] {
            let row = measure(
                || {
                    Playback::open_with_precision(
                        Media::open(Cursor::new(&file)).unwrap(),
                        PlaybackOptions::default(),
                        Precision::Fast,
                        threads,
                    )
                },
                2,
                NonZeroUsize::MIN,
            )
            .unwrap();
            assert!(row.seconds > 0.0 && row.index_speed > 0.0);
            assert_eq!(row.speeds.len(), 2);
            assert_eq!(row.reads_ms.len(), 2);
        }
    }
}
