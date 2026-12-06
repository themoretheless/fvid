//! Owned WAVE/AAC-LC extraction and shared PCM DSP, independent of libav.
use fvid_control::CopyOptions;
use fvid_media_info::{AudioDecodeStats, AudioDecodeTransform};
use std::{io::Write, path::Path};
type Result<T> = std::result::Result<T, String>;

pub(crate) fn simple_options(options: &CopyOptions) -> bool {
    (options.streams.is_empty() || options.streams == [0]) && single_audio_options(options)
}
pub(crate) fn try_apply_matroska_from_file(
    source: &Path,
    file: std::fs::File,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<Option<AudioDecodeStats>> {
    match matroska_selected_reader_and_codec_from_file(file, options)? {
        Some(("A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE", reader, index)) => {
            crate::owned_matroska_pcm_export::apply_from_reader(
                source,
                reader,
                index,
                destination,
                transform,
                options,
            )
            .map(Some)
        }
        Some(("A_AAC", reader, index)) => crate::owned_matroska_aac_export::apply_from_reader(
            source,
            reader,
            index,
            destination,
            transform,
            options,
        )
        .map(Some),
        Some(("A_OPUS", reader, index)) => crate::owned_matroska_opus_export::apply_from_reader(
            source,
            reader,
            index,
            destination,
            transform,
            options,
        )
        .map(Some),
        Some(("A_FLAC", reader, index)) => crate::owned_matroska_flac_export::apply_from_reader(
            source,
            reader,
            index,
            destination,
            transform,
            options,
        )
        .map(Some),
        Some(("A_MPEG/L1" | "A_MPEG/L2" | "A_MPEG/L3", reader, index)) => {
            crate::owned_matroska_mp3_export::apply_from_reader(
                source,
                reader,
                index,
                destination,
                transform,
                options,
            )
            .map(Some)
        }
        Some(("A_ALAC", reader, index)) => crate::owned_matroska_alac_export::apply_from_reader(
            source,
            reader,
            index,
            destination,
            transform,
            options,
        )
        .map(Some),
        _ => Ok(None),
    }
}
fn matroska_selected_reader_and_codec_from_file(
    file: std::fs::File,
    options: &CopyOptions,
) -> Result<
    Option<(
        &'static str,
        crate::owned_webm::WebmReader<std::io::BufReader<std::fs::File>>,
        usize,
    )>,
> {
    let reader = crate::owned_matroska_audio::open_audio_reader(
        std::io::BufReader::new(file),
        options,
        options.max_packet_bytes,
    )
    .map_err(|e| e.to_string())?;
    let preferred = reader.preferred_track_numbers(
        &reader
            .tracks
            .iter()
            .filter(|t| t.kind == 2)
            .map(|t| t.number)
            .collect::<Vec<_>>(),
    );
    for codec in [
        "A_PCM/INT/LIT",
        "A_PCM/INT/BIG",
        "A_PCM/FLOAT/IEEE",
        "A_AAC",
        "A_OPUS",
        "A_FLAC",
        "A_MPEG/L1",
        "A_MPEG/L2",
        "A_MPEG/L3",
        "A_ALAC",
    ] {
        if reader.tracks.iter().enumerate().any(|(index, t)| {
            ((options.streams.is_empty() && preferred.contains(&t.number))
                || options.streams.contains(&index))
                && t.kind == 2
                && t.codec == codec
        }) {
            let selected = match options.streams.as_slice() {
                [] => None,
                [index] => Some(*index),
                _ => return Err("select exactly one audio stream".into()),
            };
            let index = crate::owned_matroska_audio::matroska_audio_index(&reader, selected)
                .map_err(|e| e.to_string())?;
            return Ok(Some((codec, reader, index)));
        }
    }
    Ok(None)
}
pub(crate) fn single_audio_options(options: &CopyOptions) -> bool {
    options.streams.len() <= 1
        && options
            .metadata_set
            .iter()
            .all(|(key, _)| crate::owned_wave_metadata::tag_for_key(key).is_ok())
        && options
            .metadata_delete
            .iter()
            .all(|key| crate::owned_wave_metadata::tag_for_key(key).is_ok())
        && options.stream_metadata_set.is_empty()
        && options.stream_metadata_delete.is_empty()
}
pub(crate) fn validate_request(
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<f64> {
    if options
        .cancel
        .as_ref()
        .is_some_and(fvid_control::CancelFlag::is_cancelled)
    {
        return Err("media operation cancelled".into());
    }
    if options.max_packet_bytes == 0 {
        return Err("packet byte limit must be positive".into());
    }
    if options.max_packets == Some(0) {
        return Err("packet work limit requires at least one packet".into());
    }
    if options.max_controlled_bytes == Some(0) {
        return Err("controlled memory limit must be positive".into());
    }
    crate::owned_budget::check_rss_budget(options)?;
    if !single_audio_options(options) {
        return Err(
            "owned audio export does not yet implement these control/metadata policies".into(),
        );
    }
    if transform
        .interval
        .is_some_and(|(from, to)| from < 0 || to <= from)
    {
        return Err("decode-audio interval requires 0 <= from < to".into());
    }
    if transform
        .sample_rate
        .is_some_and(|rate| !(8000..=384000).contains(&rate))
    {
        return Err("sample rate must be within 8000..=384000".into());
    }
    if transform
        .channels
        .is_some_and(|channels| !(1..=255).contains(&channels))
    {
        return Err("channels must be within 1..=255".into());
    }
    if options.metadata_set.len() + options.metadata_delete.len() > 64 {
        return Err("at most 64 container metadata mutations".into());
    }
    if options
        .metadata_set
        .iter()
        .any(|(_, value)| value.contains('\0'))
    {
        return Err("embedded NUL in metadata value".into());
    }
    let gain = transform.volume.unwrap_or(1.0);
    if !gain.is_finite() || !(0.0..=64.0).contains(&gain) {
        return Err("volume must be a finite linear gain within 0..=64".into());
    }
    Ok(gain)
}
/// Export WAVE samples through the owned resampler/rematrix and WAV writer.
/// Integer PCM retains its decoded precision: packed 24-bit input exports as
/// left-aligned signed 32-bit PCM. Integer DSP uses double precision and
/// saturating ties-to-even quantization.
/// For WAVE, packet limits apply to frame-aligned input I/O blocks (up to
/// 4096 sample frames); `max_packets` exports the prefix read before that limit.
pub fn decode_audio_transformed(
    source: &Path,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    let _ = validate_request(transform, options)?;
    if destination.extension().and_then(|s| s.to_str()) != Some("wav") {
        return Err("owned WAVE export requires .wav output".into());
    }
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    let (file, head, head_len) = crate::owned_audio_plan::open_source_head(source)?;
    decode_audio_transformed_from_file_and_head(
        source,
        file,
        head,
        head_len,
        destination,
        transform,
        options,
    )
}

pub(crate) fn decode_audio_from_file_and_head(
    source: &Path,
    file: std::fs::File,
    head: [u8; 12],
    head_len: usize,
    destination: &Path,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    decode_audio_transformed_from_file_and_head(
        source,
        file,
        head,
        head_len,
        destination,
        Default::default(),
        options,
    )
}

pub(crate) fn decode_audio_transformed_from_file_and_head(
    source: &Path,
    file: std::fs::File,
    head: [u8; 12],
    head_len: usize,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    let gain = validate_request(transform, options)?;
    if destination.extension().and_then(|s| s.to_str()) != Some("wav") {
        return Err("owned WAVE export requires .wav output".into());
    }
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    use std::io::{Seek, SeekFrom};
    let mut head_file = Some(file);
    let head_slice = &head[..head_len];
    if head_len == 12
        && &head[..4] == b"RIFF"
        && &head[8..12] == b"WAVE"
    {
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        if let Some(law) =
            crate::owned_wave_inspect::g711_law(&mut file, options.cancel.as_ref())
                .map_err(|e| e.to_string())?
        {
            use crate::owned_audio_source::AudioExportSource;
            return crate::owned_g711_wave_export::G711WaveExportSource { file, law }
                .apply(destination, transform, options);
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        head_file = Some(file);
    }
    if head_slice.starts_with(b"OggS") {
        use crate::owned_audio_source::AudioExportSource;
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        return crate::owned_ogg_audio_export::OggAudioExportSource { file }
            .apply(destination, transform, options);
    }
    if head_len >= 8 && crate::owned_mp4::recognizes_prefix(&head[..8]) {
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        if let Some(stats) = crate::owned_mp4_audio_export::try_apply_from_file(
            source,
            file,
            destination,
            transform,
            options,
        )? {
            return Ok(stats);
        }
    }
    if head_slice.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        if let Some(stats) =
            try_apply_matroska_from_file(source, file, destination, transform, options)?
        {
            return Ok(stats);
        }
    }
    if head_slice.starts_with(b"fLaC") {
        use crate::owned_audio_source::AudioExportSource;
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        return crate::owned_raw_flac::RawFlacExportSource { file }
            .apply(destination, transform, options);
    }
    if !(head_len >= 7 && crate::owned_aac::adts::header(&head[..7]).is_some())
        && crate::owned_mpeg_audio::has_signature(&head[..head_len.min(10)])
    {
        use crate::owned_audio_source::AudioExportSource;
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        return crate::owned_raw_mp3::RawMp3ExportSource { file }
            .apply(destination, transform, options);
    }
    if head_len >= 7 && crate::owned_aac::adts::header(&head[..7]).is_some() {
        let mut file = head_file.take().unwrap();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        if !simple_options(options) {
            return Err("ADTS has only stream 0".into());
        }
        return crate::owned_adts_export::apply_from_file(
            source,
            file,
            destination,
            transform,
            options,
        );
    }
    if !simple_options(options) {
        return Err("WAVE has only stream 0".into());
    }
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    let mut wave_file = match head_file.take() {
        Some(mut f) => {
            f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            f
        }
        None => std::fs::File::open(source).map_err(|e| e.to_string())?,
    };
    let source_info = crate::owned_wave_inspect::inspect(&mut wave_file, options.cancel.as_ref())
        .map_err(|e| e.to_string())?;
    wave_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| e.to_string())?;
    let input_width = usize::from(source_info.bits_per_sample / 8);
    let integer = if source_info.float {
        None
    } else {
        match input_width {
            1 => Some(crate::owned_pcm_integer::Format::U8),
            2 => Some(crate::owned_pcm_integer::Format::I16),
            _ => Some(crate::owned_pcm_integer::Format::I32),
        }
    };
    // Integer and 64-bit sources use the double-precision DSP chain, so the
    // frame window always receives eight bytes per sample from it.
    let dsp_width = if integer.is_some() || input_width == 8 { 8 } else { 4 };
    match integer.map(|format| format.bytes()) {
        Some(1) => {
            stream_wave_export::<1>(
                wave_file,
                destination,
                transform,
                options,
                gain,
                integer,
                source_info,
            )
        }
        Some(2) => {
            stream_wave_export::<2>(
                wave_file,
                destination,
                transform,
                options,
                gain,
                integer,
                source_info,
            )
        }
        Some(3) => {
            stream_wave_export::<3>(
                wave_file,
                destination,
                transform,
                options,
                gain,
                integer,
                source_info,
            )
        }
        Some(4) => {
            stream_wave_export::<4>(
                wave_file,
                destination,
                transform,
                options,
                gain,
                integer,
                source_info,
            )
        }
        _ if dsp_width == 8 => {
            stream_wave_export::<8>(
                wave_file,
                destination,
                transform,
                options,
                gain,
                integer,
                source_info,
            )
        }
        _ => stream_wave_export::<4>(
            wave_file,
            destination,
            transform,
            options,
            gain,
            integer,
            source_info,
        ),
    }
}

/// Applies the interval window and output gain to resampled PCM frames and
/// forwards them to a streaming WAVE sink. Frames are counted as they arrive,
/// so an interval needs no prior pass over the decoded stream: a window past
/// the end simply writes nothing and is reported as an empty selection.
struct FrameWindow<'a, const DST: usize, W: Write> {
    sink: &'a mut W,
    channels: usize,
    src_width: usize,
    first: usize,
    last: usize,
    frames: usize,
    written: usize,
    pending: Vec<u8>,
    gain: f64,
    integer: Option<crate::owned_pcm_integer::Format>,
    error: Option<String>,
}

impl<const DST: usize, W: Write> FrameWindow<'_, DST, W> {
    fn poll(&mut self) -> std::io::Result<()> {
        match self.error.take() {
            Some(error) => Err(std::io::Error::other(error)),
            None => Ok(()),
        }
    }
    fn forward(&mut self, frames: &[u8], frame_bytes: usize) {
        // Widest frame the export can emit: 255 channels of f64.
        let mut encoded = [0u8; 255 * 8 + 8];
        for frame in frames.chunks_exact(frame_bytes) {
            if self.frames >= self.last {
                return;
            }
            let position = self.frames;
            self.frames += 1;
            if position < self.first {
                continue;
            }
            for (channel, sample) in frame.chunks_exact(self.src_width).enumerate() {
                let offset = channel * DST;
                match (self.integer, self.src_width) {
                    (Some(format), 8) => {
                        let value = f64::from_le_bytes(sample.try_into().unwrap()) * self.gain;
                        if !value.is_finite() {
                            self.error = Some("PCM gain overflow".into());
                            return;
                        }
                        if let Err(error) =
                            format.encode(value, &mut encoded[offset..offset + DST])
                        {
                            self.error = Some(error);
                            return;
                        }
                    }
                    (None, 8) => {
                        let value = f64::from_le_bytes(sample.try_into().unwrap()) * self.gain;
                        if !value.is_finite() {
                            self.error = Some("PCM gain overflow".into());
                            return;
                        }
                        encoded[offset..offset + DST].copy_from_slice(&value.to_le_bytes());
                    }
                    (None, 4) => {
                        let value =
                            f32::from_le_bytes(sample.try_into().unwrap()) * self.gain as f32;
                        if !value.is_finite() {
                            self.error = Some("PCM gain overflow".into());
                            return;
                        }
                        encoded[offset..offset + DST].copy_from_slice(&value.to_le_bytes());
                    }
                    _ => {
                        self.error = Some("unsupported WAVE DSP width".into());
                        return;
                    }
                }
            }
            if let Err(error) = self.sink.write_all(&encoded[..DST * self.channels]) {
                self.error = Some(error.to_string());
                return;
            }
            self.written += 1;
        }
    }
}

impl<const DST: usize, W: Write> Write for FrameWindow<'_, DST, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let len = bytes.len();
        let frame_bytes = self.channels * self.src_width;
        if self.pending.is_empty() && len % frame_bytes == 0 {
            // A frame-aligned bulk write is converted straight from the caller's
            // buffer, so the window never holds a second copy of the block.
            self.forward(bytes, frame_bytes);
            return self.poll().map(|()| len);
        }
        self.pending.extend_from_slice(bytes);
        let whole = self.pending.len() / frame_bytes * frame_bytes;
        if whole > 0 {
            let mut buffered = std::mem::take(&mut self.pending);
            self.forward(&buffered[..whole], frame_bytes);
            self.pending = buffered.split_off(whole);
        }
        self.poll()?;
        Ok(len)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if self.pending.len() % (self.channels * self.src_width) != 0 {
            return Err(std::io::Error::other("incomplete PCM channel frame"));
        }
        self.sink.flush()
    }
}

/// Reads the decoded stream in bounded blocks and pushes each block into the
/// matrix, converting integer PCM to the chain sample width on the way.
#[allow(clippy::too_many_arguments)]
fn drive<W: Write>(
    matrix: &mut W,
    wave_file: std::fs::File,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
    integer: Option<crate::owned_pcm_integer::Format>,
    input_width: usize,
    normalized: &mut Vec<u8>,
    event: &mut fvid_control::ProgressEvent,
    info_chunks: &mut Vec<u8>,
) -> Result<AudioDecodeStats> {
    let check = || {
        if options
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.is_cancelled())
        {
            Err("media operation cancelled".to_owned())
        } else {
            crate::owned_budget::check_rss_budget(options)
        }
    };
    crate::owned_audio_mix::stream_wave_from_file_with_admission(
        wave_file,
        None,
        false,
        options.cancel.as_ref(),
        options.max_packet_bytes,
        options.max_packets,
        |file, info, size| {
            let chunks =
                crate::owned_wave_inspect::info_chunks(file, info, options.cancel.as_ref())
                    .map_err(|e| e.to_string())?;
            if let Some(max) = options.max_controlled_bytes {
                let estimated = crate::owned_budget::estimate_streamed_wave_export_bytes(
                    info, size, chunks.len(), transform, options,
                )?;
                if estimated > max {
                    return Err(format!(
                        "controlled memory budget exceeded: need {estimated} bytes, limit {max}"
                    ));
                }
            }
            *info_chunks = crate::owned_wave_metadata::edit_info_chunks(
                &chunks,
                &options.metadata_delete,
                &options.metadata_set,
            )?;
            if let Some(hook) = &options.progress {
                hook.emit(fvid_control::ProgressEvent {
                    packets: 0,
                    payload_bytes: 0,
                    done: false,
                });
            }
            Ok(())
        },
        |bytes| {
            event.packets = event
                .packets
                .checked_add(1)
                .ok_or("audio packet count overflow")?;
            event.payload_bytes = event
                .payload_bytes
                .checked_add(bytes.len() as u64)
                .ok_or("audio byte count overflow")?;
            if let Some(hook) = &options.progress {
                hook.emit(*event);
            }
            check()?;
            match integer {
                Some(format) => {
                    if normalized.capacity() < bytes.len() * 8 {
                        normalized
                            .try_reserve_exact(bytes.len() * 8 - normalized.capacity())
                            .map_err(|_| "WAVE normalization allocation failed")?;
                    }
                    normalized.clear();
                    for sample in bytes.chunks_exact(input_width) {
                        let value = if input_width == 3 {
                            // Packed signed 24-bit PCM is decoded as left-aligned S32.
                            format.decode(&[0, sample[0], sample[1], sample[2]])?
                        } else {
                            format.decode(sample)?
                        };
                        normalized.extend_from_slice(&value.to_le_bytes());
                    }
                    matrix.write_all(normalized).map_err(|e| e.to_string())
                }
                None => matrix.write_all(bytes).map_err(|e| e.to_string()),
            }
        },
    )
}

/// Export a WAVE source through the owned DSP without materialising the stream.
/// Input blocks, the frame window and the output file are all bounded, so peak
/// memory is one I/O block plus the resampler history instead of four copies of
/// the whole decoded audio.
#[allow(clippy::too_many_arguments)]
fn stream_wave_export<const DST: usize>(
    wave_file: std::fs::File,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
    gain: f64,
    integer: Option<crate::owned_pcm_integer::Format>,
    source_info: crate::owned_wave_inspect::WaveInfo,
) -> Result<AudioDecodeStats> {
    let check = || {
        if options
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.is_cancelled())
        {
            Err("media operation cancelled".to_owned())
        } else {
            crate::owned_budget::check_rss_budget(options)
        }
    };
    let mut event = fvid_control::ProgressEvent {
        packets: 0,
        payload_bytes: 0,
        done: false,
    };
    let input_channels = i32::from(source_info.channels);
    let input_width = usize::from(source_info.bits_per_sample / 8);
    let src_width = if integer.is_some() || input_width == 8 { 8 } else { 4 };
    let rate = transform.sample_rate.unwrap_or(source_info.sample_rate as i32);
    let channels = transform.channels.unwrap_or(input_channels);
    if channels != input_channels
        && !crate::owned_pcm_channels::rematrix_layout_supported(
            source_info.channels,
            source_info.effective_channel_mask(),
        )
    {
        return Err("owned rematrix requires a standard explicit speaker layout".into());
    }
    let output_mask = if channels == input_channels {
        source_info.channel_mask
    } else {
        crate::owned_pcm_channels::standard_mask(channels as u16).unwrap_or(0) as u32
    };
    let boundary = |time: i64| -> Result<usize> {
        usize::try_from((time as u128 * rate as u128).div_ceil(1_000_000))
            .map_err(|_| "audio interval overflow".into())
    };
    let (first, last) = match transform.interval {
        Some((from, to)) => (boundary(from)?, boundary(to)?),
        None => (0, usize::MAX),
    };
    if last <= first {
        return Err("no decoded audio samples".into());
    }
    // INFO is independent of the payload, so it is resolved before the stream.
    let mut info_chunks = Vec::new();
    let mut sink = crate::owned_wav_file::create_wave_stream_writer::<DST, _>(
        destination,
        rate,
        channels,
        integer.is_some(),
        output_mask,
        || check(),
    )?;
    let (decoded, written) = {
        let mut window: FrameWindow<'_, DST, _> = FrameWindow {
            sink: &mut sink,
            channels: channels as usize,
            src_width,
            first,
            last,
            frames: 0,
            written: 0,
            pending: Vec::new(),
            gain,
            integer,
            error: None,
        };
        let mut normalized: Vec<u8> = Vec::new();
        if src_width == 8 {
            let mut resampler = crate::owned_resample_f64::Resampler::new(
                &mut window,
                source_info.sample_rate,
                rate as u32,
                channels as u16,
            )
            .map_err(|e| e.to_string())?;
            let mut matrix = crate::owned_pcm_gain_f64::PcmGain::with_mask(
                &mut resampler,
                1.,
                input_channels as u16,
                channels as u16,
                source_info.effective_channel_mask(),
            )?;
            let stats = drive(
                &mut matrix,
                wave_file,
                transform,
                options,
                integer,
                input_width,
                &mut normalized,
                &mut event,
                &mut info_chunks,
            )?;
            if !matrix.frame_complete() {
                return Err("incomplete PCM channel frame".into());
            }
            check()?;
            resampler.finish().map_err(|e| e.to_string())?;
            check()?;
            let written = window.written;
            drop(window);
            (stats, written)
        } else {
            let mut resampler = crate::owned_resample::Resampler::new(
                &mut window,
                source_info.sample_rate,
                rate as u32,
                channels as u16,
            )
            .map_err(|e| e.to_string())?;
            let mut matrix = crate::owned_pcm_gain::PcmGain::with_mask(
                &mut resampler,
                1.,
                input_channels as u16,
                channels as u16,
                source_info.effective_channel_mask(),
            )?;
            let stats = drive(
                &mut matrix,
                wave_file,
                transform,
                options,
                integer,
                input_width,
                &mut normalized,
                &mut event,
                &mut info_chunks,
            )?;
            if !matrix.frame_complete() {
                return Err("incomplete PCM channel frame".into());
            }
            check()?;
            resampler.finish().map_err(|e| e.to_string())?;
            check()?;
            let written = window.written;
            drop(window);
            (stats, written)
        }
    };
    if written == 0 {
        return Err("no decoded audio samples".into());
    }
    // Report the final decoded statistics before the header is published, so a
    // cancellation raised from this callback still prevents publication.
    if let Some(hook) = &options.progress {
        hook.emit(event);
    }
    check()?;
    sink.finish(&info_chunks)?;
    if let Some(hook) = &options.progress {
        hook.emit(fvid_control::ProgressEvent {
            done: true,
            ..event
        });
    }
    Ok(AudioDecodeStats {
        sample_frames: written as u64,
        sample_rate: rate,
        channels,
        ..decoded
    })
}
pub fn decode_audio_transformed_to_wave_bytes(
    source: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> Result<(AudioDecodeStats, Vec<u8>)> {
    crate::owned_wav_file::capture_in_memory_wave(|sentinel| {
        decode_audio_transformed(source, sentinel, transform, options)
    })
}

pub fn decode_audio(
    source: &Path,
    destination: &Path,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    decode_audio_transformed(source, destination, Default::default(), options)
}
pub fn decode_audio_interval(
    source: &Path,
    destination: &Path,
    interval: Option<(i64, i64)>,
    options: &CopyOptions,
) -> Result<AudioDecodeStats> {
    decode_audio_transformed(
        source,
        destination,
        AudioDecodeTransform {
            interval,
            ..Default::default()
        },
        options,
    )
}

#[cfg(test)]
pub(crate) fn supports(
    source: &Path,
    destination: &Path,
    transform: AudioDecodeTransform,
    options: &CopyOptions,
) -> bool {
        if destination.extension().and_then(|s| s.to_str()) != Some("wav")
            || !single_audio_options(options)
            || options
                .cancel
                .as_ref()
                .is_some_and(fvid_control::CancelFlag::is_cancelled)
            || options.max_packet_bytes == 0
            || options.max_packets == Some(0)
            || options.max_controlled_bytes == Some(0)
            || crate::owned_budget::check_rss_budget(options).is_err()
        {
            return false;
        }
        use std::io::{Read, Seek, SeekFrom};
        let Ok(file) = std::fs::File::open(source) else {
            return false;
        };
        let mut head_file = Some(file);
        let mut head = [0u8; 12];
        let mut head_len = 0;
        while head_len < head.len() {
            match head_file.as_mut().unwrap().read(&mut head[head_len..]) {
                Ok(0) => break,
                Ok(n) => head_len += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        let head_slice = &head[..head_len];
        if head_len == 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            match crate::owned_wave_inspect::g711_law(&mut file, options.cancel.as_ref()) {
                Ok(Some(law)) => {
                    return crate::owned_g711_wave_export::supports_from_file_and_law(
                        file, law, transform, options,
                    );
                }
                Ok(None) => {
                    if file.seek(SeekFrom::Start(0)).is_err() {
                        return false;
                    }
                    head_file = Some(file);
                }
                Err(_) => return false,
            }
        }
        if head_slice.starts_with(b"OggS") {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            return match crate::owned_ogg_audio_export::open_selected_ogg_from_file(file, options) {
                Ok((_, crate::owned_ogg_audio_export::Backend::Vorbis, ogg, index)) => {
                    crate::owned_ogg_vorbis_export::supports_from_ogg(
                        ogg, index, transform, options,
                    )
                }
                Ok((_, crate::owned_ogg_audio_export::Backend::Opus, ogg, index)) => {
                    crate::owned_ogg_opus_export::supports_from_ogg(ogg, index, transform, options)
                }
                Ok((_, crate::owned_ogg_audio_export::Backend::Joint, ogg, index)) => {
                    crate::owned_ogg_joint_export::supports_from_ogg(ogg, index, transform, options)
                }
                Err(error) => error.starts_with("controlled memory budget exceeded:"),
            };
        }
        if head_len >= 8 && crate::owned_mp4::recognizes_prefix(&head[..8]) {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            if let Some(supported) = crate::owned_mp4_audio_export::try_supports_from_file(
                source, file, transform, options,
            ) {
                return supported;
            }
        }
        if head_slice.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            return match matroska_selected_reader_and_codec_from_file(file, options) {
                Ok(Some(("A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE", reader, index))) => {
                    crate::owned_matroska_pcm_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(Some(("A_AAC", reader, index))) => {
                    crate::owned_matroska_aac_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(Some(("A_OPUS", reader, index))) => {
                    crate::owned_matroska_opus_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(Some(("A_FLAC", reader, index))) => {
                    crate::owned_matroska_flac_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(Some(("A_MPEG/L1" | "A_MPEG/L2" | "A_MPEG/L3", reader, index))) => {
                    crate::owned_matroska_mp3_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(Some(("A_ALAC", reader, index))) => {
                    crate::owned_matroska_alac_export::supports_from_reader(
                        source, reader, index, transform, options,
                    )
                }
                Ok(_) => false,
                Err(error) => error.starts_with("controlled memory budget exceeded:"),
            };
        }
        if head_slice.starts_with(b"fLaC") {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            return crate::owned_raw_flac::supports_from_file(file, transform, options);
        }
        if !(head_len >= 7 && crate::owned_aac::adts::header(&head[..7]).is_some())
            && crate::owned_mpeg_audio::has_signature(&head[..head_len.min(10)])
        {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            return crate::owned_raw_mp3::supports_from_file(file, transform, options);
        }
        if head_len >= 7 && crate::owned_aac::adts::header(&head[..7]).is_some() {
            let mut file = head_file.take().unwrap();
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            return simple_options(options)
                && crate::owned_adts_export::supports_from_file(source, file, transform, options);
        }
        if !simple_options(options) {
            return false;
        }
        let mut file = match head_file.take() {
            Some(mut f) => {
                if f.seek(SeekFrom::Start(0)).is_err() {
                    return false;
                }
                f
            }
            None => match std::fs::File::open(source) {
                Ok(f) => f,
                Err(_) => return false,
            },
        };
        crate::owned_wave_inspect::inspect(&mut file, options.cancel.as_ref()).is_ok_and(|info| {
            if info.sample_frames == 0 || !(1..=255).contains(&info.channels) {
                return false;
            }
            let frame_bytes = usize::from(info.block);
            let capacity = if frame_bytes == 0 {
                0
            } else {
                (4096 * frame_bytes).min(options.max_packet_bytes / frame_bytes * frame_bytes)
            };
            if capacity == 0 {
                return false;
            }
            let Ok(full_size) = usize::try_from(info.data_bytes) else {
                return false;
            };
            let limit = options
                .max_packets
                .map(|packets| u128::from(packets) * capacity as u128)
                .unwrap_or(full_size as u128);
            let size = (full_size as u128).min(limit) as usize;
            if size == 0 {
                return false;
            }
            if let Some((from, to)) = transform.interval {
                if from < 0 || to <= from {
                    return false;
                }
                let frames_read = size / frame_bytes;
                let Ok(out_rate) =
                    u128::try_from(transform.sample_rate.unwrap_or(info.sample_rate as i32))
                else {
                    return false;
                };
                let Some(output_frames) = (frames_read as u128)
                    .checked_mul(out_rate)
                    .and_then(|n| usize::try_from(n.div_ceil(u128::from(info.sample_rate))).ok())
                else {
                    return false;
                };
                let boundary = |time: i64| -> Option<usize> {
                    (time as u128)
                        .checked_mul(out_rate)
                        .and_then(|n| usize::try_from(n.div_ceil(1_000_000)).ok())
                        .map(|n| n.min(output_frames))
                };
                let (Some(first), Some(last)) = (boundary(from), boundary(to)) else {
                    return false;
                };
                if last <= first {
                    return false;
                }
            }
            let channels = transform.channels.unwrap_or(i32::from(info.channels));
            let changes_channels = channels != i32::from(info.channels);
            let conversion = !changes_channels
                || (info.channels <= 8 && matches!(channels, 1 | 2))
                || (matches!(info.channels, 1 | 2) && (1..=8).contains(&channels));
            let layout = !changes_channels
                || crate::owned_pcm_channels::rematrix_layout_supported(
                    info.channels,
                    info.effective_channel_mask(),
                );
            conversion && layout
        })
    }

#[cfg(test)]
mod tests {
    use super::*;
    struct Files(std::path::PathBuf);
    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn public_wave_export_preserves_identity_and_applies_output_clock_interval() {
        let files =
            Files(std::env::temp_dir().join(format!("fvid-owned-export-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&files.0);
        std::fs::create_dir(&files.0).unwrap();
        let source = files.0.join("source.wav");
        let pcm: Vec<f32> = (0..997).flat_map(|_| [0.25, 0.75]).collect();
        crate::owned_wav_file::write_wav_f32le(&source, 48000, 2, &pcm).unwrap();
        let identity = files.0.join("identity.wav");
        crate::decode_audio(&source, &identity, &CopyOptions::default()).unwrap();
        assert_eq!(
            std::fs::read(&source).unwrap(),
            std::fs::read(&identity).unwrap()
        );
        let output = files.0.join("output.wav");
        let transform = AudioDecodeTransform {
            interval: Some((63, 10125)),
            sample_rate: Some(16000),
            channels: Some(1),
            volume: Some(0.5),
        };
        assert!(supports(
            &source,
            &output,
            transform,
            &CopyOptions::default()
        ));
        let stats =
            crate::decode_audio_transformed(&source, &output, transform, &CopyOptions::default())
                .unwrap();
        assert_eq!(stats.sample_frames, 160); // ceil(162) - ceil(1.008).
        assert_eq!(stats.channels, 1);
        assert_eq!(stats.sample_rate, 16000);
        let (_, data) = crate::owned_audio_mix::decode_float_wave(&output).unwrap();
        for sample in data.chunks_exact(4) {
            assert!((f32::from_le_bytes(sample.try_into().unwrap()) - 0.25).abs() < 1e-6);
        }
        let absent = files.0.join("absent.wav");
        assert!(
            decode_audio_interval(
                &source,
                &absent,
                Some((1_000_000, 2_000_000)),
                &CopyOptions::default()
            )
            .is_err()
        );
        assert!(!absent.exists());
        let limited = CopyOptions {
            stream_metadata_set: vec![(0, "title".into(), "unmapped".into())],
            ..Default::default()
        };
        assert!(!supports(&source, &absent, transform, &limited));
        assert!(decode_audio(&source, &absent, &limited).is_err());
        let original = std::fs::read(&output).unwrap();
        assert!(decode_audio(&source, &output, &CopyOptions::default()).is_err());
        assert_eq!(std::fs::read(output).unwrap(), original);
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[test]
    fn progress_counts_source_blocks_and_cancel_never_publishes_output() {
        let directory =
            std::env::temp_dir().join(format!("fvid-export-controls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).unwrap();
        let source = directory.join("source.wav");
        crate::owned_wav_file::write_wav_f32le(&source, 48000, 2, &vec![0.25; 8193 * 2]).unwrap();
        let output = directory.join("output.wav");
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = events.clone();
        let published = output.clone();
        let hook = fvid_control::ProgressHook::new(move |event| {
            if event.done {
                assert!(published.exists());
            }
            recorded.lock().unwrap().push(event);
        });
        let options = CopyOptions {
            progress: Some(hook),
            ..Default::default()
        };
        assert!(supports(&source, &output, Default::default(), &options));
        let stats = crate::decode_audio(&source, &output, &options).unwrap();
        assert_eq!(stats.sample_frames, 8193);
        let events = events.lock().unwrap();
        assert_eq!(events.first().unwrap().packets, 0);
        assert_eq!(events.last().unwrap().packets, 3);
        assert_eq!(events.last().unwrap().payload_bytes, 8193 * 2 * 4);
        assert!(events.last().unwrap().done);
        assert_eq!(events.iter().filter(|event| event.done).count(), 1);
        drop(events);
        for mode in 0..3 {
            let flag = fvid_control::CancelFlag::new();
            if mode == 0 {
                flag.cancel();
            }
            let cancellation = flag.clone();
            let at_end = std::sync::atomic::AtomicU64::new(0);
            let output = directory.join(format!("cancelled-{mode}.wav"));
            let options = CopyOptions {
                cancel: Some(flag),
                progress: Some(fvid_control::ProgressHook::new(move |event| {
                    assert!(!event.done);
                    if mode == 1 && event.packets > 0
                        || mode == 2
                            && event.packets == 3
                            && at_end.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1
                    {
                        cancellation.cancel();
                    }
                })),
                ..Default::default()
            };
            // Pre-cancelled work is refused during admission; cancellation
            // from a progress callback occurs only after successful admission.
            assert_eq!(supports(&source, &output, Default::default(), &options), mode != 0);
            let error = crate::decode_audio(&source, &output, &options).unwrap_err();
            assert!(error.contains("cancelled"));
            assert!(!output.exists());
        }
        let output = directory.join("writer-cancelled.wav");
        let mut checks = 0;
        let result =
            crate::owned_wav_file::write_wav_f32le_checked(&output, 48000, 2, &[0.25; 8], || {
                checks += 1;
                if checks == 2 {
                    Err("cancelled".into())
                } else {
                    Ok(())
                }
            });
        assert!(result.is_err());
        assert!(!output.exists());
        assert!(std::fs::read_dir(&directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod double_tests {
    use super::*;
    #[test]
    fn double_wave_identity_and_transformed_export_retain_sub_float32_precision() {
        let dir =
            std::env::temp_dir().join(format!("fvid-double-wave-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.wav");
        let identity = dir.join("identity.wav");
        let value = 0.12345678901234567f64;
        assert_ne!(value, value as f32 as f64);
        crate::owned_wav_file::write_wav_f64le(&source, 48000, 2, &vec![value; 997 * 2]).unwrap();
        assert!(supports(
            &source,
            &identity,
            Default::default(),
            &CopyOptions::default()
        ));
        let stats = crate::decode_audio(&source, &identity, &CopyOptions::default()).unwrap();
        assert_eq!(stats.sample_format, "dbl");
        assert_eq!(
            std::fs::read(&source).unwrap(),
            std::fs::read(&identity).unwrap()
        );
        let output = dir.join("output.wav");
        let transform = AudioDecodeTransform {
            interval: Some((63, 10125)),
            sample_rate: Some(16000),
            channels: Some(1),
            volume: Some(0.5),
        };
        let stats =
            crate::decode_audio_transformed(&source, &output, transform, &CopyOptions::default())
                .unwrap();
        assert_eq!(stats.sample_frames, 160);
        assert_eq!(stats.sample_format, "dbl");
        let mut file = std::fs::File::open(&output).unwrap();
        let info = crate::owned_wave_inspect::inspect(&mut file, None).unwrap();
        assert_eq!(info.bits_per_sample, 64);
        assert_eq!(info.channels, 1);
        let (_, pcm) =
            crate::owned_audio_mix::read_float_wave_controlled(&output, None, None, |_| Ok(()))
                .unwrap();
        for sample in pcm.chunks_exact(8) {
            let actual = f64::from_le_bytes(sample.try_into().unwrap());
            assert!((actual - value * 0.5).abs() < 1e-14);
            assert_ne!(actual, actual as f32 as f64);
        }
        let mut file = std::fs::File::open(&source).unwrap();
        assert_eq!(
            crate::owned_wave_inspect::inspect(&mut file, None)
                .unwrap()
                .bits_per_sample,
            64
        );
        assert!(crate::owned_audio_mix::decode_float_wave(&source).is_err());
        let mut bytes = std::fs::read(&source).unwrap();
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&18u32.to_le_bytes());
        bytes.extend_from_slice(b"INFOINAM");
        bytes.extend_from_slice(&6u32.to_le_bytes());
        bytes.extend_from_slice(b"title\0");
        let size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        std::fs::write(&source, bytes).unwrap();
        assert_eq!(
            crate::owned_probe::probe_wave(&source).unwrap().metadata["title"],
            "title"
        );
        assert!(supports(
            &source,
            &output,
            Default::default(),
            &CopyOptions::default()
        ));
        let tagged = dir.join("tagged.wav");
        crate::decode_audio(&source, &tagged, &CopyOptions::default()).unwrap();
        assert_eq!(
            crate::owned_probe::probe_wave(&tagged).unwrap().metadata["title"],
            "title"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod side_data_tests {
    use super::*;
    #[test]
    fn double_surround_identity_retains_explicit_masks_and_raw_info_chunks() {
        let dir =
            std::env::temp_dir().join(format!("fvid-double-wave-side-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut chunks = Vec::new();
        chunks.extend_from_slice(b"LIST");
        chunks.extend_from_slice(&30u32.to_le_bytes());
        chunks.extend_from_slice(b"INFOINAM");
        chunks.extend_from_slice(&6u32.to_le_bytes());
        chunks.extend_from_slice(b"title\0");
        chunks.extend_from_slice(b"QWER");
        chunks.extend_from_slice(&3u32.to_le_bytes());
        chunks.extend_from_slice(b"abc");
        chunks.push(0xee);
        for (channels, mask) in [(6, 0x3f), (6, 0x60f), (7, 0x70f), (8, 0x63f)] {
            let source = dir.join(format!("source-{channels}-{mask}.wav"));
            let output = dir.join(format!("output-{channels}-{mask}.wav"));
            let pcm: Vec<f64> = (0..97 * channels).map(|i| i as f64 / 997.0).collect();
            crate::owned_wav_file::write_wav_f64le_with_side_data_checked(
                &source,
                48000,
                channels,
                &pcm,
                mask,
                &chunks,
                || Ok(()),
            )
            .unwrap();
            assert!(supports(
                &source,
                &output,
                Default::default(),
                &CopyOptions::default()
            ));
            crate::decode_audio(&source, &output, &CopyOptions::default()).unwrap();
            assert_eq!(
                std::fs::read(&source).unwrap(),
                std::fs::read(&output).unwrap()
            );
            let mut file = std::fs::File::open(&output).unwrap();
            let info = crate::owned_wave_inspect::inspect(&mut file, None).unwrap();
            assert_eq!(info.channel_mask, mask);
            assert_eq!(info.bits_per_sample, 64);
            assert_eq!(info.sample_frames, 97);
            assert_eq!(
                crate::owned_wave_inspect::info_chunks(&mut file, &info, None).unwrap(),
                chunks
            );
            let description = crate::owned_probe::probe_wave(&output).unwrap();
            assert_eq!(description.metadata["title"], "title");
            assert_eq!(description.metadata["QWER"], "abc");
            if mask == 0x3f || channels >= 7 {
                let mono = dir.join(format!("mono-{channels}.wav"));
                let transform = AudioDecodeTransform {
                    channels: Some(1),
                    sample_rate: Some(16000),
                    ..Default::default()
                };
                crate::decode_audio_transformed(&source, &mono, transform, &CopyOptions::default())
                    .unwrap();
                let mut file = std::fs::File::open(&mono).unwrap();
                let info = crate::owned_wave_inspect::inspect(&mut file, None).unwrap();
                assert_eq!(info.channel_mask, 4);
                assert_eq!(info.sample_frames, 33);
                assert_eq!(
                    crate::owned_wave_inspect::info_chunks(&mut file, &info, None).unwrap(),
                    chunks
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    #[test]
    fn public_float_wave_export_edits_tags_without_changing_pcm_or_losing_opaque_info() {
        let dir =
            std::env::temp_dir().join(format!("fvid-wave-metadata-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let initial = crate::owned_wave_metadata::edit_info_chunks(
            &[],
            &[],
            &[
                ("title".into(), "old".into()),
                ("artist".into(), "artist".into()),
                ("QWER".into(), "opaque".into()),
            ],
        )
        .unwrap();
        for bits in [32, 64] {
            let source = dir.join(format!("source-{bits}.wav"));
            let output = dir.join(format!("output-{bits}.wav"));
            if bits == 32 {
                crate::owned_wav_file::write_wav_f32le_with_side_data_checked(
                    &source,
                    48000,
                    2,
                    &[0.25, -0.5, 0.5, 0.75],
                    0,
                    &initial,
                    || Ok(()),
                )
                .unwrap();
            } else {
                crate::owned_wav_file::write_wav_f64le_with_side_data_checked(
                    &source,
                    48000,
                    2,
                    &[0.25, -0.5, 0.5, 0.75],
                    0,
                    &initial,
                    || Ok(()),
                )
                .unwrap();
            }
            let options = CopyOptions {
                metadata_delete: vec!["artist".into()],
                metadata_set: vec![
                    ("title".into(), "Новый".into()),
                    ("comment".into(), "comment".into()),
                    ("artist".into(), "transient".into()),
                ],
                ..Default::default()
            };
            assert!(supports(&source, &output, Default::default(), &options));
            crate::decode_audio(&source, &output, &options).unwrap();
            let info = crate::owned_probe::probe_wave(&output).unwrap();
            assert_eq!(info.metadata["title"], "Новый");
            assert_eq!(info.metadata["comment"], "comment");
            assert_eq!(info.metadata["QWER"], "opaque");
            assert!(!info.metadata.contains_key("artist"));
            let (_, before) =
                crate::owned_audio_mix::read_float_wave_controlled(&source, None, None, |_| Ok(()))
                    .unwrap();
            let (_, after) =
                crate::owned_audio_mix::read_float_wave_controlled(&output, None, None, |_| Ok(()))
                    .unwrap();
            assert_eq!(before, after);
            let invalid = dir.join(format!("invalid-{bits}.wav"));
            let options = CopyOptions {
                metadata_set: vec![("title".into(), "bad\0value".into())],
                ..Default::default()
            };
            assert!(decode_audio(&source, &invalid, &options).is_err());
            assert!(!invalid.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[test]
    fn packet_limits_bound_blocks_and_export_the_exact_prefix_for_both_float_widths() {
        let dir =
            std::env::temp_dir().join(format!("fvid-wave-limit-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        for bits in [32, 64] {
            let source = dir.join(format!("source-{bits}.wav"));
            let output = dir.join(format!("output-{bits}.wav"));
            if bits == 32 {
                crate::owned_wav_file::write_wav_f32le(
                    &source,
                    48000,
                    2,
                    &(0..34).map(|i| i as f32 / 64.).collect::<Vec<_>>(),
                )
                .unwrap();
            } else {
                crate::owned_wav_file::write_wav_f64le(
                    &source,
                    48000,
                    2,
                    &(0..34).map(|i| i as f64 / 64.).collect::<Vec<_>>(),
                )
                .unwrap();
            }
            let frame_bytes = 2 * bits as usize / 8;
            let block_limit = frame_bytes * 3 + 1;
            let events = Arc::new(Mutex::new(Vec::new()));
            let recorded = events.clone();
            let options = CopyOptions {
                max_packet_bytes: block_limit,
                max_packets: Some(2),
                progress: Some(fvid_control::ProgressHook::new(move |event| {
                    recorded.lock().unwrap().push(event)
                })),
                ..Default::default()
            };
            assert!(supports(&source, &output, Default::default(), &options));
            let stats = crate::decode_audio(&source, &output, &options).unwrap();
            assert_eq!(stats.sample_frames, 6);
            assert_eq!(stats.decoded_frames, 2);
            let (_, original) =
                crate::owned_audio_mix::read_float_wave_controlled(&source, None, None, |_| Ok(()))
                    .unwrap();
            let (_, actual) =
                crate::owned_audio_mix::read_float_wave_controlled(&output, None, None, |_| Ok(()))
                    .unwrap();
            assert_eq!(actual, &original[..6 * frame_bytes]);
            let events = events.lock().unwrap();
            assert_eq!(events.last().unwrap().packets, 2);
            assert_eq!(
                events.last().unwrap().payload_bytes,
                (6 * frame_bytes) as u64
            );
            assert!(events.last().unwrap().done);
            let distinct: Vec<_> = events
                .windows(2)
                .filter(|pair| pair[0].packets != pair[1].packets)
                .collect();
            assert_eq!(distinct.len(), 2);
            for pair in distinct {
                assert!(pair[1].payload_bytes - pair[0].payload_bytes <= block_limit as u64);
            }
            drop(events);
            for (limit, packets) in [(frame_bytes - 1, None), (frame_bytes, Some(0))] {
                let invalid = dir.join(format!("invalid-{bits}-{limit}.wav"));
                let options = CopyOptions {
                    max_packet_bytes: limit,
                    max_packets: packets,
                    ..Default::default()
                };
                assert!(crate::decode_audio(&source, &invalid, &options).is_err());
                assert!(!invalid.exists());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod rss_tests {
    use super::*;
    #[test]
    fn public_wave_export_checks_requested_process_limit_without_legacy_admission() {
        let dir = std::env::temp_dir().join(format!("fvid-wave-rss-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.wav");
        let absent = dir.join("absent.wav");
        crate::owned_wav_file::write_wav_f32le(&source, 48000, 2, &[0.25; 16]).unwrap();
        let options = CopyOptions {
            max_rss_bytes: Some(0),
            ..Default::default()
        };
        assert!(!supports(&source, &absent, Default::default(), &options));
        let error = crate::decode_audio(&source, &absent, &options).unwrap_err();
        assert!(error.contains("rss"));
        assert!(!absent.exists());
        if crate::owned_budget::process_rss_bytes().is_some() {
            let output = dir.join("output.wav");
            let options = CopyOptions {
                max_rss_bytes: Some(u64::MAX),
                ..Default::default()
            };
            assert!(supports(&source, &output, Default::default(), &options));
            crate::decode_audio(&source, &output, &options).unwrap();
            assert_eq!(
                std::fs::read(&source).unwrap(),
                std::fs::read(&output).unwrap()
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[test]
    fn requested_controlled_limit_is_checked_before_pcm_reads_and_large_buffers() {
        let dir = std::env::temp_dir().join(format!("fvid-wave-admission-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        for bits in [32, 64] {
            let source = dir.join(format!("source-{bits}.wav"));
            let absent = dir.join(format!("absent-{bits}.wav"));
            if bits == 32 {
                crate::owned_wav_file::write_wav_f32le(&source, 48000, 2, &[0.25; 34]).unwrap();
            } else {
                crate::owned_wav_file::write_wav_f64le(&source, 48000, 2, &[0.25; 34]).unwrap();
            }
            let events = Arc::new(Mutex::new(Vec::new()));
            let recorded = events.clone();
            let options = CopyOptions {
                max_controlled_bytes: Some(1),
                progress: Some(fvid_control::ProgressHook::new(move |event| {
                    recorded.lock().unwrap().push(event)
                })),
                ..Default::default()
            };
            assert!(supports(&source, &absent, Default::default(), &options));
            let error = crate::decode_audio(&source, &absent, &options).unwrap_err();
            assert!(error.contains("controlled memory budget exceeded"));
            assert!(!absent.exists());
            assert!(
                events
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|event| event.packets == 0 && event.payload_bytes == 0 && !event.done)
            );
            let output = dir.join(format!("output-{bits}.wav"));
            let options = CopyOptions {
                max_controlled_bytes: Some(64 * 1024),
                ..Default::default()
            };
            crate::decode_audio(&source, &output, &options).unwrap();
            assert_eq!(
                std::fs::read(&source).unwrap(),
                std::fs::read(output).unwrap()
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod integer_tests {
    use super::*;
    #[test]
    fn integer_public_export_retains_precision_and_transforms_without_libav() {
        let dir = std::env::temp_dir().join(format!("fvid-int-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for bits in [8u16, 16, 24, 32] {
            let source = dir.join(format!("source-{bits}.wav"));
            let width = usize::from(bits / 8);
            let raw: Vec<u8> = (0..15 * width).map(|i| (i * 73 + 17) as u8).collect();
            crate::owned_wav_file::write_wav_integer_le(&source, 48000, 1, bits, &raw, 4).unwrap();
            let output = dir.join(format!("identity-{bits}.wav"));
            assert!(supports(
                &source,
                &output,
                Default::default(),
                &CopyOptions::default()
            ));
            let stats = crate::decode_audio(&source, &output, &CopyOptions::default()).unwrap();
            let mut file = std::fs::File::open(&output).unwrap();
            let info = crate::owned_wave_inspect::inspect(&mut file, None).unwrap();
            assert!(!info.float);
            assert_eq!(info.bits_per_sample, if bits == 24 { 32 } else { bits });
            assert_eq!(info.channel_mask, 4);
            assert_eq!(stats.sample_frames, 15);
            let bytes = std::fs::read(&output).unwrap();
            let expected = if bits == 24 {
                raw.chunks_exact(3)
                    .flat_map(|s| [0, s[0], s[1], s[2]])
                    .collect()
            } else {
                raw.clone()
            };
            assert_eq!(
                &bytes[info.data_offset as usize..info.data_offset as usize + expected.len()],
                expected
            );
            let output = dir.join(format!("interval-{bits}.wav"));
            let stats = crate::decode_audio_interval(
                &source,
                &output,
                Some((21, 105)),
                &CopyOptions::default(),
            )
            .unwrap();
            assert_eq!(stats.sample_frames, 4); // ceil(1.008)=2 .. ceil(5.04)=6
            let bytes = std::fs::read(&output).unwrap();
            let mut cursor = std::io::Cursor::new(&bytes);
            let info = crate::owned_wave_inspect::inspect(&mut cursor, None).unwrap();
            let out_width = usize::from(info.bits_per_sample / 8);
            assert_eq!(
                &bytes[info.data_offset as usize..info.data_offset as usize + 4 * out_width],
                &expected[2 * out_width..6 * out_width]
            );
            let limited = dir.join(format!("limited-{bits}.wav"));
            let stats = crate::decode_audio(
                &source,
                &limited,
                &CopyOptions {
                    max_packet_bytes: width * 3,
                    max_packets: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(stats.sample_frames, 6);
            assert_eq!(stats.decoded_frames, 2);
            let raw_limited = std::fs::read(&limited).unwrap();
            let mut cursor = std::io::Cursor::new(&raw_limited);
            let info = crate::owned_wave_inspect::inspect(&mut cursor, None).unwrap();
            assert_eq!(
                &raw_limited[info.data_offset as usize..info.data_offset as usize + 6 * out_width],
                &expected[..6 * out_width]
            );
            let tagged = dir.join(format!("tagged-{bits}.wav"));
            crate::decode_audio(
                &source,
                &tagged,
                &CopyOptions {
                    metadata_set: vec![("title".into(), "own PCM".into())],
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                crate::owned_probe::probe_wave(&tagged)
                    .unwrap()
                    .metadata
                    .get("title")
                    .map(String::as_str),
                Some("own PCM")
            );
            let rejected = dir.join(format!("budget-{bits}.wav"));
            assert!(
                crate::decode_audio(
                    &source,
                    &rejected,
                    &CopyOptions {
                        max_controlled_bytes: Some(1),
                        ..Default::default()
                    }
                )
                .unwrap_err()
                .contains("controlled memory")
            );
            assert!(!rejected.exists());
        }
        let source = dir.join("dc.wav");
        let raw: Vec<u8> = (0..480).flat_map(|_| 8192i16.to_le_bytes()).collect();
        crate::owned_wav_file::write_wav_integer_le(&source, 48000, 1, 16, &raw, 4).unwrap();
        let output = dir.join("dc-transformed.wav");
        let stats = crate::decode_audio_transformed(
            &source,
            &output,
            AudioDecodeTransform {
                sample_rate: Some(16000),
                channels: Some(2),
                volume: Some(2.),
                ..Default::default()
            },
            &CopyOptions::default(),
        )
        .unwrap();
        assert_eq!(stats.sample_frames, 160);
        assert_eq!(stats.sample_format, "s16");
        let bytes = std::fs::read(&output).unwrap();
        let mut cursor = std::io::Cursor::new(&bytes);
        let info = crate::owned_wave_inspect::inspect(&mut cursor, None).unwrap();
        assert_eq!(info.channels, 2);
        assert_eq!(info.channel_mask, 3);
        for sample in bytes
            [info.data_offset as usize..info.data_offset as usize + info.data_bytes as usize]
            .chunks_exact(2)
        {
            assert_eq!(i16::from_le_bytes(sample.try_into().unwrap()), 16384);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn raw_flac_mp3_and_ogg_supports_validate_budget_and_rematrix_layouts() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/playback-errors/wave-ogg-flac-plan");
        let dst = std::path::Path::new("out.wav");
        let flac_quad = root.join("flac-4ch-quad.flac");
        let flac_unassigned = root.join("flac-4ch-unassigned.flac");
        let mp3 = root.join("raw-stereo.mp3");
        let vorbis_5ch = root.join("ogg-vorbis-chained-5ch-0x37.ogg");
        let joint_5ch = root.join("ogg-joint-chained-5ch-0x37.ogg");
        let vorbis_discrete = root.join("ogg-vorbis-chained-8ch-0x73f.ogg");
        let joint_discrete = root.join("ogg-joint-chained-8ch-0x73f.ogg");

        let tight = CopyOptions {
            max_controlled_bytes: Some(1),
            ..Default::default()
        };
        for src in [
            &flac_quad,
            &flac_unassigned,
            &mp3,
            &vorbis_5ch,
            &joint_5ch,
            &vorbis_discrete,
            &joint_discrete,
        ] {
            assert!(
                supports(src, dst, Default::default(), &tight),
                "tight budget must remain owned for {}",
                src.display()
            );
        }

        let downmix = AudioDecodeTransform {
            channels: Some(2),
            ..Default::default()
        };
        assert!(supports(&flac_quad, dst, downmix, &CopyOptions::default()));
        assert!(supports(&vorbis_5ch, dst, downmix, &CopyOptions::default()));
        assert!(supports(&joint_5ch, dst, downmix, &CopyOptions::default()));
        assert!(supports(
            &flac_unassigned,
            dst,
            downmix,
            &CopyOptions::default()
        ));
        assert!(!supports(
            &vorbis_discrete,
            dst,
            downmix,
            &CopyOptions::default()
        ));
        assert!(supports(
            &joint_discrete,
            dst,
            downmix,
            &CopyOptions::default()
        ));

        let upmix_6 = AudioDecodeTransform {
            channels: Some(6),
            ..Default::default()
        };
        assert!(!supports(&flac_quad, dst, upmix_6, &CopyOptions::default()));
        assert!(supports(&mp3, dst, upmix_6, &CopyOptions::default()));
    }
}
