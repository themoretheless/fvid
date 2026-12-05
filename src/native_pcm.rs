//! Owned streaming RIFF/WAVE PCM inspection, sample slicing and float conversion.
pub(crate) mod normalize;
pub use normalize::{NormalizationPhase, NormalizationProgress, NormalizationProgressHook, normalize_file_controlled as normalize_loudness_file_controlled, normalize_file_with_options as normalize_loudness_file_with_options, NormalizeTarget, NormalizeReport, normalize_file as normalize_loudness_file};
pub(crate) mod loudness;
pub use loudness::{IntegratedLoudness, LoudnessMeter, default_weights as loudness_channel_weights, default_weights_with_options as loudness_channel_weights_with_options, measure_file_controlled as measure_loudness_file_controlled, measure_file_with_options as measure_loudness_file_with_options, measure_file as measure_loudness_file};
pub use fvid_media::owned_k_weight::KWeighting;
use crate::{
    Result, invalid,
    media_control::{CancelFlag, ProgressEvent, ProgressHook},
};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub use fvid_media_info::PcmTrimStats;

#[derive(Debug, Clone, Copy)]
pub struct WaveInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub float: bool,
    pub valid_bits: u16,
    pub channel_mask: u32,
    pub channel_mask_explicit: bool,
    data_offset: u64,
    pub sample_frames: u64,
    block: u16,
    data_bytes: u32,
    end: u64,
}

impl WaveInfo {
    /// Stored sample representation; trimming never converts these bytes.
    pub fn codec(&self) -> String {
        if self.float {
            format!("pcm_f{}le", self.bits_per_sample)
        } else if self.bits_per_sample == 8 {
            "pcm_u8".into()
        } else {
            format!("pcm_s{}le", self.bits_per_sample)
        }
    }
    pub fn effective_channel_mask(&self) -> u32 {
        if !self.channel_mask_explicit && self.channels <= 2 {
            fvid_media::owned_pcm_channels::standard_mask(self.channels).unwrap_or(0) as u32
        } else {
            self.channel_mask
        }
    }
    pub(crate) fn to_media_wave_info(self) -> fvid_media::owned_wave_inspect::WaveInfo {
        fvid_media::owned_wave_inspect::WaveInfo {
            sample_rate: self.sample_rate,
            channels: self.channels,
            bits_per_sample: self.bits_per_sample,
            float: self.float,
            valid_bits: self.valid_bits,
            channel_mask: self.channel_mask,
            channel_mask_explicit: self.channel_mask_explicit,
            data_offset: self.data_offset,
            sample_frames: self.sample_frames,
            block: self.block,
            data_bytes: self.data_bytes,
            end: self.end,
        }
    }
    pub fn frame_bytes(&self) -> u16 {
        self.block
    }
    pub fn data_bytes(&self) -> u32 {
        self.data_bytes
    }
    /// Exact half-open sample range, clipped at EOF. Shared by plans and writes.
    pub fn interval(&self, from: i64, to: i64) -> Result<std::ops::Range<u64>> {
        if from < 0 || to <= from {
            return Err(invalid("PCM interval requires 0 <= from < to"));
        }
        let first = boundary(from, self.sample_rate)?.min(self.sample_frames);
        let last = boundary(to, self.sample_rate)?.min(self.sample_frames);
        if last <= first {
            return Err(invalid("no PCM samples in selected interval"));
        }
        Ok(first..last)
    }
}

fn is_g711_riff_wave<R: Read + Seek>(input: &mut R, head: &[u8; 12]) -> bool {
    if &head[..4] != b"RIFF" || &head[8..] != b"WAVE" {
        return false;
    }
    let Ok(length) = input.seek(SeekFrom::End(0)) else {
        return false;
    };
    let end = u64::from(u32::from_le_bytes(head[4..8].try_into().unwrap())) + 8;
    if end != length {
        return false;
    }
    let mut at = 12;
    while at < end {
        let Ok((tag, size, next)) = chunk(input, at, end) else {
            return false;
        };
        if &tag == b"fmt " {
            if !matches!(size, 16 | 18 | 40) {
                return false;
            }
            let mut bytes = [0u8; 40];
            if input.read_exact(&mut bytes[..size as usize]).is_err() {
                return false;
            }
            let raw_tag = u16::from_le_bytes(bytes[..2].try_into().unwrap());
            let fmt_tag = if raw_tag == 0xfffe && size == 40 {
                u32::from_le_bytes(bytes[24..28].try_into().unwrap())
            } else {
                u32::from(raw_tag)
            };
            return matches!(fmt_tag, 6 | 7);
        }
        at = next;
    }
    false
}

pub(crate) fn is_wave_reader<R: Read + Seek>(input: &mut R) -> std::io::Result<bool> {
    input.seek(SeekFrom::Start(0))?;
    let mut prefix = [0; 12];
    match input.read_exact(&mut prefix) {
        Ok(()) => {
            if !matches!(&prefix[..4], b"RIFF" | b"RIFX" | b"RF64") || &prefix[8..] != b"WAVE" {
                input.seek(SeekFrom::Start(0))?;
                return Ok(false);
            }
            if is_g711_riff_wave(input, &prefix) {
                input.seek(SeekFrom::Start(0))?;
                return Ok(false);
            }
            input.seek(SeekFrom::Start(0))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            input.seek(SeekFrom::Start(0))?;
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub fn is_wave(path: &Path) -> std::io::Result<bool> {
    let mut file = File::open(path)?;
    is_wave_reader(&mut file)
}
fn check(cancel: Option<&CancelFlag>) -> Result<()> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        Err(invalid("media operation cancelled"))
    } else {
        Ok(())
    }
}
fn chunk<R: Read + Seek>(input: &mut R, at: u64, end: u64) -> Result<([u8; 4], u32, u64)> {
    if end - at < 8 {
        return Err(invalid("truncated WAVE chunk header"));
    }
    input.seek(SeekFrom::Start(at))?;
    let mut head = [0; 8];
    input.read_exact(&mut head)?;
    let size = u32::from_le_bytes(head[4..].try_into().unwrap());
    let next = at + 8 + u64::from(size) + u64::from(size & 1);
    if next > end {
        return Err(invalid("WAVE chunk exceeds RIFF extent"));
    }
    Ok((head[..4].try_into().unwrap(), size, next))
}
/// Inspect through the shared owned media parser.
pub fn inspect<R: Read + Seek>(input: &mut R, cancel: Option<&CancelFlag>) -> Result<WaveInfo> {
    let info = fvid_media::owned_wave_inspect::inspect(input, cancel)?;
    Ok(WaveInfo {
        sample_rate: info.sample_rate, channels: info.channels,
        bits_per_sample: info.bits_per_sample, float: info.float,
        valid_bits: info.valid_bits, channel_mask: info.channel_mask,
        channel_mask_explicit: info.channel_mask_explicit,
        data_offset: info.data_offset, sample_frames: info.sample_frames,
        block: info.block, data_bytes: info.data_bytes, end: info.end,
    })
}
fn boundary(us: i64, rate: u32) -> Result<u64> {
    let value = i128::from(us) * i128::from(rate);
    if us < 0 || value % 1_000_000 != 0 {
        return Err(invalid("PCM time boundary is not exactly representable"));
    }
    u64::try_from(value / 1_000_000).map_err(|_| invalid("PCM timestamp overflow"))
}
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Retain sample starts in the exact half-open microsecond interval. Metadata
/// safe to copy is byte-preserved, `fact` and RIFF/data lengths are rewritten.
/// Cancellation or any error leaves no destination; existing paths are never replaced.
pub fn trim_wave(
    source: &Path,
    destination: &Path,
    from: i64,
    to: i64,
    cancel: Option<&CancelFlag>,
    progress: Option<&ProgressHook>,
) -> Result<PcmTrimStats> {
    check(cancel)?;
    if from < 0 || to <= from {
        return Err(invalid("PCM interval requires 0 <= from < to"));
    }
    if destination.extension().and_then(|s| s.to_str()) != Some("wav") {
        return Err(invalid("native WAVE trim output requires .wav"));
    }
    if destination.symlink_metadata().is_ok() {
        return Err(invalid("output already exists"));
    }
    let mut input = File::open(source)?;
    let info = inspect(&mut input, cancel)?;
    let range = info.interval(from, to)?;
    let (first, last) = (range.start, range.end);
    let bytes = (last - first) * u64::from(info.block);
    let new_end = info.end - u64::from(info.data_bytes) - u64::from(info.data_bytes & 1)
        + bytes
        + (bytes & 1);
    write_wave(
        input.try_clone()?,
        info,
        destination,
        WaveExtent { end: new_end, frames: last - first },
        &mut [(
            input,
            info.data_offset + first * u64::from(info.block),
            bytes,
        )],
        cancel,
        progress,
    )
}

struct WaveExtent {
    end: u64,
    frames: u64,
}

fn write_wave(
    mut input: File,
    info: WaveInfo,
    destination: &Path,
    extent: WaveExtent,
    segments: &mut [(File, u64, u64)],
    cancel: Option<&CancelFlag>,
    progress: Option<&ProgressHook>,
) -> Result<PcmTrimStats> {
    let WaveExtent { end: new_end, frames } = extent;
    let bytes = frames * u64::from(info.block);
    if bytes > u64::from(u32::MAX)
        || new_end - 8 > u64::from(u32::MAX)
        || frames > u64::from(u32::MAX)
    {
        return Err(invalid(
            "concatenated WAVE exceeds RIFF size or sample count range",
        ));
    }
    if destination.symlink_metadata().is_ok() {
        return Err(invalid("output already exists"));
    }
    let directory = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (temporary, mut output) = (0..100)
        .find_map(|_| {
            let path = directory.join(format!(
                ".fvid-wave-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => Some(Ok((Temporary(path), file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .ok_or_else(|| invalid("cannot reserve WAVE output"))??;
    let mut stats = PcmTrimStats {
        packets: 0,
        sample_frames: frames,
        payload_bytes: 0,
        fvid_payload_copies: 0,
    };
    let emit = |s: &PcmTrimStats, done| {
        if let Some(h) = progress {
            h.emit(ProgressEvent {
                packets: s.packets,
                payload_bytes: s.payload_bytes,
                done,
            });
        }
    };
    emit(&stats, false);
    check(cancel)?;
    output.write_all(b"RIFF")?;
    output.write_all(&((new_end - 8) as u32).to_le_bytes())?;
    output.write_all(b"WAVE")?;
    let mut buffer = [0u8; 65536];
    let mut at = 12;
    while at < info.end {
        check(cancel)?;
        let (tag, size, next) = chunk(&mut input, at, info.end)?;
        output.write_all(&tag)?;
        if &tag == b"data" {
            output.write_all(&(bytes as u32).to_le_bytes())?;
            let capacity = buffer.len() / usize::from(info.block) * usize::from(info.block);
            for (source, offset, length) in segments.iter_mut() {
                source.seek(SeekFrom::Start(*offset))?;
                let mut remaining = *length;
                while remaining != 0 {
                    check(cancel)?;
                    let n = remaining.min(capacity as u64) as usize;
                    source.read_exact(&mut buffer[..n])?;
                    output.write_all(&buffer[..n])?;
                    remaining -= n as u64;
                    stats.packets += 1;
                    stats.payload_bytes += n as u64;
                    emit(&stats, false);
                }
            }
            if bytes & 1 != 0 {
                output.write_all(&[0])?;
            }
        } else if &tag == b"fact" {
            output.write_all(&size.to_le_bytes())?;
            output.write_all(&(frames as u32).to_le_bytes())?;
        } else {
            output.write_all(&size.to_le_bytes())?;
            let mut remaining = u64::from(size) + u64::from(size & 1);
            while remaining != 0 {
                check(cancel)?;
                let n = remaining.min(buffer.len() as u64) as usize;
                input.read_exact(&mut buffer[..n])?;
                output.write_all(&buffer[..n])?;
                remaining -= n as u64;
            }
        }
        at = next;
    }
    check(cancel)?;
    output.flush()?;
    output.sync_all()?;
    drop(output);
    check(cancel)?;
    crate::publish::publish_file(&temporary.0, destination)?;
    emit(&stats, true);
    Ok(stats)
}

impl WaveInfo {
    pub(crate) fn decode_interval(
        &self,
        interval: Option<(std::time::Duration, std::time::Duration)>,
    ) -> Result<std::ops::Range<u64>> {
        if interval.is_some_and(|(a, b)| a >= b) {
            return Err(invalid("audio interval requires from < to"));
        }
        let boundary = |t: std::time::Duration| -> Result<u64> {
            let n = t
                .as_nanos()
                .checked_mul(u128::from(self.sample_rate))
                .ok_or_else(|| invalid("PCM interval overflow"))?
                .div_ceil(1_000_000_000);
            Ok(n.min(u128::from(self.sample_frames)) as u64)
        };
        let (first, last) = match interval {
            Some((a, b)) => (boundary(a)?, boundary(b)?),
            None => (0, self.sample_frames),
        };
        if last <= first {
            return Err(invalid("no PCM samples in selected interval"));
        }
        Ok(first..last)
    }
    /// Converting samples independently preserves interleaving without knowing
    /// speaker positions. Rematrixing has a separate layout requirement.
    pub(crate) fn validate_decode(&self) -> Result<()> {
        if !(1..=64).contains(&self.channels) {
            return Err(invalid("native PCM decoding supports 1..=64 channels"));
        }
        if self.sample_rate > i32::MAX as u32 {
            return Err(invalid("PCM sample rate exceeds media schema range"));
        }
        Ok(())
    }
    pub(crate) fn validate_rematrix(&self) -> Result<()> {
        self.validate_decode()?;
        if !(1..=8).contains(&self.channels) {
            return Err(invalid(
                "native PCM rematrixing supports 1..=8 input channels",
            ));
        }
        if !fvid_media::owned_pcm_channels::rematrix_layout_supported(
            self.channels,
            self.effective_channel_mask(),
        ) {
            return Err(invalid(
                "native PCM rematrixing requires a supported explicit channel layout",
            ));
        }
        Ok(())
    }
}

/// Read selected PCM sample starts in [from,to), rounding up to the sample grid.
/// PCM needs no decoder pre-roll; retained interleaved frames are converted in
/// bounded blocks. Floating NaN/Inf and nonzero integer padding bits are errors.
pub(crate) fn decode_reader<R: Read + Seek, W: Write>(
    mut input: R,
    info: WaveInfo,
    output: &mut W,
    interval: Option<(std::time::Duration, std::time::Duration)>,
    control: &mut crate::native_media::DecodeProgress<'_>,
    max_packet_bytes: Option<usize>,
) -> Result<crate::native_media::AudioDecodeStats> {
    info.validate_decode()?;
    let range = info.decode_interval(interval)?;
    let (first, last) = (range.start, range.end);
    input.seek(SeekFrom::Start(
        info.data_offset + first * u64::from(info.block),
    ))?;
    let mut buffer = [0u8; 65536];
    let capacity = buffer.len().min(max_packet_bytes.unwrap_or(usize::MAX))
        / usize::from(info.block) * usize::from(info.block);
    if capacity == 0 { return Err(invalid("packet byte limit is smaller than one PCM sample frame")); }
    let mut remaining = (last - first) * u64::from(info.block);
    let sample_bytes = usize::from(info.bits_per_sample / 8);
    let mut blocks = 0;
    if info.float && sample_bytes == 4 {
        while remaining != 0 && !control.packet_limit_reached() {
            control.check()?;
            let n = remaining.min(capacity as u64) as usize;
            input.read_exact(&mut buffer[..n])?;
            for bytes in buffer[..n].chunks_exact(4) {
                if !f32::from_le_bytes(bytes.try_into().unwrap()).is_finite() {
                    return Err(invalid("non-finite PCM sample"));
                }
            }
            output.write_all(&buffer[..n])?;
            remaining -= n as u64;
            blocks += 1;
            control.packet(n)?;
        }
    } else {
        let mut float_buf = Vec::new();
        float_buf
            .try_reserve_exact((capacity / sample_bytes) * 4)
            .map_err(|_| invalid("cannot allocate PCM conversion buffer"))?;
        while remaining != 0 && !control.packet_limit_reached() {
            control.check()?;
            let n = remaining.min(capacity as u64) as usize;
            input.read_exact(&mut buffer[..n])?;
            float_buf.clear();
            for bytes in buffer[..n].chunks_exact(sample_bytes) {
                let value = if info.float {
                    f64::from_le_bytes(bytes.try_into().unwrap()) as f32
                } else {
                    let mut packed = [0u8; 4];
                    packed[..sample_bytes].copy_from_slice(bytes);
                    let raw = u32::from_le_bytes(packed);
                    let padding = info.bits_per_sample - info.valid_bits;
                    if padding != 0 && raw & ((1u32 << padding) - 1) != 0 {
                        return Err(invalid("nonzero PCM padding bits"));
                    }
                    if sample_bytes == 1 {
                        (f32::from(bytes[0]) - 128.0) / 128.0
                    } else {
                        let shift = 32 - u32::from(info.bits_per_sample);
                        let signed = ((raw << shift) as i32) >> shift;
                        (f64::from(signed) / (1u64 << (info.bits_per_sample - 1)) as f64) as f32
                    }
                };
                if !value.is_finite() {
                    return Err(invalid("non-finite PCM sample"));
                }
                float_buf.extend_from_slice(&value.to_le_bytes());
            }
            output.write_all(&float_buf)?;
            remaining -= n as u64;
            blocks += 1;
            control.packet(n)?;
        }
    }
    Ok(crate::native_media::AudioDecodeStats {
        sample_frames: last - first - remaining / u64::from(info.block),
        decoded_frames: blocks,
        sample_rate: info.sample_rate,
        channels: info.channels,
    })
}

type ConcatInputs = (WaveInfo, u64, Vec<(File, u64, u64)>);

fn concat_inputs(
    sources: &[PathBuf],
    cancel: Option<&CancelFlag>,
) -> Result<ConcatInputs> {
    check(cancel)?;
    if !(2..=256).contains(&sources.len()) {
        return Err(invalid("concat requires 2..=256 inputs"));
    }
    let mut template: Option<WaveInfo> = None;
    let mut segments = Vec::with_capacity(sources.len());
    let mut frames = 0u64;
    for source in sources {
        check(cancel)?;
        let mut input = File::open(source)?;
        let info = inspect(&mut input, cancel)?;
        if let Some(first) = template {
            if (
                first.sample_rate,
                first.channels,
                first.bits_per_sample,
                first.float,
                first.valid_bits,
                first.effective_channel_mask(),
                first.channel_mask_explicit,
            ) != (
                info.sample_rate,
                info.channels,
                info.bits_per_sample,
                info.float,
                info.valid_bits,
                info.effective_channel_mask(),
                info.channel_mask_explicit,
            ) {
                return Err(invalid(
                    "WAVE concat requires identical PCM formats and channel masks",
                ));
            }
        } else {
            template = Some(info);
        }
        frames = frames
            .checked_add(info.sample_frames)
            .ok_or_else(|| invalid("WAVE sample count overflow"))?;
        segments.push((input, info.data_offset, u64::from(info.data_bytes)));
    }
    let info = template.ok_or_else(|| invalid("missing WAVE input"))?;
    let bytes = frames
        .checked_mul(u64::from(info.block))
        .ok_or_else(|| invalid("WAVE payload size overflow"))?;
    let end = info.end - u64::from(info.data_bytes) - u64::from(info.data_bytes & 1)
        + bytes
        + (bytes & 1);
    if bytes > u64::from(u32::MAX) || frames > u64::from(u32::MAX) || end - 8 > u64::from(u32::MAX)
    {
        return Err(invalid(
            "concatenated WAVE exceeds RIFF size or sample count range",
        ));
    }
    Ok((info, frames, segments))
}

/// Validate all input headers and total RIFF size, without decoding samples.
pub fn concat_info(sources: &[PathBuf]) -> Result<(WaveInfo, u64)> {
    concat_info_with_cancel(sources, None)
}

pub fn concat_info_with_cancel(
    sources: &[PathBuf],
    cancel: Option<&CancelFlag>,
) -> Result<(WaveInfo, u64)> {
    let (info, frames, _) = concat_inputs(sources, cancel)?;
    Ok((info, frames))
}

/// Append raw PCM frames with one aligned 64 KiB buffer. Retain the first input's
/// format and safe metadata; recompute RIFF/data/fact lengths. Never overwrite.
pub fn concat_wave(
    sources: &[PathBuf],
    destination: &Path,
    cancel: Option<&CancelFlag>,
    progress: Option<&ProgressHook>,
) -> Result<PcmTrimStats> {
    check(cancel)?;
    if destination.extension().and_then(|s| s.to_str()) != Some("wav") {
        return Err(invalid("native WAVE concat output requires .wav"));
    }
    if !(2..=256).contains(&sources.len()) {
        return Err(invalid("concat requires 2..=256 inputs"));
    }
    if destination.symlink_metadata().is_ok() {
        return Err(invalid("output already exists"));
    }
    let (info, frames, mut segments) = concat_inputs(sources, cancel)?;
    let bytes = frames * u64::from(info.block);
    let end = info.end - u64::from(info.data_bytes) - u64::from(info.data_bytes & 1)
        + bytes
        + (bytes & 1);
    write_wave(
        segments[0].0.try_clone()?,
        info,
        destination,
        WaveExtent { end, frames },
        &mut segments,
        cancel,
        progress,
    )
}

#[cfg(test)]
mod directout_and_discrete_parity_tests {
    use super::*;

    fn classic_float_wav(rate: u32, channels: u16, samples: &[f32]) -> Vec<u8> {
        let block = channels * 4;
        let data_bytes = (samples.len() * 4) as u32;
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        out.extend_from_slice(&block.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn directout_and_discrete_layouts_match_across_native_and_budget_routes() {
        let dir = std::env::temp_dir().join(format!(
            "fvid-native-pcm-directout-parity-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let classic_mono = dir.join("classic-mono.wav");
        std::fs::write(&classic_mono, classic_float_wav(8000, 1, &[0.5])).unwrap();

        let mut direct_mono_bytes =
            fvid_media::owned_wav::float_wav_header_with_mask(8000, 1, 1, 0).unwrap();
        direct_mono_bytes.extend_from_slice(&0.5f32.to_le_bytes());
        let direct_mono = dir.join("direct-mono.wav");
        std::fs::write(&direct_mono, &direct_mono_bytes).unwrap();

        let info_classic = inspect(&mut File::open(&classic_mono).unwrap(), None).unwrap();
        assert!(!info_classic.channel_mask_explicit);
        assert_eq!(info_classic.effective_channel_mask(), 0x4);

        let info_direct = inspect(&mut File::open(&direct_mono).unwrap(), None).unwrap();
        assert!(info_direct.channel_mask_explicit);
        assert_eq!(info_direct.effective_channel_mask(), 0);

        assert!(
            concat_info(&[classic_mono.clone(), direct_mono.clone()]).is_err(),
            "classic mono (0x4) and DirectOut mono (0x0) must not concatenate"
        );

        let upmix_3 = crate::media::AudioDecodeTransform {
            channels: Some(3),
            ..Default::default()
        };
        for (label, src, expected) in [
            ("classic", &classic_mono, [0.0f32, 0.0, 0.5]),
            ("direct", &direct_mono, [0.5f32, 0.5, 0.0]),
        ] {
            for (tag, max_controlled_bytes) in [("native", None), ("budget", Some(16 << 20))] {
                let opts = crate::media::CopyOptions {
                    max_controlled_bytes,
                    ..Default::default()
                };
                crate::media::plan_decode_audio(src, &upmix_3, &opts).unwrap();
                let out = dir.join(format!("{label}-{tag}.f32le"));
                crate::media::decode_audio_transformed(src, &out, upmix_3.clone(), &opts).unwrap();
                let raw = std::fs::read(&out).unwrap();
                let actual: Vec<f32> = raw
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                    .collect();
                assert_eq!(actual, expected, "{label} {tag}");
            }
        }

        let mut discrete_4ch_bytes =
            fvid_media::owned_wav::float_wav_header_with_mask(8000, 4, 1, 0).unwrap();
        for s in [1.0f32, 0.0, 0.5, -0.5] {
            discrete_4ch_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let discrete_4ch = dir.join("discrete-4ch.wav");
        std::fs::write(&discrete_4ch, &discrete_4ch_bytes).unwrap();
        let downmix_2 = crate::media::AudioDecodeTransform {
            channels: Some(2),
            ..Default::default()
        };
        let mut results = Vec::new();
        for (tag, max_controlled_bytes) in [("native", None), ("budget", Some(16 << 20))] {
            let opts = crate::media::CopyOptions {
                max_controlled_bytes,
                ..Default::default()
            };
            crate::media::plan_decode_audio(&discrete_4ch, &downmix_2, &opts).unwrap();
            let out = dir.join(format!("discrete4-{tag}.f32le"));
            crate::media::decode_audio_transformed(&discrete_4ch, &out, downmix_2.clone(), &opts)
                .unwrap();
            results.push(std::fs::read(&out).unwrap());
        }
        assert_eq!(results[0], results[1], "native and budget routes must agree on discrete 4ch");
    }
}
