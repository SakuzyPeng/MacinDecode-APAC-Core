//! Two-stage, packet-ordered multi-threaded fast HOA decoding pipeline for
//! [`crate::Reader`] and [`crate::Playback`].
//!
//! Stage 1 (parallel workers): decode transport carriers (Huffman, SQ, CAC,
//! TNS, BWE2) independently of cross-packet state.
//! Stage 2 (calling thread, ~5 us/packet): parse compact HOA spatial
//! descriptors, dynamic mapping and DRC tail against a shadow
//! [`FastHoaPlanner`] in packet order, emitting a [`HoaRenderJob`].
//! Stage 3 (same worker pool, parallel): subband-blocked Float32 spatial
//! recovery, source-layout/dynamic mapping, and windowed Radix-4 IMDCT.
//! Final commit (calling thread): overlap-add, interleave, and atomically
//! commit the validated `HoaState`/`DrcState` via
//! [`apac_core::FastDecoder::finish_prepared`].
use crate::{
    Media, PacketCursor, PacketSource, Range, Source,
    fast_pipeline::{
        MAX_IN_FLIGHT_BYTES, MEDIA_BATCH_PACKETS as HOA_BATCH_PACKETS, MediaPipelineError,
        MediaPreparedItem, PipelineEvent, PreparedItem, SourceEnd, read_batch,
    },
    media::PacketRange,
};
use apac_core::{
    FastHoaPlanner, FastPacketWorker, HoaPlanOutcome, HoaRenderJob, PreparedHoaCarriers,
    PreparedPacket,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_LOCAL_CARRIER_POOL: usize = 4;

enum HoaWork<Meta> {
    Carriers {
        seq: u64,
        items: Vec<(Meta, usize, Vec<u8>)>,
    },
    Render {
        seq: u64,
        items: Vec<(Meta, usize, Duration, HoaRenderJob)>,
    },
}

enum HoaDone<Meta> {
    Carriers {
        seq: u64,
        items: Vec<(Meta, usize, Duration, PreparedHoaCarriers)>,
    },
    Render {
        seq: u64,
        worker_id: usize,
        items: Vec<(Meta, usize, Duration, PreparedPacket)>,
    },
}

struct EmittedItem<Meta> {
    meta: Meta,
    payload_bytes: usize,
    prepare_time: Duration,
    prepared: PreparedPacket,
    worker_id: usize,
    needs_resync: bool,
}

struct HoaPipelineCore<Meta: Send + 'static> {
    workers: usize,
    job_txs: Vec<mpsc::Sender<HoaWork<Meta>>>,
    done_rx: mpsc::Receiver<HoaDone<Meta>>,
    rec_txs: Vec<mpsc::Sender<Vec<f32>>>,
    handles: Vec<JoinHandle<()>>,
    planner: FastHoaPlanner,
    turn: usize,
    next_submit_seq: u64,
    next_plan_seq: u64,
    next_render_seq: u64,
    next_emit_seq: u64,
    in_flight_stage1: usize,
    in_flight_stage3: usize,
    free_bytes: usize,
    stage1_ready: BTreeMap<u64, VecDeque<(Meta, usize, Duration, PreparedHoaCarriers)>>,
    stage3_ready: BTreeMap<u64, Vec<EmittedItem<Meta>>>,
    emit_ready: VecDeque<EmittedItem<Meta>>,
    worker_failed: bool,
}

impl<Meta: Send + 'static> HoaPipelineCore<Meta> {
    fn start(
        worker_template: FastPacketWorker,
        planner: FastHoaPlanner,
        workers: usize,
        thread_prefix: &'static str,
    ) -> Option<Box<Self>> {
        debug_assert!(workers >= 2);
        let (done_tx, done_rx) = mpsc::channel::<HoaDone<Meta>>();
        let mut job_txs = Vec::with_capacity(workers);
        let mut rec_txs = Vec::with_capacity(workers);
        let mut handles = Vec::with_capacity(workers);

        for idx in 0..workers {
            let (jtx, jrx) = mpsc::channel::<HoaWork<Meta>>();
            let (btx, brx) = mpsc::channel::<Vec<f32>>();
            let dtx = done_tx.clone();
            let mut worker = worker_template.clone();
            let handle = thread::Builder::new()
                .name(format!("{thread_prefix}-{idx}"))
                .spawn(move || {
                    let mut local_carriers: Vec<Vec<[f32; 1024]>> = Vec::new();
                    while let Ok(work) = jrx.recv() {
                        match work {
                            HoaWork::Carriers { seq, items } => {
                                let mut out = Vec::with_capacity(items.len());
                                for (meta, len, bytes) in items {
                                    let cbuf = local_carriers.pop().unwrap_or_default();
                                    let start = Instant::now();
                                    let prepared = worker.prepare_hoa_carriers(bytes, cbuf);
                                    out.push((meta, len, start.elapsed(), prepared));
                                }
                                if dtx.send(HoaDone::Carriers { seq, items: out }).is_err() {
                                    break;
                                }
                            }
                            HoaWork::Render { seq, items } => {
                                let mut out = Vec::with_capacity(items.len());
                                for (meta, len, stage1_time, job) in items {
                                    let wbuf = brx.try_recv().unwrap_or_default();
                                    let start = Instant::now();
                                    let (prepared, rec_carriers) = worker.render_hoa(job, wbuf);
                                    if !rec_carriers.is_empty()
                                        && local_carriers.len() < MAX_LOCAL_CARRIER_POOL
                                    {
                                        local_carriers.push(rec_carriers);
                                    }
                                    out.push((meta, len, stage1_time + start.elapsed(), prepared));
                                }
                                if dtx
                                    .send(HoaDone::Render {
                                        seq,
                                        worker_id: idx,
                                        items: out,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                });
            match handle {
                Ok(h) => {
                    job_txs.push(jtx);
                    rec_txs.push(btx);
                    handles.push(h);
                }
                Err(_) => {
                    drop(job_txs);
                    drop(done_tx);
                    for h in handles {
                        let _ = h.join();
                    }
                    return None;
                }
            }
        }
        drop(done_tx);

        Some(Box::new(Self {
            workers,
            job_txs,
            done_rx,
            rec_txs,
            handles,
            planner,
            turn: 0,
            next_submit_seq: 0,
            next_plan_seq: 0,
            next_render_seq: 0,
            next_emit_seq: 0,
            in_flight_stage1: 0,
            in_flight_stage3: 0,
            free_bytes: MAX_IN_FLIGHT_BYTES,
            stage1_ready: BTreeMap::new(),
            stage3_ready: BTreeMap::new(),
            emit_ready: VecDeque::new(),
            worker_failed: false,
        }))
    }

    fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        if !buf.is_empty()
            && let Some(tx) = self.rec_txs.get(worker_id)
        {
            let _ = tx.send(buf);
        }
    }

    fn resync(&mut self, planner: FastHoaPlanner) {
        self.planner = planner;
        self.advance_planning();
    }

    fn in_flight_batches(&self) -> usize {
        self.in_flight_stage1
            + self.in_flight_stage3
            + self.stage1_ready.len()
            + self.stage3_ready.len()
    }

    fn can_submit_more(&self) -> bool {
        !self.planner.needs_resync()
            && !self.worker_failed
            && self.in_flight_batches() < self.workers * 2
            && self.free_bytes > 0
    }

    fn submit_carriers(&mut self, items: Vec<(Meta, usize, Vec<u8>)>, batch_bytes: usize) -> bool {
        if batch_bytes > self.free_bytes {
            return false;
        }
        let seq = self.next_submit_seq;
        self.next_submit_seq += 1;
        let w = self.turn % self.workers;
        self.turn = self.turn.wrapping_add(1);
        if self.job_txs[w]
            .send(HoaWork::Carriers { seq, items })
            .is_err()
        {
            self.worker_failed = true;
            return false;
        }
        self.in_flight_stage1 += 1;
        self.free_bytes -= batch_bytes;
        true
    }

    fn record_done(&mut self, done: HoaDone<Meta>) {
        match done {
            HoaDone::Carriers { seq, items } => {
                self.in_flight_stage1 = self.in_flight_stage1.saturating_sub(1);
                self.stage1_ready.insert(seq, items.into());
            }
            HoaDone::Render {
                seq,
                worker_id,
                items,
            } => {
                self.in_flight_stage3 = self.in_flight_stage3.saturating_sub(1);
                let emitted = items
                    .into_iter()
                    .map(
                        |(meta, payload_bytes, prepare_time, prepared)| EmittedItem {
                            meta,
                            payload_bytes,
                            prepare_time,
                            prepared,
                            worker_id,
                            needs_resync: false,
                        },
                    )
                    .collect();
                self.stage3_ready.insert(seq, emitted);
            }
        }
    }

    fn drain_done(&mut self) {
        while let Ok(done) = self.done_rx.try_recv() {
            self.record_done(done);
        }
    }

    fn advance_planning(&mut self) {
        // Keep subsequent carriers until the caller has committed the
        // sequential packet and supplied its new HOA and DRC history.
        while !self.planner.needs_resync() && !self.worker_failed {
            let Some(mut batch) = self.stage1_ready.remove(&self.next_plan_seq) else {
                break;
            };
            let mut render_items = Vec::with_capacity(batch.len());
            let mut sequential: Option<EmittedItem<Meta>> = None;
            while let Some((meta, payload_bytes, stage1_time, carriers)) = batch.pop_front() {
                match self.planner.plan(carriers) {
                    Ok(HoaPlanOutcome::Render(job)) => {
                        render_items.push((meta, payload_bytes, stage1_time, job));
                    }
                    Ok(HoaPlanOutcome::Sequential(prepared)) => {
                        sequential = Some(EmittedItem {
                            meta,
                            payload_bytes,
                            prepare_time: stage1_time,
                            prepared,
                            worker_id: usize::MAX,
                            needs_resync: true,
                        });
                        break;
                    }
                    Err(_) => {
                        self.worker_failed = true;
                        return;
                    }
                }
            }
            if !render_items.is_empty() {
                let rseq = self.next_render_seq;
                self.next_render_seq += 1;
                let w = self.turn % self.workers;
                self.turn = self.turn.wrapping_add(1);
                if self.job_txs[w]
                    .send(HoaWork::Render {
                        seq: rseq,
                        items: render_items,
                    })
                    .is_err()
                {
                    self.worker_failed = true;
                    return;
                }
                self.in_flight_stage3 += 1;
            }
            if let Some(seq_item) = sequential {
                let rseq = self.next_render_seq;
                self.next_render_seq += 1;
                self.stage3_ready.insert(rseq, vec![seq_item]);
                if !batch.is_empty() {
                    // Keep remaining items in this batch for after `resync`.
                    self.stage1_ready.insert(self.next_plan_seq, batch);
                } else {
                    self.next_plan_seq += 1;
                }
                break;
            } else {
                self.next_plan_seq += 1;
            }
        }
    }

    fn pull_ready_emit(&mut self) -> Option<EmittedItem<Meta>> {
        if self.emit_ready.is_empty()
            && let Some(batch) = self.stage3_ready.remove(&self.next_emit_seq)
        {
            self.next_emit_seq += 1;
            self.emit_ready.extend(batch);
        }
        let item = self.emit_ready.pop_front()?;
        self.free_bytes += item.payload_bytes;
        Some(item)
    }

    fn has_pending_work(&self) -> bool {
        !self.emit_ready.is_empty()
            || !self.stage3_ready.is_empty()
            || self.in_flight_stage3 > 0
            || (!self.planner.needs_resync()
                && (!self.stage1_ready.is_empty() || self.in_flight_stage1 > 0))
    }

    fn step_receive(&mut self) -> Option<EmittedItem<Meta>> {
        loop {
            self.drain_done();
            self.advance_planning();
            if self.worker_failed {
                return None;
            }
            if let Some(item) = self.pull_ready_emit() {
                return Some(item);
            }
            if !self.has_pending_work() {
                return None;
            }
            let Ok(done) = self.done_rx.recv() else {
                self.worker_failed = true;
                return None;
            };
            self.record_done(done);
        }
    }
}

impl<Meta: Send + 'static> Drop for HoaPipelineCore<Meta> {
    fn drop(&mut self) {
        self.job_txs.clear();
        self.rec_txs.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Two-stage parallel HOA pipeline for [`crate::Reader`].
pub(crate) struct HoaFastPipeline<E> {
    core: Box<HoaPipelineCore<(u64, u64)>>,
    source_end: Option<SourceEnd<E>>,
}

impl<E> HoaFastPipeline<E> {
    pub(crate) fn start(
        worker_template: FastPacketWorker,
        planner: FastHoaPlanner,
        workers: usize,
    ) -> Option<Self> {
        let core = HoaPipelineCore::start(worker_template, planner, workers, "apac-hoa")?;
        Some(Self {
            core,
            source_end: None,
        })
    }

    pub(crate) fn into_source_error(mut self) -> Option<E> {
        match self.source_end.take() {
            Some(SourceEnd::Error(error)) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        self.core.recycle(worker_id, buf);
    }

    pub(crate) fn resync(&mut self, planner: FastHoaPlanner) {
        self.core.resync(planner);
    }

    pub(crate) fn next<S: PacketSource<Error = E>>(
        &mut self,
        source: &mut S,
        range: Range,
        read_time: &mut Duration,
    ) -> PipelineEvent<E> {
        self.core.drain_done();
        self.core.advance_planning();

        while self.source_end.is_none() && self.core.can_submit_more() {
            let batch = read_batch(
                source,
                range,
                read_time,
                &mut self.source_end,
                HOA_BATCH_PACKETS,
                self.core.free_bytes,
            );
            if batch.items.is_empty() {
                break;
            }
            if !self.core.submit_carriers(batch.items, batch.bytes) {
                return PipelineEvent::WorkerFailed;
            }
            self.core.drain_done();
            self.core.advance_planning();
        }

        if let Some(item) = self.core.step_receive() {
            let (index, raw_frame) = item.meta;
            return PipelineEvent::Packet(PreparedItem {
                index,
                raw_frame,
                prepared: item.prepared,
                worker_id: item.worker_id,
                prepare_time: item.prepare_time,
                needs_resync: item.needs_resync,
            });
        }
        if self.core.worker_failed {
            return PipelineEvent::WorkerFailed;
        }
        match self.source_end.take() {
            Some(SourceEnd::RangeEnd) => PipelineEvent::RangeEnd,
            Some(SourceEnd::Eof) => PipelineEvent::Eof,
            Some(SourceEnd::Error(err)) => PipelineEvent::SourceError(err),
            None => PipelineEvent::WorkerFailed,
        }
    }
}

/// Two-stage parallel HOA pipeline for [`crate::Playback`] over stateless
/// [`Media`] cursors.
pub(crate) struct HoaMediaPipeline {
    core: Box<HoaPipelineCore<(u64, PacketCursor)>>,
    read_cursor: PacketCursor,
    pending: Option<(PacketRange, PacketCursor)>,
    end_packet: u64,
    source_end: Option<MediaPipelineError>,
}

impl HoaMediaPipeline {
    pub(crate) fn start(
        worker_template: FastPacketWorker,
        planner: FastHoaPlanner,
        workers: usize,
        start_cursor: PacketCursor,
        end_packet: u64,
    ) -> Option<Self> {
        let core = HoaPipelineCore::start(worker_template, planner, workers, "apac-play-hoa")?;
        Some(Self {
            core,
            read_cursor: start_cursor,
            pending: None,
            end_packet,
            source_end: None,
        })
    }

    pub(crate) fn recycle(&self, worker_id: usize, buf: Vec<f32>) {
        self.core.recycle(worker_id, buf);
    }

    pub(crate) fn resync(&mut self, planner: FastHoaPlanner) {
        self.core.resync(planner);
    }

    pub(crate) fn next<R: Source>(
        &mut self,
        media: &mut Media<R>,
    ) -> Result<MediaPreparedItem, MediaPipelineError> {
        self.core.drain_done();
        self.core.advance_planning();

        while self.source_end.is_none()
            && self.core.can_submit_more()
            && self
                .pending
                .is_none_or(|(range, _)| range.bytes <= self.core.free_bytes)
        {
            let mut batch_items = Vec::with_capacity(HOA_BATCH_PACKETS);
            let mut batch_bytes = 0usize;
            for _ in 0..HOA_BATCH_PACKETS {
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

                if batch_bytes + range.bytes > self.core.free_bytes {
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
                let len = bytes.len();
                batch_bytes += len;
                batch_items.push(((index, next_cursor), len, bytes));
            }
            if batch_items.is_empty() {
                break;
            }
            if !self.core.submit_carriers(batch_items, batch_bytes) {
                return Err(MediaPipelineError::WorkerFailed);
            }
            self.core.drain_done();
            self.core.advance_planning();
        }

        if let Some(item) = self.core.step_receive() {
            let (index, next_cursor) = item.meta;
            return Ok(MediaPreparedItem {
                index,
                next_cursor,
                prepared: item.prepared,
                worker_id: item.worker_id,
                payload_bytes: item.payload_bytes,
                needs_resync: item.needs_resync,
            });
        }
        if self.core.worker_failed {
            return Err(MediaPipelineError::WorkerFailed);
        }
        Err(self
            .source_end
            .take()
            .unwrap_or(MediaPipelineError::WorkerFailed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CafReader, Mp4Reader,
        test_streams::{LAYOUTS, caf, hex, mp4},
    };
    use apac_core::FastDecoder;
    use std::io::Cursor;

    fn check_budget<S: PacketSource>(mut source: S, packets: &[Vec<u8>])
    where
        S::Error: std::fmt::Debug,
    {
        let mut decoder = FastDecoder::new(source.config()).unwrap();
        let mut reference = decoder.clone();
        let mut pcm = vec![0.; 1024 * decoder.info().channel_count as usize];
        let mut expected = pcm.clone();
        let mut read_time = Duration::ZERO;
        let range = source.range(None, u64::MAX).unwrap();
        let largest = packets.iter().map(Vec::len).max().unwrap();
        assert_eq!(source.max_packet_bytes(), largest);
        for budget in [largest, largest + packets[0].len(), largest * 4] {
            let mut pipeline =
                HoaFastPipeline::start(decoder.worker(), decoder.hoa_planner().unwrap(), 2)
                    .unwrap();
            pipeline.core.free_bytes = budget;
            for (taken, bytes) in packets.iter().enumerate() {
                let PipelineEvent::Packet(item) = pipeline.next(&mut source, range, &mut read_time)
                else {
                    panic!("missing packet {taken}");
                };
                assert_eq!(item.index, taken as u64);
                let loaded = source.consumed_packets() as usize;
                let buffered = packets[taken..loaded].iter().map(Vec::len).sum::<usize>();
                assert!(buffered <= budget);
                assert_eq!(pipeline.core.free_bytes, budget - buffered + bytes.len());
                let (_, recycled) = decoder.finish_prepared(item.prepared, &mut pcm).unwrap();
                pipeline.recycle(item.worker_id, recycled);
                if item.needs_resync {
                    pipeline.resync(decoder.hoa_planner().unwrap());
                }
                reference.decode(bytes, &mut expected).unwrap();
                assert!(
                    pcm.iter()
                        .zip(&expected)
                        .all(|(a, b)| a.to_bits() == b.to_bits())
                );
                assert_eq!(
                    decoder.scanner().metadata_state().hoa,
                    reference.scanner().metadata_state().hoa
                );
            }
            assert!(matches!(
                pipeline.next(&mut source, range, &mut read_time),
                PipelineEvent::Eof
            ));
            assert_eq!(pipeline.core.free_bytes, budget);
            source.rewind().unwrap();
            decoder.reset();
            reference.reset();
        }
    }

    #[test]
    fn reader_reserves_before_reading_and_resumes_after_preroll_in_a_partial_batch() {
        let data: serde_json::Value =
            serde_json::from_str(include_str!("../../../data/hoa-additive-state-v1.json")).unwrap();
        let row = &data["fixtures"][0];
        let cookie = hex(&row["cookie"]);
        let packets = [
            "first",
            "embedded_good",
            "next",
            "embedded_good",
            "embedded_good",
            "next",
            "first",
            "next",
            "next",
        ]
        .map(|name| hex(&row[name]));
        let caf = caf(&cookie, &packets).unwrap();
        let mp4 = mp4(&cookie, &packets, LAYOUTS[0]).unwrap();
        check_budget(CafReader::new(Cursor::new(caf)).unwrap(), &packets);
        check_budget(Mp4Reader::new(Cursor::new(mp4)).unwrap(), &packets);
    }
}
