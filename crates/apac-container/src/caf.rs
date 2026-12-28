//! Restricted CAF v1 input, independent of AudioToolbox.
//! Wire reference: Apple Core Audio Format Specification, archived CAF_spec v1,
//! Audio Description, Audio Data and Packet Table chunks; public CAFFile.h.
//! No packet index or unknown chunk payload is retained in memory.
use crate::{Error, OpenMode, Packet, PacketTable, Result, Source, Track, read_at};
use apac_core::{
    MAX_PACKET_BUFFER,
    config::{self, MAX_COOKIE_BYTES},
    inspect::DecodedFrameContext,
    model::ChannelLayout,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::SystemTime};

fn invalid(tag: &[u8; 4], offset: u64, message: impl Into<String>) -> Error {
    Error::at("CAF input", tag, offset, message)
}
fn read<R: Source>(file: &mut R, tag: &[u8; 4], offset: u64, out: &mut [u8]) -> Result<()> {
    read_at(file, "CAF input", tag, offset, out)
}
fn digest_range<R: Source>(
    file: &mut R,
    tag: &[u8; 4],
    start: u64,
    bytes: u64,
    hash: &mut Sha256,
) -> Result<()> {
    let mut buffer = [0u8; 65536];
    let mut offset = start;
    while offset - start < bytes {
        let n = (bytes - (offset - start)).min(buffer.len() as u64) as usize;
        read(file, tag, offset, &mut buffer[..n])?;
        hash.update(&buffer[..n]);
        offset += n as u64;
    }
    Ok(())
}
/// A retained chunk's payload range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// Payload offset from the start of the file.
    pub offset: u64,
    /// Payload length.
    pub bytes: u64,
}
impl Chunk {
    fn end(self) -> u64 {
        self.offset + self.bytes
    }
}
struct Structure {
    chunks: BTreeMap<[u8; 4], Chunk>,
    bytes: u64,
    modified: Option<SystemTime>,
    hash: String,
    skipped: u64,
}
fn scan<R: Source>(file: &mut R, mode: OpenMode) -> Result<Structure> {
    let bytes = file.length()?;
    let modified = file.revision()?;
    let mut header = [0u8; 8];
    read(file, b"caff", 0, &mut header)?;
    if header != *b"caff\0\x01\0\0" {
        return Err(invalid(b"caff", 0, "requires CAF v1 with zero flags"));
    }
    let mut hash = (mode == OpenMode::Verified).then(Sha256::new);
    if let Some(hash) = &mut hash {
        hash.update(header);
    }
    let mut chunks = BTreeMap::new();
    let mut cursor = 8;
    let mut skipped = 0;
    while cursor < bytes {
        let mut raw = [0u8; 12];
        read(file, b"caff", cursor, &mut raw)?;
        let tag: [u8; 4] = raw[..4].try_into().unwrap();
        if cursor == 8 && tag != *b"desc" {
            return Err(invalid(&tag, cursor, "desc must be the first chunk"));
        }
        let signed = i64::from_be_bytes(raw[4..].try_into().unwrap());
        let offset = cursor
            .checked_add(12)
            .ok_or_else(|| invalid(&tag, cursor, "chunk offset overflow"))?;
        let size = if signed == -1 && tag == *b"data" {
            bytes.saturating_sub(offset)
        } else {
            u64::try_from(signed)
                .map_err(|_| invalid(&tag, cursor + 4, "only terminal data permits size -1"))?
        };
        let end = offset
            .checked_add(size)
            .filter(|&n| n <= bytes)
            .ok_or_else(|| invalid(&tag, cursor + 4, "chunk extends beyond file or overflows"))?;
        if let Some(hash) = &mut hash {
            hash.update(raw);
        }
        if matches!(&tag, b"desc" | b"kuki" | b"pakt" | b"data" | b"chan") {
            if chunks
                .insert(
                    tag,
                    Chunk {
                        offset,
                        bytes: size,
                    },
                )
                .is_some()
            {
                return Err(invalid(&tag, cursor, "duplicate singleton chunk"));
            }
            let valid = match &tag {
                b"desc" => size == 32,
                b"chan" => (12..=12 + 255 * 20).contains(&size) && (size - 12) % 20 == 0,
                b"kuki" => size > 0 && size <= MAX_COOKIE_BYTES as u64,
                b"pakt" => size >= 24,
                _ => size >= 4,
            };
            if !valid {
                return Err(invalid(
                    &tag,
                    cursor + 4,
                    "invalid or unsupported chunk size",
                ));
            }
            if let Some(hash) = &mut hash {
                digest_range(
                    file,
                    &tag,
                    offset,
                    if tag == *b"data" { 4 } else { size },
                    hash,
                )?;
            }
        } else {
            skipped += 1;
        }
        cursor = end;
    }
    for tag in [*b"desc", *b"kuki", *b"pakt", *b"data"] {
        if !chunks.contains_key(&tag) {
            return Err(invalid(&tag, bytes, "missing required chunk"));
        }
    }
    Ok(Structure {
        chunks,
        bytes,
        modified,
        hash: hash
            .map(|h| format!("{:x}", h.finalize()))
            .unwrap_or_default(),
        skipped,
    })
}

/// The structure, digests and verification state a CAF input report shows.
#[derive(Debug, Clone)]
pub struct CafSummary {
    /// The retained chunks by type.
    pub chunks: BTreeMap<[u8; 4], Chunk>,
    /// File length in bytes.
    pub file_bytes: u64,
    /// Ignorable chunks (`free` and unknown types) that were skipped.
    pub skipped_chunks: u64,
    /// Digest of the header, chunk headers and retained chunk payloads.
    pub metadata_sha256: String,
    /// `"chan"`, `"cookie"`, or `"explicit_cookie_layout"` for an opt-in correction.
    pub layout_source: &'static str,
    /// Audit of an explicitly requested container-layout correction.
    pub layout_override: Option<CafLayoutOverride>,
    /// The data chunk's edit count.
    pub edit_count: u32,
    /// Digest of the current pass's audio bytes.
    pub audio_sha256: String,
    /// Digest of the current pass's packet identities (index, data offset,
    /// size, duration and payload digest).
    pub packets_sha256: String,
    /// Whether the current pass reached the end and matched the first one.
    pub verified: bool,
}

/// Original CAF `chan` metadata retained for an explicit correction report.
#[derive(Debug, Clone)]
pub struct CafDeclaredLayout {
    /// Original Core Audio layout tag.
    pub tag: u32,
    /// Original channel bitmap.
    pub bitmap: u32,
    /// Original number of channel descriptions.
    pub description_count: u32,
    /// SHA-256 of the entire original `chan` payload, including descriptions.
    pub sha256: String,
}

/// The requested layout must equal the independently qualified cookie layout.
#[derive(Debug, Clone)]
pub struct CafLayoutOverride {
    /// Explicit layout supplied by the caller, checked against the APAC cookie.
    pub requested: ChannelLayout,
    /// Original container metadata, or `None` when `chan` was absent.
    pub original: Option<CafDeclaredLayout>,
    /// Whether an existing `chan` already agreed with the cookie; `None` if absent.
    pub original_matched_cookie: Option<bool>,
}

/// What opening validates: the structure, the stream description and the
/// fields an input report shows. Playback reads no audio or packet entries.
pub(crate) struct Header {
    structure: Structure,
    pub(crate) track: Track,
    layout_source: &'static str,
    layout_override: Option<CafLayoutOverride>,
    edit_count: u32,
}
impl Header {
    /// The packet table and audio data chunks.
    pub(crate) fn packets(&self) -> (Chunk, Chunk) {
        (
            self.structure.chunks[b"pakt"],
            self.structure.chunks[b"data"],
        )
    }
}
/// Validate the structure, description, cookie, channel layout and packet
/// table header.
pub(crate) fn header<R: Source>(file: &mut R, mode: OpenMode) -> Result<Header> {
    header_with_layout(file, mode, None)
}

fn header_with_layout<R: Source>(
    file: &mut R,
    mode: OpenMode,
    requested: Option<&ChannelLayout>,
) -> Result<Header> {
    let structure = scan(file, mode)?;
    let chunks = &structure.chunks;
    let desc = chunks[b"desc"];
    let mut raw = [0; 32];
    read(file, b"desc", desc.offset, &mut raw)?;
    let rate = f64::from_be_bytes(raw[..8].try_into().unwrap());
    let ints: Vec<u32> = raw[8..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_be_bytes(*b))
        .collect();
    let channels = ints[4];
    let layout = ChannelLayout::discrete(channels);
    let hoa_count = (1..=255).contains(&channels);
    if layout.is_none() && !hoa_count {
        return Err(invalid(
            b"desc",
            desc.offset + 24,
            "requires a supported discrete layout or a qualified HOA stream count up to 255",
        ));
    }
    let expected = [u32::from_be_bytes(*b"apac"), 0, 0, 1024, channels, 0];
    if !rate.is_finite() || rate.fract() != 0. || !config::is_supported_sample_rate(rate as u64) {
        return Err(invalid(
            b"desc",
            desc.offset,
            format!("unsupported sample rate {rate}"),
        ));
    }
    for (i, (&v, &want)) in ints.iter().zip(&expected).enumerate() {
        if v != want {
            return Err(invalid(
                b"desc",
                desc.offset + 8 + 4 * i as u64,
                format!("unsupported description field {i}: {v}, expected {want}"),
            ));
        }
    }
    let kuki = chunks[b"kuki"];
    let mut cookie = vec![0; kuki.bytes as usize];
    read(file, b"kuki", kuki.offset, &mut cookie)?;
    let parsed = config::Config::parse(&cookie).map_err(|e| {
        let mut e: Error = e.into();
        e.position = Some(crate::Position {
            byte_offset: kuki.offset + e.bit_offset.unwrap_or(0) as u64 / 8,
            chunk_type: "kuki".into(),
        });
        e
    })?;
    let output_layout = if parsed.has_hoa_component() {
        let context = DecodedFrameContext::from_config(&parsed)?;
        if let Some(reason) = context.rejection() {
            return Err(Error::new(
                "SQ decoder",
                format!("unsupported configuration: {reason}"),
            ));
        }
        context
            .channel_layout()
            .expect("qualified stream layout")
            .clone()
    } else {
        // The cookie's declared family picks among the layouts of one channel
        // count (Atmos 5.1.2 194 or 7.1 128 for 8, MPEG_5_1_D 124 or
        // MPEG_5_1_A 121 for 6); the count's default otherwise.
        parsed
            .component_layout_tag(0)
            .and_then(|tag| u32::try_from(tag >> 16).ok())
            .and_then(|family| ChannelLayout::discrete_tagged(family, channels))
            .or(layout)
            .ok_or_else(|| {
                invalid(
                    b"kuki",
                    kuki.offset,
                    "this channel count requires a qualified HOA ASC",
                )
            })?
    };
    let layout_tag = output_layout.tag;
    for (key, value, want) in [
        ("sample_rate_hz", parsed.sample_rate_hz(), rate as u64),
        ("channels", parsed.channels(), u64::from(channels)),
        ("frame_samples", parsed.frame_samples(), 1024),
    ] {
        if value != Some(want) {
            return Err(invalid(
                b"kuki",
                kuki.offset,
                format!("cookie {key} must equal {want}"),
            ));
        }
    }
    if parsed.is_single_component() && parsed.component_layout_tag(0) != Some(u64::from(layout_tag))
    {
        return Err(invalid(
            b"kuki",
            kuki.offset,
            "cookie layout tag disagrees with output",
        ));
    }
    if let Some(requested) = requested
        && !requested.equivalent(&output_layout)
    {
        return Err(invalid(
            b"kuki",
            kuki.offset,
            format!(
                "requested input layout {:#010x} disagrees with APAC cookie layout {:#010x}; container correction cannot change the decoder layout",
                requested.tag, output_layout.tag
            ),
        ));
    }
    let mut layout_override = requested.map(|layout| CafLayoutOverride {
        requested: layout.clone(),
        original: None,
        original_matched_cookie: None,
    });
    let layout_source = if let Some(chan) = chunks.get(b"chan") {
        let mut expected = Vec::with_capacity(12 + 20 * output_layout.descriptions.len());
        expected.extend_from_slice(&layout_tag.to_be_bytes());
        expected.extend_from_slice(&output_layout.bitmap.to_be_bytes());
        expected.extend_from_slice(&(output_layout.descriptions.len() as u32).to_be_bytes());
        for description in &output_layout.descriptions {
            expected.extend_from_slice(&description.label.to_be_bytes());
            expected.extend_from_slice(&description.flags.to_be_bytes());
            for coordinate in description.coordinates {
                expected.extend_from_slice(&coordinate.to_be_bytes());
            }
        }
        if requested.is_none() && chan.bytes != expected.len() as u64 {
            return Err(invalid(
                b"chan",
                chan.offset,
                "channel layout size disagrees with cookie",
            ));
        }
        // scan() already bounded this payload to 12 + 255 * 20 bytes.
        let mut raw = vec![0; chan.bytes as usize];
        read(file, b"chan", chan.offset, &mut raw)?;
        if let Some(audit) = &mut layout_override {
            let description_count = u32::from_be_bytes(raw[8..12].try_into().unwrap());
            if 12 + u64::from(description_count) * 20 != chan.bytes {
                return Err(invalid(
                    b"chan",
                    chan.offset + 8,
                    "layout correction cannot repair a malformed channel-description count",
                ));
            }
            audit.original = Some(CafDeclaredLayout {
                tag: u32::from_be_bytes(raw[..4].try_into().unwrap()),
                bitmap: u32::from_be_bytes(raw[4..8].try_into().unwrap()),
                description_count,
                sha256: format!("{:x}", Sha256::digest(&raw)),
            });
            audit.original_matched_cookie = Some(raw == expected);
        } else if raw != expected {
            return Err(invalid(
                b"chan",
                chan.offset,
                "channel layout tag, bitmap or descriptions disagree with cookie",
            ));
        }
        if requested.is_some() {
            "explicit_cookie_layout"
        } else {
            "chan"
        }
    } else {
        if requested.is_some() {
            "explicit_cookie_layout"
        } else {
            "cookie"
        }
    };
    let pakt = chunks[b"pakt"];
    let mut raw = [0; 24];
    read(file, b"pakt", pakt.offset, &mut raw)?;
    let count = i64::from_be_bytes(raw[..8].try_into().unwrap());
    let table = PacketTable {
        valid_frames: i64::from_be_bytes(raw[8..16].try_into().unwrap()),
        priming_frames: i32::from_be_bytes(raw[16..20].try_into().unwrap()),
        remainder_frames: i32::from_be_bytes(raw[20..].try_into().unwrap()),
    };
    if count < 0 || table.valid_frames < 0 || table.priming_frames < 0 || table.remainder_frames < 0
    {
        return Err(invalid(
            b"pakt",
            pakt.offset,
            "negative packet/frame counts",
        ));
    }
    let count = count as u64;
    let total = (table.valid_frames as u64)
        .checked_add(table.priming_frames as u64)
        .and_then(|v| v.checked_add(table.remainder_frames as u64));
    if count.checked_mul(1024).is_none()
        || count.checked_mul(1024) != total
        || count > pakt.bytes - 24
    {
        return Err(invalid(
            b"pakt",
            pakt.offset,
            "packet count, table capacity and frame totals disagree",
        ));
    }
    let data = chunks[b"data"];
    let mut raw = [0; 4];
    read(file, b"data", data.offset, &mut raw)?;
    let track = Track {
        sample_rate: rate,
        channels,
        layout: output_layout,
        packet_count: count,
        table,
        file_bytes: structure.bytes,
        revision: structure.modified,
        cookie,
        config: parsed,
        max_packet_bytes: 0,
    };
    Ok(Header {
        structure,
        track,
        layout_source,
        layout_override,
        edit_count: u32::from_be_bytes(raw),
    })
}

/// Where the next packet's length (in `pakt`) and payload (in `data`) are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cursor {
    /// Index of the next packet.
    pub(crate) next: u64,
    index_offset: u64,
    data_offset: u64,
}
impl Cursor {
    /// The first packet.
    pub(crate) fn start(pakt: Chunk, data: Chunk) -> Self {
        Self {
            next: 0,
            index_offset: pakt.offset + 24,
            data_offset: data.offset + 4,
        }
    }
    /// The next packet's offset and length, moving past it; `None` once all
    /// `count` packets were returned and the table and audio data are
    /// consumed exactly. On error the cursor may have moved.
    pub(crate) fn next<R: Source>(
        &mut self,
        file: &mut R,
        pakt: Chunk,
        data: Chunk,
        count: u64,
    ) -> Result<Option<(u64, u64)>> {
        if self.next == count {
            if self.index_offset != pakt.end() {
                return Err(invalid(
                    b"pakt",
                    self.index_offset,
                    "packet table has trailing entries or bytes",
                ));
            }
            if self.data_offset != data.end() {
                return Err(invalid(
                    b"data",
                    self.data_offset,
                    "packet sizes do not exactly cover audio data",
                ));
            }
            return Ok(None);
        }
        let first = self.index_offset;
        let mut size = 0u64;
        for i in 0..10 {
            if self.index_offset >= pakt.end() {
                return Err(invalid(
                    b"pakt",
                    self.index_offset,
                    "truncated packet length",
                ));
            }
            let mut byte = [0];
            read(file, b"pakt", self.index_offset, &mut byte)?;
            self.index_offset += 1;
            size = size
                .checked_mul(128)
                .and_then(|v| v.checked_add(u64::from(byte[0] & 127)))
                .ok_or_else(|| invalid(b"pakt", first, "packet length overflow"))?;
            if byte[0] & 128 == 0 {
                break;
            }
            if i == 9 {
                return Err(invalid(b"pakt", first, "packet length exceeds 10 bytes"));
            }
        }
        if size == 0 || size > MAX_PACKET_BUFFER as u64 {
            return Err(invalid(b"pakt", first, "packet length outside 1..16 MiB"));
        }
        let offset = self.data_offset;
        self.data_offset = offset
            .checked_add(size)
            .filter(|&v| v <= data.end())
            .ok_or_else(|| invalid(b"data", offset, "packet exceeds audio data"))?;
        self.next += 1;
        Ok(Some((offset, size)))
    }
}

/// Sequential, two-pass-verified CAF v1 packet reader.
pub struct CafReader<R> {
    file: R,
    structure: Structure,
    track: Track,
    layout_source: &'static str,
    layout_override: Option<CafLayoutOverride>,
    edit_count: u32,
    cursor: Cursor,
    data_hash: Sha256,
    packet_hash: Sha256,
    expected: Option<(String, String)>,
    verified: bool,
}
impl<R: Source> CafReader<R> {
    /// Validate the file and read it once to record its digests; the reader
    /// is then positioned at packet zero.
    pub fn new(file: R) -> Result<Self> {
        Self::open(file, None)
    }
    /// Correct a conflicting or missing `chan` declaration without changing
    /// codec configuration. `layout` must equal the qualified APAC cookie layout.
    /// All original metadata bytes remain covered by the input integrity checks.
    pub fn new_with_layout(file: R, layout: &ChannelLayout) -> Result<Self> {
        Self::open(file, Some(layout))
    }
    fn open(mut file: R, layout: Option<&ChannelLayout>) -> Result<Self> {
        let header = header_with_layout(&mut file, OpenMode::Verified, layout)?;
        let (pakt, data) = header.packets();
        let mut reader = Self {
            file,
            structure: header.structure,
            track: header.track,
            layout_source: header.layout_source,
            layout_override: header.layout_override,
            edit_count: header.edit_count,
            cursor: Cursor::start(pakt, data),
            data_hash: Sha256::new(),
            packet_hash: Sha256::new(),
            expected: None,
            verified: false,
        };
        while reader.next_packet()?.is_some() {}
        reader.expected = Some(reader.hashes());
        reader.rewind();
        Ok(reader)
    }
    /// Return to packet zero; the next pass is verified again at its end.
    pub fn rewind(&mut self) {
        let (pakt, data) = self.packets();
        self.cursor = Cursor::start(pakt, data);
        self.data_hash = Sha256::new();
        self.packet_hash = Sha256::new();
        self.verified = false;
    }
    fn packets(&self) -> (Chunk, Chunk) {
        (
            self.structure.chunks[b"pakt"],
            self.structure.chunks[b"data"],
        )
    }
    fn hashes(&self) -> (String, String) {
        (
            format!("{:x}", self.data_hash.clone().finalize()),
            format!("{:x}", self.packet_hash.clone().finalize()),
        )
    }
    /// The validated stream description.
    pub fn track(&self) -> &Track {
        &self.track
    }
    /// Packets read in the current pass.
    pub fn consumed_packets(&self) -> u64 {
        self.cursor.next
    }
    /// The structure, digests and verification state for reports.
    pub fn summary(&self) -> CafSummary {
        let (audio_sha256, packets_sha256) = self.hashes();
        CafSummary {
            chunks: self.structure.chunks.clone(),
            file_bytes: self.structure.bytes,
            skipped_chunks: self.structure.skipped,
            metadata_sha256: self.structure.hash.clone(),
            layout_source: self.layout_source,
            layout_override: self.layout_override.clone(),
            edit_count: self.edit_count,
            audio_sha256,
            packets_sha256,
            verified: self.verified,
        }
    }
    /// The next packet of the current pass; at the end, the pass is checked
    /// against the first one and the file structure is rescanned.
    pub fn next_packet(&mut self) -> Result<Option<Packet>> {
        let next = self.cursor.next;
        let index = (next < self.track.packet_count).then_some(next);
        self.read_packet().map_err(|mut e| {
            e.packet_index = index;
            e
        })
    }
    fn read_packet(&mut self) -> Result<Option<Packet>> {
        let (pakt, data) = self.packets();
        let mut cursor = self.cursor;
        let Some((offset, size)) =
            cursor.next(&mut self.file, pakt, data, self.track.packet_count)?
        else {
            if !self.verified {
                if self
                    .expected
                    .as_ref()
                    .is_some_and(|wanted| *wanted != self.hashes())
                {
                    return Err(invalid(
                        b"data",
                        data.offset,
                        "audio or packet boundaries changed after validation",
                    ));
                }
                let current = scan(&mut self.file, OpenMode::Verified)?;
                if current.hash != self.structure.hash
                    || current.bytes != self.structure.bytes
                    || current.modified != self.structure.modified
                {
                    return Err(invalid(b"caff", 0, "input changed during reading"));
                }
                self.verified = true;
            }
            return Ok(None);
        };
        let index = self.cursor.next;
        if self.expected.is_some() && size > u64::from(self.track.max_packet_bytes) {
            return Err(invalid(
                b"data",
                offset,
                "packet size exceeds validated maximum",
            ));
        }
        let mut bytes = vec![0; size as usize];
        read(&mut self.file, b"data", offset, &mut bytes)?;
        self.data_hash.update(&bytes);
        // Stable packet identity: source index, data-relative offset, size and duration.
        for value in [index, offset - data.offset - 4, size, 1024] {
            self.packet_hash.update(value.to_le_bytes());
        }
        self.packet_hash.update(Sha256::digest(&bytes));
        self.cursor = cursor;
        self.track.max_packet_bytes = self.track.max_packet_bytes.max(size as u32);
        Ok(Some(Packet {
            index,
            raw_frame: index * 1024,
            bytes,
        }))
    }
    /// Read the rest of the current pass, completing its verification.
    pub fn verify_remaining(&mut self) -> Result<()> {
        while self.next_packet()?.is_some() {}
        Ok(())
    }
}

#[cfg(test)]
#[path = "caf_tests.rs"]
mod tests;
