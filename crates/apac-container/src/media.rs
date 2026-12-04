//! Random-access container input for playback: opening reads metadata only,
//! and packets are read through cursors that can be saved and restored.
use crate::{Chunk, Error, OpenMode, Result, Source, Track, caf, mp4, read_at};
use sha2::{Digest, Sha256};
use std::io::{self, SeekFrom};

/// Where the next packet of a [`Media`] input is read.
///
/// A cursor is small and `Copy`: keep one to return to a packet later. It
/// belongs to the input that made it; a cursor of another CAF or MP4 file
/// reads that file's offsets.
#[derive(Clone, Copy, Debug)]
pub struct PacketCursor(Position);
/// Kept unboxed so cursors stay `Copy`: a few hundred bytes are copied per
/// packet read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
enum Position {
    Caf(caf::Cursor),
    Mp4(mp4::Index),
}
impl PacketCursor {
    /// Index of the packet this cursor reads next.
    pub fn packet(&self) -> u64 {
        match &self.0 {
            Position::Caf(cursor) => cursor.next,
            Position::Mp4(index) => index.next,
        }
    }
}

/// A validated entry in the packet table. A scanner can wait for buffer
/// space before reading its payload.
#[derive(Clone, Copy)]
pub(crate) struct PacketRange {
    index: u64,
    offset: u64,
    pub(crate) bytes: usize,
}

enum Format {
    Caf { pakt: Chunk, data: Chunk },
    Mp4 { file_bytes: u64 },
}

/// A CAF or MP4 file opened for playback.
///
/// Opening validates the same structure, stream description, cookie,
/// channel layout and timeline as [`CafReader`](crate::CafReader) and
/// [`Mp4Reader`](crate::Mp4Reader), with the same rejection texts, but reads
/// metadata only: no audio payload and no per-packet table entry. Packets are
/// read through a [`PacketCursor`] and checked against the packet table and
/// the audio data bounds as they are read; a cursor that reaches the end of
/// the table also checks that the table and the audio data were consumed
/// exactly.
///
/// There is no integrity verification across reads (no digests, no rescan):
/// use the verified readers with [`Reader`](crate::Reader) when a file must
/// be proven unchanged while it is decoded.
pub struct Media<R> {
    file: R,
    track: Track,
    format: Format,
    start: PacketCursor,
}
impl<R: Source> Media<R> {
    /// Open a CAF file (one that starts with `caff`) or an MP4 file.
    pub fn open(mut file: R) -> Result<Self> {
        if starts_with_caff(&mut file)? {
            let header = caf::header(&mut file, OpenMode::Playback)?;
            let (pakt, data) = header.packets();
            Ok(Self {
                file,
                track: header.track,
                format: Format::Caf { pakt, data },
                start: PacketCursor(Position::Caf(caf::Cursor::start(pakt, data))),
            })
        } else {
            let header = mp4::header(&mut file, OpenMode::Playback)?;
            Ok(Self {
                file,
                format: Format::Mp4 {
                    file_bytes: header.file_bytes(),
                },
                start: PacketCursor(Position::Mp4(header.index)),
                track: header.track,
            })
        }
    }
    /// The container: `"caf"` or `"mp4"`.
    pub fn container(&self) -> &'static str {
        match self.format {
            Format::Caf { .. } => "caf",
            Format::Mp4 { .. } => "mp4",
        }
    }
    /// The validated stream description.
    pub fn track(&self) -> &Track {
        &self.track
    }
    /// A cursor at the first packet.
    pub fn start(&self) -> PacketCursor {
        self.start
    }
    /// Read the packet at `cursor` into `out` (resized to the packet) and
    /// move the cursor past it. Returns the packet index, or `None` at the
    /// end of the packet table. On error the cursor is unchanged.
    pub fn read_packet(
        &mut self,
        cursor: &mut PacketCursor,
        out: &mut Vec<u8>,
    ) -> Result<Option<u64>> {
        let mut next = *cursor;
        let Some(range) = self.next_range(&mut next)? else {
            return Ok(None);
        };
        self.read_payload(range, out)?;
        *cursor = next;
        Ok(Some(range.index))
    }
    /// Read the payload of an entry returned by `next_range`.
    pub(crate) fn read_payload(&mut self, range: PacketRange, out: &mut Vec<u8>) -> Result<()> {
        let (operation, tag) = match self.format {
            Format::Caf { .. } => ("CAF input", b"data"),
            Format::Mp4 { .. } => ("MP4 input", b"mdat"),
        };
        out.resize(range.bytes, 0);
        read_at(&mut self.file, operation, tag, range.offset, out).map_err(|mut e| {
            e.packet_index = Some(range.index);
            e
        })?;
        self.track.max_packet_bytes = self.track.max_packet_bytes.max(range.bytes as u32);
        Ok(())
    }
    /// SHA-256 of the whole input, read in 1 MiB blocks. Rejected when the
    /// length or revision no longer matches the input as opened.
    pub(crate) fn sha256(&mut self) -> Result<[u8; 32]> {
        let bytes = self.track.file_bytes;
        let mut hash = Sha256::new();
        let mut block = vec![0; 1 << 20];
        let mut offset = 0;
        while offset < bytes {
            let n = usize::try_from(bytes - offset).map_or(block.len(), |n| n.min(block.len()));
            read_at(
                &mut self.file,
                "input digest",
                b"file",
                offset,
                &mut block[..n],
            )?;
            hash.update(&block[..n]);
            offset += n as u64;
        }
        self.check_digest_source()?;
        Ok(hash.finalize().into())
    }
    /// Verify the input metadata recorded when the container was opened.
    pub(crate) fn check_digest_source(&mut self) -> Result<()> {
        if self.file.length()? != self.track.file_bytes
            || self.file.revision()? != self.track.revision
        {
            return Err(Error::new("input digest", "input changed during reading"));
        }
        Ok(())
    }
    /// Check the remaining table entries and their data bounds, including
    /// the table end, without reading audio or moving the caller's cursor.
    pub(crate) fn check_end(&mut self, mut cursor: PacketCursor) -> Result<()> {
        while self.next_range(&mut cursor)?.is_some() {}
        Ok(())
    }
    /// Advance one table entry atomically, without reading its payload.
    pub(crate) fn next_range(&mut self, cursor: &mut PacketCursor) -> Result<Option<PacketRange>> {
        let index = cursor.packet();
        let count = self.track.packet_count;
        let mut next = cursor.0;
        let found = match (&mut next, &self.format) {
            (Position::Caf(at), &Format::Caf { pakt, data }) => {
                at.next(&mut self.file, pakt, data, count)
            }
            (Position::Mp4(at), &Format::Mp4 { file_bytes }) => at
                .next(&mut self.file, file_bytes)
                .map(|range| range.map(|(offset, size)| (offset, u64::from(size)))),
            _ => {
                return Err(Error::new(
                    "packet input",
                    "packet cursor belongs to another container",
                ));
            }
        };
        let range = found.map_err(|mut e| {
            if index < count {
                e.packet_index = Some(index);
            }
            e
        })?;
        cursor.0 = next;
        Ok(range.map(|(offset, size)| PacketRange {
            index,
            offset,
            bytes: size as usize,
        }))
    }
    /// Whether the metadata known at opening matches. This does not compare
    /// packet payloads or the deferred packet-table entries.
    pub(crate) fn same_input<S>(&self, other: &Media<S>) -> bool {
        let (a, b) = (&self.track, &other.track);
        let format = match (&self.format, &other.format) {
            (Format::Caf { pakt, data }, Format::Caf { pakt: p, data: d }) => {
                pakt == p && data == d
            }
            (Format::Mp4 { file_bytes }, Format::Mp4 { file_bytes: f }) => file_bytes == f,
            _ => false,
        };
        format
            // Initial cursors retain the table locations, sizes, counts,
            // entry widths and optional tables needed by saved cursors.
            && self.start.0 == other.start.0
            && a.sample_rate.to_bits() == b.sample_rate.to_bits()
            && a.channels == b.channels
            && a.packet_count == b.packet_count
            && a.table == b.table
            && a.file_bytes == b.file_bytes
            && a.revision == b.revision
            && a.cookie == b.cookie
    }
    /// The underlying source.
    pub fn into_inner(self) -> R {
        self.file
    }
}

/// Whether the first four bytes are `caff`, the rule
/// `apac-research` applies to files.
fn starts_with_caff<R: Source>(file: &mut R) -> Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0; 4];
    let mut done = 0;
    while done < magic.len() {
        match file.read(&mut magic[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(done == 4 && magic == *b"caff")
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
