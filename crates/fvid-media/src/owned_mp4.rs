//! Owned bounded ISO BMFF/QuickTime demuxer, indexed and fragmented.
//! Packet positions remain in the media timeline; edit lists are separate.
//! Container parsing does not validate codec payloads or implement playback.
#![forbid(unsafe_code)]
use crate::owned_file_tags::FileTags;
use crate::owned_mp4_od as od;
use crate::owned_matroska::{ColourDescription, HdrMetadata};
pub use fvid_control::error::{Error, Result};
pub(crate) use fvid_control::error::{buffer, invalid, unsupported};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

pub(crate) fn reduce_ratio(numerator: u64, denominator: u64) -> (u32, u32) {
    if numerator == 0 || denominator == 0 {
        return (1, 1);
    }
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        let rest = a % b;
        a = b;
        b = rest;
    }
    match (u32::try_from(numerator / a), u32::try_from(denominator / a)) {
        (Ok(n), Ok(d)) => (n, d),
        _ => (1, 1),
    }
}

use crate::owned_codec_config::aac_specific_config as mp4_aac_specific_config;
use crate::owned_aac::config::AudioSpecificConfig as Mp4AudioSpecificConfig;
// Shared indexed MP4 parser. Wrapper modules provide errors, allocation and metadata types.
// Start seeks and End(0) are idempotent: an interrupted implementation may
// already have moved, so repeat the requested absolute/end position, not a
// relative adjustment. All non-transient errors retain their original cause.
fn seek_uninterrupted(reader: &mut impl std::io::Seek, from: std::io::SeekFrom) -> std::io::Result<u64> {
    loop {
        match reader.seek(from) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// Recognize an ISO BMFF/QuickTime opening atom. Older MOV files need no `ftyp`.
/// This only selects the parser; box extents and track contents are validated
/// by `Mp4Reader`, including malformed recognized inputs.
pub fn recognizes_prefix(prefix: &[u8]) -> bool {
    prefix.len() >= 8
        && matches!(&prefix[4..8], b"ftyp" | b"styp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"uuid" | b"pnot" | b"PICT")
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub metadata_bytes: usize,
    pub samples: usize,
    pub tracks: usize,
    pub packet_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            metadata_bytes: 32 << 20,
            samples: 1_000_000,
            tracks: 64,
            packet_bytes: 32 << 20,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Sample {
    /// One-based index into the track's sample descriptions.
    pub description_index: u32,
    pub offset: u64,
    pub size: u32,
    pub dts: u64,
    pub pts: i64,
    pub duration: u32,
    pub sync: bool,
}
/// A stretch of a uniform track: `frames` back-to-back frames of one size,
/// starting at `offset` and numbered from `first`.
#[derive(Clone, Copy, Debug)]
pub struct FrameRun {
    pub description_index: u32,
    pub first: usize,
    pub offset: u64,
    pub frames: usize,
}
/// The index of a track whose frames all say the same thing, which is the shape
/// an uncompressed audio track has: the sample table gives one size for every
/// frame, `stts` one duration, and the frames follow each other inside a chunk.
/// Keeping it this way costs a record per chunk rather than one per frame, so a
/// five-minute recording of 14 million audio frames indexes in kilobytes.
#[derive(Clone, Debug)]
pub struct UniformIndex {
    pub bytes_per_frame: u32,
    pub duration: u32,
    pub count: usize,
    pub runs: Vec<FrameRun>,
}
/// Everything the sample tables of one track add up to.
#[derive(Clone, Debug)]
pub enum SampleIndex {
    /// One record per sample: the general case, and the only one a video track
    /// with varying sizes, edit shifts or reference pictures can use.
    Expanded(Vec<Sample>),
    Uniform(UniformIndex),
}

impl SampleIndex {
    /// Frames the track holds, whichever form indexes them.
    pub fn len(&self) -> usize {
        match self {
            Self::Expanded(samples) => samples.len(),
            Self::Uniform(index) => index.count,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Records the index itself costs, which is what the sample budget is
    /// charged against: a frame each for an expanded table, a chunk each for a
    /// uniform one.
    pub fn cost(&self) -> usize {
        match self {
            Self::Expanded(samples) => samples.len(),
            Self::Uniform(index) => index.runs.len(),
        }
    }
    pub fn get(&self, index: usize) -> Option<Sample> {
        match self {
            Self::Expanded(samples) => samples.get(index).cloned(),
            Self::Uniform(uniform) => {
                let found = uniform.runs.partition_point(|run| run.first <= index);
                let run = *uniform.runs.get(found.checked_sub(1)?)?;
                if index >= run.first + run.frames {
                    return None;
                }
                let at = index - run.first;
                let bytes = u64::try_from(at)
                    .ok()?
                    .checked_mul(u64::from(uniform.bytes_per_frame))?;
                // Byte offsets restart with the chunk; the timeline does not.
                let ticks = u64::try_from(index)
                    .ok()?
                    .checked_mul(u64::from(uniform.duration))?;
                Some(Sample {
                    description_index: run.description_index,
                    offset: run.offset.checked_add(bytes)?,
                    size: uniform.bytes_per_frame,
                    dts: ticks,
                    pts: i64::try_from(ticks).ok()?,
                    duration: uniform.duration,
                    sync: true,
                })
            }
        }
    }
    /// The per-sample slice, for the code that has to index every sample of a
    /// video track. `None` for a uniform table, which holds no such slice.
    pub fn expanded(&self) -> Option<&[Sample]> {
        match self {
            Self::Expanded(samples) => Some(samples),
            Self::Uniform(_) => None,
        }
    }
    /// Greatest index whose presentation time is at or before `pts`, or 0 when
    /// none is. Samples run in presentation order in both forms.
    pub fn at_or_before(&self, pts: i64) -> usize {
        let last = self.len().saturating_sub(1);
        match self {
            Self::Expanded(samples) => samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.pts <= pts)
                .max_by_key(|(_, s)| s.pts)
                .map_or(0, |(i, _)| i),
            Self::Uniform(uniform) => {
                if uniform.duration == 0 {
                    return 0;
                }
                // Divide in media-tick width before narrowing to a sample index.
                usize::try_from(pts.max(0) as u64 / u64::from(uniform.duration))
                    .unwrap_or(usize::MAX)
                    .min(last)
            }
        }
    }
}
/// A borrowed edit view; one open edit is resolved in media ticks on the stack.
/// Its effective timescale may differ from the movie header. Raw edits remain
/// unchanged, including the duration-zero marker stated by an init segment.
pub struct ResolvedEditClock<'a> {
    pub timescale: u32,
    original: &'a [Edit],
    resolved: Option<Edit>,
}
impl ResolvedEditClock<'_> {
    pub fn edits(&self) -> &[Edit] {
        self.resolved.as_ref().map_or(self.original, std::slice::from_ref)
    }
}
#[derive(Clone, Debug)]
pub struct Edit {
    /// Duration in movie ticks. Zero in a single fragmented media edit means
    /// all subsequent media; use Track::resolved_edit_clock for presentation.
    pub duration: u64,
    /// Track ticks; -1 represents an empty edit.
    pub media_time: i64,
}
/// Decoder setup and presentation geometry belonging to one `stsd` entry.
/// Samples reference these entries with a one-based `description_index`.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleDescription {
    pub codec: [u8; 4],
    pub width: u16,
    pub height: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bit_depth: u16,
    pub configuration: Vec<u8>,
    pub pixel_aspect: (u32, u32),
    pub colour: ColourDescription,
    pub hdr: HdrMetadata,
}
impl SampleDescription {
    fn from_track(track: &Track) -> Self {
        Self {
            codec: track.codec,
            width: track.width,
            height: track.height,
            channels: track.channels,
            sample_rate: track.sample_rate,
            bit_depth: track.bit_depth,
            configuration: track.configuration.clone(),
            pixel_aspect: track.pixel_aspect,
            colour: track.colour,
            hdr: track.hdr,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Track {
    /// MPEG-4 file dependencies from trak/tref/dpnd (track IDs, not stored ES_ID).
    pub dependencies: Vec<u32>,
    /// File reference table used by this OD stream (trak/tref/mpod).
    pub od_references: Vec<u32>,
    pub sample_descriptions: Vec<SampleDescription>,
    pub id: u32,
    pub handler: [u8; 4],
    pub codec: [u8; 4],
    /// The title from `trak/udta/name`, empty when the file names no track.
    pub name: String,
    /// The preferred `elng` BCP47 tag or legacy `mdhd` code, empty when it says
    /// `und` or states nothing that reads as letters.
    pub language: String,
    pub timescale: u32,
    pub duration: u64,
    pub width: u16,
    pub height: u16,
    pub channels: u16,
    pub sample_rate: u32,
    /// `sample_size` of the audio sample entry: bits in one PCM sample, and 0
    /// for a video or subtitle track. A compressed audio track carries its own
    /// depth in its configuration and its decoder ignores this.
    pub bit_depth: u16,
    /// Raw avcC / hvcC / esds payload. Decoders validate the codec-specific syntax.
    pub configuration: Vec<u8>,
    pub edits: Vec<Edit>,
    pub samples: SampleIndex,
    /// How much wider a coded pixel is than it is tall, as the file states it.
    /// `(1, 1)` when the file states nothing, which is what most writers mean.
    /// Stated for the picture after its `rotation`, since that is the one the
    /// player stretches.
    pub pixel_aspect: (u32, u32),
    /// Degrees clockwise the coded picture is turned to be shown upright, as the
    /// `tkhd` transform states it. One of 0, 90, 180 or 270; a transform that
    /// mirrors or skews states none of them and leaves the picture as decoded.
    pub rotation: u16,
    /// The colour description the sample entry states for itself, from `colr`.
    ///
    /// Zeros when the entry says nothing, which is common: an AVC or HEVC track
    /// usually carries this in its own VUI, and the decoder reads it there. The
    /// two agree on well-formed files, and this one is what a container-only
    /// path — a stream copy, or a coding whose parameter sets are not parsed —
    /// has to go on.
    pub colour: ColourDescription,
    /// Mastering display and light level from `mdcv` and `ccll`, which a tone
    /// map needs and no bitstream field carries.
    pub hdr: HdrMetadata,
}

impl Track {
    /// Packet-free source time between two indexed decode/presentation windows.
    pub fn declared_gap_after(&self, index: usize) -> Option<Range<i128>> {
        let samples = self.samples.expanded()?;
        let a = samples.get(index)?;
        let b = samples.get(index.checked_add(1)?)?;
        let start = i128::from(a.pts) + i128::from(a.duration);
        // Audio can decode continuously while composition offsets leave a
        // packet-free presentation interval. Keep the stricter decode-gap
        // condition for other handlers, whose samples may be reordered.
        ((self.handler == *b"soun"
            || i128::from(b.dts) > i128::from(a.dts) + i128::from(a.duration))
            && i128::from(b.pts) > start).then_some(start..i128::from(b.pts))
    }
    pub fn has_declared_gaps(&self) -> bool {
        self.samples.expanded().is_some_and(|samples|
            (0..samples.len().saturating_sub(1)).any(|i| self.declared_gap_after(i).is_some()))
    }
    pub fn presentation_endpoint(&self) -> Result<i128> {
        let (end, decoded) = self.indexed_endpoints()?;
        Ok(if i128::from(self.duration) > decoded { end.max(i128::from(self.duration)) } else { end })
    }
    fn indexed_endpoints(&self) -> Result<(i128, i128)> {
        match &self.samples {
            SampleIndex::Expanded(samples) => Ok(samples.iter().fold((0i128, 0i128), |(pts, dts), s| (
                pts.max(i128::from(s.pts) + i128::from(s.duration)),
                dts.max(i128::from(s.dts) + i128::from(s.duration)),
            ))),
            SampleIndex::Uniform(index) => {
                let end = i128::try_from(index.count).ok()
                    .and_then(|n| n.checked_mul(i128::from(index.duration)))
                    .ok_or_else(|| invalid("MP4 indexed endpoint overflow"))?;
                Ok((end, end))
            }
        }
    }
    /// Declared time after all indexed audio, including empty-duration fragments.
    /// Decode duration alone must not erase a signed composition shift.
    pub fn declared_empty_tail(&self) -> Result<Option<Range<i128>>> {
        let (presentation, decoded) = self.indexed_endpoints()?;
        let end = i128::from(self.duration);
        Ok((end > decoded && end > presentation).then_some(presentation..end))
    }
    pub fn has_open_edit(&self) -> bool {
        matches!(self.edits.as_slice(), [edit] if edit.duration == 0 && edit.media_time >= 0)
    }
    /// Resolve an init segment's open media edit against the complete indexed
    /// composition endpoint. Use media ticks directly, avoiding double rounding
    /// through the movie clock (which may be coarser than a single frame).
    /// Resolution scans an expanded index once; retain the view/timeline rather
    /// than resolving again for each decoded packet.
    pub fn resolved_edit_clock(&self, movie_scale: u32) -> Result<ResolvedEditClock<'_>> {
        if self.timescale == 0 || movie_scale == 0 {
            return Err(invalid("zero MP4 edit clock"));
        }
        let mut clock = ResolvedEditClock { timescale: movie_scale, original: &self.edits, resolved: None };
        if self.has_open_edit() {
            let (mut end, decoded) = self.indexed_endpoints()?;
            if i128::from(self.duration) > decoded {
                end = end.max(i128::from(self.duration));
            }
            let start = self.edits[0].media_time;
            let duration = u64::try_from(end - i128::from(start))
                .ok().filter(|n| *n != 0)
                .ok_or_else(|| invalid("MP4 open edit contains no media"))?;
            clock.timescale = self.timescale;
            clock.resolved = Some(Edit { duration, media_time: start });
        }
        Ok(clock)
    }
    /// A decoder header for one table entry, without cloning the media index.
    pub fn decoder_setup(&self, description_index: u32) -> Result<Self> {
        let d = description_index.checked_sub(1)
            .and_then(|i| self.sample_descriptions.get(i as usize))
            .ok_or_else(|| invalid("MP4 decoder description index is out of range"))?;
        Ok(Self {
            dependencies: self.dependencies.clone(),
            od_references: self.od_references.clone(),
            sample_descriptions: Vec::new(), id: self.id, handler: self.handler,
            codec: d.codec, name: String::new(), language: String::new(),
            timescale: self.timescale, duration: self.duration,
            width: d.width, height: d.height, channels: d.channels,
            sample_rate: d.sample_rate, bit_depth: d.bit_depth,
            configuration: d.configuration.clone(), edits: Vec::new(),
            samples: SampleIndex::Expanded(Vec::new()), pixel_aspect: d.pixel_aspect,
            rotation: self.rotation, colour: d.colour, hdr: d.hdr,
        })
    }

    /// The configuration selected by this indexed sample, rather than entry 1.
    pub fn description_for_sample(&self, index: usize) -> Option<&SampleDescription> {
        let selected = self.samples.get(index)?.description_index.checked_sub(1)? as usize;
        self.sample_descriptions.get(selected)
    }

    /// Test a selected description ID without expanding compact PCM chunks.
    pub(crate) fn description_used_before(&self, description: u32, limit: usize) -> bool {
        let scan = || (0..limit).any(|n| self.samples.get(n)
            .is_some_and(|s| s.description_index == description));
        let SampleIndex::Uniform(index) = &self.samples else { return scan(); };
        if limit > index.count || index.runs.len().saturating_mul(2) >= limit {
            return scan();
        }
        let mut covered = 0;
        let mut found = false;
        for run in index.runs.iter().take_while(|run| run.first < limit) {
            if run.frames == 0 { continue; }
            if run.first != covered { return scan(); }
            let Some(end) = run.first.checked_add(run.frames) else { return scan(); };
            let end = end.min(limit);
            let first_sample = self.samples.get(run.first);
            // As with a per-sample `any`, a readable hit settles a positive query.
            if first_sample.as_ref().is_some_and(|s| s.description_index == description) {
                return true;
            }
            // Preserve per-sample behavior for unreadable or overlapping affine runs.
            if !first_sample.is_some_and(|s| s.description_index == run.description_index)
                || !self.samples.get(end-1).is_some_and(|s| s.description_index == run.description_index)
            { return scan(); }
            found |= run.description_index == description;
            covered = end;
        }
        if covered == limit { found } else { scan() }
    }

    /// Compare the selected headers over a prefix without expanding a compact
    /// PCM index into one lookup per virtual sample. Header equality, rather
    /// than description-number equality, preserves duplicate-entry semantics.
    pub(crate) fn description_changes_before(&self, limit: usize) -> bool {
        let first = self.description_for_sample(0);
        match &self.samples {
            SampleIndex::Uniform(index) if limit <= index.count && first.is_some()
                && index.runs.len().saturating_mul(2) < limit => {
                let mut covered = 0;
                for run in index.runs.iter().take_while(|run| run.first < limit) {
                    if run.frames == 0 { continue; }
                    if run.first != covered {
                        // Preserve the per-sample semantics for malformed runs.
                        return (0..limit).any(|n| self.description_for_sample(n) != first);
                    }
                    let Some(end) = run.first.checked_add(run.frames) else { return true; };
                    let end = end.min(limit);
                    // The affine offset/timestamp mapping can become unreadable
                    // even while every description number remains unchanged.
                    if self.description_for_sample(run.first) != first
                        || self.description_for_sample(end-1) != first { return true; }
                    covered = end;
                }
                covered < limit
            },
            _ => (0..limit).any(|n| self.description_for_sample(n) != first),
        }
    }

    /// Playback paths that have not yet implemented decoder reconfiguration
    /// must never decode a changed entry using the initial configuration.
    pub fn ensure_constant_description(&self) -> Result<()> {
        if self.sample_descriptions.len() <= 1 {
            return Ok(());
        }
        // The legacy header is the first selected represented setup, not
        // necessarily catalog entry 1. Opaque selected entries must never
        // inherit an unused known decoder's metadata.
        let primary = SampleDescription::from_track(self);
        let first = &primary;
        if !self.samples.is_empty() && (self.description_for_sample(0) != Some(first)
            || self.description_changes_before(self.samples.len())) {
            return Err(unsupported("MP4 sample description changes require decoder reconfiguration"));
        }
        Ok(())
    }
}

/// Read a `colr` atom's payload.
///
/// The atom opens with its four-byte colour type, then three big-endian
/// 16-bit CICP codes. `nclx` adds a range flag byte; the older QuickTime
/// `nclc` spelling has no range statement. Neither is a FullBox. An
/// ICC-based `rICC`/`nICC` describes colour as a profile rather than as three
/// indices and is not decoded here.
fn colr_description(payload: &[u8]) -> Option<ColourDescription> {
    let full_range_stated = match payload.get(..4)? {
        b"nclx" => true,
        b"nclc" => false,
        _ => return None,
    };
    let body = payload.get(4..)?;
    let code = |offset: usize| -> Option<u8> {
        let bytes: [u8; 2] = body.get(offset..offset + 2)?.try_into().ok()?;
        // Do not alias an unrepresentable code to a different 8-bit CICP code.
        u8::try_from(u16::from_be_bytes(bytes)).ok()
    };
    let (primaries, transfer, matrix) = (code(0)?, code(2)?, code(4)?);
    let range_byte = if full_range_stated { *body.get(6)? } else { 0 };
    Some(ColourDescription {
        primaries,
        transfer,
        matrix,
        full_range: range_byte >> 7 != 0,
    })
}
/// A named part of the film, from the movie's own chapter list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    pub start_ns: u64,
    pub title: String,
}
/// A track this reader read as far as its sample entry and then set aside,
/// because that entry names a coding with no arm here. Which is a coding to
/// implement, not a file that failed to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkippedTrack {
    /// The `hdlr` type: `vide`, `soun`, or one of the subtitle handlers.
    pub handler: [u8; 4],
    /// The fourcc the sample entry calls itself.
    pub codec: [u8; 4],
}
#[derive(Clone, Debug)]
struct SamplePadding {
    count: usize,
    packed: Vec<u8>,
}

impl SamplePadding {
    fn get(&self, index: usize) -> u8 {
        if index >= self.count {
            return 0;
        }
        let byte = self.packed[index / 2];
        if index % 2 == 0 {
            (byte >> 4) & 7
        } else {
            byte & 7
        }
    }
}

pub struct Mp4Reader<R> {
    reader: R,
    tracks: Vec<Track>,
    track_header_flags: Vec<u32>,
    track_header_durations: Vec<Option<u64>>,
    sample_padding: Vec<Option<SamplePadding>>,
    /// Tracks read all the way to their sample entry and then set aside because
    /// that entry names a coding with no arm here. Kept so a caller can tell a
    /// coding it has to implement apart from a file it failed to read.
    refused: Vec<SkippedTrack>,
    chapters: Vec<Chapter>,
    /// What the movie's own tags say about it; every fact it states none of
    /// leaves empty.
    tags: FileTags,
    /// The writing tool / encoder from `moov/udta/©too` or `moov/udta/meta/ilst/©too`.
    encoder: String,
    movie_timescale: u32,
    movie_duration: Option<u64>,
    initial_object_tracks: Vec<u32>,
    object_timelines: Vec<od::Timeline>,
    limits: Limits,
    /// Byte position the reader was left at by the last packet read, or
    /// `u64::MAX` when unknown (open, rewind or a failed read).
    position: u64,
}

#[derive(Clone, Copy)]
struct Atom<'a> {
    kind: [u8; 4],
    data: &'a [u8],
}
fn u16be(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(
        b.get(at..at + 2)
            .ok_or_else(|| invalid("truncated MP4 field"))?
            .try_into()
            .unwrap(),
    ))
}
fn u32be(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        b.get(at..at + 4)
            .ok_or_else(|| invalid("truncated MP4 field"))?
            .try_into()
            .unwrap(),
    ))
}
fn u64be(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(
        b.get(at..at + 8)
            .ok_or_else(|| invalid("truncated MP4 field"))?
            .try_into()
            .unwrap(),
    ))
}
fn atoms(mut data: &[u8]) -> Result<Vec<Atom<'_>>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        // QuickTime writers end a sample entry's extension list with a four-byte
        // zero terminator; a short all-zero tail carries no box and is ignored.
        if data.len() < 8 && data.iter().all(|b| *b == 0) {
            break;
        }
        let size = u32be(data, 0)?;
        let kind = data
            .get(4..8)
            .ok_or_else(|| invalid("truncated MP4 box"))?
            .try_into()
            .unwrap();
        let (size, header) = match size {
            0 => (data.len(), 8),
            1 => (
                usize::try_from(u64be(data, 8)?).map_err(|_| invalid("MP4 box size overflow"))?,
                16,
            ),
            n => (n as usize, 8),
        };
        if size < header || size > data.len() {
            return Err(invalid("MP4 box exceeds parent"));
        }
        if out.len() >= 100_000 {
            return Err(invalid("too many MP4 boxes"));
        }
        out.push(Atom {
            kind,
            data: &data[header..size],
        });
        data = &data[size..];
    }
    Ok(out)
}
fn optional<'a>(items: &[Atom<'a>], kind: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let mut found = items.iter().filter(|a| &a.kind == kind);
    let value = found.next().map(|a| a.data);
    if found.next().is_some() {
        return Err(invalid("duplicate MP4 singleton box"));
    }
    Ok(value)
}
fn required<'a>(items: &[Atom<'a>], kind: &[u8; 4]) -> Result<&'a [u8]> {
    optional(items, kind)?.ok_or_else(|| {
        invalid(&format!(
            "missing MP4 {} box",
            String::from_utf8_lossy(kind)
        ))
    })
}
fn version(data: &[u8], maximum: u8) -> Result<u8> {
    let v = *data
        .first()
        .ok_or_else(|| invalid("missing MP4 box version"))?;
    if v > maximum {
        return Err(invalid("unsupported MP4 box version"));
    }
    Ok(v)
}
fn table(data: &[u8], stride: usize, limit: usize) -> Result<usize> {
    let count = u32be(data, 4)? as usize;
    if count > limit {
        return Err(invalid("MP4 table exceeds configured limit"));
    }
    if count.checked_mul(stride).and_then(|v| v.checked_add(8)) != Some(data.len()) {
        return Err(invalid("MP4 table count does not match box size"));
    }
    Ok(count)
}
fn media_time(data: &[u8], size_v0: usize) -> Result<(u32, u64)> {
    let v = version(data, 1)?;
    if u32be(data, 0)? & 0x00ff_ffff != 0 {
        return Err(invalid("reserved MP4 time-header flags"));
    }
    // Both headers have fixed payload sizes. V1 widens creation time,
    // modification time and duration by four bytes each; trailing fields
    // (including the movie matrix or media language) remain mandatory.
    if data.len() != size_v0 + if v == 0 { 0 } else { 12 } {
        return Err(invalid("MP4 time-header size does not match its version"));
    }
    let (scale, duration) = if v == 0 {
        (u32be(data, 12)?, u64::from(u32be(data, 16)?))
    } else {
        (u32be(data, 20)?, u64be(data, 24)?)
    };
    if scale == 0 {
        return Err(invalid("MP4 timescale is zero"));
    }
    Ok((scale, duration))
}
/// Apple's numeric language table applies to explicitly branded QuickTime.
/// Script distinctions stated by that table survive as extended language tags.
fn macintosh_media_language(code: u16) -> Option<String> {
    const LOW: &[&str] = &[
        "eng", "fra", "deu", "ita", "nld", "swe", "spa", "dan",
        "por", "nor", "heb", "jpn", "ara", "fin", "ell", "isl",
        "mlt", "tur", "hrv", "zh-Hant", "urd", "hin", "tha", "kor",
        "lit", "pol", "hun", "est", "lav", "smi", "fao", "fas",
        "rus", "zh-Hans", "nld", "gle", "sqi", "ron", "ces", "slk",
        "slv", "yid", "srp", "mkd", "bul", "ukr", "bel", "uzb",
        "kaz", "aze", "az-Arab", "hye", "kat", "ron", "kir", "tgk",
        "tuk", "mon", "mn-Cyrl", "pus", "kur", "kas", "snd", "bod",
        "nep", "san", "mar", "ben", "asm", "guj", "pan", "ori",
        "mal", "kan", "tam", "tel", "sin", "mya", "khm", "lao",
        "vie", "ind", "tgl", "ms-Latn", "ms-Arab", "amh", "", "orm",
        "som", "swa", "kin", "run", "nya", "mlg", "epo",
    ];
    const HIGH: &[&str] = &[
        "cym", "eus", "cat", "lat", "que", "grn", "aym", "tat",
        "uig", "dzo", "jv-Latn",
    ];
    let tag = match code {
        0..=94 => LOW[usize::from(code)],
        128..=138 => HIGH[usize::from(code - 128)],
        _ => return None,
    };
    (!tag.is_empty()).then(|| tag.to_owned())
}
/// Read explicitly branded QuickTime numeric codes or packed ISO letters.
/// Unspecified, unassigned and malformed optional values remain unknown.
fn media_language(mdhd: &[u8], quicktime: bool) -> Option<String> {
    let at = if version(mdhd, 1).ok()? == 0 { 20 } else { 32 };
    let packed = u16be(mdhd, at).ok()?;
    if quicktime && packed < 0x400 {
        return macintosh_media_language(packed);
    }
    // Packed ISO language codes reserve the top bit and encode lowercase letters.
    // Unspecified Macintosh 0x7fff consequently has no ISO interpretation.
    if packed & 0x8000 != 0 {
        return None;
    }
    let mut letters = String::with_capacity(3);
    for shift in [10, 5, 0] {
        let letter = ((packed >> shift) & 31) as u8;
        if !(1..=26).contains(&letter) {
            return None;
        }
        letters.push(char::from(letter + 0x60));
    }
    (letters != "und").then_some(letters)
}
/// Check BCP47 structure without a network registry or canonicalizing the
/// author's tag. Private-use subtags stream directly; variant duplicate checks
/// sort fixed-size ASCII keys, avoiding quadratic scans or per-subtag strings.
fn well_formed_language_tag(tag: &str) -> bool {
    if tag.is_empty() || !tag.is_ascii() { return false; }
    const GRANDFATHERED: &[&str] = &[
        "en-GB-oed", "i-ami", "i-bnn", "i-default", "i-enochian", "i-hak",
        "i-klingon", "i-lux", "i-mingo", "i-navajo", "i-pwn", "i-tao",
        "i-tay", "i-tsu", "sgn-BE-FR", "sgn-BE-NL", "sgn-CH-DE",
        "art-lojban", "cel-gaulish", "no-bok", "no-nyn", "zh-guoyu",
        "zh-hakka", "zh-min", "zh-min-nan", "zh-xiang",
    ];
    if GRANDFATHERED.iter().any(|old| tag.eq_ignore_ascii_case(old)) { return true; }
    fn alpha(s: &str) -> bool { s.bytes().all(|c| c.is_ascii_alphabetic()) }
    fn alnum(s: &str) -> bool { s.bytes().all(|c| c.is_ascii_alphanumeric()) }
    fn private<'a>(parts: impl Iterator<Item = &'a str>) -> bool {
        let mut any = false;
        for part in parts {
            if !(1..=8).contains(&part.len()) || !alnum(part) { return false; }
            any = true;
        }
        any
    }
    let mut parts = tag.split('-').peekable();
    let first = parts.next().unwrap_or("");
    if first.eq_ignore_ascii_case("x") { return private(parts); }
    if !(2..=8).contains(&first.len()) || !alpha(first) { return false; }
    if first.len() <= 3 {
        for _ in 0..3 {
            if parts.peek().is_some_and(|p| p.len() == 3 && alpha(p)) { parts.next(); }
            else { break; }
        }
    }
    if parts.peek().is_some_and(|p| p.len() == 4 && alpha(p)) { parts.next(); }
    if parts.peek().is_some_and(|p| (p.len() == 2 && alpha(p))
        || (p.len() == 3 && p.bytes().all(|c| c.is_ascii_digit()))) { parts.next(); }
    let mut variants = Vec::<[u8; 8]>::new();
    while parts.peek().is_some_and(|p| alnum(p) && ((5..=8).contains(&p.len())
        || (p.len() == 4 && p.as_bytes()[0].is_ascii_digit())))
    {
        let part = parts.next().unwrap();
        let mut key = [0u8; 8];
        for (dst, c) in key.iter_mut().zip(part.bytes()) { *dst = c.to_ascii_lowercase(); }
        if variants.try_reserve(1).is_err() { return false; }
        variants.push(key);
    }
    variants.sort_unstable();
    if variants.windows(2).any(|pair| pair[0] == pair[1]) { return false; }
    let mut extensions = 0u64;
    while parts.peek().is_some_and(|p| p.len() == 1 && alnum(p)
        && !p.eq_ignore_ascii_case("x"))
    {
        let c = parts.next().unwrap().as_bytes()[0].to_ascii_lowercase();
        let bit = if c.is_ascii_digit() { c - b'0' } else { c - b'a' + 10 };
        let mask = 1u64 << bit;
        if extensions & mask != 0 { return false; }
        extensions |= mask;
        let mut any = false;
        while parts.peek().is_some_and(|p| (2..=8).contains(&p.len()) && alnum(p)) {
            parts.next(); any = true;
        }
        if !any { return false; }
    }
    if parts.peek().is_some_and(|p| p.eq_ignore_ascii_case("x")) {
        parts.next(); return private(parts);
    }
    parts.next().is_none()
}

/// Malformed optional language metadata costs only its tag, like a malformed
/// optional track title. Mandatory atom extents were already checked by atoms().
fn extended_media_language(mdia: &[Atom<'_>]) -> Option<String> {
    let data = optional(mdia, b"elng").ok()??;
    if u32be(data, 0).ok()? != 0 { return None; }
    // A CString ends at its first NUL; later atom bytes are not tag text.
    let tag = std::ffi::CStr::from_bytes_until_nul(data.get(4..)?).ok()?.to_str().ok()?;
    if !well_formed_language_tag(tag) { return None; }
    // An explicit unknown-language override must not fall back to a conflicting
    // legacy language. Retain the reader's empty-string unknown convention.
    Some(if tag.eq_ignore_ascii_case("und") { String::new() } else { tag.to_owned() })
}
/// The title of a track, from `trak/udta/name`: plain UTF-8 with no length
/// prefix, which is what both ffmpeg and QuickTime write. A `udta` this reader
/// cannot walk, or a name that is not text, costs only the title.
fn track_name(trak: &[Atom<'_>]) -> Option<String> {
    let udta = atoms(optional(trak, b"udta").ok()??).ok()?;
    let text = String::from_utf8(optional(&udta, b"name").ok()??.to_vec()).ok()?;
    (!text.is_empty()).then_some(text)
}

impl<R: Read + Seek> Mp4Reader<R> {
    /// Open for consumers that use a single decoder setup per track.
    /// Equivalent entries are accepted; changing configurations require the
    /// explicit indexed API until that consumer handles reconfiguration.
    pub fn open(reader: R, limits: Limits) -> Result<Self> {
        let indexed = Self::open_indexed(reader, limits)?;
        for track in indexed.tracks() {
            track.ensure_constant_description()?;
        }
        Ok(indexed)
    }

    /// Index every sample description, including configuration changes.
    /// Callers must consult `Track::description_for_sample` for each packet.
    /// Reading raw packets does not implement decoder/muxer reconfiguration.
    pub fn open_indexed(mut reader: R, limits: Limits) -> Result<Self> {
        let end = seek_uninterrupted(&mut reader, SeekFrom::End(0))?;
        let mut at = 0u64;
        let mut moov = None;
        let mut quicktime_brand = false;
        let mut ftyp_seen = false;
        let mut mdats = Vec::new();
        let mut fragments: Vec<Fragment> = Vec::new();
        let mut fragment_bytes = 0usize;
        let mut boxes = 0;
        while at < end {
            boxes += 1;
            if boxes > 100_000 || end - at < 8 {
                return Err(invalid("invalid MP4 top-level boxes"));
            }
            seek_uninterrupted(&mut reader, SeekFrom::Start(at))?;
            let mut h = [0; 8];
            reader.read_exact(&mut h)?;
            let size = u32::from_be_bytes(h[..4].try_into().unwrap());
            let (size, header) = if size == 1 {
                let mut large = [0; 8];
                reader.read_exact(&mut large)?;
                (u64::from_be_bytes(large), 16)
            } else if size == 0 {
                (end - at, 8)
            } else {
                (u64::from(size), 8)
            };
            if size < header || size > end - at {
                return Err(invalid(&format!(
                    "Invalid MP4 box {:?} at byte {at}: declared size {size}, header {header}, remaining file bytes {}",
                    String::from_utf8_lossy(&h[4..]),
                    end - at
                )));
            }
            match &h[4..] {
                b"ftyp" => {
                    // Read only the fixed major brand: an arbitrarily large
                    // compatible-brand list needs no allocation or scan.
                    let mut brand = [0u8; 4];
                    if !ftyp_seen && size - header >= 8 {
                        reader.read_exact(&mut brand)?;
                        quicktime_brand = brand == *b"qt  ";
                    } else {
                        // Ambiguous duplicate or incomplete brand metadata
                        // must not turn an ISO unknown code into a language.
                        quicktime_brand = false;
                    }
                    ftyp_seen = true;
                }
                b"moov" => {
                    if moov.is_some() {
                        return Err(invalid("duplicate moov"));
                    }
                    let len = usize::try_from(size - header)
                        .map_err(|_| invalid("moov size overflow"))?;
                    if len > limits.metadata_bytes {
                        return Err(invalid("MP4 metadata exceeds budget"));
                    }
                    let mut data = buffer(len)?;
                    reader.read_exact(&mut data)?;
                    moov = Some(data);
                }
                b"mdat" => mdats.push(at + header..at + size),
                // A fragment's header is index, not media: like `moov` it is read
                // into memory and walked, and the bytes it points at stay on disk
                // until a packet is asked for.
                b"moof" => {
                    let len = usize::try_from(size - header)
                        .map_err(|_| invalid("moof size overflow"))?;
                    fragment_bytes += len;
                    if fragment_bytes > limits.metadata_bytes {
                        return Err(invalid("MP4 fragment index exceeds budget"));
                    }
                    let mut data = buffer(len)?;
                    reader.read_exact(&mut data)?;
                    fragments.push(Fragment { start: at, data });
                }
                _ => {}
            }
            at += size;
        }
        let moov = moov.ok_or_else(|| invalid("missing MP4 moov"))?;
        let movie = atoms(&moov)?;
        // Either half says the file indexes its samples by fragment: the movie
        // header can promise them with `mvex` before a single one is written, and
        // a file that holds a `moof` has written one whatever it promised.
        let fragmented = optional(&movie, b"mvex")?.is_some() || !fragments.is_empty();
        if fragmented && fragments.is_empty() {
            // An init segment on its own is the whole of what such a file holds,
            // and it names no byte of media: VLC opens it as nothing, so it is
            // refused as the incomplete file it is rather than played silent.
            return Err(invalid(
                "fragmented MP4 states no fragments: it is an init segment without media",
            ));
        }
        let initial_object_tracks = optional(&movie, b"iods")?
            .map(|data| od::initial_tracks(data, limits.tracks))
            .transpose()
            .map_err(|e| invalid(&e))?
            .unwrap_or_default();
        let movie_header = required(&movie, b"mvhd")?;
        let (movie_timescale, movie_duration) = media_time(movie_header, 100)?;
        let movie_duration_unknown = movie_duration == if version(movie_header, 1)? == 0 {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        let mut tracks = Vec::new();
        let mut track_ids = Vec::new();
        let mut track_header_flags = Vec::new();
        let mut track_header_durations = Vec::new();
        let mut sample_padding = Vec::new();
        let mut represented_descriptions = Vec::new();
        let mut refused = Vec::new();
        let mut remaining = limits.samples;
        let mut skipped = 0usize;
        // Charge every declared track, including unsupported/skipped codecs.
        // Admission must not depend on where a supported track appears.
        for (ordinal, atom) in movie.iter().filter(|a| &a.kind == b"trak").enumerate() {
            if ordinal >= limits.tracks {
                return Err(invalid("MP4 track limit exceeded"));
            }
            let Some((track, flags, duration, represented, padding)) = parse_track(atom.data, &mdats, remaining, limits.metadata_bytes, fragmented, quicktime_brand, &mut track_ids, &mut refused)?
            else {
                skipped += 1;
                continue;
            };
            remaining -= track.samples.cost();
            tracks.push(track);
            track_header_flags.push(flags);
            track_header_durations.push(duration);
            sample_padding.push(padding);
            represented_descriptions.push(represented);
        }
        if fragmented {
            index_fragments(
                &fragments,
                &fragment_defaults(&movie)?,
                &mdats,
                &mut tracks,
                &mut sample_padding,
                &mut remaining,
            )?;
        }
        // Fragments can supply the first selected description after an empty
        // init table. Retain parser recognition separately from header values:
        // zero placeholders and opaque same-fourcc versions are not setups.
        for (track, represented) in tracks.iter_mut().zip(represented_descriptions) {
            let Some(first) = track.samples.get(0) else { continue; };
            let index = first.description_index.checked_sub(1)
                .ok_or_else(|| invalid("invalid initial MP4 description"))? as usize;
            if represented.get(index) != Some(&true) { continue; }
            let description = track.sample_descriptions.get(index)
                .ok_or_else(|| invalid("invalid initial MP4 description"))?.clone();
            track.codec = description.codec;
            track.width = description.width;
            track.height = description.height;
            track.channels = description.channels;
            track.sample_rate = description.sample_rate;
            track.bit_depth = description.bit_depth;
            track.configuration = description.configuration;
            track.pixel_aspect = description.pixel_aspect;
            track.colour = description.colour;
            track.hdr = description.hdr;
        }
        // Only referenced text descriptions determine whether the stream can
        // be represented. Fragments can select entries absent from classic
        // tables, so this check follows the complete fragment index pass.
        if tracks.iter().any(|track| text_handler(&track.handler)
            && track.sample_descriptions.iter().any(|d| !supported_text_entry(&track.handler, &d.codec)))
        {
            let mut keep = Vec::with_capacity(tracks.len());
            for track in &tracks {
                let mut unsupported = None;
                if text_handler(&track.handler) && track.sample_descriptions.iter()
                    .any(|d| !supported_text_entry(&track.handler, &d.codec))
                {
                    for index in 0..track.samples.len() {
                        let description = track.description_for_sample(index)
                            .ok_or_else(|| invalid("MP4 text sample description index is out of range"))?;
                        if !supported_text_entry(&track.handler, &description.codec) {
                            unsupported = Some(description.codec);
                            break;
                        }
                    }
                }
                if let Some(codec) = unsupported {
                    refused.push(SkippedTrack { handler: track.handler, codec });
                    skipped += 1;
                }
                keep.push(unsupported.is_none());
            }
            let mut index = 0;
            tracks.retain(|_| { let retain = keep[index]; index += 1; retain });
            let mut index = 0;
            track_header_flags.retain(|_| { let retain = keep[index]; index += 1; retain });
            let mut index = 0;
            track_header_durations.retain(|_| { let retain = keep[index]; index += 1; retain });
            let mut index = 0;
            sample_padding.retain(|_| { let retain = keep[index]; index += 1; retain });
        }
        if tracks.is_empty() {
            // A file whose every track is a format there is no decoder for is
            // refused by naming those formats, as something the player has to
            // implement; a file whose tracks it could not even index is refused
            // as the container gap it is. "no tracks" would send the reader
            // looking for an empty moov instead of either.
            return Err(if refused.is_empty() {
                invalid(if skipped == 0 {
                    "MP4 contains no tracks"
                } else {
                    "MP4 has no track in a codec this reader plays (supported: AVC, HEVC, VP9, AV1 video; MPEG-4 audio)"
                })
            } else {
                unsupported(&format!(
                    "MP4 has no track in a codec this player plays: it read tracks coded {}",
                    refused_names(&refused)
                ))
            });
        }
        let udta = optional(&movie, b"udta")?;
        // An unknown marker (or an unstated fragmented movie length) is not
        // a duration bound for distinguishing chapter clocks. Use the indexed
        // presentation length, in movie ticks, including any empty edits.
        let has_chapter_list = (movie_duration_unknown || movie_duration == 0)
            && udta.and_then(|data| atoms(data).ok())
                .is_some_and(|children| children.iter().any(|atom| &atom.kind == b"chpl"));
        let chapter_duration = if movie_duration_unknown || movie_duration == 0 {
            tracks.iter().zip(&track_header_durations).try_fold(0u128, |maximum, (track, header)| -> Result<u128> {
                let clock = track.resolved_edit_clock(movie_timescale)?;
                let (ticks, scale) = if track.edits.is_empty() {
                    if let Some(header) = header.filter(|_| has_chapter_list) {
                        // tkhd states presentation duration in movie ticks.
                        // Respect it without letting a late decode-only PTS
                        // stretch the estimate used to distinguish chpl clocks.
                        let decoded = (u128::from(track.duration) * u128::from(movie_timescale))
                            .div_ceil(u128::from(track.timescale));
                        (u128::from(header).max(decoded), movie_timescale)
                    } else if has_chapter_list {
                        // Fully unstated headers need a nominal composition
                        // estimate. Scan only when chapters actually need it.
                        let mut latest = i64::MIN;
                        let mut span = 0i128;
                        if let Some(samples) = track.samples.expanded() {
                            for sample in samples {
                                match sample.pts.cmp(&latest) {
                                    std::cmp::Ordering::Greater => {
                                        latest = sample.pts;
                                        span = i128::from(sample.duration);
                                    }
                                    std::cmp::Ordering::Equal => span += i128::from(sample.duration),
                                    std::cmp::Ordering::Less => {}
                                }
                            }
                        }
                        let end = i128::from(track.duration).max(i128::from(latest) + span);
                        (end as u128, track.timescale)
                    } else {
                        (u128::from(track.duration), track.timescale)
                    }
                } else {
                    (clock.edits().iter().map(|edit| u128::from(edit.duration)).sum(), clock.timescale)
                };
                let length = (ticks * u128::from(movie_timescale)).div_ceil(u128::from(scale));
                Ok(maximum.max(length))
            })?.min(u128::from(u64::MAX)) as u64
        } else {
            movie_duration
        };
        let chapters = read_chpl(udta, movie_timescale, chapter_duration);
        let tags = read_tags(udta);
        let encoder = read_encoder(udta);
        let mut indexed = Self {
            reader,
            tracks,
            track_header_flags,
            track_header_durations,
            sample_padding,
            refused,
            chapters,
            tags,
            encoder,
            movie_timescale,
            movie_duration: (movie_duration != 0 && !movie_duration_unknown).then_some(movie_duration),
            initial_object_tracks,
            object_timelines: Vec::new(),
            limits,
            position: u64::MAX,
        };
        indexed.index_object_descriptors()?;
        Ok(indexed)
    }
    /// Known positive movie duration in movie ticks; zero and the unknown
    /// marker do not provide a finite bound for presentation estimation.
    pub fn movie_duration(&self) -> Option<u64> {
        self.movie_duration
    }
    /// The stored tkhd flags for an indexed track, without the version byte.
    pub fn track_header_flags(&self, index: usize) -> Option<u32> {
        self.track_header_flags.get(index).copied()
    }
    /// Known positive `tkhd` duration, in movie timescale ticks. Zero and the
    /// version-specific unknown marker have no finite duration bound.
    pub fn track_header_duration(&self, index: usize) -> Option<u64> {
        self.track_header_durations.get(index).copied().flatten()
    }
    /// Automatic candidates in file order, preferring enabled movie tracks,
    /// then enabled tracks. Preserve the legacy fallback if none is enabled.
    /// Explicit packet/track access is unaffected by this preference.
    pub fn automatic_track_indices(&self, handlers: &[[u8; 4]]) -> Vec<usize> {
        let mut candidates: Vec<_> = self.tracks.iter().enumerate()
            .filter_map(|(index,t)|handlers.contains(&t.handler).then_some(index)).collect();
        let rank = |index| match self.track_header_flags[index] & 3 { 3 => 2, 1 => 1, _ => 0 };
        if let Some(best) = candidates.iter().map(|&index|rank(index)).max() {
            candidates.retain(|&index|rank(index)==best);
        }
        candidates
    }
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
    /// Tracks read to the end of their sample entry and then set aside because
    /// the coding it names has no arm here, in container order.
    pub fn refused(&self) -> &[SkippedTrack] {
        &self.refused
    }
    pub fn movie_timescale(&self) -> u32 {
        self.movie_timescale
    }
    /// The `chpl` list of `moov/udta`, in order of their start; empty when the
    /// movie names no chapters.
    pub fn chapters(&self) -> &[Chapter] {
        &self.chapters
    }
    /// What `moov/udta` says about the movie as a whole.
    pub fn tags(&self) -> &FileTags {
        &self.tags
    }
    /// The writing tool / encoder from `moov/udta/©too` or `moov/udta/meta/ilst/©too`.
    pub fn encoder(&self) -> &str {
        &self.encoder
    }
    /// Retained container-owned heap payload, including spare vector/string
    /// capacity. Excludes caller I/O buffers, packet payloads and allocator
    /// headers; this is an admission component, not a process memory limit.
    pub fn estimated_index_payload_bytes(&self) -> Result<usize> {
        fn add(total: &mut usize, count: usize, width: usize) -> Result<()> {
            *total = count
                .checked_mul(width)
                .and_then(|bytes| total.checked_add(bytes))
                .ok_or_else(|| invalid("MP4 index payload size overflow"))?;
            Ok(())
        }
        let mut total = 0;
        add(&mut total, self.initial_object_tracks.capacity(), 4)?;
        add(
            &mut total,
            self.object_timelines.capacity(),
            std::mem::size_of::<od::Timeline>(),
        )?;
        for timeline in &self.object_timelines {
            add(&mut total, timeline.heap_bytes().map_err(|e| invalid(&e))?, 1)?;
        }
        add(
            &mut total,
            self.sample_padding.capacity(),
            std::mem::size_of::<Option<SamplePadding>>(),
        )?;
        for padding in self.sample_padding.iter().flatten() {
            add(&mut total, padding.packed.capacity(), 1)?;
        }
        add(&mut total, self.track_header_flags.capacity(), std::mem::size_of::<u32>())?;
        add(&mut total, self.track_header_durations.capacity(), std::mem::size_of::<Option<u64>>())?;
        add(
            &mut total,
            self.tracks.capacity(),
            std::mem::size_of::<Track>(),
        )?;
        add(
            &mut total,
            self.refused.capacity(),
            std::mem::size_of::<SkippedTrack>(),
        )?;
        add(
            &mut total,
            self.chapters.capacity(),
            std::mem::size_of::<Chapter>(),
        )?;
        for chapter in &self.chapters {
            add(&mut total, chapter.title.capacity(), 1)?;
        }
        for text in [
            &self.tags.title,
            &self.tags.artist,
            &self.tags.album,
            &self.tags.genre,
            &self.tags.date,
            &self.tags.comment,
            &self.tags.track,
            &self.tags.album_artist,
            &self.tags.disc,
            &self.tags.publisher,
            &self.tags.copyright,
            &self.tags.description,
            &self.tags.rating,
            &self.encoder,
        ] {
            add(&mut total, text.capacity(), 1)?;
        }
        for track in &self.tracks {
            add(&mut total, track.dependencies.capacity(), std::mem::size_of::<u32>())?;
            add(&mut total, track.od_references.capacity(), std::mem::size_of::<u32>())?;
            add(&mut total, track.name.capacity(), 1)?;
            add(&mut total, track.language.capacity(), 1)?;
            add(&mut total, track.configuration.capacity(), 1)?;
            add(&mut total,track.sample_descriptions.capacity(),std::mem::size_of::<SampleDescription>())?;
            for description in &track.sample_descriptions {add(&mut total,description.configuration.capacity(),1)?;}

            add(
                &mut total,
                track.edits.capacity(),
                std::mem::size_of::<Edit>(),
            )?;
            match &track.samples {
                SampleIndex::Expanded(samples) => add(
                    &mut total,
                    samples.capacity(),
                    std::mem::size_of::<Sample>(),
                )?,
                SampleIndex::Uniform(index) => add(
                    &mut total,
                    index.runs.capacity(),
                    std::mem::size_of::<FrameRun>(),
                )?,
            }
        }
        Ok(total)
    }
    /// Exact coded bits in an indexed sample, excluding the trailing padding
    /// declared by stbl/padb. Raw packet reads preserve all stored octets.
    pub fn packet_bit_len(&self, track: usize, sample: usize) -> Result<usize> {
        let size = self
            .tracks
            .get(track)
            .and_then(|t| t.samples.get(sample))
            .ok_or_else(|| invalid("MP4 packet index out of range"))?
            .size;
        let padding = self
            .sample_padding
            .get(track)
            .and_then(|p| p.as_ref())
            .map_or(0, |p| p.get(sample));
        (size as usize)
            .checked_mul(8)
            .and_then(|bits| bits.checked_sub(usize::from(padding)))
            .ok_or_else(|| invalid("MP4 sample padding exceeds stored bits"))
    }
    /// Reads exactly one indexed packet; the caller may reuse the buffer.
    pub fn read_packet(&mut self, track: usize, sample: usize, output: &mut Vec<u8>) -> Result<()> {
        let sample = self
            .tracks
            .get(track)
            .and_then(|t| t.samples.get(sample))
            .ok_or_else(|| invalid("MP4 packet index out of range"))?;
        let size = sample.size as usize;
        if size > self.limits.packet_bytes {
            return Err(invalid("MP4 packet exceeds budget"));
        }
        output.clear();
        output
            .try_reserve(size)
            .map_err(|_| invalid("packet allocation failed"))?;
        output.resize(size, 0);
        // Sequential playback reads samples back-to-back inside one mdat chunk,
        // so the file is usually already positioned at the next packet.
        if self.position != sample.offset {
            // A failed seek need not leave the source cursor unchanged.
            self.position = u64::MAX;
            if let Err(error) = seek_uninterrupted(&mut self.reader, SeekFrom::Start(sample.offset)) {
                output.clear();
                return Err(error.into());
            }
        }
        if let Err(error) = self.reader.read_exact(output) {
            output.clear();
            self.position = u64::MAX;
            return Err(error.into());
        }
        self.position = sample.offset.saturating_add(u64::from(sample.size));
        Ok(())
    }
    /// Read a bounded sample range without allocating or reading the remainder.
    /// Packet admission remains identical to a full packet read.
    pub fn read_packet_range(&mut self,track:usize,sample:usize,start:usize,out:&mut[u8])->Result<usize> {
        let sample=self.tracks.get(track).and_then(|t|t.samples.get(sample))
            .ok_or_else(||invalid("MP4 packet index out of range"))?;
        let size=sample.size as usize;
        if size>self.limits.packet_bytes {return Err(invalid("MP4 packet exceeds budget"));}
        if start>size {return Err(invalid("MP4 packet range starts beyond payload"));}
        let n=out.len().min(size-start);
        if n==0 {return Ok(0);}
        let offset=sample.offset.checked_add(start as u64).ok_or_else(||invalid("MP4 range offset overflow"))?;
        if self.position!=offset {
            self.position=u64::MAX;
            seek_uninterrupted(&mut self.reader, SeekFrom::Start(offset))?;
        }
        if let Err(error)=self.reader.read_exact(&mut out[..n]) {self.position=u64::MAX;return Err(error.into());}
        self.position=offset.checked_add(n as u64).ok_or_else(||invalid("MP4 range end overflow"))?;
        Ok(n)
    }
    /// Tighten the packet-size budget enforced by subsequent `read_packet` calls.
    pub fn restrict_packet_bytes(&mut self, maximum: usize) {
        self.limits.packet_bytes = self.limits.packet_bytes.min(maximum);
    }
    /// Forget the tracked read position; the next `read_packet` seeks again.
    pub fn invalidate_position(&mut self) {
        self.position = u64::MAX;
    }
    /// Borrow the underlying reader.
    pub fn reader_ref(&self) -> &R {
        &self.reader
    }
    /// Consume the MP4 reader and return the underlying reader.
    pub fn into_inner(self) -> R {
        self.reader
    }
}

impl<R: Read + Seek> Mp4Reader<R> {
    fn index_object_descriptors(&mut self) -> Result<()> {
        if !self.initial_object_tracks.is_empty()
            && self.refused.iter().any(|t| t.handler == *b"odsm")
        {
            return Err(unsupported(
                "MP4 referenced OD stream codec is not implemented",
            ));
        }
        let indices: Vec<_> = self
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.handler == *b"odsm" && self.initial_object_tracks.contains(&t.id))
            .map(|(i, _)| i)
            .collect();
        let mut retained = 0usize;
        for index in indices {
            let track = &self.tracks[index];
            if track.id > u32::from(u16::MAX) {
                return Err(invalid(
                    "MP4 OD elementary track ID exceeds ES identifier range",
                ));
            }
            let mut timeline = od::Timeline {
                track_id: track.id,
                timescale: track.timescale,
                references: track.od_references.clone(),
                events: Vec::new(),
            };
            if timeline
                .references
                .iter()
                .any(|id| !self.tracks.iter().any(|t| t.id == *id))
            {
                return Err(invalid("MP4 mpod references unavailable track"));
            }
            let count = track.samples.len();
            // Reserve the event array before reading any OD sample. The old
            // loop called `timeline.heap_bytes()` twice per sample, which is
            // linear in the events already collected, so a tiny file with many
            // OD samples took quadratic time before the metadata budget could
            // stop it. Account the fixed event capacity up front and keep a
            // running total below; `count` is bounded by the sample limit.
            let event_bytes = count
                .checked_mul(std::mem::size_of::<od::Event>())
                .ok_or_else(|| invalid("MP4 OD index allocation overflow"))?;
            let initial = timeline
                .heap_bytes()
                .map_err(|e| invalid(&e))?
                .checked_add(event_bytes)
                .ok_or_else(|| invalid("MP4 OD index size overflow"))?;
            if initial > self.limits.metadata_bytes {
                return Err(invalid("MP4 OD index exceeds metadata budget"));
            }
            timeline
                .events
                .try_reserve_exact(count)
                .map_err(|_| invalid("MP4 OD event allocation failed"))?;
            let mut timeline_heap = timeline.heap_bytes().map_err(|e| invalid(&e))?;
            let mut state = od::State::default();
            let mut packet = Vec::new();
            for sample in 0..count {
                let stamp = self.tracks[index]
                    .samples
                    .get(sample)
                    .ok_or_else(|| invalid("missing MP4 OD sample"))?;
                if timeline.events.last().is_some_and(|e| e.pts >= stamp.pts) {
                    return Err(invalid("MP4 OD event times must increase"));
                }
                let setup = self.tracks[index]
                    .description_for_sample(sample)
                    .ok_or_else(|| invalid("missing MP4 OD setup"))?;
                if setup.codec != *b"mp4s" {
                    return Err(unsupported("unsupported MP4 OD sample entry"));
                }
                od::validate_setup(&setup.configuration).map_err(|e| invalid(&e))?;
                if self.packet_bit_len(index, sample)? != stamp.size as usize * 8 {
                    return Err(invalid("MP4 OD access unit is not byte aligned"));
                }
                let before_heap = state.heap_bytes().map_err(|e| invalid(&e))?;
                let before = retained
                    .checked_add(timeline_heap)
                    .and_then(|v| before_heap.checked_mul(2).and_then(|h| v.checked_add(h)))
                    .and_then(|v| v.checked_add(stamp.size as usize))
                    .ok_or_else(|| invalid("MP4 OD index size overflow"))?;
                if before > self.limits.metadata_bytes {
                    return Err(invalid("MP4 OD index exceeds metadata budget"));
                }
                self.read_packet(index, sample, &mut packet)?;
                state
                    .apply(&packet, &timeline.references)
                    .map_err(|e| invalid(&e))?;
                let state_heap = state.heap_bytes().map_err(|e| invalid(&e))?;
                let next = retained
                    .checked_add(timeline_heap)
                    .and_then(|v| state_heap.checked_mul(2).and_then(|h| v.checked_add(h)))
                    .and_then(|v| v.checked_add(packet.capacity()))
                    .ok_or_else(|| invalid("MP4 OD index size overflow"))?;
                if next > self.limits.metadata_bytes {
                    return Err(invalid("MP4 OD index exceeds metadata budget"));
                }
                timeline.events.push(od::Event {
                    pts: stamp.pts,
                    state: state.clone(),
                });
                timeline_heap = timeline_heap
                    .checked_add(state_heap)
                    .ok_or_else(|| invalid("MP4 OD index size overflow"))?;
            }
            retained = retained
                .checked_add(timeline_heap)
                .ok_or_else(|| invalid("MP4 OD index size overflow"))?;
            self.object_timelines
                .try_reserve_exact(1)
                .map_err(|_| invalid("MP4 OD timeline allocation failed"))?;
            self.object_timelines.push(timeline);
        }
        Ok(())
    }
    /// Explicit OD state only; absent samples and matching ASCs never imply
    /// dynamic membership on their own. The selected members must be a prefix.
    pub fn object_descriptor_prefix(
        &self,
        chain: &[u32],
        pts: i64,
        scale: u32,
    ) -> Result<Option<usize>> {
        self.object_descriptor_prefix_context(chain, pts, scale, None)
    }
    /// Select the OD state for a specific presentation edit. None names the
    /// implicit unedited root; it is distinct from omitting presentation context.
    pub fn object_descriptor_prefix_in_edit(
        &self,
        chain: &[u32],
        pts: i64,
        scale: u32,
        edit: Option<usize>,
    ) -> Result<Option<usize>> {
        self.object_descriptor_prefix_context(chain, pts, scale, Some(edit))
    }
    pub fn has_object_descriptor(&self, root: u32) -> bool {
        self.object_timelines
            .iter()
            .any(|t| t.references.contains(&root))
    }
    fn object_descriptor_prefix_context(
        &self,
        chain: &[u32],
        pts: i64,
        scale: u32,
        context: Option<Option<usize>>,
    ) -> Result<Option<usize>> {
        let Some(root) = chain.first() else {
            return Err(invalid("empty MP4 OD programme chain"));
        };
        let mut timelines = self
            .object_timelines
            .iter()
            .filter(|t| t.references.contains(root));
        let Some(timeline) = timelines.next() else {
            return Ok(None);
        };
        if timelines.next().is_some() {
            return Err(invalid("multiple MP4 OD streams control selected root"));
        }
        let root = self
            .tracks
            .iter()
            .find(|t| t.id == *root)
            .ok_or_else(|| invalid("MP4 OD root track is unavailable"))?;
        let controller = self
            .tracks
            .iter()
            .find(|t| t.id == timeline.track_id)
            .ok_or_else(|| invalid("MP4 OD controller track is unavailable"))?;
        if root.edits.is_empty() && context.is_some_and(|edit| edit.is_some()) {
            return Err(invalid("MP4 OD root edit context is unavailable"));
        }
        if root.edits.is_empty() && controller.edits.is_empty() {
            return timeline
                .prefix(chain, pts, scale)
                .map(Some)
                .map_err(|e| invalid(&e));
        }
        if scale == 0 {
            return Err(invalid("zero MP4 OD edit clock"));
        }
        // All coordinates use 1/(root_scale * od_scale * movie_scale).
        // A constant source-clock relation also applies during decoder preroll.
        // Incompatible repeated presentations require presentation-context dispatch;
        // never guess membership from whichever occurrence happens to come first.
        let offset = if let Some(edit) = context {
            od_edit_offset_at(root, controller, self.movie_timescale, pts, scale, edit)?
        } else {
            od_edit_relation(root, controller, self.movie_timescale)?
        };
        let root_unit = i128::from(timeline.timescale) * i128::from(self.movie_timescale);
        let event_unit = i128::from(scale) * i128::from(self.movie_timescale);
        let (mut a, mut b) = (root.timescale, scale);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let source_factor = i128::from(root.timescale / a);
        let query_factor = i128::from(scale / a);
        let at = i128::from(pts)
            .checked_mul(root_unit)
            .and_then(|n| n.checked_mul(source_factor))
            .and_then(|n| {
                offset
                    .checked_mul(query_factor)
                    .and_then(|o| n.checked_add(o))
            })
            .ok_or_else(|| invalid("MP4 OD edit clock overflow"))?;
        let event_unit = event_unit
            .checked_mul(source_factor)
            .ok_or_else(|| invalid("MP4 OD edit clock overflow"))?;
        timeline
            .prefix_units(chain, at, event_unit)
            .map(Some)
            .map_err(|e| invalid(&e))
    }
}

/// Compile a single source-clock relation over every presented root window.
/// Empty root edits have no AU; nonempty root windows require an OD mapping.
fn od_edit_relation(root: &Track, controller: &Track, movie_scale: u32) -> Result<i128> {
    let overflow = || invalid("MP4 OD edit clock overflow");
    let r = i128::from(root.timescale);
    let o = i128::from(controller.timescale);
    let m = i128::from(movie_scale);
    if r == 0 || o == 0 || m == 0 {
        return Err(invalid("zero MP4 OD edit clock"));
    }
    let movie_unit = r * o;
    let mut controllers = od_edit_spans(controller, r * m, movie_unit);
    let mut current = controllers.next().transpose()?;
    let mut relation = None;
    for root in od_edit_spans(root, o * m, movie_unit) {
        let root = root?;
        let Some(root_affine) = root.affine else {
            continue;
        };
        let mut covered = root.start;
        while covered < root.end {
            while current.is_some_and(|od| od.end <= covered) {
                current = controllers.next().transpose()?;
            }
            let od = current.ok_or_else(|| invalid("MP4 OD edit leaves active audio uncovered"))?;
            if od.start > covered {
                return Err(invalid("MP4 OD edit leaves active audio uncovered"));
            }
            let affine = od
                .affine
                .ok_or_else(|| invalid("MP4 OD empty edit overlaps active audio"))?;
            let offset = affine.checked_sub(root_affine).ok_or_else(overflow)?;
            if relation.is_some_and(|old| old != offset) {
                return Err(unsupported(
                    "MP4 OD edits require presentation-dependent membership",
                ));
            }
            relation = Some(offset);
            covered = root.end.min(od.end);
        }
    }
    relation.ok_or_else(|| invalid("MP4 OD has no active audio edit"))
}

#[derive(Clone, Copy)]
struct OdEditSpan {
    start: i128,
    end: i128,
    affine: Option<i128>,
}

fn od_edit_spans(
    track: &Track,
    unit: i128,
    movie_unit: i128,
) -> impl Iterator<Item = Result<OdEditSpan>> + '_ {
    let default = track
        .edits
        .is_empty()
        .then(|| {
            Ok(OdEditSpan {
                start: 0,
                end: i128::from(track.duration)
                    .checked_mul(unit)
                    .ok_or_else(|| invalid("MP4 OD edit clock overflow"))?,
                affine: Some(0),
            })
        })
        .into_iter();
    let edits = track.edits.iter().scan(0i128, move |start, edit| {
        Some((|| {
            let end = i128::from(edit.duration)
                .checked_mul(movie_unit)
                .and_then(|n| start.checked_add(n))
                .ok_or_else(|| invalid("MP4 OD edit clock overflow"))?;
            if end <= *start {
                return Err(invalid("empty MP4 OD edit"));
            }
            let affine = match edit.media_time {
                -1 => None,
                n if n >= 0 => Some(
                    i128::from(n)
                        .checked_mul(unit)
                        .and_then(|n| n.checked_sub(*start))
                        .ok_or_else(|| invalid("MP4 OD edit clock overflow"))?,
                ),
                _ => return Err(invalid("invalid MP4 OD media edit time")),
            };
            let span = OdEditSpan {
                start: *start,
                end,
                affine,
            };
            *start = end;
            Ok(span)
        })())
    });
    default.chain(edits)
}

fn od_edit_offset_at(
    root: &Track,
    controller: &Track,
    movie_scale: u32,
    pts: i64,
    scale: u32,
    edit: Option<usize>,
) -> Result<i128> {
    let fail = || invalid("MP4 OD edit clock overflow");
    let (r, o, m) = (
        i128::from(root.timescale),
        i128::from(controller.timescale),
        i128::from(movie_scale),
    );
    if r == 0 || o == 0 || m == 0 || scale == 0 {
        return Err(invalid("zero MP4 OD edit clock"));
    }
    if root.edits.is_empty() != edit.is_none() {
        return Err(invalid("MP4 OD root edit context is unavailable"));
    }
    let mut selected_root = None;
    for (index, span) in od_edit_spans(root, o * m, r * o).enumerate() {
        let span = span?;
        if index == edit.unwrap_or(0) {
            selected_root = Some(span);
            break;
        }
    }
    let root = selected_root.ok_or_else(|| invalid("MP4 OD root edit context is unavailable"))?;
    let affine = root
        .affine
        .ok_or_else(|| invalid("MP4 OD root edit is empty"))?;
    // Coordinates are scaled by the query clock so fractional root ticks
    // remain exact. Clamp only the *edit selection*, never the OD source time:
    // decoder preroll/lookahead extrapolates the boundary edit's own mapping.
    let q = i128::from(scale);
    let source = i128::from(pts)
        .checked_mul(o * m)
        .and_then(|n| n.checked_mul(r))
        .ok_or_else(fail)?;
    let movie = source
        .checked_sub(affine.checked_mul(q).ok_or_else(fail)?)
        .ok_or_else(fail)?;
    let first = root.start.checked_mul(q).ok_or_else(fail)?;
    let last = root.end.checked_mul(q).ok_or_else(fail)?;
    let after = movie >= last;
    let anchor = movie.max(first).min(last);
    let mut covered = root.start;
    let mut selected = None;
    for od in od_edit_spans(controller, r * m, r * o) {
        let od = od?;
        let begin = od.start.max(root.start);
        let end = od.end.min(root.end);
        if begin >= end {
            continue;
        }
        if begin != covered {
            return Err(invalid("MP4 OD edit leaves active audio uncovered"));
        }
        let od_affine = od
            .affine
            .ok_or_else(|| invalid("MP4 OD empty edit overlaps active audio"))?;
        let start = begin.checked_mul(q).ok_or_else(fail)?;
        let end_scaled = end.checked_mul(q).ok_or_else(fail)?;
        if if after {
            start < anchor && anchor <= end_scaled
        } else {
            start <= anchor && anchor < end_scaled
        } {
            selected = Some(od_affine.checked_sub(affine).ok_or_else(fail)?);
        }
        covered = end;
    }
    if covered != root.end {
        return Err(invalid("MP4 OD edit leaves active audio uncovered"));
    }
    selected.ok_or_else(|| invalid("MP4 OD edit context has no source mapping"))
}

/// The uncompressed PCM tags whose sample entry is the whole description.
/// QuickTime's chapter list, `chpl` under `moov/udta`: a count, then one moment
/// and one length-stated title per chapter. QuickTime counts those moments in
/// the movie timescale and `ffmpeg` in tens of megahertz; the film's own length
/// tells the two readings apart, since no chapter starts after it ends. What a
/// chapter runs until is not asked here, so the entries are taken as the starts
/// `ffmpeg` writes them as rather than the ends an older writer means.
fn read_chpl(udta: Option<&[u8]>, timescale: u32, duration: u64) -> Vec<Chapter> {
    // A list this reader cannot walk leaves no chapters at all instead of
    // failing the file, which plays perfectly well without them.
    let Ok(children) = atoms(udta.unwrap_or_default()) else {
        return Vec::new();
    };
    let Ok(Some(list)) = optional(&children, b"chpl") else {
        return Vec::new();
    };
    // Version zero places the count directly after version/flags. Later
    // layouts retain the four reserved bytes before it.
    let Some(&version) = list.first() else {
        return Vec::new();
    };
    let count_at = if version == 0 { 4 } else { 8 };
    let Some(&count) = list.get(count_at) else {
        return Vec::new();
    };
    let nanos = |ticks: i64, per_second: u32| {
        i128::from(ticks)
            .checked_mul(1_000_000_000)?
            .checked_div(i128::from(u64::from(per_second.max(1))))
            .and_then(|value| i64::try_from(value).ok())
    };
    let mut runs: Vec<(i64, String)> = Vec::new();
    let mut at = count_at + 1;
    for _ in 0..usize::from(count).min(1_024) {
        let Some(bytes) = list.get(at..at + 8) else {
            break;
        };
        let raw = <[u8; 8]>::try_from(bytes).unwrap_or([0; 8]);
        at += 8;
        let Some(width) = list.get(at).copied() else {
            break;
        };
        at += 1;
        let Some(title) = list.get(at..at + usize::from(width)) else {
            break;
        };
        at += usize::from(width);
        runs.push((
            i64::try_from(u64::from_be_bytes(raw)).unwrap_or(i64::MAX),
            String::from_utf8_lossy(title).into_owned(),
        ));
    }
    let ends = nanos(i64::try_from(duration).unwrap_or(i64::MAX), timescale).unwrap_or(i64::MAX);
    let last = runs.iter().map(|(start, _)| *start).max().unwrap_or(0);
    let per_second = match (nanos(last, timescale), nanos(last, 10_000_000)) {
        (Some(spaced), Some(quick)) if spaced > ends && quick <= ends => 10_000_000,
        _ => timescale,
    };
    runs.into_iter()
        .filter_map(|(start, title)| {
            Some(Chapter {
                start_ns: nanos(start.max(0), per_second)? as u64,
                title,
            })
        })
        .collect()
}
/// The text a tag holds, in the one encoding this reader can spell: UTF-8, with
/// the trailing NUL byte some writers add trimmed away. A fact written any other
/// way is left unstated, since a wrong name is worse than no name at all.
fn tag_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim_end_matches('\0');
    (!text.is_empty()).then(|| text.to_owned())
}

/// The two numbers of a place-box, `trkn` for a track and `disk` for a disc,
/// kept the way the file states them: the place on its own, or `number/total`
/// when the file knows the album's length too. A zero number is no place at
/// all — a writer that fills the box with the other half only leaves this one
/// unstated — and so is a box too short to hold the pair. Text answers `None`:
/// `tag_text` is the reader for those.
fn pair_text(bytes: &[u8]) -> Option<String> {
    let number = u16be(bytes, 2).ok()?;
    if number == 0 {
        return None;
    }
    let total = u16be(bytes, 4).ok()?;
    Some(if total == 0 {
        number.to_string()
    } else {
        format!("{number}/{total}")
    })
}

/// The movie tag boxes, by the fact each one holds. The last two are the
/// iTunes-style spellings `ffmpeg` writes for copyright and description —
/// plain lowercase atoms, not the `©`-prefixed QuickTime boxes — which is what
/// the fixture-generation gate produces.
const TAGS: [(&str, &[u8; 4]); 9] = [
    ("TITLE", b"\xa9nam"),
    ("ALBUMARTIST", b"aART"),
    ("ARTIST", b"\xa9ART"),
    ("ALBUM", b"\xa9alb"),
    ("GENRE", b"\xa9gen"),
    ("DATE", b"\xa9day"),
    ("COMMENT", b"\xa9cmt"),
    ("COPYRIGHT", b"cprt"),
    ("DESCRIPTION", b"desc"),
];

/// What the movie's own boxes say about it, which two families of writers spell
/// differently. A QuickTime file states each fact as text standing in the tag
/// itself under `moov/udta`; an iTunes-style file, which is what `ffmpeg`
/// writes, nests the same tags in `meta/ilst` with the text behind a `data`
/// box. Where a file states one fact both ways the plain box answers, being the
/// older and the more direct of the two writings. The flags naming a text's
/// encoding are not consulted — the bytes are read as UTF-8, which is what a
/// fact in any other encoding fails to be. Nothing here fails a file: a list
/// this reader cannot walk leaves the movie stating nothing.
fn read_tags(udta: Option<&[u8]>) -> FileTags {
    let mut tags = FileTags::default();
    let Ok(children) = atoms(udta.unwrap_or_default()) else {
        return tags;
    };
    for (fact, kind) in TAGS {
        let text = optional(&children, kind).ok().flatten().and_then(tag_text);
        if let Some(text) = text {
            tags.insert(fact, &text);
        }
    }
    // QuickTime writes the track's two numbers as a bare binary box beside
    // the text ones.
    for (fact, kind) in [("TRACK", b"trkn"), ("DISC", b"disk")] {
        if let Some(place) = optional(&children, kind).ok().flatten().and_then(pair_text) {
            tags.insert(fact, &place);
        }
    }
    let Ok(Some(meta)) = optional(&children, b"meta") else {
        return tags;
    };
    // `meta` is a versioned box: its children start behind four bytes of version
    // and flags, which are no box of their own.
    let Ok(lists) = atoms(meta.get(4..).unwrap_or_default()) else {
        return tags;
    };
    let Ok(Some(list)) = optional(&lists, b"ilst") else {
        return tags;
    };
    let Ok(entries) = atoms(list) else {
        return tags;
    };
    for (fact, kind) in TAGS {
        let text = optional(&entries, kind)
            .ok()
            .flatten()
            .and_then(|entry| atoms(entry).ok())
            .and_then(|parts| optional(&parts, b"data").ok().flatten())
            // The `data` box puts its version and flags, then four bytes no
            // writer uses, before the text itself.
            .and_then(|data| tag_text(data.get(8..).unwrap_or_default()));
        if let Some(text) = text {
            tags.insert(fact, &text);
        }
    }
    // The iTunes layout is the one ffmpeg writes for these places too: the
    // same bare keys, the same binary behind the `data` box header.
    for (fact, kind) in [("TRACK", b"trkn"), ("DISC", b"disk")] {
        let place = optional(&entries, kind)
            .ok()
            .flatten()
            .and_then(|entry| atoms(entry).ok())
            .and_then(|parts| optional(&parts, b"data").ok().flatten())
            .and_then(|data| pair_text(data.get(8..).unwrap_or_default()));
        if let Some(place) = place {
            tags.insert(fact, &place);
        }
    }
    tags
}

fn read_encoder(udta: Option<&[u8]>) -> String {
    let Ok(children) = atoms(udta.unwrap_or_default()) else {
        return String::new();
    };
    if let Some(text) = optional(&children, b"\xa9too").ok().flatten().and_then(tag_text) {
        return text;
    }
    let Ok(Some(meta)) = optional(&children, b"meta") else {
        return String::new();
    };
    let Ok(lists) = atoms(meta.get(4..).unwrap_or_default()) else {
        return String::new();
    };
    let Ok(Some(list)) = optional(&lists, b"ilst") else {
        return String::new();
    };
    let Ok(entries) = atoms(list) else {
        return String::new();
    };
    optional(&entries, b"\xa9too")
        .ok()
        .flatten()
        .and_then(|entry| atoms(entry).ok())
        .and_then(|parts| optional(&parts, b"data").ok().flatten())
        .and_then(|data| tag_text(data.get(8..).unwrap_or_default()))
        .unwrap_or_default()
}

fn is_sample_audio(codec: &[u8; 4]) -> bool {
    matches!(codec, b"sowt" | b"twos" | b"fl32" | b"fl64" | b"in24" | b"in32" | b"raw " | b"alaw" | b"ulaw")
}

/// The ADPCM tags QuickTime writes, each spelling its coding in the entry's own
/// fourcc: the two `ms\0\xNN` ones carry the WAVE format tag in their last byte
/// (2 for Microsoft's coding, 0x11 for IMA's in a WAV-shaped block) and `ima4`
/// is Apple's IMA.
fn is_adpcm(codec: &[u8; 4]) -> bool {
    matches!(codec, b"ima4" | b"ms\x00\x02" | b"ms\x00\x11")
}

/// Apple's two MACE codings, whose entries state nothing beyond the geometry every
/// audio entry carries: each coding's block is its own - two bytes a channel for
/// 3-to-1, one for 6-to-1 - and the entry's sample width field, which a writer sets
/// to 8 for both, describes no layout anyone reads.
fn is_mace(codec: &[u8; 4]) -> bool {
    matches!(codec, b"MAC3" | b"MAC6")
}

/// How many coded samples one MACE block holds, whichever coding spells it: the
/// 3-to-1 spends two bytes a channel on six samples and the 6-to-1 one byte for
/// the same six, because the second interpolates each of a byte's three codes
/// into a pair. The reference derives both widths from the fourcc rather than
/// from a field of the entry, which is right - the shipped takes' sample width
/// states 8 for codings that cost four bytes a block.
const MACE_SAMPLES_PER_BLOCK: usize = 6;

/// The size of one MACE block for an entry's channel count, and the number of
/// samples it codes, or `None` for any other coding. A track of this coding is
/// indexed in blocks rather than in the samples its `stsz` entries count,
/// because its packets are blocks and no field of the table says so.
fn mace_block(codec: &[u8; 4], channels: u16) -> Option<(usize, usize)> {
    let bytes_per_channel = match codec {
        b"MAC3" => 2,
        b"MAC6" => 1,
        _ => return None,
    };
    let channels = usize::from(channels);
    Some((
        MACE_SAMPLES_PER_BLOCK,
        channels.checked_mul(bytes_per_channel)?,
    ))
}

/// The codings a movie was set aside for, spelled as their entries spell
/// themselves and listed once each, each with the layer it sits in: a refusal
/// that names them says which arms are missing rather than reciting which ones
/// are not, and a fourcc alone does not say whether it codes a picture or a
/// sound.
fn refused_names(refused: &[SkippedTrack]) -> String {
    let mut names: Vec<String> = Vec::new();
    for track in refused {
        let name = format!(
            "{} ({})",
            String::from_utf8_lossy(&track.codec),
            match &track.handler {
                b"vide" => "video",
                b"soun" => "audio",
                _ => "another handler",
            }
        );
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(", ")
}

/// The `WAVEFORMATEX` a compressed audio entry stores inside its `wave` atom,
/// which is where Microsoft's two ADPCM spellings state how long a block is.
/// `at` is where the entry's own atoms begin, which differs between the two
/// versions of the description. `None` when the entry carries no such record,
/// which the caller reads as a track it has no geometry for.
fn wave_record(data: &[u8], at: usize, tag: [u8; 4]) -> Option<Vec<u8>> {
    let children = atoms(data.get(at..)?).ok()?;
    let wave = optional(&children, b"wave").ok().flatten()?;
    let parts = atoms(wave).ok()?;
    optional(&parts, &tag).ok().flatten().map(<[u8]>::to_vec)
}

/// The fields every audio sample entry has: channel count, sample width and the
/// 16.16 fixed-point rate, all at the offsets QuickTime version 0 puts them at.
/// Version 1 only appends fields after the rate, so they stay put there too;
/// `false` reports an entry of a version this reader will not guess at.
/// Normalize packed interleaved QuickTime v2 LPCM to the PCM descriptions
/// already shared by playback/export. Structure offsets include the atom header.
fn lpcm_v2_entry(data: &[u8], result: &mut Track) -> Result<Option<usize>> {
    if u16be(data, 8)? != 2 { return Ok(None); }
    let structure = usize::try_from(u32be(data, 28)?)
        .ok().and_then(|n| n.checked_sub(8))
        .filter(|&n| n >= 64 && n <= data.len())
        .ok_or_else(|| invalid("invalid LPCM structure size"))?;
    if u32be(data, 44)? != 0x7f000000 {
        return Err(invalid("invalid LPCM marker"));
    }
    let rate = f64::from_be_bytes(data.get(32..40)
        .ok_or_else(|| invalid("truncated LPCM sample rate"))?.try_into().unwrap());
    if !rate.is_finite() || rate < 1.0 || rate > f64::from(u32::MAX) {
        return Err(invalid("invalid LPCM sample rate"));
    }
    let channels = u16::try_from(u32be(data, 40)?)
        .ok().filter(|&n| n != 0).ok_or_else(|| invalid("invalid LPCM channel count"))?;
    let bits = u32be(data, 48)?;
    let flags = u32be(data, 52)?;
    let bytes = u32be(data, 56)?;
    let frames = u32be(data, 60)?;
    if frames == 0 || bytes == 0 { return Err(invalid("invalid LPCM packet geometry")); }
    // Planar, unpacked, fractional-rate and unknown layouts need distinct
    // decoding semantics. Keep them skippable, never guess a packed waveform.
    if flags & !0x5f != 0 || flags & 8 == 0 || rate.fract() != 0.0 {
        return Ok(None);
    }
    let float = flags & 1 != 0;
    let signed = flags & 4 != 0;
    let big = flags & 2 != 0;
    let codec = match (float, signed, bits) {
        (true, false, 32) => *b"fl32",
        (true, false, 64) => *b"fl64",
        (false, false, 8) => *b"raw ",
        (false, true, 8 | 16 | 24 | 32) => if big { *b"twos" } else { *b"sowt" },
        _ => return Ok(None),
    };
    let expected = u64::from(channels) * u64::from(bits / 8) * u64::from(frames);
    if expected != u64::from(bytes) { return Err(invalid("invalid LPCM packet geometry")); }
    result.codec = codec;
    result.sample_rate = rate as u32;
    result.channels = channels;
    result.bit_depth = bits as u16;
    if float { result.configuration = vec![u8::from(!big)]; }
    Ok(Some(structure))
}

// Called only after audio_entry has admitted the version0/1 common fields.
fn audio_extensions_at(data: &[u8]) -> Result<usize> {
    let at = 28 + usize::from(u16be(data, 8)? == 1) * 16;
    if data.len() < at {
        return Err(invalid("truncated version-1 MP4 audio sample description"));
    }
    Ok(at)
}

fn audio_entry(data: &[u8], result: &mut Track) -> Result<bool> {
    if u16be(data, 8)? > 1 {
        return Ok(false);
    }
    result.channels = u16be(data, 16)?;
    result.bit_depth = u16be(data, 18)?;
    result.sample_rate = u32be(data, 24)? >> 16;
    Ok(true)
}

/// How much wider a coded pixel is than it is tall.
///
/// Two boxes can state it. `pasp` gives the shape of one stored pixel outright;
/// `tkhd` gives the size the track is drawn at, which for a picture set down
/// upright can differ from the coded size for no other reason. A writer that
/// knows both writes the same answer twice, and the pixel's own box is the one
/// that travels with the stream, so it is asked first; a writer that knows only
/// `tkhd` — which is how most non-square video is muxed — is still answered.
///
/// A quarter turn changes which coded edge the drawn width runs along, so the
/// coded size is turned the same way before the two are compared. A phone
/// recording of 1920×1080 coded pixels drawn at 1080×1920 is square, which is
/// what it is.
fn pixel_aspect(
    spacing: Option<(u32, u32)>,
    drawn: (u32, u32),
    rotation: u16,
    coded: (u32, u32),
) -> (u32, u32) {
    // Both boxes state the shape in the axes the picture is stored in, and the
    // player stretches the picture it is shown, which for a quarter turn is the
    // other way round.
    let quarter = rotation == 90 || rotation == 270;
    if let Some((h, v)) = spacing.filter(|(h, v)| *h != 0 && *v != 0) {
        let (h, v) = if quarter { (v, h) } else { (h, v) };
        return reduce_ratio(u64::from(h), u64::from(v));
    }
    // A writer that draws the track at exactly its coded size says nothing
    // about the shape of a pixel. That has to be heard as nothing before the
    // turn is taken into account, because turning a square pair of ratios
    // leaves the same answer only for a square picture: a 1920x1080 recording
    // drawn at 1920x1080 through a quarter turn would otherwise be read as
    // pixels more than three times as wide as they are tall.
    if u64::from(drawn.0) * u64::from(coded.1) == u64::from(drawn.1) * u64::from(coded.0) {
        return (1, 1);
    }
    let coded = if quarter { (coded.1, coded.0) } else { coded };
    if drawn.0 == 0 || drawn.1 == 0 || coded.0 == 0 || coded.1 == 0 {
        return (1, 1);
    }
    // (drawn width / coded width) over (drawn height / coded height), with the
    // fixed-point scale of the drawn size cancelling between the two.
    reduce_ratio(
        u64::from(drawn.0) * u64::from(coded.1),
        u64::from(drawn.1) * u64::from(coded.0),
    )
}

/// Which quarter turn makes the coded picture upright, read from the linear
/// part of `tkhd`'s transform: `m11`, `m12`, `m21`, `m22` in 16.16. A header
/// places a point with a row vector, so the coded corner `(x, y)` lands at
/// `(m11·x + m21·y, m12·x + m22·y)`, and the turn is whichever of the four
/// identity-sized matrices does that. A matrix that mirrors, scales or skews is
/// none of the four, and the picture is left as it was decoded rather than
/// guessed at.
fn rotation_from_matrix(linear: [i32; 4]) -> u16 {
    const UNIT: i32 = 0x0001_0000;
    if linear == [UNIT, 0, 0, UNIT] {
        0
    } else if linear == [0, UNIT, -UNIT, 0] {
        90
    } else if linear == [-UNIT, 0, 0, -UNIT] {
        180
    } else if linear == [0, -UNIT, UNIT, 0] {
        270
    } else {
        0
    }
}

/// Parse one `trak` into an indexable track, or `None` when it holds a format
/// this reader has no decoder for. Unplayable tracks are dropped before their
/// sample tables are built so a subtitle, timecode or ALAC track alongside the
/// picture costs nothing, the way it does in a player with a narrower codec set.
/// A track dropped for the coding its own entry names is recorded in `refused`
/// on the way out, so the caller knows which arm is missing.
fn parse_track(
    data: &[u8],
    mdats: &[Range<u64>],
    limit: usize,
    metadata_limit: usize,
    fragmented: bool,
    quicktime: bool,
    track_ids: &mut Vec<u32>,
    refused: &mut Vec<SkippedTrack>,
) -> Result<Option<(Track, u32, Option<u64>, Vec<bool>, Option<SamplePadding>)>> {
    let track = atoms(data)?;
    let tkhd = required(&track, b"tkhd")?;
    let narrow = version(tkhd, 1)? == 0;
    let flags = u32be(tkhd, 0)? & 0x00ff_ffff;
    let id = u32be(tkhd, if narrow { 12 } else { 20 })?;
    if id == 0 {
        return Err(invalid("zero MP4 track ID"));
    }
    // Track IDs belong to the movie namespace, even when no codec accepts
    // this track. Validate before any unsupported-track return.
    if track_ids.contains(&id) {
        return Err(invalid("duplicate track ID"));
    }
    track_ids.push(id);
    let duration = if narrow { u64::from(u32be(tkhd, 20)?) } else { u64be(tkhd, 28)? };
    let unknown = if narrow { u64::from(u32::MAX) } else { u64::MAX };
    let header_duration = (duration != 0 && duration != unknown).then_some(duration);
    // The transform that places the picture and the size it is drawn at, which
    // are the last fields of the header and whose place depends only on its
    // version. Both are 16.16, so the drawn size stays fixed-point here: the
    // ratio of two of them is the same whether or not the whole part is taken.
    let at = if narrow { 40 } else { 52 };
    // The transform, in the order the header lays it out: the linear part is
    // `m11`, `m12` on the first row and `m21`, `m22` on the second, so the two
    // off-diagonal terms are the ones that turn the picture.
    let linear = [
        u32be(tkhd, at)? as i32,
        u32be(tkhd, at + 4)? as i32,
        u32be(tkhd, at + 12)? as i32,
        u32be(tkhd, at + 16)? as i32,
    ];
    let rotation = rotation_from_matrix(linear);
    let drawn = (u32be(tkhd, at + 36)?, u32be(tkhd, at + 40)?);
    let mdia = atoms(required(&track, b"mdia")?)?;
    let mdhd = required(&mdia, b"mdhd")?;
    let (timescale, duration) = media_time(mdhd, 24)?;
    // mdhd uses all bits set, in its version's field width, for unknown.
    let duration_unknown = if version(mdhd, 1)? == 0 {
        duration == u64::from(u32::MAX)
    } else {
        duration == u64::MAX
    };
    let duration = if duration_unknown { 0 } else { duration };
    let language = extended_media_language(&mdia).or_else(|| media_language(mdhd, quicktime)).unwrap_or_default();
    let name = track_name(&track).unwrap_or_default();
    let handler: [u8; 4] = required(&mdia, b"hdlr")?
        .get(8..12)
        .ok_or_else(|| invalid("truncated MP4 handler"))?
        .try_into()
        .unwrap();
    let minf = atoms(required(&mdia, b"minf")?)?;
    // External data references must never turn packet offsets into arbitrary file access.
    let dinf = atoms(required(&minf, b"dinf")?)?;
    let dref = required(&dinf, b"dref")?;
    version(dref, 0)?;
    let references = atoms(
        dref.get(8..)
            .ok_or_else(|| invalid("truncated data references"))?,
    )?;
    // ISO files use `url `, QuickTime (macOS screen recordings) `alis`; either is
    // acceptable only with the self-contained flag and no external location.
    if references.is_empty()
        || u32be(dref, 4)? as usize != references.len()
        || references.iter().any(|reference| {
            !(reference.kind == *b"url " || reference.kind == *b"alis")
                || reference.data != [0, 0, 0, 1]
        })
    {
        return Err(invalid(
            "only self-contained MP4 data references are supported",
        ));
    }
    let stbl = atoms(required(&minf, b"stbl")?)?;
    let stsd = required(&stbl, b"stsd")?;
    version(stsd, 0)?;
    let entries = atoms(stsd.get(8..).ok_or_else(|| invalid("truncated sample description"))?)?;
    if entries.is_empty() || entries.len() != u32be(stsd, 4)? as usize {
        return Err(invalid("invalid sample description count"));
    }
    let entry = entries[0];
    let mut dependencies = Vec::new();
    let mut od_references = Vec::new();
    if let Some(tref) = optional(&track, b"tref")? {
        let references = atoms(tref)?;
        if let Some(mpod) = optional(&references, b"mpod")? {
            if handler != *b"odsm"
                || !mpod.len().is_multiple_of(4)
                || mpod.len() / 4 > usize::from(u16::MAX)
            {
                return Err(invalid("invalid MP4 mpod reference table"));
            }
            od_references
                .try_reserve_exact(mpod.len() / 4)
                .map_err(|_| invalid("MP4 OD reference allocation failed"))?;
            for at in (0..mpod.len()).step_by(4) {
                let id = u32be(mpod, at)?;
                if id == 0 {
                    return Err(invalid("zero MP4 mpod track ID"));
                }
                od_references.push(id);
            }
        }
        if let Some(dpnd) = optional(&references, b"dpnd")? {
            if !dpnd.len().is_multiple_of(4) {
                return Err(invalid("invalid MP4 dpnd table length"));
            }
            dependencies
                .try_reserve_exact(dpnd.len() / 4)
                .map_err(|_| invalid("MP4 dependency allocation failed"))?;
            for at in (0..dpnd.len()).step_by(4) {
                let id = u32be(dpnd, at)?;
                if id == 0 {
                    return Err(invalid("zero MP4 dependency track ID"));
                }
                dependencies.push(id);
            }
        }
    }
    let mut result = Track {
        dependencies,
        od_references,
        sample_descriptions: Vec::new(),
        id,
        handler,
        codec: entry.kind,
        name,
        language,
        timescale,
        duration,
        width: 0,
        height: 0,
        channels: 0,
        sample_rate: 0,
        bit_depth: 0,
        configuration: Vec::new(),
        edits: Vec::new(),
        samples: SampleIndex::Expanded(Vec::new()),
        pixel_aspect: (1, 1),
        rotation: 0,
        colour: ColourDescription::default(),
        hdr: HdrMetadata::default(),
    };
    let name = std::mem::take(&mut result.name);
    let language = std::mem::take(&mut result.language);
    let template = result.clone();
    let mut descriptions = Vec::new();
    let mut represented = Vec::new();
    represented.try_reserve_exact(entries.len())
        .map_err(|_| invalid("MP4 description recognition allocation failed"))?;
    let mut supported = false;
    let mut unknown_codec = None;
    for entry in entries {
        let mut rejected = Vec::new();
        if let Some(parsed) = parse_sample_entry(entry, template.clone(), &mut rejected, drawn, rotation, references.len())? {
            descriptions.push(SampleDescription::from_track(&parsed));
            represented.push(true);
            if !supported { result = parsed; supported = true; }
        } else if handler == *b"vide" || handler == *b"soun" || text_handler(&handler) {
            // An unreferenced SampleEntry must not hide the supported entries.
            // Its common header/data reference was validated above; the unknown
            // codec's payload stays opaque and is never supplied to a decoder.
            unknown_codec.get_or_insert(entry.kind);
            let mut opaque = template.clone();
            opaque.codec = entry.kind;
            descriptions.push(SampleDescription::from_track(&opaque));
            represented.push(false);
        } else {
            refused.extend(rejected);
            return Ok(None);
        }
    }
    if !supported {
        if let Some(codec) = unknown_codec { refused.push(SkippedTrack {handler, codec}); }
        return Ok(None);
    }
    result.name = name;
    result.language = language;
    result.sample_descriptions = descriptions;
    // A fragmented track may still carry initial samples in `moov/stbl` before
    // `moof` fragments append to the same track (ISO/IEC 14496-12:2015, 8.8.4),
    // and even an empty init `stbl` must pass structural validation.
    let Some(index) = sample_index(&stbl, &result.codec, result.channels, &result.sample_descriptions, mdats, limit, metadata_limit, fragmented)? else {
        return Ok(None);
    };
    // STTS validation already confines zero deltas to its final run. After
    // grouping legacy MACE samples into packets, zeros still form a suffix;
    // a zero penultimate packet means the permitted single tail was exceeded.
    // Check indexed units so one six-sample MACE tail block remains valid.
    let nonterminal_zero = match &index {
        SampleIndex::Expanded(samples) => samples.len().checked_sub(2)
            .and_then(|i| samples.get(i)).is_some_and(|sample| sample.duration == 0),
        SampleIndex::Uniform(uniform) => uniform.count > 1 && uniform.duration == 0,
    };
    if nonterminal_zero { return Err(invalid("invalid decode-time run")); }
    result.samples = index;
    let padding = sample_padding_table(&stbl, &result.samples)?;
    if duration_unknown && !result.samples.is_empty() {
        let last = result.samples.get(result.samples.len() - 1)
            .ok_or_else(|| invalid("MP4 duration sample is unavailable"))?;
        result.duration = last.dts.checked_add(u64::from(last.duration))
            .ok_or_else(|| invalid("MP4 media duration overflow"))?;
    }
    if let Some(edts) = optional(&track, b"edts")? {
        let children = atoms(edts)?;
        let elst = required(&children, b"elst")?;
        let v = version(elst, 1)?;
        let edit_flags = u32be(elst, 0)? & 0x00ff_ffff;
        if edit_flags & !1 != 0 {
            return Err(invalid("reserved MP4 edit-list flags"));
        }
        if edit_flags & 1 != 0 {
            return Err(unsupported("looping MP4 edits are not implemented"));
        }
        let stride = if v == 0 { 12 } else { 20 };
        let count = table(elst, stride, 1024)?;
        if count == 0 {
            return Err(invalid("empty MP4 elst box"));
        }
        for i in 0..count {
            let at = 8 + i * stride;
            let (duration, media_time, rate_at) = if v == 0 {
                (
                    u64::from(u32be(elst, at)?),
                    i64::from(u32be(elst, at + 4)? as i32),
                    at + 8,
                )
            } else {
                (u64be(elst, at)?, u64be(elst, at + 8)? as i64, at + 16)
            };
            let open_media = fragmented && count == 1 && media_time >= 0;
            if (duration == 0 && !open_media) || media_time < -1 || u32be(elst, rate_at)? != 0x0001_0000 {
                return Err(invalid("unsupported MP4 edit rate, duration or media time"));
            }
            result.edits.push(Edit {
                duration,
                media_time,
            });
        }
    }
    Ok(Some((result, flags, header_duration, represented, padding)))
}

fn record_padding(slot: &mut Option<SamplePadding>, index: usize, bits: u8) -> Result<()> {
    if slot.is_none() && bits == 0 {
        return Ok(());
    }
    if slot.is_none() {
        let mut packed = Vec::new();
        packed
            .try_reserve_exact(index.div_ceil(2))
            .map_err(|_| invalid("MP4 padding allocation failed"))?;
        packed.resize(index.div_ceil(2), 0);
        *slot = Some(SamplePadding {
            count: index,
            packed,
        });
    }
    let padding = slot.as_mut().unwrap();
    if padding.count != index {
        return Err(invalid("MP4 fragment padding index mismatch"));
    }
    if index % 2 == 0 {
        padding
            .packed
            .try_reserve(1)
            .map_err(|_| invalid("MP4 padding allocation failed"))?;
        padding.packed.push(bits << 4);
    } else {
        // A padb with an odd count has an unused low nibble, not a sample.
        let last = padding.packed.last_mut().unwrap();
        *last = (*last & 0xf0) | bits;
    }
    padding.count += 1;
    Ok(())
}

fn sample_padding_table(stbl: &[Atom<'_>], samples: &SampleIndex) -> Result<Option<SamplePadding>> {
    let Some(data) = optional(stbl, b"padb")? else {
        return Ok(None);
    };
    if u32be(data, 0)? != 0 {
        return Err(invalid("unsupported MP4 padding version or flags"));
    }
    let count = u32be(data, 4)? as usize;
    let sizes = required(stbl, b"stsz")?;
    if count != u32be(sizes, 8)? as usize {
        return Err(invalid(
            "MP4 padding sample count disagrees with size table",
        ));
    }
    if data.len().checked_sub(8) != Some(count.div_ceil(2)) {
        return Err(invalid("invalid MP4 padding table length"));
    }
    if data[8..].iter().any(|b| b & 0x88 != 0) {
        return Err(invalid("nonzero MP4 padding reserved bits"));
    }
    let mut packed = Vec::new();
    packed
        .try_reserve_exact(data.len() - 8)
        .map_err(|_| invalid("MP4 padding allocation failed"))?;
    packed.extend_from_slice(&data[8..]);
    let padding = SamplePadding { count, packed };
    if samples.len() != count {
        // Block-indexed legacy PCM/MACE may group original table rows. Zero
        // padding needs no remapping; nonzero bit spans need coded-unit support.
        if (0..count).any(|i| padding.get(i) != 0) {
            return Err(unsupported(
                "MP4 padding on grouped audio units is not implemented",
            ));
        }
        return Ok(None);
    }
    for index in 0..count {
        let size = samples
            .get(index)
            .ok_or_else(|| invalid("MP4 padding sample index out of range"))?
            .size;
        if u64::from(padding.get(index)) > u64::from(size) * 8 {
            return Err(invalid("MP4 sample padding exceeds stored bits"));
        }
    }
    Ok(Some(padding))
}

fn text_handler(handler: &[u8; 4]) -> bool {
    matches!(handler, b"sbtl" | b"text" | b"subt")
}
fn supported_text_entry(handler: &[u8; 4], codec: &[u8; 4]) -> bool {
    matches!((handler, codec),
        (b"sbtl" | b"text" | b"subt", b"tx3g") | (b"text", b"text"))
}

fn parse_sample_entry(entry: Atom<'_>, mut result: Track, refused: &mut Vec<SkippedTrack>, drawn: (u32, u32), rotation: u16, reference_count: usize) -> Result<Option<Track>> {
    // Every catalog entry was validated as referring to this same file.
    // Sample entries still require a nonzero, in-range one-based index,
    // including opaque descriptions that no sample currently selects.
    let reference = usize::from(u16be(entry.data, 6)?);
    if reference == 0 || reference > reference_count {
        return Err(invalid("invalid sample data reference"));
    }
    let handler = result.handler;
    result.codec = entry.kind;
    // The byte offset the entry's child atoms start at, and which of them holds
    // the codec configuration; PCM has none, its entry is the whole description.
    let (config_at, config_kind) = match (&handler, &entry.kind) {
        (b"vide", b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"vp09" | b"av01") => {
            result.width = u16be(entry.data, 24)?;
            result.height = u16be(entry.data, 26)?;
            if result.width == 0 || result.height == 0 {
                return Err(invalid("zero video dimensions"));
            }
            (
                78,
                Some(match &entry.kind {
                    b"avc1" | b"avc3" => b"avcC",
                    b"hvc1" | b"hev1" => b"hvcC",
                    b"vp09" => b"vpcC",
                    b"av01" => b"av1C",
                    _ => unreachable!(),
                }),
            )
        }
        // Historical QuickTime v0 sometimes spells classic raw/twos PCM as
        // NONE or zero. Wider/newer/compressed meanings are ambiguous, so only
        // normalize the classic mono/stereo8/16-bit uncompressed form.
        (b"soun", b"NONE" | b"\0\0\0\0") => {
            if u16be(entry.data,8)? != 0 || u16be(entry.data,20)? != 0
                || u16be(entry.data,22)? != 0 { return Ok(None); }
            audio_entry(entry.data,&mut result)?;
            if !matches!(result.bit_depth,8|16) { return Ok(None); }
            if result.channels == 0 { return Err(invalid("zero classic QuickTime PCM channel count")); }
            if result.sample_rate == 0 { return Err(invalid("zero classic QuickTime PCM sample rate")); }
            if result.channels > 2 { return Ok(None); }
            result.codec = if result.bit_depth == 8 { *b"raw " } else { *b"twos" };
            (entry.data.len(),None)
        }
        (b"soun", b"lpcm") => {
            let Some(at) = lpcm_v2_entry(entry.data, &mut result)? else { return Ok(None); };
            (at, None)
        }
        (b"odsm", b"mp4s") => (8, Some(b"esds")),
        (b"soun", b"mp4a") => {
            match u16be(entry.data, 8)? {
                0 => {
                    audio_entry(entry.data, &mut result)?;
                    (28, Some(b"esds"))
                }
                1 => {
                    audio_entry(entry.data, &mut result)?;
                    if entry.data.len() < 44 { return Err(invalid("truncated AAC version-1 sample description")); }
                    (44, Some(b"esds"))
                }
                2 => {
                    if u32be(entry.data, 28)? != 72 || u32be(entry.data, 44)? != 0x7f000000 {
                        return Err(invalid("invalid AAC version-2 sample description"));
                    }
                    let rate = f64::from_be_bytes(entry.data.get(32..40)
                        .ok_or_else(|| invalid("truncated AAC sample rate"))?.try_into().unwrap());
                    if !rate.is_finite() || rate < 1.0 || rate > f64::from(u32::MAX) || rate.fract() != 0.0 {
                        return Err(invalid("invalid AAC version-2 sample rate"));
                    }
                    result.sample_rate = rate as u32;
                    result.channels = u16::try_from(u32be(entry.data, 40)?)
                        .ok().filter(|n| *n > 0).ok_or_else(|| invalid("invalid AAC channel count"))?;
                    (64, Some(b"esds"))
                }
                _ => return Ok(None),
            }
        }
        // Sample-addressable linear or G.711 PCM. Companded samples occupy one
        // coded byte per channel; stsz states coded bytes, not sampleSize bits.
        // Linear PCM, as QuickTime writes it for a screen recording: the
        // Integer tags sowt/twos state byte order directly. Float and in24/in32
        // entries use enda, usually nested in wave; absent enda defaults to big
        // endian. Preserve its normalized flag for both export and playback.
        (b"soun", codec) if is_sample_audio(codec) => {
            if !audio_entry(entry.data, &mut result)? {
                return Ok(None);
            }
            if matches!(codec, b"in24" | b"in32" | b"fl32" | b"fl64") {
                let at = usize::from(u16be(entry.data, 8)? != 0) * 16 + 28;
                let children = atoms(entry.data.get(at..).ok_or_else(|| invalid("short PCM description"))?)?;
                let nested_enda = if let Some(wave) = optional(&children,b"wave")? {
                    optional(&atoms(wave)?,b"enda")?
                } else { None };
                // An unrelated wave extension must not hide the direct byte order.
                // Keep the existing nested precedence when that field is present.
                let enda = match nested_enda {
                    Some(data) => Some(data),
                    None => optional(&children,b"enda")?,
                };
                let little = match enda {Some(data) => u16be(data,0)?, None => 0};
                if little > 1 {return Err(invalid("invalid PCM enda byte order"));}
                result.configuration = vec![little as u8];
                if codec == b"in24" {result.bit_depth=24;}
                if codec == b"in32" {result.bit_depth=32;}
            }
            (entry.data.len(), None)
        }
        // ADPCM. Apple's `ima4` needs nothing beyond the entry's own fields: its
        // block is fixed by the format. Microsoft's two spellings are read in
        // blocks whose length only the `wave` record states, so a track without
        // one goes by unfound rather than by a length this reader makes up.
        (b"soun", codec) if is_adpcm(codec) => {
            if !audio_entry(entry.data, &mut result)? {
                return Ok(None);
            }
            // A version 1 description, which is how a QuickTime writer spells
            // these, puts sixteen bytes of its own between the sample rate and
            // the atoms; version 0 goes straight to them.
            let at = usize::from(u16be(entry.data, 8)? != 0) * 16 + 28;
            result.configuration = wave_record(entry.data, at, entry.kind).unwrap_or_default();
            (entry.data.len(), None)
        }
        // Apple MACE: the entry's own fields are the whole description, as with PCM.
        // What the fourcc adds is the block - two bytes a channel for 3-to-1, one for
        // 6-to-1, six samples for either - which no field of the entry states, and
        // which is why a track of this coding is indexed in blocks rather than in the
        // samples its `stsz` counts: measured over the shipped take, that table states
        // one byte for each of 630 630 entries where the 420 420 bytes of data are
        // 105 105 blocks of four. The reference coalesces those blocks into packets of
        // up to 1020 samples, which is a demuxer's convenience rather than a fact of
        // the coding; this reader hands one block a packet, and measures the take's
        // decoded output as identical either way.
        (b"soun", codec) if is_mace(codec) => {
            if !audio_entry(entry.data, &mut result)? {
                return Ok(None);
            }
            (entry.data.len(), None)
        }
        // Apple Lossless: the entry's own `alac` box, nested where an `esds` would
        // sit, holds the geometry every frame is measured against. Its first four
        // bytes are the cookie's version, which says nothing a decoder needs, so
        // the setup data handed on starts at the frame length - the same 24 bytes a
        // Matroska track carries as `A_ALAC` private data.
        (b"soun", b"alac") => {
            if !audio_entry(entry.data, &mut result)? {
                return Ok(None);
            }
            (audio_extensions_at(entry.data)?, Some(b"alac"))
        }
        // E-AC-3 dec3 carries a stable per-programme union of dependent
        // speaker locations. Retain it even when packet zero uses fewer roles.
        // Older writers without dec3 retain packet-probed playback.
        (b"soun", b"ec-3") => {
            if !audio_entry(entry.data, &mut result)? { return Ok(None); }
            let at = audio_extensions_at(entry.data)?;
            let children = atoms(&entry.data[at..])?;
            if let Some(config) = optional(&children, b"dec3")? {
                result.configuration = config.to_vec();
            }
            (entry.data.len(), None)
        }
        (b"soun", b"ac-3") => {
            if !audio_entry(entry.data, &mut result)? {
                return Ok(None);
            }
            (entry.data.len(), None)
        }
        // A text subtitle: `tx3g`, which is what a muxer writes for a track
        // whose handler calls itself a subtitle (`sbtl`), plain text (`text`) or
        // MPEG-4 text (`subt`). The sample entry describes how the letters are
        // drawn, none of which this player asks; the samples are the lines
        // themselves, so the entry is the whole description here too.
        // QuickTime chapter text shares the common-entry handling, while its
        // own consumers interpret its packets. Keep the supported set in one
        // predicate with post-fragment text validation.
        (handler, codec) if supported_text_entry(handler, codec) => (entry.data.len(), None),
        // The entry was read right through and says what it codes; there is only
        // no arm here for that coding, which is a gap of a different kind from a
        // box this reader could not parse.
        _ => {
            refused.push(SkippedTrack {
                handler,
                codec: entry.kind,
            });
            return Ok(None);
        }
    };
    let configs = atoms(
        entry
            .data
            .get(config_at.min(entry.data.len())..)
            .ok_or_else(|| invalid("truncated sample entry"))?,
    )?;
    if let Some(kind) = config_kind {
        let nested;
        let atom = if kind == b"esds" && optional(&configs, kind)?.is_none() {
            nested = atoms(required(&configs, b"wave")?)?;
            required(&nested, kind)?
        } else { required(&configs, kind)? };
        // An ALAC cookie opens with four bytes of its own version, which a Matroska
        // track leaves out; past them both spell the same fields.
        let at = usize::from(kind == b"alac") * 4;
        result.configuration = atom.get(at..).unwrap_or_default().to_vec();
        // The AAC bitstream config defines decoded geometry. QuickTime/ISO
        // sample entries may retain a generic stereo declaration for mono AAC.
        if result.codec == *b"mp4a"
            && let Ok(asc) = mp4_aac_specific_config(&result.configuration)
                && let Ok(config) = Mp4AudioSpecificConfig::parse(asc) {
                    result.sample_rate = config.resolve_output_rate(result.sample_rate).unwrap_or_else(|_| config.output_sample_rate());
                    result.channels = u16::from(config.output_channels());
                }
    }
    let spacing = match optional(&configs, b"pasp")? {
        Some(payload) => {
            if payload.len() != 8 {
                return Err(invalid("invalid MP4 pixel-aspect box size"));
            }
            Some((u32be(payload, 0)?, u32be(payload, 4)?))
        }
        None => None,
    };
    if let Some(colr) = optional(&configs, b"colr")?
        && let Some(description) = colr_description(colr)
    {
        result.colour = description;
    }
    // The two HDR blocks hold the payload an HEVC SEI message would carry, box
    // header and all, so the same decoders read them. A track can state either,
    // both, or none, and `merge` keeps whichever half each one knows.
    for kind in [*b"mdcv", *b"ccll"] {
        let decode = if kind == *b"mdcv" {
            HdrMetadata::from_mdcv
        } else {
            HdrMetadata::from_clli
        };
        if let Some(payload) = optional(&configs, &kind)?
            && let Some(metadata) = decode(payload)
        {
            result.hdr.merge(metadata);
        }
    }
    result.rotation = rotation;
    result.pixel_aspect = pixel_aspect(
        spacing,
        drawn,
        rotation,
        (u32::from(result.width), u32::from(result.height)),
    );
    Ok(Some(result))
}

// Separate ESC transport may carry an explicitly empty AU. This is not an
// omitted sample or an invitation to feed empty byte packets to ordinary AAC.
fn empty_esc_description(d: &SampleDescription) -> bool {
    d.codec == *b"mp4a"
        && mp4_aac_specific_config(&d.configuration)
            .is_ok_and(|asc| Mp4AudioSpecificConfig::parse(asc).is_ok_and(|c| c.separate_esc))
}

/// The sample tables of one track collapsed into an index, or `None` when the
/// track holds more index than the budget allows.
///
/// An uncompressed audio track states one size for every frame in `stsz` and
/// one length for every frame in a single `stts` run, so frame `n` of a chunk
/// starts `n * size` past the chunk offset and `n * length` past the run's
/// start. Indexing that as a record per chunk instead of a record per frame is
/// what lets a long recording be played at all: five minutes of 48 kHz stereo
/// PCM is 13 million frames, which as per-frame records cost 529 MB of index
/// against the 861 bytes of header the file actually carries.
///
/// A MACE track is indexed the same way over blocks rather than frames, since
/// its packets are blocks and its tables count samples; `channels` is what the
/// coding needs to size a block.
fn sample_index(
    stbl: &[Atom<'_>],
    codec: &[u8; 4],
    channels: u16,
    descriptions: &[SampleDescription],
    mdats: &[Range<u64>],
    limit: usize,
    metadata_limit: usize,
    fragmented: bool,
) -> Result<Option<SampleIndex>> {
    // Only interpreted sample tables have these reserved flag fields. Keep
    // stz2's existing combined flags/reserved-field validation and diagnostic.
    for atom in stbl {
        if matches!(&atom.kind, b"stsd" | b"stts" | b"ctts" | b"stsc"
            | b"stsz" | b"stco" | b"co64" | b"stss")
            && u32be(atom.data, 0)? & 0x00ff_ffff != 0
        {
            return Err(invalid("reserved MP4 sample-table flags"));
        }
    }
    let regular = optional(stbl, b"stsz")?;
    let compact = optional(stbl, b"stz2")?;
    let sizes = match (regular, compact) {
        (Some(table), None) | (None, Some(table)) => table,
        (None, None) => required(stbl, b"stsz")?,
        (Some(_), Some(_)) => return Err(invalid("expected exactly one MP4 sample-size table")),
    };
    version(sizes, 0)?;
    let (fixed_size, field_size) = if compact.is_some() {
        if u32be(sizes, 0)? != 0 || u32be(sizes, 4)? & 0xffff_ff00 != 0 {
            return Err(invalid("reserved MP4 compact sample-size fields"));
        }
        let field = u32be(sizes, 4)? as u8;
        if !matches!(field, 4 | 8 | 16) {
            return Err(invalid("invalid MP4 compact sample-size field width"));
        }
        (0, field)
    } else {
        (u32be(sizes, 4)?, 32)
    };
    let count = u32be(sizes, 8)? as usize;
    if !fragmented && count == 0 {
        return Err(invalid("empty MP4 sample table"));
    }
    let expected = if fixed_size == 0 {
        match field_size {
            4 => Some(count / 2 + count % 2),
            8 => Some(count),
            16 => count.checked_mul(2),
            _ => count.checked_mul(4),
        }
            .and_then(|n| n.checked_add(12))
    } else {
        Some(12)
    };
    if expected != Some(sizes.len()) {
        return Err(invalid("invalid sample-size table"));
    }
    if compact.is_some() && field_size == 4 && count % 2 == 1
        && sizes.last().is_some_and(|byte| byte & 15 != 0)
    {
        return Err(invalid("nonzero MP4 compact sample-size padding"));
    }
    let size_at = |index: usize| -> Result<u32> {
        if index >= count {
            return Err(invalid("MP4 sample-size index out of range"));
        }
        if fixed_size != 0 { return Ok(fixed_size); }
        Ok(match field_size {
            4 => u32::from((sizes[12 + index / 2] >> if index % 2 == 0 { 4 } else { 0 }) & 15),
            8 => u32::from(sizes[12 + index]),
            16 => u32::from(u16be(sizes, 12 + index * 2)?),
            _ => return u32be(sizes, 12 + index * 4),
        })
    };
    let stts = required(stbl, b"stts")?;
    version(stts, 0)?;
    let mut timing = Vec::new();
    let mut timed = 0usize;
    let runs = table(stts, 8, count)?;
    for i in 0..runs {
        let run = u32be(stts, 8 + i * 8)? as usize;
        let delta = u32be(stts, 12 + i * 8)?;
        // The last run of a table may state no length at all: a muxer that ends
        // a track with a sample of its own duration nothing says so, and no
        // later sample needs the gap. A zero in the middle would put two
        // samples at one instant, which is refused.
        if run == 0 || run > count - timed || (delta == 0 && i + 1 < runs) {
            return Err(invalid("invalid decode-time run"));
        }
        timed += run;
        timing.push((run, delta));
    }
    if timed != count {
        return Err(invalid("decode-time count differs from sample count"));
    }
    // Index units follow descriptions selected by STSC, not dormant catalog
    // entries. Resolve only mapping rows here; the ordinary chunk walker still
    // validates order, coverage, unit divisibility and every byte extent.
    let mapping = required(stbl, b"stsc")?;
    version(mapping, 0)?;
    let mut primary: Option<&SampleDescription> = None;
    let mut selected_mace = false;
    let mut changing_units = false;
    for row in 0..table(mapping, 12, count)? {
        let description = u32be(mapping, 16 + row * 12)?.checked_sub(1)
            .and_then(|i| descriptions.get(i as usize))
            .ok_or_else(|| invalid("invalid sample-to-chunk mapping"))?;
        let first = primary.get_or_insert(description);
        changing_units |= description.codec != first.codec || description.channels != first.channels;
        selected_mace |= is_mace(&description.codec);
    }
    let codec = primary.map_or(codec, |description| &description.codec);
    let channels = primary.map_or(channels, |description| description.channels);
    // MACE's block index does not visit each raw sample size. Compact size
    // entries must still be validated before selecting that representation.
    if compact.is_some() && descriptions.iter().any(|d| is_mace(&d.codec)) {
        for index in 0..count {
            if size_at(index)? == 0 { return Err(invalid("zero MP4 sample size")); }
        }
    }
    if count != 0 && selected_mace
        && (changing_units
            || fragmented || timing.len() != 1 || optional(stbl,b"ctts")?.is_some() || optional(stbl,b"stss")?.is_some())
    {
        return changing_mace_index(stbl, descriptions, count, timing, mdats, limit, metadata_limit, size_at).map(Some);
    }
    // Everything the compact form would have to guess is a table it refuses to
    // read alongside it: varying sizes, a second frame length, a composition
    // shift, or a subset of frames worth restarting from.
    //
    // The unit the compact form indexes in is one frame for a table that states
    // a frame's whole size, which uncompressed PCM does. A MACE track's table
    // states something else: measured over the shipped takes, `stsz` counts one
    // entry per coded sample - 630 630 of them at one byte each in the 3-to-1
    // movie, 17 856 in the 6-to-1 one - and `stts` runs the same count at one
    // tick, while the data is blocks of six samples costing four bytes and one.
    // So the unit there is the block, sized and timed by the coding; the chunks
    // divide into it exactly in both takes, as they must for the reference's own
    // reading of the same tables.
    // Compact tables spell every size, even when PCM frames are all equal.
    // Preserve the existing chunk-sized uniform index and its sample budget
    // without materializing one size/index record for every PCM frame.
    let mut uniform_size = fixed_size;
    if compact.is_some() && !fragmented && is_sample_audio(codec) && count != 0 {
        let candidate = size_at(0)?;
        let mut constant = candidate != 0;
        for index in 1..count {
            if size_at(index)? != candidate { constant = false; break; }
        }
        if constant { uniform_size = candidate; }
    }
    let unit = if fragmented {
        None
    } else if is_sample_audio(codec) && uniform_size != 0 {
        Some((1, usize::try_from(uniform_size).unwrap_or(usize::MAX)))
    } else {
        mace_block(codec, channels)
    };
    let Some((samples_per_unit, bytes_per_unit)) = unit else {
        return expanded_index(stbl, codec, descriptions, count, timing, limit, metadata_limit, size_at, mdats);
    };
    if bytes_per_unit == 0 { return Err(invalid("zero MP4 sample size")); }
    if timing.len() == 1 && optional(stbl, b"ctts")?.is_none() && optional(stbl, b"stss")?.is_none()
    {
        let units = match count.checked_div(samples_per_unit) {
            Some(units) if count.is_multiple_of(samples_per_unit) => units,
            _ => return Err(invalid("sample count is not a whole number of blocks")),
        };
        let ticks = u64::from(timing[0].1)
            .checked_mul(u64::try_from(samples_per_unit).unwrap_or(u64::MAX))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid("block duration overflow"))?;
        let chunk_bytes = |_: usize, units: usize, _: u32| {
            u64::try_from(units)
                .ok()
                .and_then(|n| n.checked_mul(u64::try_from(bytes_per_unit).unwrap_or(u64::MAX)))
                .ok_or_else(|| invalid("chunk size overflow"))
        };
        let runs = chunk_runs(stbl, units, mdats, samples_per_unit, chunk_bytes)?;
        let index = SampleIndex::Uniform(UniformIndex {
            bytes_per_frame: u32::try_from(bytes_per_unit)
                .map_err(|_| invalid("block size exceeds a frame's byte count"))?,
            duration: ticks,
            count: units,
            runs,
        });
        if index.cost() > limit {
            return Ok(None);
        }
        return Ok(Some(index));
    }
    expanded_index(stbl, codec, descriptions, count, timing, limit, metadata_limit, size_at, mdats)
}

/// QuickTime MACE counts six decoded samples per encoded block; other entries
/// count packets or PCM frames. Resolve that unit and byte size per chunk.
fn changing_mace_index(
    stbl: &[Atom<'_>],
    descriptions: &[SampleDescription],
    count: usize,
    timing: Vec<(usize, u32)>,
    mdats: &[Range<u64>],
    limit: usize,
    metadata_limit: usize,
    size_at: impl Fn(usize) -> Result<u32>,
) -> Result<SampleIndex> {
    let index_bytes = count
        .checked_mul(std::mem::size_of::<Sample>())
        .ok_or_else(|| invalid("MP4 sample index size overflow"))?;
    if index_bytes > metadata_limit {
        return Err(invalid("MP4 sample index exceeds metadata budget"));
    }
    let geometry = |d: u32| {
        mace_block(
            &descriptions[d as usize - 1].codec,
            descriptions[d as usize - 1].channels,
        )
    };
    let units = |d: u32| geometry(d).map_or(1, |g| g.0);
    let size = |d: u32, raw: usize| -> Result<u32> {
        let bytes = if let Some((_, bytes)) = geometry(d) {
            u32::try_from(bytes).map_err(|_| invalid("MACE block size overflow"))?
        } else {
            size_at(raw)?
        };
        if bytes == 0 && !descriptions.get(d as usize - 1).is_some_and(empty_esc_description) {
            return Err(invalid("zero MP4 sample size"));
        }
        Ok(bytes)
    };
    let runs = chunk_runs_with_units(stbl, count, mdats, units, |_, raw, n, d| {
        if geometry(d).is_some() {
            (n as u64)
                .checked_mul(u64::from(size(d, raw)?))
                .ok_or_else(|| invalid("MACE chunk size overflow"))
        } else {
            (raw..raw + n).try_fold(0u64, |total, i| {
                total
                    .checked_add(u64::from(size(d, i)?))
                    .ok_or_else(|| invalid("chunk size overflow"))
            })
        }
    })?;
    let blocks = runs.last().map_or(0, |r| r.first + r.frames);
    if blocks > limit {
        return Err(invalid("MP4 sample count exceeds budget"));
    }
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(blocks)
        .map_err(|_| invalid("MACE index allocation failed"))?;
    let mut timing = timing.into_iter();
    let (mut remaining, mut delta) = timing.next().unwrap_or((0, 0));
    let mut dts = 0u64;
    let mut raw = 0usize;
    for run in runs {
        let unit = units(run.description_index);
        let mut offset = run.offset;
        for _ in 0..run.frames {
            let bytes = size(run.description_index, raw)?;
            let mut duration = 0u32;
            for _ in 0..unit {
                if remaining == 0 {
                    (remaining, delta) = timing
                        .next()
                        .ok_or_else(|| invalid("missing MACE sample timing"))?;
                }
                duration = duration
                    .checked_add(delta)
                    .ok_or_else(|| invalid("MACE block duration overflow"))?;
                remaining -= 1;
            }
            samples.push(Sample {
                description_index: run.description_index,
                offset,
                size: bytes,
                dts,
                pts: i64::try_from(dts).map_err(|_| invalid("MACE timestamp overflow"))?,
                duration,
                sync: true,
            });
            raw += unit;
            offset = offset
                .checked_add(u64::from(bytes))
                .ok_or_else(|| invalid("MACE block offset overflow"))?;
            dts = dts
                .checked_add(u64::from(duration))
                .ok_or_else(|| invalid("MACE timestamp overflow"))?;
        }
    }
    if let Some(ctts) = optional(stbl, b"ctts")? {
        let v = version(ctts, 1)?;
        let mut at = 0usize;
        let mut raw = 0usize;
        let entries = table(ctts, 8, count)?;
        let mut i = 0;
        while i < entries {
            let mut n = u32be(ctts, 8 + i * 8)? as usize;
            let value = u32be(ctts, 12 + i * 8)?;
            if n == 0 || n > count - raw {
                return Err(invalid("MACE composition run must cover whole blocks"));
            }
            i += 1;
            // CTTS rows compress consecutive equal offsets; their boundaries
            // need not coincide with codec blocks. Only an actual offset
            // change inside a block is unrepresentable by one packet PTS.
            while i < entries && u32be(ctts, 12 + i * 8)? == value {
                let next = u32be(ctts, 8 + i * 8)? as usize;
                if next == 0 || next > count - raw - n {
                    return Err(invalid("MACE composition run must cover whole blocks"));
                }
                n += next;
                i += 1;
            }
            let end = raw + n;
            let shift = if v == 1 {
                i64::from(value as i32)
            } else {
                i64::from(value)
            };
            while raw < end {
                let sample = samples
                    .get_mut(at)
                    .ok_or_else(|| invalid("MACE composition count differs from sample count"))?;
                raw += units(sample.description_index);
                if raw > end {
                    return Err(invalid("MACE composition run must cover whole blocks"));
                }
                sample.pts = sample
                    .pts
                    .checked_add(shift)
                    .ok_or_else(|| invalid("MACE composition timestamp overflow"))?;
                at += 1;
            }
        }
        if raw != count {
            return Err(invalid("MACE composition count differs from sample count"));
        }
    }
    if let Some(stss) = optional(stbl, b"stss")? {
        version(stss, 0)?;
        for sample in &mut samples {
            sample.sync = false;
        }
        let mut previous = 0usize;
        let mut raw = 0usize;
        let mut at = 0usize;
        for i in 0..table(stss, 4, count)? {
            let n = u32be(stss, 8 + i * 4)? as usize;
            if n <= previous || n > count {
                return Err(invalid("MACE sync index must select a block start"));
            }
            while raw < n - 1 {
                raw += units(samples[at].description_index);
                at += 1;
            }
            if raw != n - 1 {
                return Err(invalid("MACE sync index must select a block start"));
            }
            samples[at].sync = true;
            previous = n;
        }
    }
    Ok(SampleIndex::Expanded(samples))
}

/// The per-sample form: one record for every entry the sample tables count,
/// which is the only shape a track with varying sizes, a composition shift or
/// reference pictures can take.
fn expanded_index(
    stbl: &[Atom<'_>],
    codec: &[u8; 4],
    descriptions: &[SampleDescription],
    count: usize,
    timing: Vec<(usize, u32)>,
    limit: usize,
    metadata_limit: usize,
    size_at: impl Fn(usize) -> Result<u32>,
    mdats: &[Range<u64>],
) -> Result<Option<SampleIndex>> {
    if count > limit {
        // A PCM frame costs an index entry each, so a long recording of it can
        // be over budget for a reason no compressed track is. Leaving such a
        // track out costs only the sound a reader without PCM support would not
        // have played anyway; refusing the file would cost the picture beside
        // it. The uniform form is what most such tracks use now.
        if is_sample_audio(codec) {
            return Ok(None);
        }
        return Err(invalid("MP4 sample count exceeds budget"));
    }
    let index_bytes = count
        .checked_mul(std::mem::size_of::<Sample>())
        .ok_or_else(|| invalid("MP4 sample index size overflow"))?;
    if index_bytes > metadata_limit {
        return Err(invalid("MP4 sample index exceeds metadata budget"));
    }
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(count)
        .map_err(|_| invalid("sample index allocation failed"))?;
    let may_have_empty_esc = descriptions.iter().any(empty_esc_description);
    for index in 0..count {
        let size = size_at(index)?;
        if size == 0 && !may_have_empty_esc {
            return Err(invalid("zero MP4 sample size"));
        }
        samples.push(Sample {
            description_index: 1,
            offset: 0,
            size,
            dts: 0,
            pts: 0,
            duration: 0,
            sync: true,
        });
    }
    let mut at = 0usize;
    let mut dts = 0u64;
    for (run, delta) in timing {
        for sample in &mut samples[at..at + run] {
            sample.dts = dts;
            sample.pts = i64::try_from(dts).map_err(|_| invalid("MP4 timestamp overflow"))?;
            sample.duration = delta;
            dts = dts
                .checked_add(u64::from(delta))
                .ok_or_else(|| invalid("MP4 timestamp overflow"))?;
        }
        at += run;
    }
    if let Some(ctts) = optional(stbl, b"ctts")? {
        let v = version(ctts, 1)?;
        let mut at = 0;
        for i in 0..table(ctts, 8, count)? {
            let run = u32be(ctts, 8 + i * 8)? as usize;
            let offset = u32be(ctts, 12 + i * 8)?;
            let offset = if v == 1 {
                i64::from(offset as i32)
            } else {
                i64::from(offset)
            };
            if run == 0 || run > count - at {
                return Err(invalid("invalid composition-time run"));
            }
            for sample in &mut samples[at..at + run] {
                sample.pts = sample
                    .pts
                    .checked_add(offset)
                    .ok_or_else(|| invalid("MP4 PTS overflow"))?;
            }
            at += run;
        }
        if at != count {
            return Err(invalid("composition-time count differs from sample count"));
        }
    }
    if let Some(stss) = optional(stbl, b"stss")? {
        version(stss, 0)?;
        for s in &mut samples {
            s.sync = false;
        }
        let mut last = 0;
        for i in 0..table(stss, 4, count)? {
            let index = u32be(stss, 8 + i * 4)? as usize;
            if index <= last || index > count {
                return Err(invalid("invalid sync sample index"));
            }
            samples[index - 1].sync = true;
            last = index;
        }
    }
    let chunk_bytes = |first: usize, frames: usize, _: u32| {
        samples[first..first + frames]
            .iter()
            .try_fold(0u64, |sum, s| sum.checked_add(u64::from(s.size)))
            .ok_or_else(|| invalid("chunk size overflow"))
    };
    let runs = chunk_runs(stbl, count, mdats, 1, chunk_bytes)?;
    for run in runs {
        let mut offset = run.offset;
        let empty_esc = descriptions
            .get(run.description_index as usize - 1)
            .is_some_and(empty_esc_description);
        for s in &mut samples[run.first..run.first + run.frames] {
            if s.size == 0 && !empty_esc {
                return Err(invalid("zero MP4 sample size"));
            }
            s.description_index = run.description_index;
            s.offset = offset;
            offset += u64::from(s.size);
        }
    }
    Ok(Some(SampleIndex::Expanded(samples)))
}

/// One `moof` read into memory: the byte its header starts at, and the box's own
/// contents. A fragment is index rather than media, so like `moov` it is walked
/// from a buffer while the samples it names stay on disk until asked for.
#[derive(Clone, Debug)]
struct Fragment {
    /// Where the box begins. This is what a run's data offset counts from
    /// whenever the fragment header says its own `moof` is the base, which is
    /// how this build's muxer spells every fragment it writes.
    start: u64,
    data: Vec<u8>,
}

/// What `moov/mvex/trex` promises for one track, for the fields a `traf` leaves
/// out. A sample's length and size can live in the init segment alone, which is
/// how a file that will hold a hundred fragments states them once.
#[derive(Clone, Copy, Debug)]
struct TrackExtends {
    track: u32,
    description: u32,
    duration: u32,
    size: u32,
    /// `None` when the box states no flags at all, which leaves a sample's own
    /// run to say whether it may be restarted from.
    flags: Option<u32>,
}

/// The `tfhd` flag bits this reader acts on: the two ways of naming where a
/// fragment's bytes begin, the three defaults a run may leave out, the selected
/// sample description, and the flag naming an interval without sample data.
const TFHD_SUPPORTED: u32 = 0x00_0001 | 0x00_0002 | 0x00_0008 | 0x00_0010 | 0x00_0020 | 0x01_0000 | 0x02_0000;
/// The `trun` bits likewise: where the media starts, the flags of the run's first
/// sample, and the four per-sample fields, which the box always states in the
/// order length, size, flags, display shift.
const TRUN_SUPPORTED: u32 = 0x00_0001 | 0x00_0004 | 0x00_0100 | 0x00_0200 | 0x00_0400 | 0x00_0800;

fn fragment_defaults(moov: &[Atom<'_>]) -> Result<Vec<TrackExtends>> {
    let Some(mvex) = optional(moov, b"mvex")? else {
        return Ok(Vec::new());
    };
    let children = atoms(mvex)?;
    let mut out = Vec::new();
    for trex in children.iter().filter(|a| &a.kind == b"trex") {
        version(trex.data, 0)?;
        if trex.data.len() != 24 {
            return Err(invalid("MP4 track-extends box size does not match its fields"));
        }
        let track = u32be(trex.data, 4)?;
        if track == 0 {
            return Err(invalid("zero MP4 track-extends track ID"));
        }
        if out.iter().any(|entry: &TrackExtends| entry.track == track) {
            return Err(invalid("duplicate MP4 track-extends track ID"));
        }
        let description = u32be(trex.data, 8)?;
        let flags = u32be(trex.data, 20)?;
        out.push(TrackExtends {
            track,
            description,
            duration: u32be(trex.data, 12)?,
            size: u32be(trex.data, 16)?,
            flags: (flags != 0).then_some(flags),
        });
    }
    Ok(out)
}

/// Resolve byte extent without decoding or retaining an unsupported track's
/// packets. A following legacy traf can depend on these bytes. Work is bounded
/// by run metadata: a default-sized run is summed without looping sample_count.
fn unindexed_fragment_end(
    boxes: &[Atom<'_>],
    base: u64,
    default_size: Option<u32>,
    mdats: &[Range<u64>],
) -> Result<u64> {
    let mut cursor = base;
    for run in boxes.iter().filter(|atom| &atom.kind == b"trun") {
        let bytes = run.data;
        version(bytes, 1)?;
        let flags = u32be(bytes, 0)? & 0x00ff_ffff;
        if flags & !TRUN_SUPPORTED != 0 {
            return Err(invalid("unsupported MP4 track-run flags"));
        }
        if flags & 0x00_0004 != 0 && flags & 0x00_0400 != 0 {
            return Err(invalid("conflicting MP4 track-run sample flags"));
        }
        let count = u32be(bytes, 4)? as usize;
        let mut at = 8usize;
        let offset = if flags & 1 != 0 {
            let shift = u32be(bytes, at)? as i32;
            at += 4;
            if shift < 0 {
                base.checked_sub(u64::from(shift.unsigned_abs()))
                    .ok_or_else(|| invalid("MP4 fragment data offset before its base"))?
            } else {
                base.checked_add(shift as u64)
                    .ok_or_else(|| invalid("MP4 fragment data offset overflow"))?
            }
        } else {
            cursor
        };
        if flags & 4 != 0 {
            u32be(bytes, at)?;
            at += 4;
        }
        let fields = usize::from(flags & 0x100 != 0)
            + usize::from(flags & 0x200 != 0)
            + usize::from(flags & 0x400 != 0)
            + usize::from(flags & 0x800 != 0);
        let stride = fields * 4;
        if count.checked_mul(stride).and_then(|size| size.checked_add(at)) != Some(bytes.len()) {
            return Err(invalid("MP4 track-run size does not match its rows"));
        }
        let total = if count == 0 {
            0
        } else if flags & 0x200 != 0 {
            let size_at = at + usize::from(flags & 0x100 != 0) * 4;
            let mut total = 0u64;
            for row in 0..count {
                let size = u32be(bytes, size_at + row * stride)?;
                if size == 0 {
                    return Err(invalid("zero MP4 fragment sample size"));
                }
                total = total.checked_add(u64::from(size))
                    .ok_or_else(|| invalid("MP4 sample span overflow"))?;
            }
            total
        } else {
            let size = default_size.ok_or_else(|| invalid(
                "MP4 fragment sample states no size and none is defaulted"))?;
            if size == 0 {
                return Err(invalid("zero MP4 fragment sample size"));
            }
            u64::from(size).checked_mul(count as u64)
                .ok_or_else(|| invalid("MP4 sample span overflow"))?
        };
        cursor = offset.checked_add(total).ok_or_else(|| invalid("MP4 sample span overflow"))?;
        if count != 0 {
            let containing = mdats.partition_point(|range| range.start <= offset);
            if containing == 0 || cursor > mdats[containing - 1].end {
                return Err(invalid("sample chunk outside mdat"));
            }
        }
    }
    Ok(cursor)
}

/// Append what every fragment indexes to the track its own `traf` names, in the
/// order the boxes stand in the file.
///
/// A fragment states nothing of where its media sits by itself: the base is
/// either an absolute offset, the enclosing `moof`, or the end of the preceding
/// track fragment's data (the `moof` start for the first legacy fragment).
/// Every later sample is measured from the end of the one before, so a file that
/// interleaves one fragment's picture and sound still resolves to one ordered
/// list per track.
///
/// Times are the track's own, in the track's own units: `tfdt` says where a
/// fragment's first sample is decoded and each sample's length carries the count
/// to the next, so a fragment that leaves `tfdt` out - which is what a muxer
/// appending to a live stream writes - continues where the last sample ended.
/// A run's composition shift is the only place a fragmented file says anything
/// about display order, and the one bit of a sample's flags that says "not
/// restartable from here" is the fragment form of a `stss` list.
fn index_fragments(
    fragments: &[Fragment],
    defaults: &[TrackExtends],
    mdats: &[Range<u64>],
    tracks: &mut [Track],
    padding: &mut [Option<SamplePadding>],
    limit: &mut usize,
) -> Result<()> {
    // An empty-duration traf carries time without a sample-index entry. Keep
    // its end independently so a following traf without tfdt can continue it.
    let mut decode_ends = Vec::new();
    decode_ends.try_reserve_exact(tracks.len())
        .map_err(|_| invalid("MP4 fragment clock allocation failed"))?;
    for track in tracks.iter() {
        let end = match track.samples.len().checked_sub(1).and_then(|i| track.samples.get(i)) {
            Some(last) => last.dts.checked_add(u64::from(last.duration))
                .ok_or_else(|| invalid("MP4 timestamp overflow"))?,
            None => 0,
        };
        decode_ends.push(end);
    }
    for fragment in fragments {
        let moof_boxes = atoms(&fragment.data)?;
        let mfhd = required(&moof_boxes, b"mfhd")?;
        version(mfhd, 0)?;
        if mfhd.len() != 8 {
            return Err(invalid(
                "MP4 movie-fragment header size does not match its fields",
            ));
        }
        if u32be(mfhd, 4)? == 0 {
            return Err(invalid("zero MP4 movie-fragment sequence number"));
        }
        // Legacy addressing starts at moof, then follows the data end of the
        // preceding traf. Explicit bases override it but still establish the
        // inherited base for the next traf.
        let mut implicit_base = Some(fragment.start);
        for traf in moof_boxes
            .iter()
            .filter(|atom| &atom.kind == b"traf")
        {
            let boxes = atoms(traf.data)?;
            let header = required(&boxes, b"tfhd")?;
            version(header, 0)?;
            let flags = u32be(header, 0)? & 0x00ff_ffff;
            if flags & !TFHD_SUPPORTED != 0 {
                return Err(invalid("unsupported MP4 track-fragment header flags"));
            }
            let empty_duration = flags & 0x01_0000 != 0;
            if empty_duration && boxes.iter().any(|atom| &atom.kind == b"trun") {
                return Err(invalid("empty-duration MP4 fragment contains track runs"));
            }
            let id = u32be(header, 4)?;
            let mut at = 8usize;
            let mut stated_base = None;
            if flags & 0x00_0001 != 0 {
                stated_base = Some(u64be(header, at)?);
                at += 8;
            }
            let mut description = None;
            if flags & 0x00_0002 != 0 {
                let value = u32be(header, at)?;
                description = Some(value);
                at += 4;
            }
            let mut duration = None;
            if flags & 0x00_0008 != 0 {
                duration = Some(u32be(header, at)?);
                at += 4;
            }
            let mut size = None;
            if flags & 0x00_0010 != 0 {
                size = Some(u32be(header, at)?);
                at += 4;
            }
            let mut header_flags = None;
            if flags & 0x00_0020 != 0 {
                header_flags = Some(u32be(header, at)?);
                at += 4;
            }
            if at != header.len() {
                return Err(invalid(
                    "MP4 track-fragment header size does not match its flags",
                ));
            }
            let base = match (stated_base, flags & 0x02_0000) {
                (Some(value), _) => value,
                (None, 0x02_0000) => fragment.start,
                (None, _) => implicit_base.ok_or_else(|| invalid(
                    "MP4 implicit fragment base follows unresolved track data"))?,
            };
            let extends = defaults.iter().find(|entry| entry.track == id);
            // Keep unrepresented packets unread, but resolve their declared byte
            // extent for a following implicit base. Unresolvable foreign data
            // does not block an independently addressed represented track.
            let Some(position) = tracks.iter().position(|track| track.id == id) else {
                let default_size = size.or_else(|| extends.and_then(|e| (e.size != 0).then_some(e.size)));
                implicit_base = unindexed_fragment_end(&boxes, base, default_size, mdats).ok();
                continue;
            };
            let description = description
                .or_else(|| extends.map(|entry| entry.description))
                .unwrap_or(1);
            // Presence selects the override; zero is a stated duration too.
            let duration = duration
                .or_else(|| extends.map(|entry| entry.duration))
                .unwrap_or(0);
            let empty_esc = description
                .checked_sub(1)
                .and_then(|i| tracks[position].sample_descriptions.get(i as usize))
                .is_some_and(empty_esc_description);
            let size = size.or_else(|| {
                extends.and_then(|e| (e.size != 0 || empty_esc).then_some(e.size))
            });
            let header_flags = header_flags.or_else(|| extends.and_then(|e| e.flags));
            let track = &mut tracks[position];
            let descriptions = track.sample_descriptions.len();
            let SampleIndex::Expanded(list) = &mut track.samples else {
                // Only a track whose own sample tables were read can hold the
                // compact form, and the fragment pass never reads them.
                return Err(invalid("fragmented MP4 track holds a compact sample index"));
            };
            let mut dts = match optional(&boxes, b"tfdt")? {
                Some(stamp) => {
                    let v = version(stamp, 1)?;
                    if u32be(stamp, 0)? & 0x00ff_ffff != 0 {
                        return Err(invalid("reserved MP4 track-fragment decode time flags"));
                    }
                    let expected = if v == 0 { 8 } else { 12 };
                    if stamp.len() != expected {
                        return Err(invalid(
                            "MP4 track-fragment decode time size does not match its version",
                        ));
                    }
                    if v == 0 {
                        u64::from(u32be(stamp, 4)?)
                    } else {
                        u64be(stamp, 4)?
                    }
                }
                None => decode_ends[position],
            };
            if empty_duration {
                let end = dts.checked_add(u64::from(duration))
                    .ok_or_else(|| invalid("MP4 empty-fragment timestamp overflow"))?;
                decode_ends[position] = end;
                track.duration = track.duration.max(end);
                // There are no data runs to move the inherited byte base.
                implicit_base = Some(base);
                continue;
            }
            let mut traf_cursor = base;
            for run in boxes.iter().filter(|atom| &atom.kind == b"trun") {
                let bytes = run.data;
                let v = version(bytes, 1)?;
                let flags = u32be(bytes, 0)? & 0x00ff_ffff;
                if flags & !TRUN_SUPPORTED != 0 {
                    return Err(invalid("unsupported MP4 track-run flags"));
                }
                if flags & 0x00_0004 != 0 && flags & 0x00_0400 != 0 {
                    return Err(invalid(
                        "MP4 track-run states both first-sample flags and per-sample flags",
                    ));
                }
                let count = u32be(bytes, 4)? as usize;
                let mut at = 8usize;
                // A run that says nothing about where it begins follows the last
                // byte positioned in this track fragment, which for the first run
                // of the fragment is the fragment's own base.
                let mut offset = if flags & 0x00_0001 != 0 {
                    let shift = u32be(bytes, at)? as i32;
                    at += 4;
                    if shift < 0 {
                        base.checked_sub(u64::from(shift.unsigned_abs()))
                            .ok_or_else(|| {
                                invalid("MP4 fragment data offset before its base")
                            })?
                    } else {
                        base.checked_add(u64::try_from(shift).unwrap_or(u64::MAX))
                            .ok_or_else(|| invalid("MP4 fragment data offset overflow"))?
                    }
                } else {
                    traf_cursor
                };
                let leading = if flags & 0x00_0004 != 0 {
                    let value = u32be(bytes, at)?;
                    at += 4;
                    Some(value)
                } else {
                    None
                };
                let fields = usize::from(flags & 0x00_0100 != 0)
                    + usize::from(flags & 0x00_0200 != 0)
                    + usize::from(flags & 0x00_0400 != 0)
                    + usize::from(flags & 0x00_0800 != 0);
                if count
                    .checked_mul(fields * 4)
                    .and_then(|n| n.checked_add(at))
                    != Some(bytes.len())
                {
                    return Err(invalid("MP4 track-run size does not match its rows"));
                }
                // Only a populated run selects a description. A tfhd override
                // may replace an unused zero trex default;empty runs use none.
                if count != 0 && description == 0 {
                    return Err(unsupported("MP4 fragment sample description zero is not supported"));
                }
                if count != 0 && description as usize > descriptions {
                    return Err(invalid("MP4 fragment sample description index"));
                }
                for index in 0..count {
                    if *limit == 0 {
                        return Err(invalid("MP4 sample count exceeds budget"));
                    }
                    *limit -= 1;
                    let step = if flags & 0x00_0100 != 0 {
                        let value = u32be(bytes, at)?;
                        at += 4;
                        value
                    } else {
                        duration
                    };
                    let bytes_of_sample = if flags & 0x00_0200 != 0 {
                        let value = u32be(bytes, at)?;
                        at += 4;
                        value
                    } else {
                        size.ok_or_else(|| {
                            invalid("MP4 fragment sample states no size and none is defaulted")
                        })?
                    };
                    if bytes_of_sample == 0 && !empty_esc {
                        return Err(invalid("zero MP4 fragment sample size"));
                    }
                    let bits = if flags & 0x00_0400 != 0 {
                        let value = u32be(bytes, at)?;
                        at += 4;
                        value
                    } else if index == 0 {
                        leading.or(header_flags).unwrap_or(0)
                    } else {
                        header_flags.unwrap_or(0)
                    };
                    if u64::from((bits >> 17) & 7) > u64::from(bytes_of_sample) * 8 {
                        return Err(invalid("MP4 sample padding exceeds stored bits"));
                    }
                    let shift = if flags & 0x00_0800 != 0 {
                        let value = u32be(bytes, at)?;
                        at += 4;
                        if v == 1 {
                            i64::from(value as i32)
                        } else {
                            i64::from(value)
                        }
                    } else {
                        0
                    };
                    let end = offset
                        .checked_add(u64::from(bytes_of_sample))
                        .ok_or_else(|| invalid("MP4 sample span overflow"))?;
                    let containing = mdats.partition_point(|range| range.start <= offset);
                    if containing == 0 || end > mdats[containing - 1].end {
                        return Err(invalid("sample chunk outside mdat"));
                    }
                    // tfdt is unsigned, while V1 composition offsets are signed.
                    // Check the composed value rather than narrowing DTS first.
                    let pts = i64::try_from(i128::from(dts) + i128::from(shift))
                        .map_err(|_| invalid("MP4 PTS overflow"))?;
                    record_padding(&mut padding[position], list.len(), ((bits >> 17) & 7) as u8)?;
                    list.push(Sample {
                        description_index: description,
                        offset,
                        size: bytes_of_sample,
                        dts,
                        pts,
                        duration: step,
                        sync: bits & 0x0001_0000 == 0,
                    });
                    offset = end;
                    dts = dts
                        .checked_add(u64::from(step))
                        .ok_or_else(|| invalid("MP4 timestamp overflow"))?;
                }
                traf_cursor = offset;
            }
            decode_ends[position] = dts;
            implicit_base = Some(traf_cursor);
        }
    }
    // Init segments can leave mdhd at zero. Sample endpoints establish the
    // populated duration after all fragments are read; empty-duration endpoints
    // were retained above even when no sample follows the final gap.
    for track in tracks {
        if track.samples.len() == 0 {
            return Err(invalid("MP4 track states no samples"));
        }
        let stated = track
            .samples
            .expanded()
            .and_then(|list| list.last())
            .map(|last| last.dts.saturating_add(u64::from(last.duration)));
        track.duration = track.duration.max(stated.unwrap_or(0));
    }
    Ok(())
}

/// Walk `stsc` and the chunk-offset table together into one record per chunk,
/// each checked against the `mdat`s the file declares so a chunk can never read
/// outside media data. `chunk_bytes(first, units)` reports how much a chunk of
/// `units` index units starting at unit `first` occupies, which the two index
/// forms know in different ways. `samples_per_unit` is how many of the samples
/// the table counts one unit holds: one for every coding whose packets are the
/// frames `stsz` and `stsc` speak of, and six for MACE, whose chunks are written
/// in samples but read in blocks.
fn chunk_runs(
    stbl: &[Atom<'_>],
    count: usize,
    mdats: &[Range<u64>],
    samples_per_unit: usize,
    chunk_bytes: impl Fn(usize, usize, u32) -> Result<u64>,
) -> Result<Vec<FrameRun>> {
    let raw_count = count
        .checked_mul(samples_per_unit)
        .ok_or_else(|| invalid("MP4 sample count overflow"))?;
    chunk_runs_with_units(
        stbl,
        raw_count,
        mdats,
        |_| samples_per_unit,
        |first, _, n, d| chunk_bytes(first, n, d),
    )
}

fn chunk_runs_with_units(
    stbl: &[Atom<'_>],
    count: usize,
    mdats: &[Range<u64>],
    samples_per_unit: impl Fn(u32) -> usize,
    chunk_bytes: impl Fn(usize, usize, usize, u32) -> Result<u64>,
) -> Result<Vec<FrameRun>> {
    let stco = optional(stbl, b"stco")?;
    let co64 = optional(stbl, b"co64")?;
    let (offsets, stride) = match (stco, co64) {
        (Some(b), None) => (b, 4),
        (None, Some(b)) => (b, 8),
        _ => return Err(invalid("expected exactly one chunk-offset table")),
    };
    version(offsets, 0)?;
    let chunks = table(offsets, stride, count)?;
    let stsc = required(stbl, b"stsc")?;
    version(stsc, 0)?;
    let runs = table(stsc, 12, chunks)?;
    let descriptions = u32be(required(stbl, b"stsd")?, 4)?;
    let mut mapping = Vec::new();
    for i in 0..runs {
        let first = u32be(stsc, 8 + i * 12)? as usize;
        let per_chunk = u32be(stsc, 12 + i * 12)? as usize;
        let description = u32be(stsc, 16 + i * 12)?;
        let unit = if description > 0 && description <= descriptions {
            samples_per_unit(description)
        } else {
            1
        };
        if first == 0
            || first > chunks
            || per_chunk == 0
            || description == 0
            || description > descriptions
            || unit == 0
            || !per_chunk.is_multiple_of(unit)
            || mapping.last().is_some_and(|&(prev, _, _)| first <= prev)
        {
            return Err(invalid("invalid sample-to-chunk mapping"));
        }
        mapping.push((first, per_chunk, description));
    }
    if count > 0 && mapping.first().map(|p| p.0) != Some(1) {
        return Err(invalid("chunk mapping must start at one"));
    }
    let mut walked = Vec::new();
    walked
        .try_reserve_exact(chunks)
        .map_err(|_| invalid("chunk index allocation failed"))?;
    let mut extents = Vec::new();
    extents.try_reserve_exact(chunks)
        .map_err(|_| invalid("chunk overlap index allocation failed"))?;
    let mut first = 0usize;
    let mut raw_first = 0usize;
    let mut run = 0usize;
    for chunk in 1..=chunks {
        while run + 1 < runs && chunk >= mapping[run + 1].0 {
            run += 1;
        }
        let raw_frames = mapping
            .get(run)
            .ok_or_else(|| invalid("missing chunk mapping"))?
            .1;
        if raw_frames > count - raw_first {
            return Err(invalid("chunk mapping exceeds sample count"));
        }
        let frames = raw_frames / samples_per_unit(mapping[run].2);
        let offset = if stride == 4 {
            u64::from(u32be(offsets, 8 + (chunk - 1) * 4)?)
        } else {
            u64be(offsets, 8 + (chunk - 1) * 8)?
        };
        let end = offset
            .checked_add(chunk_bytes(first, raw_first, frames, mapping[run].2)?)
            .ok_or_else(|| invalid("chunk offset overflow"))?;
        let containing = mdats.partition_point(|range| range.start <= offset);
        if containing == 0 || end > mdats[containing - 1].end {
            return Err(invalid("sample chunk outside mdat"));
        }
        extents.push((offset, end));
        walked.push(FrameRun {
            description_index: mapping[run].2,
            first,
            offset,
            frames,
        });
        first += frames;
        raw_first += raw_frames;
    }
    if raw_first != count {
        return Err(invalid("chunk mapping omits samples"));
    }
    // Decode/sample order is the table order, not physical storage order.
    // Sort only the byte extents to reject actual overlaps without moving
    // FrameRun records or changing their sample/description associations.
    extents.sort_unstable();
    if extents.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(invalid("overlapping or non-increasing MP4 chunk offsets"));
    }
    Ok(walked)
}

#[cfg(test)]
mod selected_membership_equivalence {
    use super::*;
    #[test]
    fn compact_membership_matches_virtual_samples_at_prefix_boundaries_and_fallbacks() {
        let input = include_bytes!("../../../tests/fixtures/playback-errors/mp4-admission-catalog/catalog32-selected32.mp4");
        let reader = Mp4Reader::open_indexed(std::io::Cursor::new(input), Default::default()).unwrap();
        let mut track = reader.tracks()[1].clone();
        let row = |description_index,first,offset,frames| FrameRun { description_index,first,offset,frames };
        let shapes = vec![
            vec![row(1,0,0,8)],
            vec![row(1,0,0,3),row(32,3,6,5)],
            vec![row(1,0,0,3),row(2,3,6,0),row(32,3,6,5)],
            vec![row(1,0,0,2),row(32,3,6,5)],
            vec![row(1,0,0,6),row(32,3,6,5)],
            vec![row(1,0,u64::MAX-2,8)],
            vec![],
        ];
        for runs in shapes {
            track.samples = SampleIndex::Uniform(UniformIndex {bytes_per_frame:2,duration:1,count:8,runs});
            for limit in 0..=17 { for id in [0,1,2,3,32,33,u32::MAX] {
                let expected=(0..limit).any(|n|track.samples.get(n).is_some_and(|s|s.description_index==id));
                assert_eq!(track.description_used_before(id,limit),expected,"{limit}:{id}:{:?}",track.samples);
            }}
        }
        let mut sample=reader.tracks()[1].samples.get(0).unwrap();
        let mut samples=Vec::new();for id in [1,1,32,2,32,3,3,1] {sample.description_index=id;samples.push(sample.clone());}
        track.samples=SampleIndex::Expanded(samples);
        for limit in 0..=17 {for id in [0,1,2,3,32,33,u32::MAX] {
            let expected=(0..limit).any(|n|track.samples.get(n).is_some_and(|s|s.description_index==id));
            assert_eq!(track.description_used_before(id,limit),expected);
        }}
    }
}

#[cfg(test)]
mod constant_guard_equivalence {
    use super::*;
    #[test]
    fn constant_guard_keeps_scalar_primary_header_semantics_for_compact_and_empty_tracks() {
        let input=include_bytes!("../../../tests/fixtures/playback-errors/mp4-admission-catalog/catalog32-selected32.mp4");
        let reader=Mp4Reader::open_indexed(std::io::Cursor::new(input),Default::default()).unwrap();
        let base=reader.tracks()[1].clone();
        let run=|description_index,first,offset,frames|FrameRun{description_index,first,offset,frames};
        let uniform=|runs,count|SampleIndex::Uniform(UniformIndex{bytes_per_frame:2,duration:1,count,runs});
        let expanded=|ids:&[u32]|{let mut s=base.samples.get(0).unwrap();SampleIndex::Expanded(ids.iter().map(|&id|{s.description_index=id;s.clone()}).collect())};
        let shapes=vec![
            uniform(vec![run(1,0,0,8)],8),
            uniform(vec![run(2,0,0,8)],8),
            uniform(vec![run(1,0,0,3),run(32,3,6,5)],8),
            uniform(vec![run(1,0,0,3),run(2,3,6,5)],8),
            uniform(vec![run(1,0,0,2),run(32,3,6,5)],8),
            uniform(vec![run(1,0,0,6),run(32,3,6,5)],8),
            uniform(vec![run(1,0,u64::MAX-2,8)],8),
            uniform(vec![run(2,0,0,0),run(1,0,0,8)],8),
            expanded(&[1,32,1,32,1,32,1,32]),
            expanded(&[1,2,1,2,1,2,1,2]),
            expanded(&[2,2,2,2,2,2,2,2]),
            expanded(&[]),
            uniform(vec![],0),
            uniform(vec![run(1,1,2,7)],8),
        ];
        for length in [0,1,2,32] {for primary in 0..3 {for samples in &shapes {
            let mut t=base.clone();t.samples=samples.clone();t.sample_descriptions[1].channels=2;t.sample_descriptions[1].bit_depth=24;t.sample_descriptions.truncate(length);
            if primary == 1 { t.channels = 2; t.bit_depth = 24; }
            if primary == 2 { t.codec = *b"zzzz"; }
            let expected=if length<=1 {true}else {let header=SampleDescription::from_track(&t);!(0..t.samples.len()).any(|i|t.description_for_sample(i)!=Some(&header))};
            let result=t.ensure_constant_description();assert_eq!(result.is_ok(),expected,"catalog{length}/primary{primary}/{:?}",t.samples);
            if let Err(e)=result {assert!(e.to_string().contains("MP4 sample description changes require decoder reconfiguration"));}
        }}}
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    #[test]
    fn compact_description_prefix_keeps_unreadable_samples_visible() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/playback-errors/mp4-uniform-plan-scan/frames-64.mp4");
        let reader = Mp4Reader::open_indexed(std::io::BufReader::new(std::fs::File::open(source).unwrap()), Default::default()).unwrap();
        let mut track = reader.tracks().iter().find(|t| t.handler == *b"soun").unwrap().clone();
        track.samples = SampleIndex::Uniform(UniformIndex {
            bytes_per_frame: 4, duration: 1, count: 3,
            runs: vec![FrameRun { first: 0, offset: u64::MAX-4, frames: 3, description_index: 1 }],
        });
        let reference = (0..3).any(|i| track.description_for_sample(i) != track.description_for_sample(0));
        assert!(reference);
        assert_eq!(track.description_changes_before(3), reference);
        assert!(!track.description_changes_before(1));
        let count = (i64::MAX as u64 / u64::from(u32::MAX) + 2) as usize;
        track.samples = SampleIndex::Uniform(UniformIndex {
            bytes_per_frame: 1, duration: u32::MAX, count,
            runs: vec![FrameRun { first: 0, offset: 0, frames: count, description_index: 1 }],
        });
        assert!(track.description_for_sample(0).is_some());
        assert!(track.description_for_sample(count-1).is_none());
        assert!(track.description_changes_before(count));
        assert!(!track.description_changes_before(1));
    }

    #[test]
    fn index_payload_accounts_for_spare_capacity_and_both_sample_forms() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/audio/aac-native-edit.m4a");
        let mut reader = Mp4Reader::open(
            std::io::BufReader::new(std::fs::File::open(path).unwrap()),
            Limits::default(),
        )
        .unwrap();
        let before=reader.estimated_index_payload_bytes().unwrap();
        let capacity=reader.tracks[0].sample_descriptions.capacity();
        reader.tracks[0].sample_descriptions.reserve_exact(7);
        let growth=(reader.tracks[0].sample_descriptions.capacity()-capacity)*std::mem::size_of::<SampleDescription>();
        assert_eq!(reader.estimated_index_payload_bytes().unwrap(),before+growth);
        let before=reader.estimated_index_payload_bytes().unwrap();
        let capacity=reader.tracks[0].sample_descriptions[0].configuration.capacity();
        reader.tracks[0].sample_descriptions[0].configuration.reserve_exact(128);
        assert_eq!(reader.estimated_index_payload_bytes().unwrap(),before+reader.tracks[0].sample_descriptions[0].configuration.capacity()-capacity);
        let before = reader.estimated_index_payload_bytes().unwrap();
        let old = reader.tracks[0].configuration.capacity();
        reader.tracks[0].configuration.reserve_exact(16384);
        let growth = reader.tracks[0].configuration.capacity() - old;
        assert_eq!(
            reader.estimated_index_payload_bytes().unwrap(),
            before + growth
        );
        let before = reader.estimated_index_payload_bytes().unwrap();
        let old = reader.tags.comment.capacity();
        reader.tags.comment.reserve_exact(128);
        assert_eq!(
            reader.estimated_index_payload_bytes().unwrap(),
            before + reader.tags.comment.capacity() - old
        );
        let old = match &reader.tracks[0].samples {
            SampleIndex::Expanded(samples) => samples.capacity() * std::mem::size_of::<Sample>(),
            _ => panic!("fixture must have expanded samples"),
        };
        let before = reader.estimated_index_payload_bytes().unwrap();
        let runs = Vec::with_capacity(7);
        let expected = runs.capacity() * std::mem::size_of::<FrameRun>();
        reader.tracks[0].samples = SampleIndex::Uniform(UniformIndex {
            bytes_per_frame: 4,
            duration: 1,
            count: 1_000_000,
            runs,
        });
        assert_eq!(
            reader.estimated_index_payload_bytes().unwrap(),
            before - old + expected
        );
    }
}

#[cfg(test)]
mod tests {
    use super::colr_description;
    use super::read_tags;
    use super::ColourDescription;
    use crate::owned_file_tags::FileTags;

    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap().to_be_bytes();
        [&size[..], kind, payload].concat()
    }
    /// The iTunes `data` box, whose text stands behind a stated encoding and
    /// four bytes no writer explains.
    fn data(text: &[u8]) -> Vec<u8> {
        atom(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0][..], text].concat())
    }
    /// A Microsoft ADPCM entry: the fixed part every audio description carries,
    /// then the sixteen bytes of packet geometry a version 1 one adds, then the
    /// `wave` atom holding the `WAVEFORMATEX` the block length comes from.
    #[test]
    fn the_wave_record_sits_where_the_entry_version_puts_the_children() {
        use super::{is_adpcm, wave_record};
        let record: Vec<u8> = (0..18u8).collect();
        let wave = atom(b"wave", &atom(b"ms\x00\x02", &record));
        let mut entry = vec![0u8; 28];
        entry[8..10].copy_from_slice(&1u16.to_be_bytes());
        entry.extend_from_slice(&[255u8; 16]);
        entry.extend_from_slice(&wave);
        assert_eq!(
            wave_record(&entry, 44, *b"ms\x00\x02").as_deref(),
            Some(&record[..]),
            "a version 1 description states its own geometry before the atoms"
        );
        let mut plain = vec![0u8; 28];
        plain.extend_from_slice(&wave);
        assert_eq!(
            wave_record(&plain, 28, *b"ms\x00\x02").as_deref(),
            Some(&record[..]),
            "version 0 goes straight from the sample rate to them"
        );
        // Apple's entry carries a `chan` atom instead and needs no record; one
        // that is looked for in it comes back absent, which the decoder reads as
        // a track it has no geometry for rather than a length of its own.
        let mut ima4 = vec![0u8; 28];
        ima4[8..10].copy_from_slice(&1u16.to_be_bytes());
        ima4.extend_from_slice(&[255u8; 16]);
        ima4.extend_from_slice(&atom(b"chan", &[0u8; 16]));
        assert_eq!(wave_record(&ima4, 44, *b"ms\x00\x02"), None);
        assert!(is_adpcm(b"ima4") && is_adpcm(b"ms\x00\x11") && !is_adpcm(b"mp4a"));
    }

    #[test]
    fn colr_reads_both_writers_spellings_of_the_cicp_triple() {
        // BT.2020 primaries, PQ transfer, BT.2020 NCL matrix, full-range flag
        // in the top bit of the byte following the three 16-bit codes.
        let nclx = [
            b"nclx"[..].to_vec(),
            vec![0, 9, 0, 16, 0, 9, 0x80],
        ]
        .concat();
        assert_eq!(
            colr_description(&nclx),
            Some(ColourDescription {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                full_range: true,
            })
        );
        let narrow = {
            let mut v = nclx.clone();
            v[10] = 0x00;
            v
        };
        assert_eq!(colr_description(&narrow).map(|c| c.full_range), Some(false));
        // QuickTime's older spelling has no version header and no range at all.
        let mut nclc = b"nclc"[..].to_vec();
        nclc.extend_from_slice(&[0, 1, 0, 1, 0, 1]);
        assert_eq!(
            colr_description(&nclc),
            Some(ColourDescription {
                primaries: 1,
                transfer: 1,
                matrix: 1,
                full_range: false,
            })
        );
        let mut wide_code = nclx.clone();
        wide_code[4] = 1;
        assert_eq!(colr_description(&wide_code), None, "0x0109 must not alias BT.2020");
        // An ICC profile states colour another way and is not guessed at here.
        assert_eq!(colr_description(b"rICC\x00\x00\x00\x00"), None);
        // Truncated atoms of either spelling are refused, not read past.
        for len in 0..nclc.len() {
            assert_eq!(colr_description(&nclc[..len]), None, "{len} bytes");
        }
        for len in 0..nclx.len() {
            assert_eq!(colr_description(&nclx[..len]), None, "{len} bytes");
        }
    }
    /// Every fact the movie can be named by, in the spelling a QuickTime file
    /// states it — text standing in the tag itself — and in the one an
    /// iTunes-style file nests it in.
    #[test]
    fn the_movie_tags_name_it_in_either_writers_spelling() {
        let plain = [
            atom(b"\xa9nam", "Имя".as_bytes()),
            atom(b"\xa9ART", b"A"),
            atom(b"\xa9alb", b"B"),
            atom(b"\xa9gen", b"G"),
            atom(b"\xa9day", b"2026"),
            atom(b"\xa9cmt", b"C"),
        ];
        assert_eq!(
            read_tags(Some(&plain.concat())),
            FileTags {
                title: "Имя".to_owned(),
                artist: "A".to_owned(),
                album: "B".to_owned(),
                genre: "G".to_owned(),
                date: "2026".to_owned(),
                comment: "C".to_owned(),
                track: String::new(),
                album_artist: String::new(),
                disc: String::new(),
                publisher: String::new(),
                copyright: String::new(),
                description: String::new(),
                rating: String::new(),
            }
        );
        // A name the writer ended with a NUL byte is the name without it.
        assert_eq!(read_tags(Some(&atom(b"\xa9nam", b"Ok\0"))).title, "Ok");
        let nested = atom(
            b"meta",
            &[
                &[0, 0, 0, 0][..],
                &atom(b"ilst", &atom(b"\xa9nam", &data(b"Ok"))),
            ]
            .concat(),
        );
        assert_eq!(read_tags(Some(&nested)).title, "Ok");
        // Where a file states one fact both ways, the plain box answers.
        let both = [atom(b"\xa9nam", b"plain"), nested].concat();
        assert_eq!(read_tags(Some(&both)).title, "plain");
    }
    /// A file this reader finds no facts in states nothing: no `udta` at all, a
    /// tag of something else, a value in bytes no UTF-8 text spells, and a tag
    /// with nothing behind it all answer the same way.
    #[test]
    fn tags_this_reader_cannot_read_leave_the_file_unstated() {
        assert_eq!(read_tags(None), FileTags::default());
        // The writer's own name is no fact about the file it tags.
        assert_eq!(
            read_tags(Some(&atom(b"\xa9too", b"Lavf"))),
            FileTags::default()
        );
        assert_eq!(read_tags(Some(&atom(b"\xa9nam", &[]))), FileTags::default());
        assert_eq!(
            read_tags(Some(&atom(b"\xa9nam", &[0xff, 0xfe]))),
            FileTags::default()
        );
        let empty = atom(
            b"meta",
            &[&[0, 0, 0, 0][..], &atom(b"ilst", &atom(b"\xa9nam", &[]))].concat(),
        );
        assert_eq!(read_tags(Some(&empty)), FileTags::default());
    }

    /// Who holds the rights and what the file says of itself reach the panel
    /// beside the rest. `ffmpeg` files both under iTunes-style names with no
    /// `©` mark — `cprt` and `desc` — and this reader asks the one table for
    /// them in both of a file's writings: wrapped in a `data` box under
    /// `meta/ilst`, the way the muxer leaves them, and standing as a plain box
    /// under `udta`, the way an older writer might.
    #[test]
    fn the_rights_and_the_note_read_from_their_atoms_both_ways() {
        let nested = atom(
            b"meta",
            &[
                &[0, 0, 0, 0][..],
                &atom(
                    b"ilst",
                    &[
                        atom(b"cprt", &data(b"Right")),
                        atom(b"desc", &data(b"Note")),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let tags = read_tags(Some(&nested));
        assert_eq!(
            (tags.copyright.as_str(), tags.description.as_str()),
            ("Right", "Note")
        );
        let plain = [atom(b"cprt", b"R"), atom(b"desc", b"D")].concat();
        let tags = read_tags(Some(&plain));
        assert_eq!(
            (tags.copyright.as_str(), tags.description.as_str()),
            ("R", "D")
        );
    }

    /// A track number is the one tag whose value is not text: two sixteen-bit
    /// numbers behind two reserved bytes, which QuickTime writes as a bare box
    /// under `udta` and ffmpeg's iTunes layout wraps in a `data` box, and both
    /// ways land in the panel's `Track` line — the total only when the file
    /// knows it. A box whose number is zero states no place, however full the
    /// rest of it is, and one too short for the pair states nothing at all.
    #[test]
    fn a_track_number_reads_from_its_binary_box_both_writers_spell_it() {
        fn stated(number: u16, total: u16, short: bool) -> Vec<u8> {
            let mut bytes = vec![0, 0];
            bytes.extend(number.to_be_bytes());
            if !short {
                bytes.extend(total.to_be_bytes());
                bytes.extend([0; 6]);
            }
            bytes
        }
        assert_eq!(
            read_tags(Some(&atom(b"trkn", &stated(3, 12, false)))).track,
            "3/12"
        );
        assert_eq!(
            read_tags(Some(&atom(b"trkn", &stated(7, 0, false)))).track,
            "7"
        );
        let inside = atom(
            b"trkn",
            &atom(
                b"data",
                &[&[0; 8][..], stated(2, 9, false).as_slice()].concat(),
            ),
        );
        let list = atom(
            b"meta",
            &[&[0, 0, 0, 0][..], &atom(b"ilst", &inside)].concat(),
        );
        assert_eq!(read_tags(Some(&list)).track, "2/9");
        assert_eq!(
            read_tags(Some(&atom(b"trkn", &stated(0, 12, false)))),
            FileTags::default(),
            "a zero place is no place"
        );
        assert_eq!(
            read_tags(Some(&atom(b"trkn", &stated(3, 12, true)))),
            FileTags::default(),
            "a box cut short states nothing"
        );
    }

    /// The disc's place travels in the same binary pair as the track's, under
    /// its own `disk` key, and the album's artist is plain text under `aART` —
    /// ffmpeg writes both ways, the bare QuickTime box and the `data`-wrapped
    /// iTunes one, and both reach the panel's `Disc` and `Album artist` lines.
    #[test]
    fn a_disc_and_the_albums_own_artist_read_from_their_boxes() {
        fn stated(number: u16, total: u16) -> Vec<u8> {
            let mut bytes = vec![0, 0];
            bytes.extend(number.to_be_bytes());
            bytes.extend(total.to_be_bytes());
            bytes.extend([0; 6]);
            bytes
        }
        let file = [atom(b"disk", &stated(2, 10)), atom(b"aART", b"AA")].concat();
        let tags = read_tags(Some(&file));
        assert_eq!(tags.disc, "2/10");
        assert_eq!(tags.album_artist, "AA");
        let inside = atom(
            b"disk",
            &atom(b"data", &[&[0; 8][..], stated(4, 0).as_slice()].concat()),
        );
        let list = atom(
            b"meta",
            &[&[0, 0, 0, 0][..], &atom(b"ilst", &inside)].concat(),
        );
        assert_eq!(read_tags(Some(&list)).disc, "4");
    }


    use super::{is_mace, mace_block};
    #[test]
    fn the_coding_s_block_is_two_or_one_bytes_a_channel_and_six_samples_whichever_it_is() {
        assert_eq!(mace_block(b"MAC3", 1), Some((6, 2)));
        assert_eq!(mace_block(b"MAC3", 2), Some((6, 4)));
        assert_eq!(mace_block(b"MAC6", 1), Some((6, 1)));
        assert_eq!(mace_block(b"MAC6", 2), Some((6, 2)));
        // Every other coding's `stsz` entry is the frame it names, blocks included: a track of
        // any of them goes on being indexed per sample as it was before this arm existed.
        for codec in [*b"twos", *b"MAC0", *b"lpcm", *b"sowt", *b"mp4a"] {
            assert_eq!(mace_block(&codec, 2), None, "{:?} is not MACE", codec);
        }
        assert!(is_mace(b"MAC3") && is_mace(b"MAC6") && !is_mace(b"MAC0"));
    }


    /// The two fragmented takes this reader was written against, each exactly as
    /// the command above its own path in `tests/fixtures/fragmented` reproduces
    /// it. One is mono AAC at 48 kHz, indexed by a single `moof`; the other is
    /// H.264 with B-frames, indexed by five, each pointing into its own `mdat`.
    const FRAG_AUDIO: &[u8] = include_bytes!("../../../tests/fixtures/fragmented/audio.mp4");
    const FRAG_VIDEO: &[u8] = include_bytes!("../../../tests/fixtures/fragmented/video.mp4");

    /// Where the audio take states the four things a lying file can get wrong:
    /// the `tfhd` flags that say how its samples are described, the `trun` count
    /// that says how many rows follow, the first row's size, and the moment the
    /// one `moof` begins - which is also where the media it indexes does not.
    const AUDIO_TFHD_FLAGS: usize = 768;
    const AUDIO_TRUN_COUNT: usize = 820;
    const AUDIO_TRUN_ROW0_SIZE: usize = 832;
    /// Where the audio take's one `moof` begins, which is also where an init
    /// segment on its own stops.
    const AUDIO_MOOF: usize = 728;
    /// The second video fragment's `tfdt`: its box header, where the kind stands,
    /// and the `baseMediaDecodeTime` the take-away test compares against.
    const VIDEO_TFDT2_KIND: usize = 4_884;

    /// The take with big-endian fields rewritten at the byte offsets above.
    fn rewriting(take: &[u8], patches: &[(usize, u32)]) -> Vec<u8> {
        let mut bytes = take.to_vec();
        for (at, value) in patches {
            bytes[*at..*at + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes
    }
    /// A box renamed so that a reader walks past it as past any it does not know,
    /// which is how a file that simply never wrote it looks - with every other
    /// offset in the take left alone.
    fn hiding(take: &[u8], at: usize) -> Vec<u8> {
        let mut bytes = take.to_vec();
        bytes[at..at + 4].copy_from_slice(b"zzzz");
        bytes
    }

    fn demux(bytes: &[u8]) -> super::Result<super::Mp4Reader<std::io::Cursor<&[u8]>>> {
        super::Mp4Reader::open(std::io::Cursor::new(bytes), super::Limits::default())
    }

    /// One sample's worth of an index, in the order the reader keeps it.
    fn entry(sample: &super::Sample) -> (u64, u32, u64, i64, u32, bool) {
        (
            sample.offset,
            sample.size,
            sample.dts,
            sample.pts,
            sample.duration,
            sample.sync,
        )
    }

    #[test]
    fn a_fragment_of_audio_is_indexed_as_its_own_run_states() {
        let file = demux(FRAG_AUDIO).expect("the take opens");
        assert_eq!(file.refused().len(), 0, "nothing here lacks a coding");
        let [track] = file.tracks() else {
            panic!("one audio track, as ffprobe says");
        };
        assert_eq!((track.handler, track.codec), (*b"soun", *b"mp4a"));
        assert_eq!(
            (track.timescale, track.sample_rate, track.channels),
            (48_000, 48_000, 1)
        );
        // The `mvex` promises samples by fragment and the `stbl` holds none, so
        // every number below came out of the `moof`: 58 rows of a duration and a
        // size, laid from the run's own offset inside the `mdat` that follows it.
        let samples = track.samples.expanded().expect("an expanded index");
        assert_eq!(samples.len(), 58, "as many rows as the run counts");
        assert_eq!(
            entry(&samples[0]),
            (1_300, 451, 0, 0, 1_024, true),
            "the first row, at the offset the run offsets from its `moof`"
        );
        assert_eq!(entry(&samples[1]), (1_751, 359, 1_024, 1_024, 1_024, true));
        assert_eq!(
            entry(&samples[57]),
            (20_013, 5, 58_368, 58_368, 256, true),
            "the fill row the encoder ends on, and the last byte of media the take holds"
        );
        assert!(
            samples
                .iter()
                .all(|s| s.pts == i64::try_from(s.dts).unwrap()),
            "sound is displayed as it is decoded"
        );
        assert!(
            samples.iter().all(|s| s.sync),
            "every row of sound restarts"
        );
        assert_eq!(
            samples.iter().map(|s| u64::from(s.duration)).sum::<u64>(),
            track.duration,
            "the track is as long as its samples, which is what the empty init segment left unsaid"
        );
        assert_eq!(track.duration, 58_624);
    }

    #[test]
    fn fragments_of_video_keep_the_decode_stamps_and_the_restart_points() {
        let file = demux(FRAG_VIDEO).expect("the take opens");
        let [track] = file.tracks() else {
            panic!("one video track, as ffprobe says");
        };
        assert_eq!((track.handler, track.codec), (*b"vide", *b"avc1"));
        assert_eq!(
            (track.width, track.height, track.timescale),
            (320, 240, 12_800)
        );
        // The init segment describes the coding in its `stsd`, exactly as a file
        // with a complete sample table does: a fragment adds nothing to it, and a
        // decoder that got no `avcC` here could not start at any of these rows.
        assert_eq!(
            track.configuration.get(..4),
            Some(&[1, 0x64, 0x00, 0x0d][..]),
            "an H.264 configuration record, version and profile and length size"
        );
        let samples = track.samples.expanded().expect("an expanded index");
        assert_eq!(samples.len(), 25, "five fragments of five rows each");
        // Each tuple is one row as the fragments state it: where its bytes start
        // and how many, then decode time, display time and length in ticks of
        // 12 800 Hz, then whether a player may start from it. The display times
        // are the decode ones plus the composition shift each row carries, and
        // only the first row of a fragment is a keyframe - which is the fragment
        // form of a `stss` list, and what a seek lands on.
        #[rustfmt::skip]
        let expected: [(u64, u32, u64, i64, u32, bool); 25] = [
            (   930,  3485,      0,   1024, 512, true),
            (  4415,   268,    512,   3072, 512, false),
            (  4683,    68,   1024,   2048, 512, false),
            (  4751,    36,   1536,   1536, 512, false),
            (  4787,    33,   2048,   2560, 512, false),
            (  4972,  3066,   2560,   3584, 512, true),
            (  8038,   258,   3072,   5632, 512, false),
            (  8296,    63,   3584,   4608, 512, false),
            (  8359,    25,   4096,   4096, 512, false),
            (  8384,    30,   4608,   5120, 512, false),
            (  8566,  3066,   5120,   6144, 512, true),
            ( 11632,   245,   5632,   8192, 512, false),
            ( 11877,    70,   6144,   7168, 512, false),
            ( 11947,    50,   6656,   6656, 512, false),
            ( 11997,    42,   7168,   7680, 512, false),
            ( 12191,  3087,   7680,   8704, 512, true),
            ( 15278,   232,   8192,  10240, 512, false),
            ( 15510,    50,   8704,   9216, 512, false),
            ( 15560,    28,   9216,   9728, 512, false),
            ( 15588,   138,   9728,  10752, 512, false),
            ( 15878,  3018,  10240,  11264, 512, true),
            ( 18896,   240,  10752,  12800, 512, false),
            ( 19136,    64,  11264,  11776, 512, false),
            ( 19200,    27,  11776,  12288, 512, false),
            ( 19227,   125,  12288,  13312, 512, false),        ];
        for (index, sample) in samples.iter().enumerate() {
            assert_eq!(entry(sample), expected[index], "sample {index}");
        }
        assert_eq!(
            track.duration, 12_800,
            "one second, as the last sample ends"
        );
    }

    #[test]
    fn every_fragmented_sample_reads_the_bytes_its_index_points_at() {
        // The index is only worth what the reader can fetch by it: each packet
        // has to come back the length the row said, and the whole walk has to
        // cover the media exactly once - which is what the audio take's one
        // `mdat` and the video take's five each of their own test together.
        for (take, samples, media) in [(FRAG_AUDIO, 58usize, 18_718usize), (FRAG_VIDEO, 25, 17_814)]
        {
            let mut file = demux(take).expect("the take opens");
            let track = &file.tracks()[0];
            let indexed: usize = track
                .samples
                .expanded()
                .expect("an expanded index")
                .iter()
                .map(|s| usize::try_from(s.size).unwrap())
                .sum();
            assert_eq!(indexed, media, "the rows add up to the media they name");
            let mut read = 0usize;
            for index in 0..samples {
                let mut packet = Vec::new();
                file.read_packet(0, index, &mut packet).expect("packet");
                assert_eq!(
                    packet.len(),
                    usize::try_from(file.tracks()[0].samples.get(index).unwrap().size).unwrap()
                );
                read += packet.len();
            }
            assert_eq!(read, media, "and nothing was read twice or left over");
        }
    }

    #[test]
    fn a_fragment_that_leaves_out_its_decode_time_continues_the_track() {
        // `tfdt` is optional, and a muxer appending to a live stream is what
        // leaves it out. The take says 2 560 for its second fragment either way,
        // so hiding that box only keeps the test honest if the stamps are still
        // the ones the first fragment's samples add up to.
        let take = hiding(FRAG_VIDEO, VIDEO_TFDT2_KIND);
        let file = demux(&take).expect("the take opens");
        let samples = file.tracks()[0]
            .samples
            .expanded()
            .expect("an expanded index");
        assert_eq!(samples.len(), 25);
        assert_eq!(
            samples[5].dts, 2_560,
            "where the last sample of the one before ended"
        );
        assert_eq!(samples[5].pts, 3_584, "and its own shift on top");
        assert_eq!(
            samples[10].dts, 5_120,
            "the next fragment still says its own"
        );
        assert_eq!(
            samples[9].offset, 8_384,
            "and the run still measures from a row's end"
        );
    }


    #[test]
    fn fragment_validation_preserves_refusals_and_resolves_an_implicit_base() {
        // Flags this reader has no rule for, a run whose rows do not fill it, a
        // sample reaching past the media: each
        // is said in the bytes of the take above, and each has to stop the file
        // rather than index a wrong sample list a player would play quietly.
        let error = demux(&rewriting(FRAG_AUDIO, &[(AUDIO_TFHD_FLAGS, 0x0002_0078)]))
            .err()
            .expect("a reserved `tfhd` bit is no reading this one has");
        assert!(
            error.to_string().contains("track-fragment header flags"),
            "{error}"
        );
        let error = demux(&rewriting(FRAG_AUDIO, &[(AUDIO_TRUN_COUNT, 57)]))
            .err()
            .expect("57 rows are not 476 bytes of them");
        assert!(error.to_string().contains("track-run size"), "{error}");
        let error = demux(&rewriting(
            FRAG_AUDIO,
            &[(AUDIO_TRUN_ROW0_SIZE, 0x0fff_ffff)],
        ))
        .err()
        .expect("no sample is 268 MB of a 20 KB take");
        assert!(error.to_string().contains("outside mdat"), "{error}");
        // The first fragment has a defined implicit moof base even without
        // default-base-is-moof. Its complete index and payload must match.
        let implicit = rewriting(FRAG_AUDIO, &[(AUDIO_TFHD_FLAGS, 0x0000_0038)]);
        let mut actual = demux(&implicit).expect("the first fragment has an implicit base");
        let mut expected = demux(FRAG_AUDIO).unwrap();
        assert_eq!(actual.tracks().len(), expected.tracks().len());
        for track in 0..actual.tracks().len() {
            assert_eq!(actual.tracks()[track].duration, expected.tracks()[track].duration);
            assert_eq!(actual.tracks()[track].timescale, expected.tracks()[track].timescale);
            assert_eq!(actual.tracks()[track].samples.len(), expected.tracks()[track].samples.len());
            for sample in 0..actual.tracks()[track].samples.len() {
                assert_eq!(entry(&actual.tracks()[track].samples.get(sample).unwrap()), entry(&expected.tracks()[track].samples.get(sample).unwrap()));
                let (mut a,mut b)=(Vec::new(),Vec::new());
                actual.read_packet(track,sample,&mut a).unwrap();
                expected.read_packet(track,sample,&mut b).unwrap();
                assert_eq!(a,b);
            }
        }
        // An init segment on its own names no media at all: `mvex` says the file
        // indexes by fragment and no fragment was ever written, which is what a
        // stream that stopped before it began leaves behind.
        let error = demux(&FRAG_AUDIO[..AUDIO_MOOF])
            .err()
            .expect("an init segment is not a playable file");
        assert!(
            error.to_string().contains("init segment without media"),
            "{error}"
        );
        // And the same take whole is what all four of those bytes came from.
        assert!(demux(FRAG_AUDIO).is_ok());
    }


    #[test]
    fn expanded_index_is_budgeted_before_the_sample_vector_is_allocated() {
        let error = super::expanded_index(
            &[],
            b"mp4a",
            &[],
            1_000_000,
            vec![(0, 1)],
            1_000_000,
            1 << 20,
            |_| Ok(4),
            &[],
        )
        .err()
        .expect("a 40 MiB index cannot fit a 1 MiB metadata budget");
        assert!(error.to_string().contains("metadata budget"), "{error}");
    }
}
