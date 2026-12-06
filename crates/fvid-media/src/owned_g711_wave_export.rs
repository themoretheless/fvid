//! Native G.711 RIFF/WAVE decode with controlled streaming and common WAVE DSP.
use crate::{
    owned_ogg_opus_export::{admit, check},
    owned_pcm_decoder::{PcmDecoder, PcmFormat},
    owned_wave_inspect::WaveInfo,
};
use fvid_control::{CopyOptions, ProgressEvent};
use fvid_media_info::{AudioDecodeStats, AudioDecodeTransform};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
type Result<T> = std::result::Result<T, String>;
struct Input {
    file: File,
    shape: WaveInfo,
    decoder: PcmDecoder,
    mask: u32,
    codec: &'static str,
}
pub(crate) fn recognizes(path: &Path, options: &CopyOptions) -> Result<bool> {
    check(options)?;
    let file = File::open(path).map_err(|e| e.to_string())?;
    recognizes_from_file(file, options)
}
pub(crate) fn recognizes_from_file(mut file: File, options: &CopyOptions) -> Result<bool> {
    check(options)?;
    crate::owned_wave_inspect::g711_law(&mut file, options.cancel.as_ref())
        .map(|law| law.is_some())
        .map_err(|e| e.to_string())
}
fn open_from_file_and_law(
    mut file: File,
    law: fvid_codecs::g711::Law,
    options: &CopyOptions,
) -> Result<(Input, Vec<u8>)> {
    check(options)?;
    if !crate::owned_audio_export::simple_options(options) {
        return Err("WAVE has only stream 0".into());
    }
    let shape = crate::owned_wave_inspect::inspect_g711(&mut file, options.cancel.as_ref(), law)
        .map_err(|e| e.to_string())?;
    if !(1..=255).contains(&shape.channels) {
        return Err("owned WAVE output supports 1..255 channels".into());
    }
    if options.max_packet_bytes < usize::from(shape.channels) {
        return Err("G.711 channel frame exceeds byte limit".into());
    }
    let metadata =
        crate::owned_wave_inspect::info_chunks_bytes(&mut file, &shape, options.cancel.as_ref())
            .map_err(|e| e.to_string())?;
    let wave_meta_bytes =
        crate::owned_wave_metadata::wave_metadata_working_bytes(metadata, options)?;
    admit(
        usize::from(shape.channels)
            .checked_mul(2048 * 9)
            .and_then(|n| n.checked_add(wave_meta_bytes))
            // The spool sink is an 8 KiB `BufWriter` plus the RIFF header it
            // builds before the first sample; nothing else is held per stream.
            .and_then(|n| n.checked_add(8 * 1024 + 4096))
            .ok_or("G.711 decode reserve overflow")?,
        options,
    )?;
    let info = if metadata == 0 {
        Vec::new()
    } else {
        crate::owned_wave_inspect::info_chunks(&mut file, &shape, options.cancel.as_ref())
            .map_err(|e| e.to_string())?
    };
    if options
        .max_controlled_bytes
        .is_some_and(|max| info.len() > max)
    {
        return Err("controlled memory budget exceeded: WAVE metadata limit".into());
    }
    let (format, codec) = if law == fvid_codecs::g711::Law::ALaw {
        (PcmFormat::ALaw, "pcm_alaw")
    } else {
        (PcmFormat::MuLaw, "pcm_mulaw")
    };
    let decoder =
        PcmDecoder::new(format, shape.sample_rate, shape.channels).map_err(|e| e.to_string())?;
    let mask = shape.effective_channel_mask();
    file.seek(SeekFrom::Start(shape.data_offset))
        .map_err(|e| e.to_string())?;
    Ok((
        Input {
            file,
            shape,
            decoder,
            mask,
            codec,
        },
        info,
    ))
}
fn packet_window(channels: usize, options: &CopyOptions) -> Result<usize> {
    let window = options.max_packet_bytes.checked_div(channels).unwrap_or(0).min(2048);
    if window == 0 { return Err("G.711 channel frame exceeds byte limit".into()); }
    Ok(window)
}

pub(crate) struct G711WaveExportSource {
    pub(crate) file: File,
    pub(crate) law: fvid_codecs::g711::Law,
}

impl crate::owned_audio_source::AudioExportSource for G711WaveExportSource {
    fn descriptor(
        self,
        transform: Option<AudioDecodeTransform>,
        options: &CopyOptions,
    ) -> Result<crate::owned_audio_source::AudioSourceDescriptor> {
        descriptor_from_file_and_law_for_decode(self.file, self.law, transform, options)
    }

    fn apply(
        self,
        destination: &Path,
        transform: AudioDecodeTransform,
        options: &CopyOptions,
    ) -> Result<AudioDecodeStats> {
        apply_from_file_and_law(self.file, self.law, destination, transform, options)
    }
}

pub(crate) fn try_packet_work_from_file(file: File, options: &CopyOptions) -> Result<Option<u64>> {
    let Some(desc) = try_descriptor_from_file_for_decode(file, None, options)? else {
        return Ok(None);
    };
    Ok(Some(
        desc.estimated_frames
            .div_ceil(packet_window(usize::from(desc.channels), options)? as u64),
    ))
}

pub(crate) fn try_descriptor_from_file_for_decode(
    mut file: File,
    transform: Option<AudioDecodeTransform>,
    options: &CopyOptions,
) -> Result<Option<crate::owned_audio_source::AudioSourceDescriptor>> {
    check(options)?;
    let Some(law) = crate::owned_wave_inspect::g711_law(&mut file, options.cancel.as_ref())
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    descriptor_from_file_and_law_for_decode(file, law, transform, options).map(Some)
}
pub(crate) fn descriptor_from_file_and_law_for_decode(
    file: File,
    law: fvid_codecs::g711::Law,
    transform: Option<AudioDecodeTransform>,
    options: &CopyOptions,
) -> Result<crate::owned_audio_source::AudioSourceDescriptor> {
    let (input, info) = open_from_file_and_law(file, law, options)?;
    descriptor_from_input_for_decode(input, info, transform, options)
}
fn descriptor_from_input_for_decode(
    input: Input,
    info: Vec<u8>,
    transform: Option<AudioDecodeTransform>,
    options: &CopyOptions,
) -> Result<crate::owned_audio_source::AudioSourceDescriptor> {
    if input.shape.sample_frames == 0 {
        return Err("no decoded audio samples or invalid channel count (nonempty input required)".into());
    }
    let channels = usize::from(input.shape.channels);
    let window = packet_window(channels, options)?;
    let rate = input.shape.sample_rate;
    let until = transform
        .and_then(|t| crate::owned_adts_export::decoded_prefix(t, rate))
        .map(|(_, end)| {
            u64::try_from((end.as_nanos() * u128::from(rate)).div_ceil(1_000_000_000))
                .map_err(|_| "G.711 PCM prefix overflow".to_string())
        })
        .transpose()?;
    let end = until.map_or(input.shape.sample_frames, |n| {
        n.min(input.shape.sample_frames)
    });
    let frames_read = options.max_packets.map_or(end, |pkts| {
        end.min(pkts.saturating_mul(window as u64))
    });
    if frames_read == 0 {
        return Err("no decoded audio samples or invalid channel count (nonempty input required)".into());
    }
    if let Some(transform) = transform {
        if let Some((from, to)) = transform.interval {
            let out_rate = u128::try_from(transform.sample_rate.unwrap_or(rate as i32))
                .map_err(|_| "invalid output sample rate")?;
            let output_frames = usize::try_from(
                u128::from(frames_read)
                    .checked_mul(out_rate)
                    .ok_or("audio interval overflow")?
                    .div_ceil(u128::from(rate)),
            )
            .map_err(|_| "audio interval overflow")?;
            let boundary = |time: i64| -> Result<usize> {
                usize::try_from(
                    (time as u128)
                        .checked_mul(out_rate)
                        .ok_or("audio interval overflow")?
                        .div_ceil(1_000_000),
                )
                .map(|n| n.min(output_frames))
                .map_err(|_| "audio interval overflow".into())
            };
            let (first, last) = (boundary(from)?, boundary(to)?);
            if last <= first {
                return Err("no decoded audio samples".into());
            }
        }
    }
    Ok(crate::owned_audio_source::AudioSourceDescriptor::float32(
        0,
        input.shape.sample_rate,
        input.shape.channels,
        input.mask,
        input.codec,
        frames_read,
        info.len(),
    ))
}
#[cfg(test)]
pub(crate) fn supports_from_file_and_law(
    file: File,
    law: fvid_codecs::g711::Law,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> bool {
    match descriptor_from_file_and_law_for_decode(file, law, Some(transform), options) {
        Ok(desc) => {
            let channels = desc.channels;
            let mask = desc.channel_mask;
            let target = transform.channels.unwrap_or(i32::from(channels));
            target == i32::from(channels)
                || (matches!(target, 1 | 2)
                    && crate::owned_pcm_channels::rematrix_layout_supported(channels, mask))
                || (channels <= 2 && (1..=8).contains(&target))
        }
        Err(error) => error.starts_with("controlled memory budget exceeded:"),
    }
}
fn decode(
    input: &mut Input,
    writer: &mut impl Write,
    until: Option<u64>,
    options: &CopyOptions,
) -> Result<crate::owned_matroska_audio::AudioDecodeStats> {
    let channels = usize::from(input.shape.channels);
    let window = packet_window(channels, options)?;
    let end = until.map_or(input.shape.sample_frames, |n| {
        n.min(input.shape.sample_frames)
    });
    let mut bytes = crate::owned_frame::buffer(window * channels)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(window * channels * 4)
        .map_err(|_| "G.711 PCM output allocation failed")?;
    let mut frames = 0;
    let mut event = ProgressEvent {
        packets: 0,
        payload_bytes: 0,
        done: false,
    };
    while frames < end && !options.max_packets.is_some_and(|n| event.packets >= n) {
        check(options)?;
        let count = (end - frames).min(window as u64) as usize;
        let data = &mut bytes[..count * channels];
        input.file.read_exact(data).map_err(|e| e.to_string())?;
        let samples = input.decoder.decode_pcm(data).map_err(|e| e.to_string())?;
        event.packets += 1;
        event.payload_bytes += data.len() as u64;
        if let Some(hook) = &options.progress {
            hook.emit(event);
        }
        check(options)?;
        output.clear();
        for s in &samples {
            output.extend_from_slice(&s.to_le_bytes());
        }
        writer.write_all(&output).map_err(|e| e.to_string())?;
        frames += count as u64;
    }
    Ok(crate::owned_matroska_audio::AudioDecodeStats {
        decoded_frames: event.packets,
        sample_frames: frames,
        sample_rate: input.shape.sample_rate,
        channels: input.shape.channels,
    })
}
pub(crate) fn try_decode_to_wave_from_file(
    mut file: File,
    options: &CopyOptions,
) -> Result<Option<crate::owned_adts_export::DecodedSpool>> {
    check(options)?;
    let Some(law) = crate::owned_wave_inspect::g711_law(&mut file, options.cancel.as_ref())
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let (input, info) = open_from_file_and_law(file, law, options)?;
    decode_input_to_wave(input, info, options).map(Some)
}
fn decode_input_to_wave(
    mut input: Input,
    info: Vec<u8>,
    options: &CopyOptions,
) -> Result<crate::owned_adts_export::DecodedSpool> {
    let rate = input.shape.sample_rate;
    let channels = input.shape.channels;
    let mask = input.mask;
    let spool = crate::owned_adts_export::spool_decoded(
        rate,
        channels,
        mask,
        options,
        move |writer, options| decode(&mut input, writer, None, options),
    )?;
    check(options)?;
    crate::owned_ogg_opus_export::append_info(&spool.wave, &info)?;
    Ok(spool)
}
pub(crate) fn apply_from_file_and_law(
    file: File,
    law: fvid_codecs::g711::Law,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    check(options)?;
    if destination.symlink_metadata().is_ok() {
        return Err("destination already exists".into());
    }
    let (input, info) = open_from_file_and_law(file, law, options)?;
    apply_input(input, info, destination, transform, options)
}
fn apply_input(
    mut input: Input,
    info: Vec<u8>,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    let rate = input.shape.sample_rate;
    let channels = input.shape.channels;
    let mask = input.mask;
    let until = crate::owned_adts_export::decoded_prefix(transform, rate)
        .map(|(_, end)| {
            u64::try_from((end.as_nanos() * u128::from(rate)).div_ceil(1_000_000_000))
                .map_err(|_| "G.711 PCM prefix overflow")
        })
        .transpose()?;
    let end = until.map_or(input.shape.sample_frames, |n| {
        n.min(input.shape.sample_frames)
    });
    let window = packet_window(usize::from(channels), options)?;
    let frames_read = options.max_packets.map_or(end, |pkts| {
        end.min(pkts.saturating_mul(window as u64))
    });
    crate::owned_adts_export::check_spool_wave_export_budget(
        rate,
        channels,
        32,
        frames_read.max(1024),
        info.len(),
        false,
        transform,
        options,
    )?;
    let spool = crate::owned_adts_export::spool_decoded(
        rate,
        channels,
        mask,
        options,
        move |writer, options| decode(&mut input, writer, until, options),
    )?;
    check(options)?;
    crate::owned_ogg_opus_export::append_info(&spool.wave, &info)?;
    crate::owned_adts_export::export_spool(spool, destination, transform, options)
}
