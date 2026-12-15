//! Bounded, packet-ordered multi-threaded fast decoding pipeline for [`crate::Reader`].
//!
//! Reads batches of packets from a [`PacketSource`] on the calling thread,
//! fans them out round-robin to worker threads running [`FastPacketWorker`],
//! and yields [`PreparedPacket`]s in exact source order while recycling sample
//! buffers so steady-state memory allocation stays near zero.
use crate::{Error, Media, Packet, PacketCursor, PacketSource, Range, Source, media::PacketRange};
use apac_core::{FastPacketWorker, PreparedPacket};
use std::{
    collections::VecDeque,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const BATCH_PACKETS: usize = 8;
const MEDIA_BATCH_PACKETS: usize = 4;
const MAX_IN_FLIGHT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct PreparedItem {
    pub(crate) index: u64,
    pub(crate) raw_frame: u64,
    pub(crate) prepared: PreparedPacket,
    pub(crate) worker_id: usize,
    pub(crate) prepare_time: Duration,
}

pub(crate) enum PipelineEvent<E> {
    Packet(PreparedItem),
    RangeEnd,
    Eof,
    SourceError(E),
    WorkerFailed,
}

enum SourceEnd<E> {
    RangeEnd,
    Eof,
    Error(E),
}

struct JobBatch {
    items: Vec<(u64, u64, Vec<u8>)>,
}

struct ResultBatch {
    items: Vec<(u64, u64, usize, Duration, PreparedPacket)>,
}

pub(crate) struct FastPipeline<E> {
    workers: usize,
    job_txs: Vec<mpsc::SyncSender<JobBatch>>,
    res_rxs: Vec<mpsc::Receiver<ResultBatch>>,
    rec_txs: Vec<mpsc::Sender<Vec<f32>>>,
    handles: Vec<JoinHandle<()>>,
    submitted_batches: usize,
    collected_batches: usize,
    in_flight_bytes: usize,
    ready: VecDeque<PreparedItem>,
    source_end: Option<SourceEnd<E>>,
}

impl<E> FastPipeline<E> {
    /// Start `workers` background threads with cloned [`FastPacketWorker`]s.
    /// Returns `None` if thread spawning fails (caller falls back to 1 thread).
    pub(crate) fn start(worker_template: FastPacketWorker, workers: usize) -> Option<Self> {
        let workers = workers.max(1);
        let mut job_txs = Vec::with_capacity(workers);
        let mut res_rxs = Vec::with_capacity(workers);
        let mut rec_txs = Vec::with_capacity(workers);
        let mut handles = Vec::with_capacity(workers);

        for idx in 0..workers {
            let (jtx, jrx) = mpsc::sync_channel::<JobBatch>(2);
            let (rtx, rrx) = mpsc::sync_channel::<ResultBatch>(2);
            let (btx, brx) = mpsc::channel::<Vec<f32>>();
            let mut worker = worker_template.clone();
            let handle = thread::Builder::new()
                .name(format!("apac-fast-{idx}"))
                .spawn(move || {
                    while let Ok(batch) = jrx.recv() {
                        let mut out = Vec::with_capacity(batch.items.len());
                        for (index, raw_frame, bytes) in batch.items {
                            let len = bytes.len();
                            let buf = brx.try_recv().unwrap_or_default();
                            let start = Instant::now();
                            let prepared = worker.prepare_with_buffer(bytes, buf);
                            out.push((index, raw_frame, len, start.elapsed(), prepared));
                        }
                        if rtx.send(ResultBatch { items: out }).is_err() {
                            break;
                        }
                    }
                });
            match handle {
                Ok(h) => {
                    job_txs.push(jtx);
                    res_rxs.push(rrx);
                    rec_txs.push(btx);
                    handles.push(h);
                }
                Err(_) => {
                    drop(job_txs);
                    for h in handles {
                        let _ = h.join();
                    }
                    return None;
                }
            }
        }

        Some(Self {
            workers,
            job_txs,
            res_rxs,
            rec_txs,
            handles,
            submitted_batches: 0,
            collected_batches: 0,
            in_flight_bytes: 0,
            ready: VecDeque::new(),
            source_end: None,
        })
    }

    /// A prefetched source failure survives an early finish or rewind.
    pub(crate) fn into_source_error(mut self) -> Option<E> {
        match self.source_end.take() {
            Some(SourceEnd::Error(error)) => Some(error),
            _ => None,
        }
    }

    /// Return a recycled windowed sample buffer to the worker that allocated it.
    pub(crate) fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        if !buf.is_empty()
            && let Some(tx) = self.rec_txs.get(worker_id)
        {
            let _ = tx.send(buf);
        }
    }

    /// Fetch the next prepared packet in exact source order, topping up worker
    /// queues from `source` as needed and accumulating source I/O time into
    /// `read_time`.
    pub(crate) fn next<S: PacketSource<Error = E>>(
        &mut self,
        source: &mut S,
        range: Range,
        read_time: &mut Duration,
    ) -> PipelineEvent<E> {
        let max_in_flight_batches = self.workers * 2;
        while self.source_end.is_none()
            && self.submitted_batches - self.collected_batches < max_in_flight_batches
            && (self.submitted_batches == self.collected_batches
                || self.in_flight_bytes < MAX_IN_FLIGHT_BYTES)
        {
            let mut batch_items = Vec::with_capacity(BATCH_PACKETS);
            let mut batch_bytes = 0usize;
            for _ in 0..BATCH_PACKETS {
                let timer = Instant::now();
                let next = source.next_packet();
                *read_time += timer.elapsed();
                match next {
                    Ok(Some(Packet {
                        index,
                        raw_frame,
                        bytes,
                    })) => {
                        if !range.drain_to_eof && raw_frame >= range.raw_end {
                            self.source_end = Some(SourceEnd::RangeEnd);
                            break;
                        }
                        batch_bytes += bytes.len();
                        batch_items.push((index, raw_frame, bytes));
                        if self.in_flight_bytes + batch_bytes >= MAX_IN_FLIGHT_BYTES {
                            break;
                        }
                    }
                    Ok(None) => {
                        self.source_end = Some(SourceEnd::Eof);
                        break;
                    }
                    Err(err) => {
                        self.source_end = Some(SourceEnd::Error(err));
                        break;
                    }
                }
            }
            if batch_items.is_empty() {
                break;
            }
            let w = self.submitted_batches % self.workers;
            if self.job_txs[w]
                .send(JobBatch { items: batch_items })
                .is_err()
            {
                return PipelineEvent::WorkerFailed;
            }
            self.submitted_batches += 1;
            self.in_flight_bytes += batch_bytes;
        }

        if let Some(item) = self.ready.pop_front() {
            return PipelineEvent::Packet(item);
        }

        if self.collected_batches < self.submitted_batches {
            let w = self.collected_batches % self.workers;
            let Ok(batch) = self.res_rxs[w].recv() else {
                return PipelineEvent::WorkerFailed;
            };
            self.collected_batches += 1;
            for (index, raw_frame, payload_bytes, prepare_time, prepared) in batch.items {
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(payload_bytes);
                self.ready.push_back(PreparedItem {
                    index,
                    raw_frame,
                    prepared,
                    worker_id: w,
                    prepare_time,
                });
            }
            if let Some(item) = self.ready.pop_front() {
                return PipelineEvent::Packet(item);
            }
        }

        match self.source_end.take() {
            Some(SourceEnd::RangeEnd) => PipelineEvent::RangeEnd,
            Some(SourceEnd::Eof) => PipelineEvent::Eof,
            None => PipelineEvent::WorkerFailed,
            Some(SourceEnd::Error(err)) => PipelineEvent::SourceError(err),
        }
    }
}

impl<E> Drop for FastPipeline<E> {
    fn drop(&mut self) {
        self.job_txs.clear();
        self.res_rxs.clear();
        self.rec_txs.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

pub(crate) struct MediaPreparedItem {
    pub(crate) index: u64,
    pub(crate) next_cursor: PacketCursor,
    pub(crate) prepared: PreparedPacket,
    pub(crate) worker_id: usize,
}

pub(crate) enum MediaEvent {
    Packet(MediaPreparedItem),
    RangeEnd,
    Eof,
    SourceError(Error),
    WorkerFailed,
}

enum MediaSourceEnd {
    RangeEnd,
    Eof,
    Error(Error),
}

struct MediaJobBatch {
    items: Vec<(u64, PacketCursor, Vec<u8>)>,
}

struct MediaResultBatch {
    items: Vec<(u64, PacketCursor, usize, PreparedPacket)>,
}

/// Bounded, packet-ordered multi-threaded fast decoding pipeline for
/// [`crate::Playback`] over a stateless [`Media`] cursor.
pub(crate) struct MediaPipeline {
    workers: usize,
    job_txs: Vec<mpsc::SyncSender<MediaJobBatch>>,
    res_rxs: Vec<mpsc::Receiver<MediaResultBatch>>,
    rec_txs: Vec<mpsc::Sender<Vec<f32>>>,
    handles: Vec<JoinHandle<()>>,
    submitted_batches: usize,
    collected_batches: usize,
    in_flight_bytes: usize,
    ready: VecDeque<MediaPreparedItem>,
    read_cursor: PacketCursor,
    pending: Option<(PacketRange, PacketCursor)>,
    end_packet: u64,
    source_end: Option<MediaSourceEnd>,
}

impl MediaPipeline {
    /// Start `workers` background threads prefetching packets from
    /// `start_cursor` up to `end_packet` (exclusive). Returns `None` if thread
    /// spawning fails (caller falls back to 1 thread).
    pub(crate) fn start(
        worker_template: FastPacketWorker,
        workers: usize,
        start_cursor: PacketCursor,
        end_packet: u64,
    ) -> Option<Self> {
        let workers = workers.max(1);
        let mut job_txs = Vec::with_capacity(workers);
        let mut res_rxs = Vec::with_capacity(workers);
        let mut rec_txs = Vec::with_capacity(workers);
        let mut handles = Vec::with_capacity(workers);

        for idx in 0..workers {
            let (jtx, jrx) = mpsc::sync_channel::<MediaJobBatch>(2);
            let (rtx, rrx) = mpsc::sync_channel::<MediaResultBatch>(2);
            let (btx, brx) = mpsc::channel::<Vec<f32>>();
            let mut worker = worker_template.clone();
            let handle = thread::Builder::new()
                .name(format!("apac-play-{idx}"))
                .spawn(move || {
                    while let Ok(batch) = jrx.recv() {
                        let mut out = Vec::with_capacity(batch.items.len());
                        for (index, next_cursor, bytes) in batch.items {
                            let len = bytes.len();
                            let buf = brx.try_recv().unwrap_or_default();
                            let prepared = worker.prepare_with_buffer(bytes, buf);
                            out.push((index, next_cursor, len, prepared));
                        }
                        if rtx.send(MediaResultBatch { items: out }).is_err() {
                            break;
                        }
                    }
                });
            match handle {
                Ok(h) => {
                    job_txs.push(jtx);
                    res_rxs.push(rrx);
                    rec_txs.push(btx);
                    handles.push(h);
                }
                Err(_) => {
                    drop(job_txs);
                    for h in handles {
                        let _ = h.join();
                    }
                    return None;
                }
            }
        }

        Some(Self {
            workers,
            job_txs,
            res_rxs,
            rec_txs,
            handles,
            submitted_batches: 0,
            collected_batches: 0,
            in_flight_bytes: 0,
            ready: VecDeque::new(),
            read_cursor: start_cursor,
            pending: None,
            end_packet,
            source_end: None,
        })
    }

    /// Return a recycled windowed sample buffer to the worker that allocated it.
    pub(crate) fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        if !buf.is_empty()
            && let Some(tx) = self.rec_txs.get(worker_id)
        {
            let _ = tx.send(buf);
        }
    }

    /// Fetch the next prepared packet in exact table order, topping up worker
    /// queues from `media` within the in-flight byte and batch budgets.
    pub(crate) fn next<R: Source>(&mut self, media: &mut Media<R>) -> MediaEvent {
        let max_in_flight_batches = self.workers * 2;
        while self.source_end.is_none()
            && self.submitted_batches - self.collected_batches < max_in_flight_batches
            && (self.submitted_batches == self.collected_batches
                || self.in_flight_bytes < MAX_IN_FLIGHT_BYTES)
            && self.pending.is_none_or(|(range, _)| {
                self.submitted_batches == self.collected_batches
                    || self.in_flight_bytes + range.bytes <= MAX_IN_FLIGHT_BYTES
            })
        {
            let mut batch_items = Vec::with_capacity(MEDIA_BATCH_PACKETS);
            let mut batch_bytes = 0usize;
            for _ in 0..MEDIA_BATCH_PACKETS {
                let (range, next_cursor) = if let Some(pending) = self.pending.take() {
                    pending
                } else {
                    if self.read_cursor.packet() >= self.end_packet {
                        self.source_end = Some(MediaSourceEnd::RangeEnd);
                        break;
                    }
                    let mut next = self.read_cursor;
                    match media.next_range(&mut next) {
                        Ok(Some(range)) => (range, next),
                        Ok(None) => {
                            self.source_end = Some(MediaSourceEnd::Eof);
                            break;
                        }
                        Err(err) => {
                            self.source_end = Some(MediaSourceEnd::Error(err));
                            break;
                        }
                    }
                };

                let has_in_flight =
                    self.submitted_batches > self.collected_batches || !batch_items.is_empty();
                if has_in_flight && self.in_flight_bytes + batch_bytes + range.bytes > MAX_IN_FLIGHT_BYTES {
                    self.pending = Some((range, next_cursor));
                    break;
                }

                let mut bytes = Vec::with_capacity(range.bytes);
                if let Err(err) = media.read_payload(range, &mut bytes) {
                    self.source_end = Some(MediaSourceEnd::Error(err));
                    break;
                }
                let index = self.read_cursor.packet();
                self.read_cursor = next_cursor;
                batch_bytes += bytes.len();
                batch_items.push((index, next_cursor, bytes));
            }
            if batch_items.is_empty() {
                break;
            }
            let w = self.submitted_batches % self.workers;
            if self.job_txs[w]
                .send(MediaJobBatch { items: batch_items })
                .is_err()
            {
                return MediaEvent::WorkerFailed;
            }
            self.submitted_batches += 1;
            self.in_flight_bytes += batch_bytes;
        }

        if let Some(item) = self.ready.pop_front() {
            return MediaEvent::Packet(item);
        }

        if self.collected_batches < self.submitted_batches {
            let w = self.collected_batches % self.workers;
            let Ok(batch) = self.res_rxs[w].recv() else {
                return MediaEvent::WorkerFailed;
            };
            self.collected_batches += 1;
            for (index, next_cursor, payload_bytes, prepared) in batch.items {
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(payload_bytes);
                self.ready.push_back(MediaPreparedItem {
                    index,
                    next_cursor,
                    prepared,
                    worker_id: w,
                });
            }
            if let Some(item) = self.ready.pop_front() {
                return MediaEvent::Packet(item);
            }
        }

        match self.source_end.take() {
            Some(MediaSourceEnd::RangeEnd) => MediaEvent::RangeEnd,
            Some(MediaSourceEnd::Eof) => MediaEvent::Eof,
            None => MediaEvent::WorkerFailed,
            Some(MediaSourceEnd::Error(err)) => MediaEvent::SourceError(err),
        }
    }
}

impl Drop for MediaPipeline {
    fn drop(&mut self) {
        self.job_txs.clear();
        self.res_rxs.clear();
        self.rec_txs.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}
