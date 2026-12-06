//! Owned audio decoding, float PCM mix and channel merge without FFmpeg.
#![forbid(unsafe_code)]
use crate::owned_wav_file::write_wav_f32le;
use fvid_media_info::AudioDecodeStats;
pub use fvid_media_info::{MixAudioOptions, MixAudioStats, MixDuration};
use std::path::{Path, PathBuf};
type Result<T> = std::result::Result<T, String>;

pub fn mix_audio(
    sources: &[PathBuf],
    destination: &Path,
    options: &MixAudioOptions,
) -> Result<MixAudioStats> {
    mix_audio_with_controls(sources, destination, options, &Default::default())
}
pub fn mix_audio_with_controls(
    sources: &[PathBuf],
    destination: &Path,
    options: &MixAudioOptions,
    controls: &fvid_control::CopyOptions,
) -> Result<MixAudioStats> {
    mix_with_controls(sources, destination, options, controls)
}
pub fn merge_audio(sources: &[PathBuf], destination: &Path) -> Result<MergeAudioStats> {
    merge_audio_with_controls(sources, destination, &Default::default())
}
pub fn merge_audio_with_controls(
    sources: &[PathBuf],
    destination: &Path,
    controls: &fvid_control::CopyOptions,
) -> Result<MergeAudioStats> {
    merge_with_controls(sources, destination, controls)
}

/// Build a read-only plan from the same owned decoder configuration as execution.
pub fn plan_mix_audio(
    sources: &[PathBuf],
    options: &MixAudioOptions,
) -> Result<fvid_media_info::MediaPlan> {
    plan_mix_audio_with_controls(sources, options, &Default::default())
}
pub fn plan_mix_audio_with_controls(
    sources: &[PathBuf],
    options: &MixAudioOptions,
    controls: &fvid_control::CopyOptions,
) -> Result<fvid_media_info::MediaPlan> {
    validate_mix_controls(controls)?;
    if !(2..=16).contains(&sources.len()) {
        return Err("mix-audio requires 2..=16 inputs".into());
    }
    let weights = expand_weights(sources.len(), &options.weights)?;
    let sum: f32 = weights.iter().sum();
    if !sum.is_finite() || sum <= 0.0 {
        return Err("mix-audio weight sum must be finite and > 0".into());
    }
    audio_plan_with_controls(
        sources,
        false,
        format!(
            "weighted float mix, duration={}, normalize={}, weights={weights:?}",
            options.duration.as_str(),
            options.normalize
        ),
        controls,
    )
}
pub fn plan_merge_audio(sources: &[PathBuf]) -> Result<fvid_media_info::MediaPlan> {
    plan_merge_audio_with_controls(sources, &Default::default())
}
pub fn plan_merge_audio_with_controls(
    sources: &[PathBuf],
    controls: &fvid_control::CopyOptions,
) -> Result<fvid_media_info::MediaPlan> {
    validate_mix_controls(controls)?;
    if sources.len() != 2 {
        return Err("merge-audio v1 requires exactly two inputs".into());
    }
    audio_plan_with_controls(
        sources,
        true,
        "concatenate channel vectors, shortest input duration".into(),
        controls,
    )
}
fn validate_mix_controls(controls: &fvid_control::CopyOptions) -> Result<()> {
    if controls.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err("media operation cancelled".into());
    }
    if controls.max_packet_bytes == 0 {
        return Err("packet byte limit must be positive".into());
    }
    if controls.max_packets == Some(0) {
        return Err("packet work limit requires at least one packet".into());
    }
    if controls.max_controlled_bytes == Some(0) {
        return Err("controlled memory limit must be positive".into());
    }
    crate::owned_budget::check_rss_budget(controls)?;
    if controls.streams.len() > 1
        || !controls.metadata_set.is_empty()
        || !controls.metadata_delete.is_empty()
        || !controls.stream_metadata_set.is_empty()
        || !controls.stream_metadata_delete.is_empty()
    {
        return Err(
            "owned audio mix/merge does not support stream selection or metadata mutations".into(),
        );
    }
    Ok(())
}
fn audio_plan_with_controls(
    sources: &[PathBuf],
    merge: bool,
    detail: String,
    controls: &fvid_control::CopyOptions,
) -> Result<fvid_media_info::MediaPlan> {
    use fvid_media_info::{MediaPlan, PlanStep};
    validate_mix_controls(controls)?;
    let mut geometry = None;
    let mut min_frames: Option<u64> = None;
    let mut total_input_pcm_bytes = 0u128;
    let mut total_out_channels = 0u32;
    for source in sources {
        validate_mix_controls(controls)?;
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(source).map_err(|e| e.to_string())?;
        let mut head = [0u8; 12];
        let mut head_len = 0;
        while head_len < head.len() {
            match file.read(&mut head[head_len..]) {
                Ok(0) => break,
                Ok(n) => head_len += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        let is_wave_header = matches!(&head[..head_len.min(4)], b"RIFF" | b"RIFX" | b"RF64")
            && head_len == 12
            && &head[8..12] == b"WAVE";
        let (rate, channels) = if is_wave_header {
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            if let Some(law) =
                crate::owned_wave_inspect::g711_law(&mut file, controls.cancel.as_ref())
                    .map_err(|e| e.to_string())?
            {
                let desc =
                    crate::owned_g711_wave_export::descriptor_from_file_and_law_for_decode(
                        file, law, None, controls,
                    )?;
                let rate = desc.sample_rate;
                let channels = desc.channels;
                let g711_frames = desc.estimated_frames;
                let info_len = desc.metadata_bytes;
                crate::owned_adts_export::check_spool_wave_export_budget(
                    rate,
                    channels,
                    32,
                    g711_frames.max(1024),
                    info_len,
                    false,
                    Default::default(),
                    controls,
                )?;
                let decoded_bytes = u128::from(g711_frames)
                    .saturating_mul(u128::from(channels))
                    .saturating_mul(4);
                total_input_pcm_bytes = total_input_pcm_bytes.saturating_add(decoded_bytes);
                min_frames = Some(min_frames.map_or(g711_frames, |m| m.min(g711_frames)));
                (rate, channels)
            } else {
                file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                let wave_info =
                    crate::owned_wave_inspect::inspect(&mut file, controls.cancel.as_ref())
                        .map_err(|e| e.to_string())?;
                if !wave_info.float || wave_info.bits_per_sample != 32 {
                    return Err(
                        "mix-audio requires float PCM inputs (flt); integer formats are not qualified"
                            .into(),
                    );
                }
                if wave_info.sample_frames == 0 || !(1..=255).contains(&wave_info.channels) {
                    return Err("audio mix/merge requires nonempty owned audio inputs".into());
                }
                let frame_bytes = usize::from(wave_info.block);
                let capacity = (4096 * frame_bytes)
                    .min(controls.max_packet_bytes / frame_bytes * frame_bytes);
                if capacity == 0 {
                    return Err("PCM packet limit cannot hold one sample frame".into());
                }
                let full_size = usize::try_from(wave_info.data_bytes)
                    .map_err(|_| "WAVE PCM payload exceeds address space")?;
                let limit = controls
                    .max_packets
                    .map(|packets| u128::from(packets) * capacity as u128)
                    .unwrap_or(full_size as u128);
                let size = (full_size as u128).min(limit) as usize;
                if size == 0 {
                    return Err("packet limit leaves no decoded audio samples".into());
                }
                if let Some(max_bytes) = controls.max_controlled_bytes {
                    if size > max_bytes {
                        return Err("controlled memory budget exceeded by WAVE PCM input".into());
                    }
                }
                let wave_frames = (size / frame_bytes) as u64;
                let decoded_bytes = u128::from(wave_frames)
                    .saturating_mul(u128::from(wave_info.channels))
                    .saturating_mul(4);
                total_input_pcm_bytes = total_input_pcm_bytes.saturating_add(decoded_bytes);
                min_frames = Some(min_frames.map_or(wave_frames, |m| m.min(wave_frames)));
                (wave_info.sample_rate, wave_info.channels)
            }
        } else {
            let (_, info) =
                crate::owned_audio_plan::plan_decode_audio_from_file_and_head_with_descriptor(
                    source,
                    file,
                    head,
                    head_len,
                    &Default::default(),
                    controls,
                )?;
            if info.precision != "float32" {
                return Err(
                    "mix-audio requires float PCM inputs (flt); integer formats are not qualified"
                        .into(),
                );
            }
            let frames = if info.adts && controls.max_controlled_bytes.is_some() {
                crate::owned_audio_plan::source_descriptor_for_decode(source, controls, None)?
                    .stage2_frames
            } else {
                info.stage2_frames
            };
            let decoded_bytes = u128::from(frames)
                .saturating_mul(u128::from(info.channels))
                .saturating_mul(4);
            total_input_pcm_bytes = total_input_pcm_bytes.saturating_add(decoded_bytes);
            min_frames = Some(min_frames.map_or(frames, |m| m.min(frames)));
            (info.rate, info.channels)
        };
        if !(1..=255).contains(&channels) {
            return Err("audio mix/merge requires nonempty owned audio inputs".into());
        }
        if let Some((expected_rate, expected_channels)) = geometry {
            if expected_rate != rate || (!merge && expected_channels != channels) {
                return Err("audio inputs must share sample rate and mixing channel count".into());
            }
        } else {
            geometry = Some((rate, channels));
        }
        total_out_channels = if merge {
            total_out_channels.saturating_add(u32::from(channels))
        } else {
            u32::from(channels)
        };
    }
    if merge && total_out_channels > 64 {
        return Err("merge-audio output exceeds 64 channels".into());
    }
    if let (Some(frames), Some(max_bytes)) = (min_frames, controls.max_controlled_bytes) {
        let out_bytes = u128::from(frames) * u128::from(total_out_channels) * 4;
        let working_bytes = if merge {
            total_input_pcm_bytes.saturating_add(out_bytes.saturating_mul(2))
        } else {
            total_input_pcm_bytes.saturating_add(out_bytes)
        };
        if working_bytes > max_bytes as u128 {
            return Err("controlled memory budget exceeded by audio mix/merge output buffer".into());
        }
    }
    Ok(MediaPlan {
        command: if merge { "merge-audio" } else { "mix-audio" }.into(),
        input: sources[0].clone(),
        inputs: sources.to_vec(),
        streams: Vec::new(),
        steps: vec![
            PlanStep {
                action: "decode".into(),
                detail: "owned audio decoder to float32 PCM".into(),
            },
            PlanStep {
                action: if merge { "merge" } else { "mix" }.into(),
                detail,
            },
            PlanStep {
                action: "encode".into(),
                detail: "owned float32 WAVE writer".into(),
            },
        ],
        graph: None,
        notes: vec!["no FFmpeg or libav execution".into()],
    })
}

pub(crate) fn decode_owned_audio_with_controls(
    source: &Path,
    controls: &fvid_control::CopyOptions,
) -> Result<(AudioDecodeStats, Vec<u8>)> {
    use std::io::{Seek, SeekFrom};
    validate_mix_controls(controls)?;
    let (file, head, head_len) = crate::owned_audio_plan::open_source_head(source)?;
    let mut head_file = Some(file);
    if head_len == 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        let mut wave_file = head_file.take().unwrap();
        wave_file
            .seek(SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        if crate::owned_wave_inspect::g711_law(&mut wave_file, controls.cancel.as_ref())
            .map_err(|e| e.to_string())?
            .is_some()
        {
            wave_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| e.to_string())?;
            head_file = Some(wave_file);
        } else {
            wave_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| e.to_string())?;
            match read_wave_from_file_with_admission(
                wave_file,
                Some(32),
                true,
                controls.cancel.as_ref(),
                controls.max_packet_bytes,
                controls.max_packets,
                |_, _, size| {
                    if let Some(limit) = controls.max_controlled_bytes {
                        if size > limit {
                            return Err(
                                "controlled memory budget exceeded by WAVE PCM input".into()
                            );
                        }
                    }
                    Ok(())
                },
                |_| crate::owned_budget::check_rss_budget(controls),
            ) {
                Ok(result) => return Ok(result),
                Err(err)
                    if err.starts_with("mix-audio requires float PCM inputs")
                        || err.starts_with("owned WAVE reader requires PCM or IEEE float") => {}
                Err(err) => return Err(err),
            }
        }
    }
    let spool = crate::owned_adts_export::Spool::create()?;
    let wave = spool.0.join("decoded.wav");
    match head_file {
        Some(file) => {
            crate::owned_audio_export::decode_audio_from_file_and_head(
                source, file, head, head_len, &wave, controls,
            )?;
        }
        None => {
            crate::owned_audio_export::decode_audio(source, &wave, controls)?;
        }
    }
    read_float_wave_with_admission(
        &wave,
        Some(32),
        controls.cancel.as_ref(),
        usize::MAX,
        None,
        |_, _, size| {
            if let Some(limit) = controls.max_controlled_bytes {
                if size > limit {
                    return Err("controlled memory budget exceeded by decoded PCM input".into());
                }
            }
            Ok(())
        },
        |_| crate::owned_budget::check_rss_budget(controls),
    )
}

#[cfg(test)]
pub(crate) fn decode_float_wave(source: &Path) -> Result<(AudioDecodeStats, Vec<u8>)> {
    decode_float_wave_controlled(source, None, |_| Ok(()))
}

#[cfg(test)]
pub(crate) fn decode_float_wave_controlled<F: FnMut(usize) -> Result<()>>(
    source: &Path,
    cancel: Option<&fvid_control::CancelFlag>,
    block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)> {
    read_float_wave_controlled(source, Some(32), cancel, block)
}
#[cfg(test)]
pub(crate) fn read_float_wave_controlled<F: FnMut(usize) -> Result<()>>(
    source: &Path,
    bits: Option<u16>,
    cancel: Option<&fvid_control::CancelFlag>,
    block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)> {
    read_float_wave_with_limits(source, bits, cancel, usize::MAX, None, block)
}
#[cfg(test)]
pub(crate) fn read_float_wave_with_limits<F: FnMut(usize) -> Result<()>>(
    source: &Path,
    bits: Option<u16>,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)> {
    read_float_wave_with_admission(
        source,
        bits,
        cancel,
        max_packet_bytes,
        max_packets,
        |_, _, _| Ok(()),
        block,
    )
}
pub(crate) fn read_float_wave_with_admission<F, A>(
    source: &Path,
    bits: Option<u16>,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    admit: A,
    block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)>
where
    F: FnMut(usize) -> Result<()>,
    A: FnMut(&mut std::fs::File, &crate::owned_wave_inspect::WaveInfo, usize) -> Result<()>,
{
    read_wave_with_admission(
        source,
        bits,
        true,
        cancel,
        max_packet_bytes,
        max_packets,
        admit,
        block,
    )
}
pub(crate) fn read_wave_with_admission<F, A>(
    source: &Path,
    bits: Option<u16>,
    float_only: bool,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    admit: A,
    block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)>
where
    F: FnMut(usize) -> Result<()>,
    A: FnMut(&mut std::fs::File, &crate::owned_wave_inspect::WaveInfo, usize) -> Result<()>,
{
    if cancel.is_some_and(|flag| flag.is_cancelled()) {
        return Err("media operation cancelled".to_owned());
    }
    let file = std::fs::File::open(source).map_err(|e| e.to_string())?;
    read_wave_from_file_with_admission(
        file,
        bits,
        float_only,
        cancel,
        max_packet_bytes,
        max_packets,
        admit,
        block,
    )
}
struct WaveReadPlan {
    info: crate::owned_wave_inspect::WaveInfo,
    size: usize,
    capacity: usize,
    rate: i32,
    frame_bytes: usize,
}
fn plan_wave_read<A>(
    file: &mut std::fs::File,
    bits: Option<u16>,
    float_only: bool,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    admit: &mut A,
) -> Result<WaveReadPlan>
where
    A: FnMut(&mut std::fs::File, &crate::owned_wave_inspect::WaveInfo, usize) -> Result<()>,
{
    let check = || {
        if cancel.is_some_and(|flag| flag.is_cancelled()) {
            Err("media operation cancelled".to_owned())
        } else {
            Ok(())
        }
    };
    let info = crate::owned_wave_inspect::inspect(file, cancel).map_err(|e| e.to_string())?;
    if (float_only && !info.float) || bits.is_some_and(|bits| info.bits_per_sample != bits) {
        return Err(
            "mix-audio requires float PCM inputs (flt); integer formats are not qualified".into(),
        );
    }
    if info.sample_frames == 0 || !(1..=255).contains(&info.channels) {
        return Err("no decoded audio samples or invalid channel count".into());
    }
    let rate = i32::try_from(info.sample_rate).map_err(|_| "invalid decoded audio rate")?;
    let frame_bytes = usize::from(info.block);
    let capacity = (4096 * frame_bytes).min(max_packet_bytes / frame_bytes * frame_bytes);
    if capacity == 0 {
        return Err("PCM packet limit cannot hold one sample frame".into());
    }
    let full_size =
        usize::try_from(info.data_bytes).map_err(|_| "WAVE PCM payload exceeds address space")?;
    let limit = max_packets
        .map(|packets| u128::from(packets) * capacity as u128)
        .unwrap_or(full_size as u128);
    let size = (full_size as u128).min(limit) as usize;
    if size == 0 {
        return Err("packet limit leaves no decoded audio samples".into());
    }
    admit(file, &info, size)?;
    check()?;
    Ok(WaveReadPlan { info, size, capacity, rate, frame_bytes })
}
fn validate_pcm_block(info: &crate::owned_wave_inspect::WaveInfo, bytes: &[u8]) -> Result<()> {
    let width = usize::from(info.bits_per_sample / 8);
    if info.float
        && bytes.chunks_exact(width).any(|sample| {
            if width == 4 {
                !f32::from_le_bytes(sample.try_into().unwrap()).is_finite()
            } else {
                !f64::from_le_bytes(sample.try_into().unwrap()).is_finite()
            }
        })
    {
        return Err("non-finite PCM sample".into());
    }
    if !info.float && info.valid_bits < info.bits_per_sample {
        let padding_mask = (1u32 << (info.bits_per_sample - info.valid_bits)) - 1;
        if bytes.chunks_exact(width).any(|sample| {
            let mut packed = [0u8; 4];
            packed[..width].copy_from_slice(sample);
            u32::from_le_bytes(packed) & padding_mask != 0
        }) {
            return Err("nonzero PCM padding bits".into());
        }
    }
    Ok(())
}
fn sample_format_name(info: &crate::owned_wave_inspect::WaveInfo) -> String {
    let width = usize::from(info.bits_per_sample / 8);
    if info.float {
        if width == 4 { "flt".into() } else { "dbl".into() }
    } else {
        match width {
            1 => "u8".into(),
            2 => "s16".into(),
            _ => "s32".into(),
        }
    }
}
/// Decode a WAVE payload one bounded block at a time into `on_block`, so an
/// export never needs the whole stream resident. `admit` sees the total size
/// before the first byte is read and remains the only memory gate.
pub(crate) fn stream_wave_from_file_with_admission<B, A>(
    mut file: std::fs::File,
    bits: Option<u16>,
    float_only: bool,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    mut admit: A,
    mut on_block: B,
) -> Result<AudioDecodeStats>
where
    B: FnMut(&[u8]) -> Result<()>,
    A: FnMut(&mut std::fs::File, &crate::owned_wave_inspect::WaveInfo, usize) -> Result<()>,
{
    use std::io::{Read, Seek, SeekFrom};
    let check = || {
        if cancel.is_some_and(|flag| flag.is_cancelled()) {
            Err("media operation cancelled".to_owned())
        } else {
            Ok(())
        }
    };
    check()?;
    let plan = plan_wave_read(
        &mut file,
        bits,
        float_only,
        cancel,
        max_packet_bytes,
        max_packets,
        &mut admit,
    )?;
    file.seek(SeekFrom::Start(plan.info.data_offset))
        .map_err(|e| e.to_string())?;
    let mut buffer = vec![0u8; plan.capacity.min(plan.size)];
    let mut remaining = plan.size;
    let mut blocks = 0u64;
    while remaining > 0 {
        check()?;
        let want = plan.capacity.min(remaining);
        let bytes = &mut buffer[..want];
        file.read_exact(bytes).map_err(|e| e.to_string())?;
        validate_pcm_block(&plan.info, bytes)?;
        blocks += 1;
        on_block(bytes)?;
        check()?;
        remaining -= want;
    }
    Ok(AudioDecodeStats {
        sample_frames: (plan.size / plan.frame_bytes) as u64,
        decoded_frames: blocks,
        sample_rate: plan.rate,
        channels: i32::from(plan.info.channels),
        sample_format: sample_format_name(&plan.info),
        planar_interleave_bytes: 0,
        decode_errors: 0,
    })
}
pub(crate) fn read_wave_from_file_with_admission<F, A>(
    mut file: std::fs::File,
    bits: Option<u16>,
    float_only: bool,
    cancel: Option<&fvid_control::CancelFlag>,
    max_packet_bytes: usize,
    max_packets: Option<u64>,
    mut admit: A,
    mut block: F,
) -> Result<(AudioDecodeStats, Vec<u8>)>
where
    F: FnMut(usize) -> Result<()>,
    A: FnMut(&mut std::fs::File, &crate::owned_wave_inspect::WaveInfo, usize) -> Result<()>,
{
    use std::io::{Read, Seek, SeekFrom};
    let check = || {
        if cancel.is_some_and(|flag| flag.is_cancelled()) {
            Err("media operation cancelled".to_owned())
        } else {
            Ok(())
        }
    };
    check()?;
    let plan = plan_wave_read(
        &mut file,
        bits,
        float_only,
        cancel,
        max_packet_bytes,
        max_packets,
        &mut admit,
    )?;
    let info = plan.info;
    let size = plan.size;
    let capacity = plan.capacity;
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(size)
        .map_err(|_| "cannot allocate WAVE PCM payload")?;
    pcm.resize(size, 0);
    file.seek(SeekFrom::Start(info.data_offset))
        .map_err(|e| e.to_string())?;
    let mut blocks = 0;
    for bytes in pcm.chunks_mut(capacity) {
        check()?;
        file.read_exact(bytes).map_err(|e| e.to_string())?;
        validate_pcm_block(&info, bytes)?;
        blocks += 1;
        block(bytes.len())?;
        check()?;
    }
    Ok((
        AudioDecodeStats {
            sample_frames: (size / plan.frame_bytes) as u64,
            decoded_frames: blocks,
            sample_rate: plan.rate,
            channels: i32::from(info.channels),
            sample_format: sample_format_name(&info),
            planar_interleave_bytes: 0,
            decode_errors: 0,
        },
        pcm,
    ))
}
fn mix_with_controls(
    sources: &[PathBuf],
    destination: &Path,
    options: &MixAudioOptions,
    controls: &fvid_control::CopyOptions,
) -> Result<MixAudioStats> {
    mix_with_controls_and_decoder(
        sources,
        destination,
        options,
        controls,
        decode_owned_audio_with_controls,
    )
}
fn mix_with_controls_and_decoder<D>(
    sources: &[PathBuf],
    destination: &Path,
    options: &MixAudioOptions,
    controls: &fvid_control::CopyOptions,
    decoder: D,
) -> Result<MixAudioStats>
where
    D: Fn(&Path, &fvid_control::CopyOptions) -> Result<(AudioDecodeStats, Vec<u8>)> + Sync,
{
    if !cfg!(target_endian = "little") {
        return Err("PCM export requires little-endian host".into());
    }
    validate_mix_controls(controls)?;
    if !(2..=16).contains(&sources.len()) {
        return Err("mix-audio requires 2..=16 inputs".into());
    }
    if destination.extension().and_then(|v| v.to_str()) != Some("wav") {
        return Err("mix-audio requires a .wav output".into());
    }
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    let _ = options.duration;
    let weights = expand_weights(sources.len(), &options.weights)?;
    let weight_sum: f32 = weights.iter().copied().sum();
    if !(weight_sum.is_finite() && weight_sum > 0.0) {
        return Err("mix-audio weight sum must be finite and > 0".into());
    }

    // Parallel demux/decode: independent contexts per input.
    let decoded = std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .iter()
            .map(|source| scope.spawn(|| decoder(source, controls)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("mix-audio decode worker"))
            .collect::<Result<Vec<_>>>()
    })?;
    validate_mix_controls(controls)?;

    let (stats0, _) = &decoded[0];
    for (stats, _) in &decoded[1..] {
        if stats.sample_rate != stats0.sample_rate || stats.channels != stats0.channels {
            return Err("mix-audio inputs must share sample rate and channel count".into());
        }
    }

    let channels = stats0.channels as usize;
    if channels == 0 {
        return Err("decoded PCM sample count is not channel-aligned".into());
    }
    let frames = decoded
        .iter()
        .map(|(_, pcm)| {
            if pcm.len() % (channels * 4) != 0 {
                return Err("decoded PCM sample count is not channel-aligned".to_string());
            }
            Ok(pcm.len() / (channels * 4))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .min()
        .unwrap_or(0);
    let samples = frames * channels;
    if let Some(limit) = controls.max_controlled_bytes {
        let input_pcm_bytes = decoded
            .iter()
            .fold(0usize, |sum, (_, pcm)| sum.saturating_add(pcm.len()));
        if input_pcm_bytes.saturating_add(samples.saturating_mul(4)) > limit {
            return Err("controlled memory budget exceeded by audio mix output buffer".into());
        }
    }
    let scales: Vec<f32> = weights
        .iter()
        .map(|&w| if options.normalize { w / weight_sum } else { w })
        .collect();
    let mut out = Vec::new();
    out.try_reserve_exact(samples)
        .map_err(|_| "cannot allocate audio mix output buffer".to_string())?;
    out.resize(samples, 0.0);
    // Match FFmpeg amix fmac into an f32 buffer: each input is scaled in f64-wide
    // expression then stored back to f32 (N=2 coincides with pure f32; N>2 needs this).
    for (pcm, &scale) in decoded.iter().map(|(_, pcm)| pcm).zip(scales.iter()) {
        validate_mix_controls(controls)?;
        let src = pcm
            .chunks_exact(4)
            .take(samples)
            .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()));
        let scale = f64::from(scale);
        for (idx, (dst, sample)) in out.iter_mut().zip(src).enumerate() {
            if idx % 4096 == 0 {
                validate_mix_controls(controls)?;
            }
            *dst = (f64::from(*dst) + f64::from(sample) * scale) as f32;
        }
    }

    validate_mix_controls(controls)?;
    write_wav_f32le(destination, stats0.sample_rate, stats0.channels, &out)?;
    Ok(MixAudioStats {
        backend: "native decode + amix-compatible float mix",
        sample_frames: frames as u64,
        sample_rate: stats0.sample_rate,
        channels: stats0.channels,
        sample_format: "flt".into(),
        inputs: sources.len(),
        duration: options.duration.as_str(),
        normalize: options.normalize,
        weights,
    })
}

fn expand_weights(inputs: usize, weights: &[f32]) -> Result<Vec<f32>> {
    if weights.is_empty() {
        return Ok(vec![1.0; inputs]);
    }
    if weights.len() > inputs {
        return Err("mix-audio weights exceed input count".into());
    }
    for &w in weights {
        if !(w.is_finite() && w >= 0.0) {
            return Err("mix-audio weights must be finite and >= 0".into());
        }
    }
    let mut out = weights.to_vec();
    let last = *out.last().unwrap();
    while out.len() < inputs {
        out.push(last);
    }
    Ok(out)
}

pub use fvid_media_info::MergeAudioStats;

fn merge_with_controls(
    sources: &[PathBuf],
    destination: &Path,
    controls: &fvid_control::CopyOptions,
) -> Result<MergeAudioStats> {
    merge_with_controls_and_decoder(
        sources,
        destination,
        controls,
        decode_owned_audio_with_controls,
    )
}
fn merge_with_controls_and_decoder<D>(
    sources: &[PathBuf],
    destination: &Path,
    controls: &fvid_control::CopyOptions,
    decoder: D,
) -> Result<MergeAudioStats>
where
    D: Fn(&Path, &fvid_control::CopyOptions) -> Result<(AudioDecodeStats, Vec<u8>)> + Sync,
{
    if !cfg!(target_endian = "little") {
        return Err("PCM export requires little-endian host".into());
    }
    validate_mix_controls(controls)?;
    if sources.len() != 2 {
        return Err("merge-audio v1 requires exactly two inputs".into());
    }
    if destination.extension().and_then(|v| v.to_str()) != Some("wav") {
        return Err("merge-audio requires a .wav output".into());
    }
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    let (decoded_a, decoded_b) = std::thread::scope(|scope| {
        let left = scope.spawn(|| decoder(&sources[0], controls));
        let right = scope.spawn(|| decoder(&sources[1], controls));
        (
            left.join().expect("merge-audio decode worker"),
            right.join().expect("merge-audio decode worker"),
        )
    });
    let (stats_a, pcm_a) = decoded_a?;
    let (stats_b, pcm_b) = decoded_b?;
    validate_mix_controls(controls)?;
    if stats_a.sample_rate != stats_b.sample_rate {
        return Err("merge-audio inputs must share sample rate".into());
    }
    let ch_a = stats_a.channels as usize;
    let ch_b = stats_b.channels as usize;
    if ch_a == 0 || ch_b == 0 {
        return Err("merge-audio inputs must have at least one channel".into());
    }
    if pcm_a.len() % (ch_a * 4) != 0 || pcm_b.len() % (ch_b * 4) != 0 {
        return Err("decoded PCM sample count is not channel-aligned".into());
    }
    let frames = (pcm_a.len() / (ch_a * 4)).min(pcm_b.len() / (ch_b * 4));
    let out_ch = ch_a
        .checked_add(ch_b)
        .ok_or("merge-audio channel count overflow")?;
    if out_ch > 64 {
        return Err("merge-audio output exceeds 64 channels".into());
    }
    if let Some(limit) = controls.max_controlled_bytes {
        let input_pcm_bytes = pcm_a.len().saturating_add(pcm_b.len());
        let out_bytes = frames.saturating_mul(out_ch).saturating_mul(4);
        if input_pcm_bytes.saturating_add(out_bytes.saturating_mul(2)) > limit {
            return Err("controlled memory budget exceeded by audio merge output buffer".into());
        }
    }
    let total_samples = frames
        .checked_mul(out_ch)
        .ok_or("merge-audio sample count overflow")?;
    let mut out = Vec::new();
    out.try_reserve_exact(total_samples)
        .map_err(|_| "cannot allocate audio merge output buffer".to_string())?;
    out.resize(total_samples, 0.0);
    for frame in 0..frames {
        if frame % 4096 == 0 {
            validate_mix_controls(controls)?;
        }
        let dst = &mut out[frame * out_ch..(frame + 1) * out_ch];
        for (slot, sample) in dst[..ch_a]
            .iter_mut()
            .zip(pcm_a[frame * ch_a * 4..(frame + 1) * ch_a * 4].chunks_exact(4))
        {
            *slot = f32::from_le_bytes(sample.try_into().unwrap());
        }
        for (slot, sample) in dst[ch_a..]
            .iter_mut()
            .zip(pcm_b[frame * ch_b * 4..(frame + 1) * ch_b * 4].chunks_exact(4))
        {
            *slot = f32::from_le_bytes(sample.try_into().unwrap());
        }
    }
    validate_mix_controls(controls)?;
    write_wav_f32le(destination, stats_a.sample_rate, out_ch as i32, &out)?;
    Ok(MergeAudioStats {
        backend: "native decode + amerge-compatible channel merge",
        sample_frames: frames as u64,
        sample_rate: stats_a.sample_rate,
        channels: out_ch as i32,
        sample_format: "flt".into(),
        inputs: 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Files(PathBuf);
    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn wav_mix_weights_shortest_merge_and_public_entrypoints_are_owned() {
        let files =
            Files(std::env::temp_dir().join(format!("fvid-owned-mix-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&files.0);
        std::fs::create_dir(&files.0).unwrap();
        let first = files.0.join("a.wav");
        let second = files.0.join("b.wav");
        write_wav_f32le(&first, 48000, 2, &[0.25, -0.5, 0.5, 0.25, 1., 1.]).unwrap();
        write_wav_f32le(&second, 48000, 2, &[0.75, 0.5, -0.25, 0.75]).unwrap();
        let sources = [first, second];
        let plan = plan_mix_audio(&sources, &MixAudioOptions::default()).unwrap();
        assert_eq!(plan.command, "mix-audio");
        assert!(plan.graph.is_none());
        assert_eq!(plan_merge_audio(&sources).unwrap().command, "merge-audio");
        assert!(
            plan_mix_audio(
                &sources,
                &MixAudioOptions {
                    weights: vec![-1.0],
                    ..Default::default()
                }
            )
            .is_err()
        );

        let mixed = files.0.join("mix.wav");
        let stats = crate::mix_audio(&sources, &mixed, &MixAudioOptions::default()).unwrap();
        assert_eq!(stats.sample_frames, 2);
        assert_eq!(stats.channels, 2);
        assert_eq!(stats.weights, [1., 1.]);
        let (_, pcm) = decode_float_wave(&mixed).unwrap();
        let floats: Vec<_> = pcm
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(floats, [0.5, 0., 0.125, 0.5]);
        let weighted = files.0.join("weighted.wav");
        let options = MixAudioOptions {
            normalize: false,
            weights: vec![2., 1.],
            ..Default::default()
        };
        mix_audio(&sources, &weighted, &options).unwrap();
        let (_, pcm) = decode_float_wave(&weighted).unwrap();
        let floats: Vec<_> = pcm
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(floats, [1.25, -0.5, 0.75, 1.25]);
        let merged = files.0.join("merge.wav");
        let stats = crate::merge_audio(&sources, &merged).unwrap();
        assert_eq!(stats.sample_frames, 2);
        assert_eq!(stats.channels, 4);
        let (_, pcm) = decode_float_wave(&merged).unwrap();
        let floats: Vec<_> = pcm
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(floats, [0.25, -0.5, 0.75, 0.5, 0.5, 0.25, -0.25, 0.75]);
        let original = std::fs::read(&mixed).unwrap();
        assert!(mix_audio(&sources, &mixed, &options).is_err());
        assert_eq!(std::fs::read(&mixed).unwrap(), original);
        let invalid = files.0.join("invalid.wav");
        let options = MixAudioOptions {
            weights: vec![-1.],
            ..Default::default()
        };
        assert!(mix_audio(&sources, &invalid, &options).is_err());
        assert!(!invalid.exists());
    }
}
