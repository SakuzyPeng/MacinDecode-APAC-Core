//! Bounded, packet-ordered fast decoding for [`crate::Reader`] and [`crate::Playback`].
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

pub(crate) const BATCH_PACKETS: usize = 8;
pub(crate) const MEDIA_BATCH_PACKETS: usize = 4;
pub(crate) const MAX_IN_FLIGHT_BYTES: usize = apac_core::MAX_PACKET_BUFFER;

pub(crate) fn worker_limit(threads: usize) -> usize {
    if threads == 1 {
        return 1;
    }
    let requested = if threads == 0 { 8 } else { threads };
    requested.min(thread::available_parallelism().map_or(1, |n| n.get()))
}

pub(crate) fn workers_for(limit: usize, packets: u64, batch_size: usize) -> usize {
    let batches = packets.div_ceil(batch_size as u64);
    limit
        .min(usize::try_from(batches).unwrap_or(usize::MAX))
        .max(1)
}

pub(crate) struct PreparedItem {
    pub(crate) index: u64,
    pub(crate) raw_frame: u64,
    pub(crate) prepared: PreparedPacket,
    pub(crate) worker_id: usize,
    pub(crate) prepare_time: Duration,
    pub(crate) needs_resync: bool,
}

pub(crate) enum PipelineEvent<E> {
    Packet(PreparedItem),
    RangeEnd,
    Eof,
    SourceError(E),
    WorkerFailed,
}

pub(crate) enum SourceEnd<E> {
    RangeEnd,
    Eof,
    Error(E),
}

pub(crate) struct JobBatch {
    pub(crate) items: Vec<((u64, u64), usize, Vec<u8>)>,
    pub(crate) bytes: usize,
}

/// Reserve the source's bound before consuming a packet. Once next_packet
/// returns, the payload is already in memory and the cursor has advanced.
pub(crate) fn read_batch<S: PacketSource>(
    source: &mut S,
    range: Range,
    read_time: &mut Duration,
    source_end: &mut Option<SourceEnd<S::Error>>,
    capacity: usize,
    free_bytes: usize,
) -> JobBatch {
    let mut items = Vec::with_capacity(capacity);
    let mut used = 0;
    for _ in 0..capacity {
        if source.max_packet_bytes().min(MAX_IN_FLIGHT_BYTES) > free_bytes - used {
            break;
        }
        let timer = Instant::now();
        let next = source.next_packet();
        *read_time += timer.elapsed();
        let Packet {
            index,
            raw_frame,
            bytes,
        } = match next {
            Ok(Some(packet)) => packet,
            Ok(None) => {
                *source_end = Some(SourceEnd::Eof);
                break;
            }
            Err(err) => {
                *source_end = Some(SourceEnd::Error(err));
                break;
            }
        };
        if !range.drain_to_eof && raw_frame >= range.raw_end {
            *source_end = Some(SourceEnd::RangeEnd);
            break;
        }
        used += bytes.len();
        items.push(((index, raw_frame), bytes.len(), bytes));
        if used >= free_bytes {
            break;
        }
    }
    JobBatch { items, bytes: used }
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
    ready: VecDeque<(usize, PreparedItem)>,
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
                        for ((index, raw_frame), len, bytes) in batch.items {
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
            && self.in_flight_bytes < MAX_IN_FLIGHT_BYTES
        {
            let batch = read_batch(
                source,
                range,
                read_time,
                &mut self.source_end,
                BATCH_PACKETS,
                MAX_IN_FLIGHT_BYTES - self.in_flight_bytes,
            );
            if batch.items.is_empty() {
                break;
            }
            self.in_flight_bytes += batch.bytes;
            let w = self.submitted_batches % self.workers;
            if self.job_txs[w].send(batch).is_err() {
                return PipelineEvent::WorkerFailed;
            }
            self.submitted_batches += 1;
        }

        if self.ready.is_empty() && self.collected_batches < self.submitted_batches {
            let w = self.collected_batches % self.workers;
            let Ok(batch) = self.res_rxs[w].recv() else {
                return PipelineEvent::WorkerFailed;
            };
            self.collected_batches += 1;
            for (index, raw_frame, payload_bytes, prepare_time, prepared) in batch.items {
                self.ready.push_back((
                    payload_bytes,
                    PreparedItem {
                        index,
                        raw_frame,
                        prepared,
                        worker_id: w,
                        prepare_time,
                        needs_resync: false,
                    },
                ));
            }
        }
        if let Some((bytes, item)) = self.ready.pop_front() {
            self.in_flight_bytes -= bytes;
            return PipelineEvent::Packet(item);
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
    pub(crate) payload_bytes: usize,
    pub(crate) needs_resync: bool,
}

#[derive(Debug)]
pub(crate) enum MediaPipelineError {
    End,
    Source(Error),
    WorkerFailed,
}

struct MediaJobBatch {
    items: Vec<(u64, PacketCursor, Vec<u8>)>,
}

/// Bounded, packet-ordered multi-threaded fast decoding pipeline for
/// [`crate::Playback`] over a stateless [`Media`] cursor.
pub(crate) struct MediaPipeline {
    workers: usize,
    job_txs: Vec<mpsc::SyncSender<MediaJobBatch>>,
    res_rxs: Vec<mpsc::Receiver<Vec<MediaPreparedItem>>>,
    rec_txs: Vec<mpsc::Sender<Vec<f32>>>,
    handles: Vec<JoinHandle<()>>,
    submitted_batches: usize,
    collected_batches: usize,
    // A prepared packet can still own its payload for preroll, tail parsing
    // or error reporting. Keep it charged until it leaves the ready batch.
    free_bytes: usize,
    ready: std::vec::IntoIter<MediaPreparedItem>,
    read_cursor: PacketCursor,
    pending: Option<(PacketRange, PacketCursor)>,
    end_packet: u64,
    source_end: Option<MediaPipelineError>,
}

impl MediaPipeline {
    /// At most one worker per remaining batch. A single batch can be
    /// decoded directly on the calling thread.
    pub(crate) fn workers_for(limit: usize, packets: u64) -> usize {
        workers_for(limit, packets, MEDIA_BATCH_PACKETS)
    }

    /// Start `workers` background threads prefetching packets from
    /// `start_cursor` up to `end_packet` (exclusive). Returns `None` if thread
    /// spawning fails (caller falls back to 1 thread).
    pub(crate) fn start(
        worker_template: FastPacketWorker,
        workers: usize,
        start_cursor: PacketCursor,
        end_packet: u64,
    ) -> Option<Self> {
        debug_assert!(workers >= 2);
        let mut job_txs = Vec::with_capacity(workers);
        let mut res_rxs = Vec::with_capacity(workers);
        let mut rec_txs = Vec::with_capacity(workers);
        let mut handles = Vec::with_capacity(workers);

        for idx in 0..workers {
            let (jtx, jrx) = mpsc::sync_channel::<MediaJobBatch>(2);
            let (rtx, rrx) = mpsc::sync_channel(2);
            let (btx, brx) = mpsc::channel::<Vec<f32>>();
            let mut worker = worker_template.clone();
            let handle = thread::Builder::new()
                .name(format!("apac-play-{idx}"))
                .spawn(move || {
                    while let Ok(batch) = jrx.recv() {
                        let mut out = Vec::with_capacity(batch.items.len());
                        for (index, next_cursor, bytes) in batch.items {
                            let payload_bytes = bytes.len();
                            let buf = brx.try_recv().unwrap_or_default();
                            let prepared = worker.prepare_with_buffer(bytes, buf);
                            out.push(MediaPreparedItem {
                                index,
                                next_cursor,
                                prepared,
                                worker_id: idx,
                                payload_bytes,
                                needs_resync: false,
                            });
                        }
                        if rtx.send(out).is_err() {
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
            free_bytes: MAX_IN_FLIGHT_BYTES,
            ready: Vec::new().into_iter(),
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
    pub(crate) fn next<R: Source>(
        &mut self,
        media: &mut Media<R>,
    ) -> Result<MediaPreparedItem, MediaPipelineError> {
        let max_in_flight_batches = self.workers * 2;
        while self.source_end.is_none()
            && self.submitted_batches - self.collected_batches < max_in_flight_batches
            && self.free_bytes > 0
            && self
                .pending
                .is_none_or(|(range, _)| range.bytes <= self.free_bytes)
        {
            let mut batch_items = Vec::with_capacity(MEDIA_BATCH_PACKETS);
            for _ in 0..MEDIA_BATCH_PACKETS {
                let (range, next_cursor) = if let Some(pending) = self.pending.take() {
                    pending
                } else {
                    if self.read_cursor.packet() >= self.end_packet {
                        self.source_end = Some(MediaPipelineError::End);
                        break;
                    }
                    let mut next = self.read_cursor;
                    match media.next_range(&mut next) {
                        Ok(Some(range)) => (range, next),
                        Ok(None) => {
                            self.source_end = Some(MediaPipelineError::End);
                            break;
                        }
                        Err(err) => {
                            self.source_end = Some(MediaPipelineError::Source(err));
                            break;
                        }
                    }
                };

                if range.bytes > self.free_bytes {
                    self.pending = Some((range, next_cursor));
                    break;
                }

                let mut bytes = Vec::with_capacity(range.bytes);
                if let Err(err) = media.read_payload(range, &mut bytes) {
                    self.source_end = Some(MediaPipelineError::Source(err));
                    break;
                }
                let index = self.read_cursor.packet();
                self.read_cursor = next_cursor;
                self.free_bytes -= range.bytes;
                batch_items.push((index, next_cursor, bytes));
            }
            if batch_items.is_empty() {
                break;
            }
            let w = self.submitted_batches % self.workers;
            self.job_txs[w]
                .send(MediaJobBatch { items: batch_items })
                .map_err(|_| MediaPipelineError::WorkerFailed)?;
            self.submitted_batches += 1;
        }

        if self.ready.len() == 0 && self.collected_batches < self.submitted_batches {
            let w = self.collected_batches % self.workers;
            self.ready = self.res_rxs[w]
                .recv()
                .map_err(|_| MediaPipelineError::WorkerFailed)?
                .into_iter();
            self.collected_batches += 1;
        }
        let item = self.ready.next().ok_or_else(|| {
            self.source_end
                .take()
                .unwrap_or(MediaPipelineError::WorkerFailed)
        })?;
        self.free_bytes += item.payload_bytes;
        Ok(item)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_streams::{LAYOUTS, caf, mp4, streams};
    use apac_core::FastDecoder;
    use std::io::Cursor;

    #[test]
    fn media_pipeline_keeps_ready_payloads_charged_until_taken() {
        let cookie = &streams()[0].cookie;
        // Invalid packets stay in PreparedPacket for ordered error reporting.
        // Scale the budget down so a full-size packet can follow a partial batch.
        let sizes = [1, 1, 13, 16, 2, 2, 2, 2, 16];
        let packets = sizes.map(|n| vec![0xff; n]);
        let budget = 16;
        for file in [
            caf(cookie, &packets).unwrap(),
            mp4(cookie, &packets, LAYOUTS[0]).unwrap(),
        ] {
            let mut media = Media::open(Cursor::new(file)).unwrap();
            let worker = FastDecoder::from_cookie(cookie).unwrap().worker();
            let mut pipeline =
                MediaPipeline::start(worker, 2, media.start(), sizes.len() as u64).unwrap();
            assert_eq!(pipeline.free_bytes, 16 * 1024 * 1024);
            pipeline.free_bytes = budget;
            for taken in 0..sizes.len() {
                let item = pipeline.next(&mut media).unwrap();
                assert_eq!(item.index, taken as u64);
                assert_eq!(item.next_cursor.packet(), item.index + 1);
                let loaded = pipeline.read_cursor.packet() as usize;
                let buffered = sizes[taken..loaded].iter().sum::<usize>();
                assert!(buffered <= budget);
                assert_eq!(pipeline.free_bytes, budget - buffered + sizes[taken]);
                if taken < 3 {
                    assert_eq!(loaded, 3);
                    assert_eq!(media.track().max_packet_bytes, 13);
                }
            }
            assert_eq!(pipeline.free_bytes, budget);
            assert!(matches!(
                pipeline.next(&mut media),
                Err(MediaPipelineError::End)
            ));
        }
    }
}
