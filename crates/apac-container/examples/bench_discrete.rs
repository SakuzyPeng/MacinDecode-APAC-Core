//! Benchmark discrete-channel APAC decoding in memory, comparing the frozen
//! Float64 decoder against the fast Float32 decoder (single-threaded and
//! packet-parallel), including numerical accuracy (RMS, max-abs, SNR).
//!
//! ```sh
//! cargo +1.98.0 run --release -p apac-container --example bench_discrete -- input.m4a
//! cargo +1.98.0 run --release -p apac-container --example bench_discrete -- input.caf --repeats 3 --threads 8
//! ```
use apac_container::{CafReader, Error, Mp4Reader, PacketSource};
use apac_core::{Config, Decoder, FastDecoder, PreparedPacket};
use std::{
    fs::File,
    hint::black_box,
    io::Read,
    process::ExitCode,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    All,
    Decode,
    Fast,
    Parallel,
    Verify,
    Split,
    Advance,
    LoopDecode,
    LoopFast,
}

struct Options {
    input: String,
    max_packets: Option<usize>,
    repeats: usize,
    threads: usize,
    mode: Mode,
    loop_seconds: f64,
}

fn parse_options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: bench_discrete <input.caf|input.m4a|input.mp4> [--max-packets N] [--repeats N] [--threads N] [--mode all|decode|fast|parallel|verify|split|advance|loop-decode|loop-fast] [--loop-seconds S]";
    let input = args.next().ok_or(usage)?;
    let default_threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mut options = Options {
        input,
        max_packets: None,
        repeats: 3,
        threads: default_threads,
        mode: Mode::All,
        loop_seconds: 4.0,
    };
    while let Some(arg) = args.next() {
        let mut next = || args.next().ok_or(usage);
        match arg.as_str() {
            "--max-packets" => {
                options.max_packets = Some(
                    next()?
                        .parse()
                        .map_err(|_| format!("{arg}: invalid integer"))?,
                );
            }
            "--repeats" => {
                options.repeats = next()?
                    .parse::<usize>()
                    .map_err(|_| format!("{arg}: invalid integer"))?
                    .max(1);
            }
            "--threads" => {
                options.threads = next()?
                    .parse::<usize>()
                    .map_err(|_| format!("{arg}: invalid integer"))?
                    .max(1);
            }
            "--loop-seconds" => {
                options.loop_seconds = next()?
                    .parse::<f64>()
                    .map_err(|_| format!("{arg}: invalid seconds"))?;
            }
            "--mode" => {
                options.mode = match next()?.as_str() {
                    "all" => Mode::All,
                    "decode" => Mode::Decode,
                    "fast" => Mode::Fast,
                    "parallel" => Mode::Parallel,
                    "verify" => Mode::Verify,
                    "split" => Mode::Split,
                    "advance" => Mode::Advance,
                    "loop-decode" => Mode::LoopDecode,
                    "loop-fast" => Mode::LoopFast,
                    other => return Err(format!("unknown mode: {other}")),
                };
            }
            _ => return Err(usage.into()),
        }
    }
    Ok(options)
}

struct LoadedStream {
    config: Config,
    packets: Vec<Vec<u8>>,
    total_bytes: usize,
    load_elapsed: Duration,
}

fn load_from_source<S: PacketSource<Error = Error>>(
    mut source: S,
    max_packets: Option<usize>,
) -> Result<LoadedStream, String> {
    let start = Instant::now();
    let config = source.config().clone();
    let mut packets = Vec::new();
    let mut total_bytes = 0usize;
    while let Some(packet) = source.next_packet().map_err(|e| e.to_string())? {
        total_bytes += packet.bytes.len();
        packets.push(packet.bytes);
        if max_packets.is_some_and(|limit| packets.len() >= limit) {
            break;
        }
    }
    Ok(LoadedStream {
        config,
        packets,
        total_bytes,
        load_elapsed: start.elapsed(),
    })
}

fn load_input(path: &str, max_packets: Option<usize>) -> Result<LoadedStream, String> {
    let mut file = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut magic = [0u8; 4];
    let is_caf = file.read_exact(&mut magic).is_ok() && &magic == b"caff";
    let file = File::open(path).map_err(|e| format!("reopen failed: {e}"))?;
    if is_caf {
        let reader = CafReader::new(file).map_err(|e| e.to_string())?;
        load_from_source(reader, max_packets)
    } else {
        let reader = Mp4Reader::new(file).map_err(|e| e.to_string())?;
        load_from_source(reader, max_packets)
    }
}

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort();
    values[values.len() / 2]
}

fn run_decode(config: &Config, packets: &[Vec<u8>]) -> Result<(Duration, u64, f64), String> {
    let mut decoder = Decoder::new(config).map_err(|e| e.to_string())?;
    let channels = decoder.info().channel_count as usize;
    let mut out = vec![0f32; 1024 * channels];
    let mut drc_frames = 0u64;
    let mut checksum = 0f64;
    let start = Instant::now();
    for packet in packets {
        let info = decoder.decode(packet, &mut out).map_err(|e| e.to_string())?;
        drc_frames += info.drc_payload_frames;
        checksum += f64::from(out[0]) + f64::from(out[out.len() - 1]);
    }
    let elapsed = start.elapsed();
    black_box(checksum);
    Ok((elapsed, drc_frames, checksum))
}

fn run_fast(config: &Config, packets: &[Vec<u8>]) -> Result<(Duration, u64, f64), String> {
    let mut decoder = FastDecoder::new(config).map_err(|e| e.to_string())?;
    let channels = decoder.info().channel_count as usize;
    let mut out = vec![0f32; 1024 * channels];
    let mut drc_frames = 0u64;
    let mut checksum = 0f64;
    let start = Instant::now();
    for packet in packets {
        let info = decoder.decode(packet, &mut out).map_err(|e| e.to_string())?;
        drc_frames += info.drc_payload_frames;
        checksum += f64::from(out[0]) + f64::from(out[out.len() - 1]);
    }
    let elapsed = start.elapsed();
    black_box(checksum);
    Ok((elapsed, drc_frames, checksum))
}

fn run_parallel(
    config: &Config,
    packets: &[Vec<u8>],
    threads: usize,
) -> Result<(Duration, u64, f64), String> {
    let mut decoder = FastDecoder::new(config).map_err(|e| e.to_string())?;
    let channels = decoder.info().channel_count as usize;
    let mut out = vec![0f32; 1024 * channels];
    let mut drc_frames = 0u64;
    let mut checksum = 0f64;
    let workers = threads.max(1);
    let batch_size = 16usize;

    let start = Instant::now();
    thread::scope(|scope| -> Result<(), String> {
        // Dispatch batches round-robin to workers, collect in order.
        let mut job_txs = Vec::with_capacity(workers);
        let mut res_rxs = Vec::with_capacity(workers);
        let mut rec_txs = Vec::with_capacity(workers);

        for _ in 0..workers {
            let (jtx, jrx) = mpsc::sync_channel::<Vec<Vec<u8>>>(2);
            let (rtx, rrx) = mpsc::sync_channel::<Vec<PreparedPacket>>(2);
            let (btx, brx) = mpsc::channel::<Vec<f32>>();
            let mut worker = decoder.worker();
            scope.spawn(move || {
                while let Ok(batch) = jrx.recv() {
                    let mut prepared = Vec::with_capacity(batch.len());
                    for pkt in batch {
                        let buf = brx.try_recv().unwrap_or_default();
                        prepared.push(worker.prepare_with_buffer(pkt, buf));
                    }
                    if rtx.send(prepared).is_err() {
                        break;
                    }
                }
            });
            job_txs.push(jtx);
            res_rxs.push(rrx);
            rec_txs.push(btx);
        }

        let total_batches = packets.len().div_ceil(batch_size);
        let mut submitted = 0usize;
        let mut collected = 0usize;
        let max_in_flight = workers * 2;

        while collected < total_batches {
            while submitted < total_batches && submitted - collected < max_in_flight {
                let b_start = submitted * batch_size;
                let b_end = (b_start + batch_size).min(packets.len());
                let batch = packets[b_start..b_end].to_vec();
                job_txs[submitted % workers]
                    .send(batch)
                    .map_err(|_| "worker channel closed".to_owned())?;
                submitted += 1;
            }
            let w = collected % workers;
            let batch = res_rxs[w]
                .recv()
                .map_err(|_| "worker result channel closed".to_owned())?;
            for prep in batch {
                let (info, buf) = decoder
                    .finish_prepared(prep, &mut out)
                    .map_err(|e| e.to_string())?;
                drc_frames += info.drc_payload_frames;
                checksum += f64::from(out[0]) + f64::from(out[out.len() - 1]);
                if !buf.is_empty() {
                    let _ = rec_txs[w].send(buf);
                }
            }
            collected += 1;
        }
        drop(job_txs);
        Ok(())
    })?;
    let elapsed = start.elapsed();
    black_box(checksum);
    Ok((elapsed, drc_frames, checksum))
}

fn verify_accuracy(config: &Config, packets: &[Vec<u8>]) -> Result<(), String> {
    let mut frozen = Decoder::new(config).map_err(|e| e.to_string())?;
    let mut fast = FastDecoder::new(config).map_err(|e| e.to_string())?;
    let mut par_dec = FastDecoder::new(config).map_err(|e| e.to_string())?;
    let mut worker = par_dec.worker();
    let channels = frozen.info().channel_count as usize;
    let mut out_ref = vec![0f32; 1024 * channels];
    let mut out_fast = vec![0f32; 1024 * channels];
    let mut out_par = vec![0f32; 1024 * channels];

    let mut max_abs = 0.0f64;
    let mut sum_sq_err = 0.0f64;
    let mut sum_sq_sig = 0.0f64;
    let mut max_par_diff = 0.0f64;
    let mut count = 0u64;

    for (idx, packet) in packets.iter().enumerate() {
        let info_ref = frozen
            .decode(packet, &mut out_ref)
            .map_err(|e| format!("frozen pkt {idx}: {e}"))?;
        let info_fast = fast
            .decode(packet, &mut out_fast)
            .map_err(|e| format!("fast pkt {idx}: {e}"))?;
        if info_ref != info_fast {
            return Err(format!(
                "FrameInfo mismatch at pkt {idx}: ref={info_ref:?}, fast={info_fast:?}"
            ));
        }
        let prep = worker.prepare(packet.clone());
        let (info_par, _) = par_dec
            .finish_prepared(prep, &mut out_par)
            .map_err(|e| format!("parallel pkt {idx}: {e}"))?;
        if info_ref != info_par {
            return Err(format!(
                "Parallel FrameInfo mismatch at pkt {idx}: ref={info_ref:?}, par={info_par:?}"
            ));
        }
        for ((&r, &f), &p) in out_ref.iter().zip(&out_fast).zip(&out_par) {
            let err = (f64::from(r) - f64::from(f)).abs();
            if err > max_abs {
                max_abs = err;
            }
            sum_sq_err += err * err;
            sum_sq_sig += f64::from(r) * f64::from(r);
            let pdiff = (f64::from(f) - f64::from(p)).abs();
            if pdiff > max_par_diff {
                max_par_diff = pdiff;
            }
            count += 1;
        }
    }
    let rms_err = (sum_sq_err / count.max(1) as f64).sqrt();
    let snr_db = if sum_sq_err > 0.0 {
        10.0 * (sum_sq_sig / sum_sq_err).log10()
    } else {
        f64::INFINITY
    };
    println!(
        "  verify:  max_abs={:.3e}  rms={:.3e}  SNR={:.1} dB  fast_vs_par_max={:.3e}",
        max_abs, rms_err, snr_db, max_par_diff
    );
    Ok(())
}

fn run_split(config: &Config, packets: &[Vec<u8>]) -> Result<(Duration, Duration), String> {
    let mut decoder = Decoder::new(config).map_err(|e| e.to_string())?;
    let channels = decoder.info().channel_count as usize;
    let mut out = vec![0f32; 1024 * channels];
    let mut parse_total = Duration::ZERO;
    let mut synth_total = Duration::ZERO;
    let mut checksum = 0f64;
    for packet in packets {
        let t0 = Instant::now();
        let parsed = decoder.parse(packet).map_err(|e| e.to_string())?;
        let t1 = Instant::now();
        decoder
            .synthesize(parsed, &mut out)
            .map_err(|e| e.to_string())?;
        let t2 = Instant::now();
        parse_total += t1 - t0;
        synth_total += t2 - t1;
        checksum += f64::from(out[0]);
    }
    black_box(checksum);
    Ok((parse_total, synth_total))
}

fn run_advance(config: &Config, packets: &[Vec<u8>]) -> Result<(Duration, u64, u64), String> {
    let mut decoder = Decoder::new(config).map_err(|e| e.to_string())?;
    let mut present_elements = 0u64;
    let mut numeric_elements = 0u64;
    let start = Instant::now();
    for packet in packets {
        let info = decoder.advance(packet).map_err(|e| e.to_string())?;
        present_elements += info.present_elements;
        numeric_elements += info.numeric_elements;
    }
    Ok((start.elapsed(), present_elements, numeric_elements))
}

fn run_loop_decode(
    config: &Config,
    packets: &[Vec<u8>],
    seconds: f64,
    use_fast: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    let mut passes = 0u64;
    let mut checksum = 0f64;
    if use_fast {
        let mut decoder = FastDecoder::new(config).map_err(|e| e.to_string())?;
        let channels = decoder.info().channel_count as usize;
        let mut out = vec![0f32; 1024 * channels];
        while Instant::now() < deadline {
            decoder.reset();
            for packet in packets {
                decoder.decode(packet, &mut out).map_err(|e| e.to_string())?;
                checksum += f64::from(out[0]);
            }
            passes += 1;
        }
    } else {
        let mut decoder = Decoder::new(config).map_err(|e| e.to_string())?;
        let channels = decoder.info().channel_count as usize;
        let mut out = vec![0f32; 1024 * channels];
        while Instant::now() < deadline {
            decoder.reset();
            for packet in packets {
                decoder.decode(packet, &mut out).map_err(|e| e.to_string())?;
                checksum += f64::from(out[0]);
            }
            passes += 1;
        }
    }
    black_box(checksum);
    eprintln!("loop completed {passes} passes");
    Ok(())
}

fn print_perf(label: &str, secs: f64, audio_secs: f64, packets: usize, channels: u32, baseline: Option<f64>) {
    let xrt = audio_secs / secs;
    let us_per_pkt = secs * 1e6 / packets as f64;
    let us_per_ch_pkt = us_per_pkt / f64::from(channels);
    let pcm_mib_s = (packets as f64 * 1024.0 * f64::from(channels) * 4.0)
        / (1024.0 * 1024.0)
        / secs;
    if let Some(base) = baseline {
        println!(
            "  {label:<10} median={secs:.3}s  {xrt:6.1}x RT  {us_per_pkt:5.1} us/pkt  {us_per_ch_pkt:5.2} us/ch/pkt  {pcm_mib_s:6.1} MiB/s  ({:.2}x)",
            base / secs
        );
    } else {
        println!(
            "  {label:<10} median={secs:.3}s  {xrt:6.1}x RT  {us_per_pkt:5.1} us/pkt  {us_per_ch_pkt:5.2} us/ch/pkt  {pcm_mib_s:6.1} MiB/s"
        );
    }
}

fn run(options: &Options) -> Result<(), String> {
    let loaded = load_input(&options.input, options.max_packets)?;
    let probe = Decoder::new(&loaded.config).map_err(|e| e.to_string())?;
    let info = probe.info();
    let packets = loaded.packets.len();
    let audio_secs = (packets as f64 * f64::from(info.frame_samples)) / info.sample_rate_hz as f64;
    let avg_pkt_bytes = loaded.total_bytes as f64 / packets.max(1) as f64;
    let bitrate_kbps = (loaded.total_bytes as f64 * 8.0) / audio_secs / 1000.0;

    println!(
        "stream: kind={:?} ch={} rate={}Hz packets={} audio={:.2}s avg_pkt={:.1}B bitrate={:.1}kbps load={:.1}ms",
        info.kind,
        info.channel_count,
        info.sample_rate_hz,
        packets,
        audio_secs,
        avg_pkt_bytes,
        bitrate_kbps,
        loaded.load_elapsed.as_secs_f64() * 1000.0
    );

    if options.mode == Mode::LoopDecode {
        return run_loop_decode(&loaded.config, &loaded.packets, options.loop_seconds, false);
    }
    if options.mode == Mode::LoopFast {
        return run_loop_decode(&loaded.config, &loaded.packets, options.loop_seconds, true);
    }

    let mut frozen_secs = None;
    if matches!(options.mode, Mode::All | Mode::Decode) {
        let mut times = Vec::with_capacity(options.repeats);
        for _ in 0..options.repeats {
            let (elapsed, _, _) = run_decode(&loaded.config, &loaded.packets)?;
            times.push(elapsed);
        }
        let secs = median(times).as_secs_f64();
        frozen_secs = Some(secs);
        print_perf("frozen:", secs, audio_secs, packets, info.channel_count, None);
    }

    if matches!(options.mode, Mode::All | Mode::Fast) && FastDecoder::supports_config(&loaded.config) {
        let mut times = Vec::with_capacity(options.repeats);
        for _ in 0..options.repeats {
            let (elapsed, _, _) = run_fast(&loaded.config, &loaded.packets)?;
            times.push(elapsed);
        }
        let secs = median(times).as_secs_f64();
        print_perf("fast 1T:", secs, audio_secs, packets, info.channel_count, frozen_secs);
    }

    if matches!(options.mode, Mode::All | Mode::Parallel) && FastDecoder::supports_config(&loaded.config) {
        let mut times = Vec::with_capacity(options.repeats);
        for _ in 0..options.repeats {
            let (elapsed, _, _) = run_parallel(&loaded.config, &loaded.packets, options.threads)?;
            times.push(elapsed);
        }
        let secs = median(times).as_secs_f64();
        let label = format!("fast {}T:", options.threads);
        print_perf(&label, secs, audio_secs, packets, info.channel_count, frozen_secs);
    }

    if matches!(options.mode, Mode::All | Mode::Verify) && FastDecoder::supports_config(&loaded.config) {
        verify_accuracy(&loaded.config, &loaded.packets)?;
    }

    if options.mode == Mode::Split {
        let mut parse_times = Vec::with_capacity(options.repeats);
        let mut synth_times = Vec::with_capacity(options.repeats);
        for _ in 0..options.repeats {
            let (p, s) = run_split(&loaded.config, &loaded.packets)?;
            parse_times.push(p);
            synth_times.push(s);
        }
        let mp = median(parse_times).as_secs_f64();
        let ms = median(synth_times).as_secs_f64();
        let total = mp + ms;
        println!(
            "  split:   parse={:.3}s ({:.1}%)  synthesize={:.3}s ({:.1}%)  total={:.3}s",
            mp,
            mp / total * 100.0,
            ms,
            ms / total * 100.0,
            total
        );
    }

    if options.mode == Mode::Advance {
        let mut times = Vec::with_capacity(options.repeats);
        let mut present = 0;
        let mut numeric = 0;
        for _ in 0..options.repeats {
            let (elapsed, p, n) = run_advance(&loaded.config, &loaded.packets)?;
            times.push(elapsed);
            present = p;
            numeric = n;
        }
        let med = median(times).as_secs_f64();
        println!(
            "  advance: median={:.3}s  {:.1}x RT  {:.1} us/pkt  present_el={} numeric_el={}",
            med,
            audio_secs / med,
            med * 1e6 / packets as f64,
            present,
            numeric
        );
    }

    Ok(())
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) = run(&options) {
        eprintln!("error: {error}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
