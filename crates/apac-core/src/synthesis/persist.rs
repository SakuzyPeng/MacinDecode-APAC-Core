//! Saved checkpoints: [`Decoder::save_checkpoints`] encodes what stereo, mono
//! and multichannel checkpoints hold (the DRC history) for a seek index kept
//! between runs, and [`Decoder::load_checkpoints`] decodes them for the same
//! stream.
//!
//! The encoding is canonical: equal states give equal bytes. Each structure
//! is destructured completely, so a new state field fails to compile here
//! until the encoding carries it. Field lists, declarations and scene graphs
//! that several checkpoints share are stored once: a declaration whose
//! loudness metadata changes in every packet repeats only its sources. The
//! decoder refuses stereo, mono and multichannel cookies that declare a
//! scene graph, so their states never hold one and loading rejects one.
use crate::prelude::*;
use crate::{
    config::PositionSyntax,
    error::{DecodeError, Result},
    frame::{
        DrcSequenceParameters, DrcState, SceneGraphState,
        drc::{DrcConfiguration, DrcNode, DrcParameters},
    },
    record::{ConfigField, DigestUnit, FieldValue},
    synthesis::{Checkpoint, CheckpointState, Decoder, Engine},
};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"APACCKPT";
/// Changes with the encoding.
const VERSION: u16 = 1;
/// The features that change what a state scan accepts: checkpoints saved
/// with CAC or BWE2 support must not let a build without it skip the scans
/// that reject such packets.
const FEATURES: u8 = crate::CAC_ENABLED as u8 | (crate::BWE2_ENABLED as u8) << 1;
/// SHA-256 of everything before it.
const TRAILER: usize = 32;

impl Decoder {
    /// Encode checkpoints of this decoder, or of its clones, to keep a seek
    /// index between runs: the DRC history that stereo, mono and
    /// multichannel checkpoints hold. `None` for HOA and composite
    /// streams, for an empty list and for a checkpoint of another decoder.
    ///
    /// The bytes record this encoding's version, the `cac` and `bwe2`
    /// features and the stream's cookie digest, and end with a SHA-256 of
    /// the rest; [`Decoder::load_checkpoints`] checks all four. They do not
    /// identify the input or the decoder's source: a caller that keeps them
    /// across builds must bind both, as saved indexes of `apac-container` do.
    pub fn save_checkpoints<'a>(
        &self,
        checkpoints: impl IntoIterator<Item = &'a Checkpoint>,
    ) -> Option<Vec<u8>> {
        let (engine, _) = self.saved_engine()?;
        let mut field_lists = Table::default();
        let mut configurations = Table::default();
        let mut graphs = Table::default();
        let mut body = Writer::default();
        let mut count = 0u32;
        for checkpoint in checkpoints {
            let Checkpoint {
                stream,
                drc,
                state: CheckpointState::Channels,
            } = checkpoint
            else {
                return None;
            };
            if !Arc::ptr_eq(stream, &self.stream) {
                return None;
            }
            let DrcState {
                channels,
                configuration,
                previous_nodes,
                previous_sequences,
                shared_syntax_used,
                scene_graph,
            } = drc;
            body.u64(*channels);
            body.u32(configurations.reference(configuration.as_ref(), |w, c| {
                write_configuration(w, c, &mut field_lists)
            })?);
            body.list(previous_nodes, write_node)?;
            body.list(previous_sequences, |w, nodes| w.list(nodes, write_node))?;
            body.bool(*shared_syntax_used);
            body.u32(graphs.reference(scene_graph.as_ref(), write_graph)?);
            count = count.checked_add(1)?;
        }
        if count == 0 {
            return None;
        }
        let mut out = Writer::default();
        out.raw(MAGIC);
        out.u16(VERSION);
        out.u8(FEATURES);
        out.u8(engine);
        out.str(&self.access.cookie_sha256)?;
        for table in [field_lists, configurations, graphs] {
            out.count(table.encoded.len())?;
            table.encoded.iter().for_each(|bytes| out.raw(bytes));
        }
        out.u32(count);
        out.raw(&body.0);
        let trailer = Sha256::digest(&out.0);
        out.raw(&trailer);
        Some(out.0)
    }
    /// Decode checkpoints that [`Decoder::save_checkpoints`] encoded for
    /// this stream; they restore into this decoder and its clones. Rejected
    /// when the bytes are damaged, were saved with another encoding version
    /// or other features, or belong to another stream, and for HOA and
    /// composite decoders.
    pub fn load_checkpoints(&self, saved: &[u8]) -> Result<Vec<Checkpoint>> {
        let Some((engine, channels)) = self.saved_engine() else {
            return Err(error(
                "cover stereo, mono and multichannel streams only".into(),
            ));
        };
        let (body, trailer) = saved
            .split_at_checked(saved.len().saturating_sub(TRAILER))
            .filter(|(_, trailer)| trailer.len() == TRAILER)
            .ok_or_else(damaged)?;
        if Sha256::digest(body).as_slice() != trailer {
            return Err(damaged());
        }
        let mut r = Reader(body);
        if r.take(MAGIC.len())? != MAGIC || r.u16()? != VERSION {
            return Err(error("use another encoding".into()));
        }
        if r.u8()? != FEATURES {
            return Err(error("were saved with other cac or bwe2 features".into()));
        }
        if r.u8()? != engine || r.str()? != self.access.cookie_sha256 {
            return Err(error("belong to another stream".into()));
        }
        let field_lists = r.list(|r| r.list(read_field))?;
        let configurations = r.list(|r| read_configuration(r, &field_lists))?;
        let graphs = r.list(read_graph)?;
        // Stereo, mono and multichannel cookies cannot declare a scene
        // graph, so none of their states holds one.
        if !graphs.is_empty() {
            return Err(malformed("scene graph"));
        }
        let checkpoints = r.list(|r| {
            let drc = DrcState {
                channels: r.u64()?,
                configuration: reference(r, &configurations)?,
                previous_nodes: r.list(read_node)?,
                previous_sequences: r.list(|r| r.list(read_node))?,
                shared_syntax_used: r.bool()?,
                scene_graph: reference(r, &graphs)?,
            };
            if drc.channels != channels {
                return Err(malformed("channel count"));
            }
            Ok(Checkpoint {
                stream: Arc::clone(&self.stream),
                drc,
                state: CheckpointState::Channels,
            })
        })?;
        if !r.0.is_empty() {
            return Err(malformed("trailing bytes"));
        }
        if checkpoints.is_empty() {
            return Err(malformed("no checkpoint"));
        }
        Ok(checkpoints)
    }
    /// The saved engine code and the channel count of the DRC state;
    /// `None` for HOA and composite streams.
    fn saved_engine(&self) -> Option<(u8, u64)> {
        match &self.engine {
            Engine::Stereo { context } => Some((1, DrcState::new(context).channels)),
            Engine::Channels { context } => Some((2, context.initial_state().channels)),
            Engine::Hoa { .. } | Engine::Composite { .. } => None,
        }
    }
}

fn error(message: String) -> DecodeError {
    DecodeError::new("SQ decoder", format!("saved checkpoints {message}"))
}
fn damaged() -> DecodeError {
    error("are damaged".into())
}
/// Only bytes with a matching trailer that this encoder did not write reach
/// these checks.
fn malformed(what: &str) -> DecodeError {
    error(format!("are malformed: {what}"))
}

/// Values shared by several checkpoints, each encoded once in order of
/// first use.
#[derive(Default)]
struct Table {
    encoded: Vec<Vec<u8>>,
    index: BTreeMap<Vec<u8>, u32>,
}
impl Table {
    /// 0 for no value, else 1 + the index of its encoding.
    fn reference<T: ?Sized>(
        &mut self,
        value: Option<&T>,
        write: impl FnOnce(&mut Writer, &T) -> Option<()>,
    ) -> Option<u32> {
        let Some(value) = value else {
            return Some(0);
        };
        let mut w = Writer::default();
        write(&mut w, value)?;
        let index = match self.index.get(&w.0) {
            Some(&index) => index,
            None => {
                let index = u32::try_from(self.encoded.len()).ok()?;
                self.index.insert(w.0.clone(), index);
                self.encoded.push(w.0);
                index
            }
        };
        index.checked_add(1)
    }
}
fn reference<T: Clone>(r: &mut Reader<'_>, table: &[T]) -> Result<Option<T>> {
    match r.u32()? {
        0 => Ok(None),
        n => table
            .get(n as usize - 1)
            .cloned()
            .map(Some)
            .ok_or_else(|| malformed("reference")),
    }
}

/// Little-endian integers, `u32` counts and UTF-8 text. `None` when a count
/// does not fit or a value cannot be encoded.
#[derive(Default)]
struct Writer(Vec<u8>);
impl Writer {
    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.raw(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.raw(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.raw(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.raw(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.raw(&v.to_le_bytes());
    }
    fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }
    fn count(&mut self, n: usize) -> Option<()> {
        self.u32(u32::try_from(n).ok()?);
        Some(())
    }
    fn str(&mut self, v: &str) -> Option<()> {
        self.count(v.len())?;
        self.raw(v.as_bytes());
        Some(())
    }
    fn option<T: ?Sized>(
        &mut self,
        value: Option<&T>,
        write: impl FnOnce(&mut Self, &T) -> Option<()>,
    ) -> Option<()> {
        match value {
            None => {
                self.u8(0);
                Some(())
            }
            Some(value) => {
                self.u8(1);
                write(self, value)
            }
        }
    }
    fn list<T>(
        &mut self,
        items: &[T],
        mut write: impl FnMut(&mut Self, &T) -> Option<()>,
    ) -> Option<()> {
        self.count(items.len())?;
        items.iter().try_for_each(|item| write(self, item))
    }
}

/// Reads what [`Writer`] wrote. Every read is bounds-checked, and every item
/// of a list takes at least one byte, so a count cannot exceed the bytes
/// left.
struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| malformed("truncated"))?;
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| malformed("truncated"))
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array()?))
    }
    fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(malformed("flag")),
        }
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    fn usize(&mut self) -> Result<usize> {
        usize::try_from(self.u64()?).map_err(|_| malformed("size"))
    }
    fn count(&mut self) -> Result<usize> {
        let count = self.u32()? as usize;
        if count > self.0.len() {
            return Err(malformed("count"));
        }
        Ok(count)
    }
    fn str(&mut self) -> Result<String> {
        let len = self.count()?;
        core::str::from_utf8(self.take(len)?)
            .map(String::from)
            .map_err(|_| malformed("text"))
    }
    fn option<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        match self.u8()? {
            0 => Ok(None),
            1 => read(self).map(Some),
            _ => Err(malformed("option")),
        }
    }
    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let count = self.count()?;
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(read(self)?);
        }
        Ok(items)
    }
}

fn write_parameters(w: &mut Writer, parameters: &DrcParameters) -> Option<()> {
    let DrcParameters {
        coefficient_location,
        gain_sequences,
        gain_sets,
        bands,
        coding_profile,
        interpolation,
        full_frame,
        time_alignment,
        frame_samples,
        time_delta_min,
    } = parameters;
    for value in [
        coefficient_location,
        gain_sequences,
        gain_sets,
        bands,
        coding_profile,
    ] {
        w.u8(*value);
    }
    w.str(interpolation)?;
    w.bool(*full_frame);
    w.bool(*time_alignment);
    w.u16(*frame_samples);
    w.u16(*time_delta_min);
    Some(())
}
fn read_parameters(r: &mut Reader<'_>) -> Result<DrcParameters> {
    let parameters = DrcParameters {
        coefficient_location: r.u8()?,
        gain_sequences: r.u8()?,
        gain_sets: r.u8()?,
        bands: r.u8()?,
        coding_profile: r.u8()?,
        interpolation: r.str()?,
        full_frame: r.bool()?,
        time_alignment: r.bool()?,
        frame_samples: r.u16()?,
        time_delta_min: r.u16()?,
    };
    if !DrcParameters::TIME_DELTA_MIN_RANGE.contains(&parameters.time_delta_min) {
        return Err(malformed("DRC time step"));
    }
    Ok(parameters)
}

fn write_sequence(w: &mut Writer, sequence: &DrcSequenceParameters) -> Option<()> {
    let DrcSequenceParameters {
        sequence_index,
        gain_set_index,
        parameters,
    } = sequence;
    w.usize(*sequence_index);
    w.usize(*gain_set_index);
    write_parameters(w, parameters)
}
fn read_sequence(r: &mut Reader<'_>) -> Result<DrcSequenceParameters> {
    Ok(DrcSequenceParameters {
        sequence_index: r.usize()?,
        gain_set_index: r.usize()?,
        parameters: read_parameters(r)?,
    })
}

fn write_configuration(
    w: &mut Writer,
    configuration: &DrcConfiguration,
    field_lists: &mut Table,
) -> Option<()> {
    let DrcConfiguration {
        parameters,
        shared_parameters,
        shared_coefficient_index,
        shared_profile,
        shared_format_sha256,
        source,
        source_sha256,
        loudness_metadata_source,
        loudness_metadata_source_sha256,
        loudness_metadata,
        fields,
    } = configuration;
    write_parameters(w, parameters)?;
    w.option(shared_parameters.as_deref(), |w, sequences| {
        w.list(sequences, write_sequence)
    })?;
    w.option(shared_coefficient_index.as_ref(), |w, index| {
        w.usize(*index);
        Some(())
    })?;
    w.option(shared_profile.as_deref(), Writer::str)?;
    w.option(shared_format_sha256.as_deref(), Writer::str)?;
    for text in [
        source,
        source_sha256,
        loudness_metadata_source,
        loudness_metadata_source_sha256,
    ] {
        w.str(text)?;
    }
    for list in [loudness_metadata, fields] {
        w.u32(field_lists.reference(Some(list.as_slice()), |w, list| w.list(list, write_field))?);
    }
    Some(())
}
fn read_configuration(
    r: &mut Reader<'_>,
    field_lists: &[Vec<ConfigField>],
) -> Result<DrcConfiguration> {
    let list =
        |r: &mut Reader<'_>| reference(r, field_lists)?.ok_or_else(|| malformed("reference"));
    Ok(DrcConfiguration {
        parameters: read_parameters(r)?,
        shared_parameters: r.option(|r| r.list(read_sequence))?,
        shared_coefficient_index: r.option(Reader::usize)?,
        shared_profile: r.option(Reader::str)?,
        shared_format_sha256: r.option(Reader::str)?,
        source: r.str()?,
        source_sha256: r.str()?,
        loudness_metadata_source: r.str()?,
        loudness_metadata_source_sha256: r.str()?,
        loudness_metadata: list(r)?,
        fields: list(r)?,
    })
}

fn write_field(w: &mut Writer, field: &ConfigField) -> Option<()> {
    let ConfigField {
        name,
        bit_offset,
        bit_length,
        value,
    } = field;
    w.str(name)?;
    w.usize(*bit_offset);
    w.usize(*bit_length);
    match value {
        FieldValue::Bool(v) => {
            w.u8(0);
            w.bool(*v);
        }
        FieldValue::U64(v) => {
            w.u8(1);
            w.u64(*v);
        }
        FieldValue::I64(v) => {
            w.u8(2);
            w.i64(*v);
        }
        FieldValue::Str(v) => {
            w.u8(3);
            w.str(v)?;
        }
        FieldValue::U64s(values) => {
            w.u8(4);
            w.list(values, |w, v| {
                w.u64(*v);
                Some(())
            })?;
        }
        FieldValue::I64s(values) => {
            w.u8(5);
            w.list(values, |w, v| {
                w.i64(*v);
                Some(())
            })?;
        }
        FieldValue::Digest {
            unit,
            count,
            sha256,
        } => {
            w.u8(6);
            w.u8(match unit {
                DigestUnit::Bits => 0,
                DigestUnit::Bytes => 1,
            });
            w.usize(*count);
            w.str(sha256)?;
        }
        // Frame syntax: DRC declarations do not record these.
        FieldValue::Ordering(_)
        | FieldValue::Positions(_)
        | FieldValue::Tns(_)
        | FieldValue::Bwe2(_)
        | FieldValue::ElementBwe2(_) => return None,
    }
    Some(())
}
fn read_field(r: &mut Reader<'_>) -> Result<ConfigField> {
    let name = r.str()?;
    let bit_offset = r.usize()?;
    let bit_length = r.usize()?;
    let value = match r.u8()? {
        0 => FieldValue::Bool(r.bool()?),
        1 => FieldValue::U64(r.u64()?),
        2 => FieldValue::I64(r.i64()?),
        3 => FieldValue::Str(Cow::Owned(r.str()?)),
        4 => FieldValue::U64s(r.list(Reader::u64)?),
        5 => FieldValue::I64s(r.list(Reader::i64)?),
        6 => FieldValue::Digest {
            unit: match r.u8()? {
                0 => DigestUnit::Bits,
                1 => DigestUnit::Bytes,
                _ => return Err(malformed("digest unit")),
            },
            count: r.usize()?,
            sha256: r.str()?,
        },
        _ => return Err(malformed("field value")),
    };
    Ok(ConfigField {
        name,
        bit_offset,
        bit_length,
        value,
    })
}

fn write_node(w: &mut Writer, node: &DrcNode) -> Option<()> {
    let DrcNode {
        gain_eighth_db,
        time,
        gain_bit_offset,
        gain_bit_length,
        slope_index,
    } = node;
    w.i32(*gain_eighth_db);
    w.i32(*time);
    w.usize(*gain_bit_offset);
    w.usize(*gain_bit_length);
    w.option(slope_index.as_ref(), |w, slope| {
        w.u8(*slope);
        Some(())
    })
}
fn read_node(r: &mut Reader<'_>) -> Result<DrcNode> {
    Ok(DrcNode {
        gain_eighth_db: r.i32()?,
        time: r.i32()?,
        gain_bit_offset: r.usize()?,
        gain_bit_length: r.usize()?,
        slope_index: r.option(Reader::u8)?,
    })
}

fn write_graph(w: &mut Writer, graph: &SceneGraphState) -> Option<()> {
    let SceneGraphState {
        positions,
        history_sha256,
    } = graph;
    w.list(positions, |w, position| {
        let PositionSyntax {
            parent_dynamic,
            range_dynamic,
            position_precision,
            rotation_precision,
            parent,
            polar,
        } = position;
        w.bool(*parent_dynamic);
        w.bool(*range_dynamic);
        w.usize(*position_precision);
        w.usize(*rotation_precision);
        w.usize(*parent);
        w.bool(*polar);
        Some(())
    })?;
    w.str(history_sha256)
}
fn read_graph(r: &mut Reader<'_>) -> Result<SceneGraphState> {
    Ok(SceneGraphState {
        positions: r.list(|r| {
            Ok(PositionSyntax {
                parent_dynamic: r.bool()?,
                range_dynamic: r.bool()?,
                position_precision: r.usize()?,
                rotation_precision: r.usize()?,
                parent: r.usize()?,
                polar: r.bool()?,
            })
        })?,
        history_sha256: r.str()?,
    })
}
