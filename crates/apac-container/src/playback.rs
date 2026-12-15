//! Seekable decoding for playback over a [`Media`] input: frame-exact seeks
//! that replay a bounded number of packets from decoder checkpoints, with
//! an [`Indexer`] that builds the checkpoints on another thread. Indexing can
//! scan discrete-channel and single-ASC HOA packets on several threads.
//! Discrete-channel indexes can be saved and loaded again for the same input.
use crate::{
    Error, Media, PacketCursor, Precision, ReadError, ReaderBackend, ReaderDecoder, Source,
    fast_pipeline::{MediaPipeline, MediaPipelineError, MediaPreparedItem, worker_limit},
    hoa_pipeline::HoaMediaPipeline,
    media::PacketRange,
    reader_decoder::BackendMut,
    saved::{self, SavedIndex},
};
use apac_core::{
    Checkpoint, Decoder, FastDecoder, FastHoaPlanner, PacketScanner, ScannedPacket, StreamKind,
    error::DecodeError,
};
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

/// Identifies a [`Playback`] so that [`IndexBatch`]es of its indexers are
/// not merged into another.
static NEXT_PLAYBACK: AtomicU64 = AtomicU64::new(0);

/// How a [`Playback`] keeps its seek index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackOptions {
    /// Packets between checkpoints at first; at least 1.
    pub checkpoint_interval: u64,
    /// Checkpoints kept at most; at least 2. When the index is full, every
    /// other checkpoint is dropped and the interval doubles.
    pub max_checkpoints: usize,
}
impl Default for PlaybackOptions {
    /// 64 packets (about 1.4 s at 48 kHz) and 1024 checkpoints.
    fn default() -> Self {
        Self {
            checkpoint_interval: 64,
            max_checkpoints: 1024,
        }
    }
}

/// What a [`Playback`] processed, accumulated over its life.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackStats {
    /// Packets before an output position that only advanced the state.
    pub advanced_packets: u64,
    /// Fully decoded packets, including warm-up packets.
    pub decoded_packets: u64,
    /// Fully decoded packets whose PCM lies before the output position:
    /// the predecessor that rebuilds the overlap after a seek.
    pub warmup_packets: u64,
    /// Checkpoints restored by seeks.
    pub restored_checkpoints: u64,
    /// Packets advanced by [`Playback::extend_index`].
    pub indexed_packets: u64,
}

/// Checkpoint `i` is the state before packet `i × interval`, from the first
/// packet on without gaps: every position is reached by advancing from an
/// earlier checkpoint, and each checkpoint is kept as it is passed.
struct SeekIndex {
    interval: u64,
    max: usize,
    entries: Vec<(PacketCursor, Checkpoint)>,
}
impl SeekIndex {
    /// Whether the state before `packet` is the next checkpoint to keep.
    fn due(&self, packet: u64) -> bool {
        packet == self.entries.len() as u64 * self.interval
    }
    /// Keep the state before the due packet. A full index first drops every
    /// other checkpoint and doubles the interval; the packet may then no
    /// longer be due.
    fn push(&mut self, cursor: PacketCursor, checkpoint: Checkpoint) {
        if self.entries.len() == self.max {
            self.thin();
            if !self.due(cursor.packet()) {
                return;
            }
        }
        self.entries.push((cursor, checkpoint));
    }
    /// Drop every other checkpoint and double the interval.
    fn thin(&mut self) {
        let mut keep = false;
        self.entries.retain(|_| {
            keep = !keep;
            keep
        });
        self.interval *= 2;
    }
    /// Take the checkpoints of a loaded index, one every `interval` packets
    /// from the first, thinned until they fit.
    fn replace(&mut self, interval: u64, entries: Vec<(PacketCursor, Checkpoint)>) {
        self.interval = interval;
        self.entries = entries;
        while self.entries.len() > self.max {
            self.thin();
        }
    }
    /// The last checkpoint at or before `packet`.
    fn before(&self, packet: u64) -> &(PacketCursor, Checkpoint) {
        let index = usize::try_from(packet / self.interval).unwrap_or(usize::MAX);
        &self.entries[index.min(self.entries.len() - 1)]
    }
    fn last(&self) -> &(PacketCursor, Checkpoint) {
        self.entries.last().expect("the initial checkpoint")
    }
}

fn invalid(operation: &'static str, message: impl Into<String>) -> ReadError<Error> {
    ReadError::Invalid {
        operation,
        message: message.into(),
    }
}

const UNSAVED_KIND: &str = "saved indexes cover stereo, mono and multichannel streams only";
const OTHER_INPUT: &str = "saved index belongs to another input";
/// Whether the decoder's checkpoints can be saved.
fn saves_checkpoints(decoder: &Decoder) -> bool {
    matches!(
        decoder.info().kind,
        StreamKind::Stereo | StreamKind::Channels
    )
}

/// Continue `scanner` from the checkpoint `last` when it has not reached it:
/// at first a clone of `decoder`, restored there.
fn resume_scanner(
    scanner: &mut Option<(Decoder, PacketCursor)>,
    decoder: &Decoder,
    (cursor, checkpoint): &(PacketCursor, Checkpoint),
) -> Result<(), ReadError<Error>> {
    if scanner
        .as_ref()
        .is_none_or(|(_, at)| at.packet() < cursor.packet())
    {
        let mut resumed = match scanner.take() {
            Some((decoder, _)) => decoder,
            None => decoder.clone(),
        };
        resumed
            .restore(checkpoint)
            .map_err(|error| ReadError::Decode {
                error,
                packet_index: None,
            })?;
        *scanner = Some((resumed, *cursor));
    }
    Ok(())
}

/// Read the packet at `cursor` and advance `decoder` over it without
/// synthesis, or take the packet from `ahead`, which read and scanned it
/// already. Returns the cursor after the packet, or `None` at the end of the
/// packet table. An error names the packet; the decoder has not moved.
fn advance_packet<R: Source>(
    media: &mut Media<R>,
    decoder: &mut Decoder,
    cursor: PacketCursor,
    packet: &mut Vec<u8>,
    ahead: Option<&mut ScanAhead<'_>>,
) -> Result<Option<PacketCursor>, ReadError<Error>> {
    let failed = |error| ReadError::Decode {
        error,
        packet_index: Some(cursor.packet()),
    };
    let Some(ahead) = ahead else {
        let mut next = cursor;
        if media
            .read_packet(&mut next, packet)
            .map_err(ReadError::Source)?
            .is_none()
        {
            return Ok(None);
        }
        decoder.advance(packet).map_err(failed)?;
        return Ok(Some(next));
    };
    let Some((next, scanned)) = ahead.next(media).map_err(ReadError::Source)? else {
        return Ok(None);
    };
    decoder.advance_scanned(scanned).map_err(failed)?;
    Ok(Some(next))
}

/// The most packets in one job of a scanning thread, and the jobs queued
/// per thread.
const JOB_PACKETS: usize = 16;
const JOBS_PER_THREAD: usize = 2;
// One shared payload budget, large enough to admit any single container packet.
const READ_AHEAD_BYTES: usize = apac_core::MAX_PACKET_BUFFER;
// A small HOA payload can expand to hundreds of KiB of carrier spectra.
const HOA_SPECTRUM_BYTES: usize = 16 * 1024 * 1024;

struct ScanPlan {
    scanner: PacketScanner,
    workers: usize,
    packets_per_job: usize,
    packet_limit: usize,
}

impl ScanPlan {
    fn new(
        decoder: &Decoder,
        threads: NonZeroUsize,
        max_packets: u64,
        remaining_packets: u64,
    ) -> Option<Self> {
        let packets = usize::try_from(max_packets.min(remaining_packets)).unwrap_or(usize::MAX);
        let requested = threads.get().min(packets);
        if requested < 2 {
            return None;
        }
        let workers = requested.min(thread::available_parallelism().ok()?.get());
        Self::for_workers(decoder, workers, packets)
    }

    fn for_workers(decoder: &Decoder, workers: usize, packets: usize) -> Option<Self> {
        // Reserve both the current frame and a possible embedded preroll.
        // Count at least one slot per element, including opaque extensions.
        let packet_limit = decoder.hoa().map_or(usize::MAX, |hoa| {
            let slots = hoa.transport_channels().max(hoa.transport_elements().len());
            HOA_SPECTRUM_BYTES / (2 * slots * size_of::<[f32; 1024]>())
        });
        let packets = packets.min(packet_limit);
        let workers = workers.min(packets);
        if workers < 2 {
            return None;
        }
        Some(Self {
            scanner: decoder.packet_scanner()?,
            workers,
            packets_per_job: (packets / workers / JOBS_PER_THREAD).clamp(1, JOB_PACKETS),
            packet_limit,
        })
    }
}

/// Scans packets on scoped threads ahead of a decoder that advances over
/// them in order, for [`Playback::extend_index_parallel`] and
/// [`Indexer::run_parallel`].
///
/// The calling thread reads the packets in table order and hands them out a
/// job at a time; each thread runs [`PacketScanner::scan`].
/// [`ScanAhead::next`] returns the scanned packets in table order, then the
/// read that stopped reading ahead.
struct ScanAhead<'scope> {
    threads: Vec<ScanThread<'scope>>,
    /// The thread that gets the next job.
    turn: usize,
    /// Jobs handed out, oldest first: the thread and the cursor after each
    /// packet.
    jobs: VecDeque<(usize, Vec<BufferedCursor>)>,
    /// The scanned packets of the oldest job, with the cursor after each.
    ready: VecDeque<(BufferedCursor, ScannedPacket)>,
    /// Packets per job: fewer when the budget is short, so that every
    /// thread gets some.
    job: usize,
    /// Where the next packet-table lookup starts.
    read: PacketCursor,
    /// The entry already looked up when its payload could not yet fit.
    pending: Option<PacketRange>,
    /// Shared by queued jobs, workers and ready results. Credits return as
    /// the calling thread takes each packet in order.
    free_bytes: usize,
    /// Packet credits also cover the job taken from `jobs` before receiving
    /// its results and the packets waiting in `ready`.
    free_packets: usize,
    /// Reads left in the caller's budget.
    reads: u64,
    /// The read that stopped reading ahead: `Ok` at the end of the packet
    /// table, or the source error.
    stop: Option<Result<(), Error>>,
}
struct BufferedCursor {
    next: PacketCursor,
    bytes: usize,
}
struct ScanThread<'scope> {
    jobs: mpsc::Sender<Vec<Vec<u8>>>,
    results: mpsc::Receiver<Vec<ScannedPacket>>,
    handle: thread::ScopedJoinHandle<'scope, ()>,
}
impl<'scope> ScanAhead<'scope> {
    /// Start the planned workers for at most `reads` reads from `read` on,
    /// including the table-end check. Fall back if fewer than two start.
    fn start(
        scope: &'scope thread::Scope<'scope, '_>,
        plan: ScanPlan,
        read: PacketCursor,
        reads: u64,
    ) -> Option<Self> {
        let mut started = Vec::new();
        for _ in 0..plan.workers {
            let (jobs, queue) = mpsc::channel::<Vec<Vec<u8>>>();
            let (done, results) = mpsc::channel();
            let mut scanner = plan.scanner.clone();
            let spawned = thread::Builder::new()
                .name("apac-index".into())
                .spawn_scoped(scope, move || {
                    for job in queue {
                        let scanned: Vec<_> =
                            job.into_iter().map(|packet| scanner.scan(packet)).collect();
                        if done.send(scanned).is_err() {
                            break;
                        }
                    }
                });
            match spawned {
                Ok(handle) => started.push(ScanThread {
                    jobs,
                    results,
                    handle,
                }),
                Err(_) => break,
            }
        }
        (started.len() > 1).then(|| Self {
            threads: started,
            turn: 0,
            jobs: VecDeque::new(),
            ready: VecDeque::new(),
            job: plan.packets_per_job,
            read,
            pending: None,
            free_bytes: READ_AHEAD_BYTES,
            free_packets: plan.packet_limit,
            reads,
            stop: None,
        })
    }
    /// Read one payload when it fits. A deferred range retains only its
    /// table entry and consumes no read from the caller's budget.
    fn read_next<R: Source>(&mut self, media: &mut Media<R>) -> Option<Vec<u8>> {
        let range = match self.pending.take() {
            Some(range) => range,
            None => match media.next_range(&mut self.read) {
                Ok(Some(range)) => range,
                end => {
                    self.stop = Some(end.map(|_| ()));
                    return None;
                }
            },
        };
        if range.bytes > self.free_bytes {
            self.pending = Some(range);
            return None;
        }
        let mut packet = Vec::new();
        if let Err(error) = media.read_payload(range, &mut packet) {
            self.stop = Some(Err(error));
            return None;
        }
        self.free_bytes -= range.bytes;
        self.reads -= 1;
        Some(packet)
    }
    /// Read packets and hand out jobs until every thread has its jobs
    /// queued, a budget is spent or a read stops reading ahead.
    fn fill<R: Source>(&mut self, media: &mut Media<R>) {
        while self.stop.is_none()
            && self.reads > 0
            && self.free_packets > 0
            && self.jobs.len() < self.threads.len() * JOBS_PER_THREAD
            && self
                .pending
                .is_none_or(|range| range.bytes <= self.free_bytes)
        {
            let count = self.job.min(self.free_packets);
            let mut packets = Vec::with_capacity(count);
            let mut cursors = Vec::with_capacity(count);
            while self.reads > 0 && packets.len() < count {
                let Some(packet) = self.read_next(media) else {
                    break;
                };
                cursors.push(BufferedCursor {
                    next: self.read,
                    bytes: packet.len(),
                });
                packets.push(packet);
            }
            if packets.is_empty() {
                break;
            }
            self.free_packets -= packets.len();
            let turn = self.turn;
            self.turn = (turn + 1) % self.threads.len();
            if self.threads[turn].jobs.send(packets).is_err() {
                self.failed(turn);
            }
            self.jobs.push_back((turn, cursors));
        }
    }
    /// The next packet in table order, scanned, with the cursor after it;
    /// after the last packet read, `None` at the end of the packet table or
    /// the source error that stopped reading. Call it at most once per read
    /// in the budget.
    fn next<R: Source>(
        &mut self,
        media: &mut Media<R>,
    ) -> Result<Option<(PacketCursor, ScannedPacket)>, Error> {
        self.fill(media);
        if self.ready.is_empty()
            && let Some((turn, cursors)) = self.jobs.pop_front()
        {
            // Queue another job first, so that no thread waits for one.
            self.fill(media);
            let scanned = match self.threads[turn].results.recv() {
                Ok(scanned) => scanned,
                Err(_) => self.failed(turn),
            };
            self.ready = cursors.into_iter().zip(scanned).collect();
        }
        if let Some((cursor, packet)) = self.ready.pop_front() {
            self.free_bytes += cursor.bytes;
            self.free_packets += 1;
            return Ok(Some((cursor.next, packet)));
        }
        match self.stop.take() {
            Some(Ok(())) => Ok(None),
            Some(Err(error)) => Err(error),
            None => unreachable!("every call has a read"),
        }
    }
    /// A scanning thread ended early, which only a panic does: continue that
    /// panic here.
    fn failed(&mut self, turn: usize) -> ! {
        match self.threads.swap_remove(turn).handle.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => unreachable!("scanning threads run until their jobs end"),
        }
    }
}

enum PlaybackPipeline {
    Discrete(MediaPipeline),
    Hoa(HoaMediaPipeline),
}

impl PlaybackPipeline {
    fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        match self {
            Self::Discrete(p) => p.recycle(worker_id, buf),
            Self::Hoa(p) => p.recycle(worker_id, buf),
        }
    }
    fn resync(&mut self, planner: FastHoaPlanner) {
        if let Self::Hoa(p) = self {
            p.resync(planner);
        }
    }
    fn next<R: Source>(
        &mut self,
        media: &mut Media<R>,
    ) -> Result<MediaPreparedItem, MediaPipelineError> {
        match self {
            Self::Discrete(p) => p.next(media),
            Self::Hoa(p) => p.next(media),
        }
    }
}

/// Decodes a [`Media`] input into interleaved `f32` PCM with frame-exact,
/// bounded-cost seeking, for players.
///
/// The output covers the valid audio (priming and remainder removed) and is
/// bit-identical to `decode-sq` and to [`Reader`](crate::Reader) at the same
/// precision for the same frames, from the start or after any seek.
///
/// APAC state depends on every earlier packet, so seeking restores a
/// [`Checkpoint`] taken at most one checkpoint interval before the target,
/// advances the state to the packet before the target and decodes that
/// packet to rebuild the overlap. Checkpoints are kept as packets are passed
/// while reading, and ahead of playback by [`Playback::extend_index`]; until
/// the index reaches a position, a seek there advances from the last
/// checkpoint. [`Playback::seek`] only chooses where to start: the work
/// happens in the next [`Playback::read`].
///
/// To index while playing, scan on another thread with an [`Indexer`]
/// ([`Playback::indexer`]) and merge its batches with
/// [`Playback::merge_index`]. [`Playback::extend_index_parallel`] and
/// [`Indexer::run_parallel`] scan discrete-channel and single-ASC HOA streams
/// on several threads during the call, with the same result.
///
/// A packet that fails to decode stops reading where it is: the error names
/// the packet, the position does not move and a retry fails the same way.
/// No packet is skipped and no state is guessed, so positions after it
/// cannot be reached; earlier positions stay seekable. A source error is
/// reported the same way and may succeed when retried.
pub struct Playback<R, D = Decoder> {
    /// Accepts only the batches of its own indexers.
    id: u64,
    media: Media<R>,
    decoder: D,
    precision: Precision,
    fast_threads: usize,
    // The result receivers are !Sync. Keep them behind a Mutex so shared
    // playback references stay Sync. Only &mut self accesses the pipeline,
    // via get_mut(), so playback never needs to lock it.
    pipeline: Option<Mutex<PlaybackPipeline>>,
    /// The next packet for `decoder`.
    cursor: PacketCursor,
    /// Whether the decoder's overlap equals a sequential decode's at
    /// `cursor`: after a full decode, or at the first packet.
    synthesized: bool,
    /// The next output frame and the end of the valid audio, counting
    /// priming frames.
    output: u64,
    end: u64,
    priming: u64,
    samples: Vec<f32>,
    packet: Vec<u8>,
    index: SeekIndex,
    /// The decoder and cursor of [`Playback::extend_index`].
    scanner: Option<(Decoder, PacketCursor)>,
    /// The scanner reached the end of the packet table.
    complete: bool,
    /// The current playback pass has checked the remaining packet table.
    ended: bool,
    stats: PlaybackStats,
}
impl<R: Source> Playback<R> {
    /// [`Playback::open_with`] with the default options.
    pub fn open(media: Media<R>) -> Result<Self, ReadError<Error>> {
        Self::open_with(media, PlaybackOptions::default())
    }
    /// Build the decoder for `media`'s stream, with the configuration checks
    /// and rejection texts of [`Reader::open`](crate::Reader::open), and
    /// position the output at the first valid frame.
    pub fn open_with(media: Media<R>, options: PlaybackOptions) -> Result<Self, ReadError<Error>> {
        Self::open_backend(media, options, Precision::Frozen, 1, Decoder::new)
    }
    /// Like [`Playback::open_with`], selecting numerical [`Precision`] and
    /// worker limit for discrete channels and single-ASC HOA. Zero selects
    /// up to eight workers. One runs on the calling thread. Composite streams
    /// use [`Precision::Frozen`].
    ///
    /// Available parallelism and the remaining packet batches limit the
    /// worker count. With fewer than two usable workers, decoding stays on
    /// the calling thread. Otherwise [`Playback::read`] reads ahead on the
    /// calling thread and prepares packets on background threads. Up to
    /// 16 MiB of raw packets may be in flight, including ready results.
    /// Overlap-add, checkpoints and errors are committed in exact packet
    /// order. As with [`Playback::extend_index_parallel`], packets after
    /// a failing one may have been read ahead, while position and decoder state
    /// stop cleanly at the failing packet.
    pub fn open_with_precision(
        media: Media<R>,
        options: PlaybackOptions,
        precision: Precision,
        threads: usize,
    ) -> Result<Playback<R, ReaderDecoder>, ReadError<Error>> {
        Playback::open_backend(media, options, precision, threads, |config| {
            if precision == Precision::Fast
                && let Ok(d) = FastDecoder::new(config)
            {
                return Ok(ReaderDecoder::Fast(Box::new(d)));
            }
            Decoder::new(config).map(|d| ReaderDecoder::Frozen(Box::new(d)))
        })
    }
}
impl<R: Source, D: ReaderBackend> Playback<R, D> {
    fn open_backend(
        media: Media<R>,
        options: PlaybackOptions,
        precision: Precision,
        threads: usize,
        build: impl FnOnce(&apac_core::Config) -> Result<D, DecodeError>,
    ) -> Result<Self, ReadError<Error>> {
        if options.checkpoint_interval == 0 || options.max_checkpoints < 2 {
            return Err(invalid(
                "SQ access",
                "requires a positive checkpoint interval and room for two checkpoints",
            ));
        }
        let track = media.track();
        let decoder = build(&track.config).map_err(|error| ReadError::Decode {
            error,
            packet_index: None,
        })?;
        let info = decoder.info();
        if track.channels != info.channel_count {
            return Err(invalid(
                "SQ decoder",
                "input channel count disagrees with decoder",
            ));
        }
        if !track.layout.equivalent(info.layout) {
            return Err(invalid(
                "SQ decoder",
                format!(
                    "input channel layout disagrees with decoder: expected cookie layout tag {:#010x}, zero bitmap and no descriptions",
                    info.layout.tag
                ),
            ));
        }
        let priming = track.table.priming_frames as u64;
        let end = priming + track.table.valid_frames as u64;
        let resolved_threads = if decoder.fast().is_some() && threads != 1 {
            let first = (priming / 1024).saturating_sub(1);
            MediaPipeline::workers_for(worker_limit(threads), end.div_ceil(1024) - first)
        } else {
            1
        };
        let samples = vec![0f32; 1024 * info.channel_count as usize];
        let cursor = media.start();
        let index = SeekIndex {
            interval: options.checkpoint_interval,
            max: options.max_checkpoints,
            entries: vec![(cursor, decoder.scanner_ref().checkpoint())],
        };
        Ok(Self {
            id: NEXT_PLAYBACK.fetch_add(1, Ordering::Relaxed),
            media,
            decoder,
            precision,
            fast_threads: resolved_threads,
            pipeline: None,
            cursor,
            synthesized: true,
            output: priming,
            end,
            priming,
            samples,
            packet: Vec::new(),
            index,
            scanner: None,
            complete: false,
            ended: false,
            stats: PlaybackStats::default(),
        })
    }
    /// Requested numerical precision mode.
    pub fn precision(&self) -> Precision {
        self.precision
    }
    /// Whether fast Float32 decoding is active for this stream.
    pub fn fast_active(&self) -> bool {
        self.decoder.fast().is_some()
    }
    /// Worker limit for fast playback (`1` = calling thread). A seek near
    /// the end can leave fewer batches than this limit.
    pub fn fast_threads(&self) -> usize {
        self.fast_threads
    }
    /// The fast decoder when active.
    pub fn fast_decoder(&self) -> Option<&FastDecoder> {
        self.decoder.fast()
    }
    /// The decoder, in the state after the last processed packet.
    pub fn decoder(&self) -> &D {
        &self.decoder
    }
    /// The input.
    pub fn media(&self) -> &Media<R> {
        &self.media
    }
    /// The input, giving up the decoder and the index.
    pub fn into_media(self) -> Media<R> {
        self.media
    }
    /// Frames of valid audio.
    pub fn frames(&self) -> u64 {
        self.end - self.priming
    }
    /// The valid-audio frame the next [`Playback::read`] returns first.
    pub fn position(&self) -> u64 {
        self.output - self.priming
    }
    /// Counts accumulated over this playback's life.
    pub fn stats(&self) -> &PlaybackStats {
        &self.stats
    }
    /// Packets between the checkpoints kept now.
    pub fn checkpoint_interval(&self) -> u64 {
        self.index.interval
    }
    /// Checkpoints kept now.
    pub fn checkpoints(&self) -> usize {
        self.index.entries.len()
    }
    /// The valid-audio frame up to which the index reaches: a seek up to
    /// this frame plus one checkpoint interval replays at most one interval.
    pub fn indexed_frames(&self) -> u64 {
        let packet = self.index.last().0.packet();
        (packet * 1024)
            .saturating_sub(self.priming)
            .min(self.frames())
    }
    /// Whether [`Playback::extend_index`] or a merged [`Indexer`] reached the
    /// end of the packet table, so that every seek replays at most one
    /// checkpoint interval.
    pub fn index_complete(&self) -> bool {
        self.complete
    }
    /// Decode up to the next packet holding output frames and write them,
    /// interleaved, to the front of `out` (at least 1024 frames of all
    /// channels). Returns the frame count, zero at the end of the valid
    /// audio. Before returning zero, checks the remaining packet table,
    /// including packets wholly trimmed by the container, without reading
    /// their audio. These checks do not change the decoder or the position.
    pub fn read(&mut self, out: &mut [f32]) -> Result<usize, ReadError<Error>> {
        if out.len() < self.samples.len() {
            return Err(invalid(
                "SQ decoder",
                format!(
                    "output buffer holds {} samples, {} required",
                    out.len(),
                    self.samples.len()
                ),
            ));
        }
        let channels = self.samples.len() / 1024;
        while self.output < self.end {
            let target = self.output / 1024;
            let index = self.cursor.packet();
            if self.index.due(index) {
                self.index
                    .push(self.cursor, self.decoder.scanner_ref().checkpoint());
            }
            let failed = |error| ReadError::Decode {
                error,
                packet_index: Some(index),
            };
            if index + 1 < target {
                self.pipeline = None;
                let mut cursor = self.cursor;
                if self
                    .media
                    .read_packet(&mut cursor, &mut self.packet)
                    .map_err(ReadError::Source)?
                    .is_none()
                {
                    // Opening checked that the packets cover the valid audio.
                    return Err(invalid(
                        "SQ access",
                        "packet table ended before the valid audio",
                    ));
                }
                match self.decoder.backend_mut() {
                    BackendMut::Frozen(d) => d.advance(&self.packet),
                    BackendMut::Fast(d) => d.advance(&self.packet),
                }
                .map_err(failed)?;
                self.cursor = cursor;
                self.synthesized = false;
                self.stats.advanced_packets += 1;
                continue;
            }
            debug_assert!(self.synthesized || index + 1 == target);
            if self.fast_threads > 1 && self.pipeline.is_none() {
                let end_packet = self.end.div_ceil(1024);
                let workers = MediaPipeline::workers_for(self.fast_threads, end_packet - index);
                if workers > 1 {
                    let fast_dec = self
                        .decoder
                        .fast()
                        .expect("fast workers require fast precision");
                    let worker = fast_dec.worker();
                    self.pipeline = if let Some(planner) = fast_dec.hoa_planner() {
                        HoaMediaPipeline::start(worker, planner, workers, self.cursor, end_packet)
                            .map(PlaybackPipeline::Hoa)
                    } else {
                        MediaPipeline::start(worker, workers, self.cursor, end_packet)
                            .map(PlaybackPipeline::Discrete)
                    }
                    .map(Mutex::new);
                    if self.pipeline.is_none() {
                        self.fast_threads = 1;
                    }
                }
            }
            if let Some(pipeline) = &mut self.pipeline {
                let pipeline = pipeline.get_mut().expect("the pipeline is never locked");
                match pipeline.next(&mut self.media) {
                    Ok(item) => {
                        debug_assert_eq!(item.index, index);
                        let BackendMut::Fast(fast) = self.decoder.backend_mut() else {
                            unreachable!("media pipeline requires fast decoder");
                        };
                        match fast.finish_prepared(item.prepared, &mut self.samples) {
                            Ok((_, recycled)) => {
                                pipeline.recycle(item.worker_id, recycled);
                                if item.needs_resync
                                    && let Some(planner) = fast.hoa_planner()
                                {
                                    pipeline.resync(planner);
                                }
                                self.cursor = item.next_cursor;
                                self.synthesized = true;
                                self.stats.decoded_packets += 1;
                            }
                            Err(error) => {
                                self.pipeline = None;
                                return Err(failed(error));
                            }
                        }
                    }
                    Err(error) => {
                        self.pipeline = None;
                        return Err(match error {
                            MediaPipelineError::End => {
                                invalid("SQ access", "packet table ended before the valid audio")
                            }
                            MediaPipelineError::Source(err) => ReadError::Source(err),
                            MediaPipelineError::WorkerFailed => {
                                invalid("SQ decoder", "fast worker disconnected")
                            }
                        });
                    }
                }
            } else {
                let mut cursor = self.cursor;
                if self
                    .media
                    .read_packet(&mut cursor, &mut self.packet)
                    .map_err(ReadError::Source)?
                    .is_none()
                {
                    // Opening checked that the packets cover the valid audio.
                    return Err(invalid(
                        "SQ access",
                        "packet table ended before the valid audio",
                    ));
                }
                match self.decoder.backend_mut() {
                    BackendMut::Frozen(d) => d.decode(&self.packet, &mut self.samples),
                    BackendMut::Fast(d) => d.decode(&self.packet, &mut self.samples),
                }
                .map_err(failed)?;
                self.cursor = cursor;
                self.synthesized = true;
                self.stats.decoded_packets += 1;
            }
            let raw = index * 1024;
            let first = raw.max(self.output);
            let last = (raw + 1024).min(self.end);
            if first < last {
                let frames = (last - first) as usize;
                let from = (first - raw) as usize * channels;
                out[..frames * channels]
                    .copy_from_slice(&self.samples[from..from + frames * channels]);
                self.output = last;
                if last >= self.end {
                    self.pipeline = None;
                }
                return Ok(frames);
            }
            self.stats.warmup_packets += 1;
        }
        self.pipeline = None;
        if !self.ended {
            // A checkpoint ahead of playback has already checked its table
            // prefix. This also makes a seek to EOF use any existing index.
            let last = self.index.last().0;
            let cursor = if last.packet() > self.cursor.packet() {
                last
            } else {
                self.cursor
            };
            self.media.check_end(cursor).map_err(ReadError::Source)?;
            self.ended = true;
        }
        Ok(0)
    }
    /// Move the output to valid-audio frame `frame` (up to
    /// [`Playback::frames`]). The decoder continues from where it is when
    /// that is closest, or restores the last checkpoint before the target's
    /// predecessor; the next [`Playback::read`] replays the packets between.
    pub fn seek(&mut self, frame: u64) -> Result<(), ReadError<Error>> {
        if frame > self.frames() {
            return Err(invalid(
                "SQ access",
                "seek position lies outside the valid audio",
            ));
        }
        let output = self.priming + frame;
        if output != self.output {
            self.pipeline = None;
        }
        let target = output / 1024;
        let next = self.cursor.packet();
        let start = target.saturating_sub(1);
        let continues = output >= self.end
            || (self.synthesized && next == target)
            || (target > 0 && next <= start && self.index.before(start).0.packet() <= next);
        if !continues {
            self.pipeline = None;
            let (cursor, checkpoint) = self.index.before(start);
            match self.decoder.backend_mut() {
                BackendMut::Frozen(d) => d.restore(checkpoint),
                BackendMut::Fast(d) => d.restore(checkpoint),
            }
            .map_err(|error| ReadError::Decode {
                error,
                packet_index: None,
            })?;
            self.cursor = *cursor;
            self.synthesized = cursor.packet() == 0;
            self.stats.restored_checkpoints += 1;
        }
        self.output = output;
        self.ended = false;
        Ok(())
    }
    /// Advance the index up to `max_packets` packets ahead of its last
    /// checkpoint, keeping checkpoints on the way, without synthesis and
    /// without moving the output. Returns whether the index is complete:
    /// then every packet was scanned and the end of the packet table checked.
    ///
    /// Call it with a large budget before playback starts (for example on a
    /// loader thread before handing the playback to the decoding thread), or
    /// with small budgets when the decoding thread is idle. An error names
    /// the packet that failed; the index stays where it is.
    pub fn extend_index(&mut self, max_packets: u64) -> Result<bool, ReadError<Error>> {
        self.extend_index_parallel(max_packets, NonZeroUsize::MIN)
    }
    /// [`Playback::extend_index`] with up to `threads` workers scanning
    /// discrete-channel packets or single-ASC HOA carriers during the call.
    /// The calling thread reads packets, completes HOA spatial recovery
    /// and advances the index in order. Checkpoints, counts, results and
    /// errors match `extend_index`. The caller may have read past a failing packet.
    ///
    /// Workers and queues share a 16 MiB payload budget. A separate 16 MiB
    /// budget for HOA carrier spectra reserves space for both the current
    /// frame and a possible embedded preroll. These budgets exclude parsing
    /// reports, workspaces and checkpoints. Available parallelism, remaining
    /// packets and HOA spectrum capacity limit the worker count. Composite
    /// streams and calls with fewer than two usable workers run on the caller.
    pub fn extend_index_parallel(
        &mut self,
        max_packets: u64,
        threads: NonZeroUsize,
    ) -> Result<bool, ReadError<Error>> {
        if self.complete || max_packets == 0 {
            return Ok(self.complete);
        }
        resume_scanner(
            &mut self.scanner,
            self.decoder.scanner_ref(),
            self.index.last(),
        )?;
        let start = self.scanner.as_ref().expect("scanner").1;
        let remaining = self.media.track().packet_count - start.packet();
        let Some(plan) = ScanPlan::new(self.decoder.scanner_ref(), threads, max_packets, remaining)
        else {
            return self.extend(max_packets, None);
        };
        thread::scope(|scope| {
            let mut ahead = ScanAhead::start(scope, plan, start, max_packets);
            self.extend(max_packets, ahead.as_mut())
        })
    }
    fn extend(
        &mut self,
        max_packets: u64,
        mut ahead: Option<&mut ScanAhead<'_>>,
    ) -> Result<bool, ReadError<Error>> {
        let (decoder, cursor) = self.scanner.as_mut().expect("scanner");
        for _ in 0..max_packets {
            if self.index.due(cursor.packet()) {
                self.index.push(*cursor, decoder.checkpoint());
            }
            let next = advance_packet(
                &mut self.media,
                decoder,
                *cursor,
                &mut self.packet,
                ahead.as_deref_mut(),
            )?;
            let Some(next) = next else {
                self.complete = true;
                break;
            };
            *cursor = next;
            self.stats.indexed_packets += 1;
        }
        Ok(self.complete)
    }
    /// An [`Indexer`] that continues this playback's index from its last
    /// checkpoint, reading packets from `source`: a second handle to the same
    /// input (for example the file opened again), which the indexer opens as
    /// a [`Media`]. Rejected when that input differs from this playback's in
    /// table layout, stream description, cookie, timeline, length or revision
    /// known at opening. As with [`Media`], packet payloads and deferred table
    /// entries are not compared: the caller must supply the same input.
    pub fn indexer<S: Source>(&self, source: S) -> Result<Indexer<S>, ReadError<Error>> {
        let media = Media::open(source).map_err(ReadError::Source)?;
        if !media.same_input(&self.media) {
            return Err(invalid(
                "SQ access",
                "indexer input differs from the playback input",
            ));
        }
        let (cursor, checkpoint) = self.index.last();
        let mut decoder = self.decoder.scanner_ref().clone();
        decoder
            .restore(checkpoint)
            .map_err(|error| ReadError::Decode {
                error,
                packet_index: None,
            })?;
        Ok(Indexer {
            playback: self.id,
            media,
            decoder,
            cursor: *cursor,
            last_checkpoint: cursor.packet(),
            interval: self.index.interval,
            packet: Vec::new(),
            batch: IndexBatch {
                playback: self.id,
                start: cursor.packet(),
                end: cursor.packet(),
                entries: Vec::new(),
                complete: false,
                loaded: None,
            },
            complete: false,
            scanned_packets: 0,
            digest: None,
        })
    }
    /// Add the checkpoints of a batch taken from one of this playback's
    /// indexers. Batches must be merged in the order they were taken; the
    /// index keeps the checkpoints it is due, with the same interval and
    /// thinning as checkpoints kept by reading. Returns whether the index is
    /// complete. A batch of another playback, or one that leaves a gap
    /// because an earlier batch was not merged, is rejected and changes
    /// nothing.
    ///
    /// The batch that follows [`Indexer::load_index`] holds the saved index
    /// and replaces this index, taking its interval (thinned to
    /// `max_checkpoints`), unless this index is complete. Its checkpoints
    /// equal those that scanning would keep, and the indexer continues from
    /// its last one, so the batches it takes later merge as usual.
    /// An indexer started before the replacement may have a different
    /// interval. If its batch misses a checkpoint due on the new interval,
    /// it is rejected in full. A new indexer can resume the current index.
    pub fn merge_index(&mut self, batch: IndexBatch) -> Result<bool, ReadError<Error>> {
        if batch.playback != self.id {
            return Err(invalid(
                "SQ access",
                "index batch belongs to a different playback",
            ));
        }
        if let Some(interval) = batch.loaded {
            if !self.complete {
                self.index.replace(interval, batch.entries);
                self.complete = batch.complete;
                // `extend_index` resumes from the new last checkpoint.
                self.scanner = None;
            }
            return Ok(self.complete);
        }
        let due = self.index.entries.len() as u64 * self.index.interval;
        let mut next_due = due;
        // A worker can still be collecting on the grid of a replaced index.
        // Check the whole batch before changing any of the kept checkpoints.
        for (cursor, _) in &batch.entries {
            if cursor.packet() == next_due {
                next_due = next_due.saturating_add(self.index.interval);
            }
        }
        if due < batch.start
            || next_due < batch.end
            || (batch.complete && next_due <= self.media.track().packet_count)
        {
            return Err(invalid(
                "SQ access",
                "index batch does not continue the index",
            ));
        }
        for (cursor, checkpoint) in batch.entries {
            if self.index.due(cursor.packet()) {
                self.index.push(cursor, checkpoint);
            }
        }
        if batch.complete {
            self.complete = true;
        }
        Ok(self.complete)
    }
    /// This index as bytes to keep between runs: the checkpoints, the
    /// interval and whether the index is complete, bound to `input` (the
    /// digest of this playback's input from one of its indexers,
    /// [`Indexer::input_digest`]) and to this build. Load them with
    /// [`Indexer::load_index`] when the input is opened again. A partial
    /// index can be saved too; equal indexes give equal bytes. Stereo, mono
    /// and multichannel streams only: the state of HOA and composite
    /// streams cannot be saved yet.
    /// Saving rechecks the input's length and revision. Sources without a
    /// revision are hashed again to verify the supplied digest.
    pub fn save_index(&mut self, input: &InputDigest) -> Result<Vec<u8>, ReadError<Error>> {
        if input.playback != self.id {
            return Err(saved::invalid(
                "input digest belongs to a different playback",
            ));
        }
        if !saves_checkpoints(self.decoder.scanner_ref()) {
            return Err(saved::invalid(UNSAVED_KIND));
        }
        if self.media.track().revision.is_some() {
            self.media
                .check_digest_source()
                .map_err(ReadError::Source)?;
        } else if self.media.sha256().map_err(ReadError::Source)? != input.sha256 {
            return Err(saved::invalid(OTHER_INPUT));
        }
        let states = self
            .decoder
            .scanner_ref()
            .save_checkpoints(self.index.entries.iter().map(|(_, checkpoint)| checkpoint))
            .ok_or_else(|| saved::invalid("the index state cannot be saved"))?;
        let track = self.media.track();
        let index = SavedIndex {
            input_sha256: input.sha256,
            input_bytes: track.file_bytes,
            packet_count: track.packet_count,
            interval: self.index.interval,
            complete: self.complete,
            checkpoints: u32::try_from(self.index.entries.len())
                .map_err(|_| saved::invalid("too many checkpoints to save"))?,
            states,
        };
        Ok(index.encode(saved::BUILD))
    }
}

/// The SHA-256 of a [`Playback`]'s whole input, to which
/// [`Playback::save_index`] binds a saved index, taken by
/// [`Indexer::input_digest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDigest {
    playback: u64,
    sha256: [u8; 32],
    bytes: u64,
}
impl InputDigest {
    /// The SHA-256 of the input's bytes, for example to name a saved index
    /// so that a renamed copy of the input finds it.
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }
    /// The input's length in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Scans a [`Playback`]'s input ahead of it, on any thread, and collects
/// checkpoints for [`Playback::merge_index`].
///
/// An indexer reads its own handle to the input and advances a clone of the
/// playback's decoder without synthesis, from the playback's last checkpoint
/// when it was made. It keeps the checkpoint before every packet at a
/// multiple of the playback's checkpoint interval at that time. Take the
/// checkpoints collected so far with [`Indexer::take_batch`] and hand them to
/// the playback's thread; they accumulate until taken.
///
/// ```no_run
/// # use apac_container::{Media, Playback};
/// # use std::{fs::File, sync::mpsc};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let path = "input.m4a";
/// let mut playback = Playback::open(Media::open(File::open(path)?)?)?;
/// let mut indexer = playback.indexer(File::open(path)?)?;
/// let (batches, received) = mpsc::channel();
/// std::thread::spawn(move || {
///     loop {
///         let result = indexer.run(256);
///         if batches.send(indexer.take_batch()).is_err() || !matches!(result, Ok(false)) {
///             break;
///         }
///     }
/// });
/// // On the decoding thread, between reads and seeks:
/// for batch in received.try_iter() {
///     playback.merge_index(batch)?;
/// }
/// # Ok(())
/// # }
/// ```
///
/// A packet that fails stops the indexer there, as in
/// [`Playback::extend_index`]: the error names the packet and the
/// checkpoints before it can still be taken. [`Indexer::run_parallel`] scans
/// discrete-channel and single-ASC HOA packets on several threads.
pub struct Indexer<S> {
    playback: u64,
    media: Media<S>,
    decoder: Decoder,
    /// The next packet to scan.
    cursor: PacketCursor,
    /// Last checkpoint saved, including those already handed off in a batch.
    last_checkpoint: u64,
    interval: u64,
    packet: Vec<u8>,
    batch: IndexBatch,
    complete: bool,
    scanned_packets: u64,
    /// The input digest, once read.
    digest: Option<InputDigest>,
}
impl<S: Source> Indexer<S> {
    /// Scan up to `max_packets` packets, collecting checkpoints. Returns
    /// whether the end of the packet table was reached, so that every packet
    /// was scanned and the end of the table checked.
    pub fn run(&mut self, max_packets: u64) -> Result<bool, ReadError<Error>> {
        self.run_parallel(max_packets, NonZeroUsize::MIN)
    }
    /// [`Indexer::run`] with up to `threads` workers scanning discrete-channel
    /// packets or single-ASC HOA carriers. The worker and buffer limits of
    /// [`Playback::extend_index_parallel`] apply for the duration of the call.
    /// The batch, counts, result and any error match `run`.
    pub fn run_parallel(
        &mut self,
        max_packets: u64,
        threads: NonZeroUsize,
    ) -> Result<bool, ReadError<Error>> {
        if self.complete || max_packets == 0 {
            return Ok(self.complete);
        }
        let remaining = self.media.track().packet_count - self.cursor.packet();
        let Some(plan) = ScanPlan::new(&self.decoder, threads, max_packets, remaining) else {
            return self.run_with(max_packets, None);
        };
        thread::scope(|scope| {
            let mut ahead = ScanAhead::start(scope, plan, self.cursor, max_packets);
            self.run_with(max_packets, ahead.as_mut())
        })
    }
    fn run_with(
        &mut self,
        max_packets: u64,
        mut ahead: Option<&mut ScanAhead<'_>>,
    ) -> Result<bool, ReadError<Error>> {
        for _ in 0..max_packets {
            let index = self.cursor.packet();
            if index > self.last_checkpoint && index.is_multiple_of(self.interval) {
                self.batch
                    .entries
                    .push((self.cursor, self.decoder.checkpoint()));
                self.last_checkpoint = index;
            }
            let next = advance_packet(
                &mut self.media,
                &mut self.decoder,
                self.cursor,
                &mut self.packet,
                ahead.as_deref_mut(),
            )?;
            let Some(next) = next else {
                self.complete = true;
                self.batch.complete = true;
                break;
            };
            self.cursor = next;
            self.batch.end = next.packet();
            self.scanned_packets += 1;
        }
        Ok(self.complete)
    }
    /// The checkpoints collected since the last batch was taken.
    pub fn take_batch(&mut self) -> IndexBatch {
        let next = IndexBatch {
            playback: self.playback,
            start: self.batch.end,
            end: self.batch.end,
            entries: Vec::new(),
            complete: self.complete,
            loaded: None,
        };
        std::mem::replace(&mut self.batch, next)
    }
    /// Whether [`Indexer::run`] reached the end of the packet table.
    pub fn is_complete(&self) -> bool {
        self.complete
    }
    /// Packets scanned so far.
    pub fn scanned_packets(&self) -> u64 {
        self.scanned_packets
    }
    /// The SHA-256 of the whole input, read through this indexer's handle.
    /// A source with a revision can reuse its digest after its length and
    /// revision are checked against opening. Other sources are hashed on
    /// every call.
    pub fn input_digest(&mut self) -> Result<InputDigest, ReadError<Error>> {
        if let Some(digest) = &self.digest {
            self.media
                .check_digest_source()
                .map_err(ReadError::Source)?;
            return Ok(digest.clone());
        }
        let sha256 = self.media.sha256().map_err(ReadError::Source)?;
        let digest = InputDigest {
            playback: self.playback,
            sha256,
            bytes: self.media.track().file_bytes,
        };
        if self.media.track().revision.is_some() {
            self.digest = Some(digest.clone());
        }
        Ok(digest)
    }
    /// Continue from an index that [`Playback::save_index`] saved for this
    /// input. The bytes are checked first: their integrity, their format,
    /// that this build wrote them and, through [`Indexer::input_digest`],
    /// which checks the current input digest, that the input is byte for byte
    /// the one they were saved for. The packet table is then walked to the
    /// last saved checkpoint, without reading audio, to place each one.
    ///
    /// When the saved index reaches past this indexer's position, or is
    /// complete, the indexer continues from its last checkpoint with its
    /// interval, and the next [`Indexer::take_batch`] holds the whole saved
    /// index for [`Playback::merge_index`]; otherwise nothing changes and
    /// the input is not read. Returns whether the indexer is complete. A
    /// rejected index changes nothing. Stereo, mono and multichannel streams
    /// only.
    pub fn load_index(&mut self, saved: &[u8]) -> Result<bool, ReadError<Error>> {
        if !saves_checkpoints(&self.decoder) {
            return Err(saved::invalid(UNSAVED_KIND));
        }
        let index = SavedIndex::decode(saved, saved::BUILD)?;
        let track = self.media.track();
        if index.input_bytes != track.file_bytes || index.packet_count != track.packet_count {
            return Err(saved::invalid(OTHER_INPUT));
        }
        let count = u64::from(index.checkpoints);
        let last = count
            .checked_sub(1)
            .and_then(|n| n.checked_mul(index.interval))
            .filter(|&last| index.interval > 0 && last <= track.packet_count)
            .ok_or_else(|| saved::malformed("checkpoint positions"))?;
        if self.complete || !(last > self.cursor.packet() || index.complete) {
            return Ok(self.complete);
        }
        if self.input_digest()?.sha256 != index.input_sha256 {
            return Err(saved::invalid(OTHER_INPUT));
        }
        let checkpoints = self
            .decoder
            .load_checkpoints(&index.states)
            .map_err(|error| saved::invalid(error.message))?;
        if checkpoints.len() as u64 != count {
            return Err(saved::malformed("checkpoint count"));
        }
        if index.complete && self.media.track().packet_count - last >= index.interval {
            return Err(saved::malformed("complete index coverage"));
        }
        let mut initial = self.decoder.clone();
        initial.reset();
        if self.decoder.save_checkpoints([&checkpoints[0]])
            != self.decoder.save_checkpoints([&initial.checkpoint()])
        {
            return Err(saved::malformed("first checkpoint"));
        }
        let mut cursor = self.media.start();
        let mut entries = Vec::with_capacity(checkpoints.len());
        for checkpoint in checkpoints {
            let packet = entries.len() as u64 * index.interval;
            while cursor.packet() < packet {
                self.media
                    .next_range(&mut cursor)
                    .map_err(ReadError::Source)?
                    .ok_or_else(|| saved::malformed("checkpoint positions"))?;
            }
            entries.push((cursor, checkpoint));
        }
        let (cursor, checkpoint) = entries.last().expect("a saved checkpoint");
        let mut decoder = self.decoder.clone();
        decoder
            .restore(checkpoint)
            .map_err(|error| ReadError::Decode {
                error,
                packet_index: None,
            })?;
        self.media
            .check_digest_source()
            .map_err(ReadError::Source)?;
        self.decoder = decoder;
        self.cursor = *cursor;
        self.last_checkpoint = cursor.packet();
        self.interval = index.interval;
        self.complete = index.complete;
        self.batch = IndexBatch {
            playback: self.playback,
            start: 0,
            end: cursor.packet(),
            entries,
            complete: index.complete,
            loaded: Some(index.interval),
        };
        Ok(self.complete)
    }
}

/// Checkpoints an [`Indexer`] collected over a run of packets, for
/// [`Playback::merge_index`] on the playback's thread.
pub struct IndexBatch {
    playback: u64,
    /// The first packet scanned for this batch.
    start: u64,
    /// The packet after the last one scanned.
    end: u64,
    entries: Vec<(PacketCursor, Checkpoint)>,
    /// The indexer reached the end of the packet table.
    complete: bool,
    /// The interval of a saved index that [`Indexer::load_index`] loaded,
    /// whose checkpoints, from the first packet on, replace the index.
    loaded: Option<u64>,
}
impl IndexBatch {
    /// Checkpoints in the batch.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// Whether the batch holds no checkpoint.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// The packets scanned for this batch, as a range of packet indices.
    pub fn packets(&self) -> std::ops::Range<u64> {
        self.start..self.end
    }
    /// Whether the indexer had reached the end of the packet table.
    pub fn is_complete(&self) -> bool {
        self.complete
    }
}

#[cfg(test)]
#[path = "saved_tests.rs"]
mod saved_tests;
#[cfg(test)]
#[path = "playback_tests.rs"]
mod tests;
