//! Public decode dispatch using FVid-owned container and codec implementations.
use fvid_media_info::{DecodeStats, DecodeTransform};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};
type Result<T> = std::result::Result<T, String>;

/// Budget used when a caller passes no controlled-memory limit. A finite
/// default keeps malformed headers from requesting gigabytes; callers that
/// really need more can pass an explicit `CopyOptions` budget.
pub const DEFAULT_DECODE_BUDGET_BYTES: usize = 2 << 30;

pub fn decode_video(source: &Path) -> Result<DecodeStats> {
    decode_video_transformed(source, DecodeTransform::default())
}
pub fn decode_video_transformed(source: &Path, transform: DecodeTransform) -> Result<DecodeStats> {
    if crate::owned_y4m_decode::supports_transformed(source, &transform) {
        return crate::owned_y4m_decode::decode_video_transformed(source, transform);
    }
    if let Some(stats)=crate::owned_compressed_video::try_decode(source,&transform)? {return Ok(stats);}
    try_ffv1(source, &transform)?.ok_or_else(|| {
        "owned video decode does not yet support this container, codec or transform".into()
    })
}

/// Qualify an owned container decoder without publishing output.
/// Unsupported requests return None for dispatch; corrupt packets remain errors.
pub(crate) fn try_ffv1(source: &Path, transform: &DecodeTransform) -> Result<Option<DecodeStats>> {
    decode_ffv1(source, transform, None, None).map(|result| result.map(|(stats, _)| stats))
}

pub(crate) fn try_webm(source:&Path,transform:&DecodeTransform)->Result<Option<DecodeStats>> {
    decode_webm(source,transform,None,None).map(|value|value.map(|(stats,_)|stats))
}

pub(crate) struct FrameView<'a> {
    pub pixels: &'a [u8],
    pub alpha: Option<&'a [u8]>,
    pub width: u32,
    pub height: u32,
    pub depth: u8,
    /// Planar YUV axes, or interleaved RGB when absent; samples retain `depth`.
    pub subsampling: Option<[usize; 2]>,
    pub monochrome: bool,
    pub full_range: bool,
    pub matrix: u8,
    pub primaries:u8,
    pub transfer:u8,
    pub hdr:crate::owned_matroska::HdrMetadata,
    pub origin_ns: i64,
    pub pts_ns: i64,
    pub duration_ns: Option<u64>,
    /// Additional working-set bytes live in `decode_webm` while this view is visited
    /// (`live_source_bytes + live_alpha_bytes + (working - data.len())`).
    pub extra_working_bytes: usize,
}
type Visitor<'a> = dyn FnMut(FrameView<'_>) -> Result<()> + 'a;
pub(crate) fn decode_ffv1(
    source: &Path,
    transform: &DecodeTransform,
    visit: Option<&mut Visitor<'_>>,
    options: Option<&fvid_control::CopyOptions>,
) -> Result<Option<(DecodeStats, u64)>> {
    decode_webm(source,transform,visit,options)
}
pub(crate) fn decode_webm(
    source: &Path,
    transform: &DecodeTransform,
    visit: Option<&mut Visitor<'_>>,
    options: Option<&fvid_control::CopyOptions>,
) -> Result<Option<(DecodeStats, u64)>> {
    if let Some(options) = options {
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
    }
    let mut frame_transform = transform.clone();
    frame_transform.input_format = None;
    frame_transform.interval = None;
    frame_transform.framestep = None;
    frame_transform.reverse = None;
    frame_transform.shuffleframes = None;
    frame_transform.overlay = None;
    if transform
        .reverse
        .as_deref()
        .is_some_and(|args| !args.is_empty())
    {
        return Ok(None);
    }
    if transform
        .shuffleframes
        .as_deref()
        .map(crate::owned_shuffleframes::ShuffleFrames::parse)
        .transpose()
        .is_err()
    {
        return Ok(None);
    }
    if !crate::owned_y4m_decode::supported_request(&frame_transform)
        || !transform
            .input_format
            .as_deref()
            .is_none_or(|f| matches!(f, "matroska" | "webm"))
    {
        return Ok(None);
    }
    let _ = transform
        .lutyuv
        .as_deref()
        .map(crate::owned_lutyuv::LutYuv::parse)
        .transpose()?;
    let _ = crate::owned_pixel_context::PixelContext::parse(transform)?;
    let _ = transform
        .fade
        .as_deref()
        .map(crate::owned_fade::FadeClock::parse)
        .transpose()?;
    if crate::owned_framestep::FrameStep::parse(transform.framestep.as_deref().unwrap_or(""))
        .is_err()
    {
        return Ok(None);
    }
    if transform
        .interval
        .is_some_and(|(from, to)| from < 0 || to <= from)
    {
        return Err("decode interval requires 0 <= from < to".into());
    }
    let mut file = File::open(source).map_err(|e| e.to_string())?;
    let mut signature = [0; 4];
    if file.read(&mut signature).map_err(|e| e.to_string())? != 4
        || signature != [0x1a, 0x45, 0xdf, 0xa3]
    {
        return Ok(None);
    }
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut reader_limits = crate::owned_webm::Limits::default();
    let memory_packets = options.and_then(|o| {
        o.max_controlled_bytes
            .map(|bytes| bytes / std::mem::size_of::<crate::owned_webm::Packet>())
    });
    if let Some(maximum) = memory_packets {
        reader_limits.packets = reader_limits.packets.min(maximum);
    }
    let map_packet_limit = |error: crate::owned_webm::Error| {
        if memory_packets.is_some_and(|max| max < crate::owned_webm::Limits::default().packets)
            && error
                .to_string()
                .contains("WebM packet count exceeds limit")
        {
            "controlled memory budget exceeded: Matroska packet index limit".to_owned()
        } else {
            error.to_string()
        }
    };
    let mut reader = crate::owned_webm::WebmReader::open(BufReader::new(file), reader_limits)
        .map_err(map_packet_limit)?;
    if let Some(options) = options {
        if options
            .cancel
            .as_ref()
            .is_some_and(fvid_control::CancelFlag::is_cancelled)
        {
            return Err("media operation cancelled".into());
        }
    }
    reader.scan_all().map_err(map_packet_limit)?;
    decode_webm_from_scanned_reader(reader, transform, visit, options)
}

pub(crate) fn decode_webm_from_scanned_reader<R: std::io::Read + std::io::Seek>(
    mut reader: crate::owned_webm::WebmReader<R>,
    transform: &DecodeTransform,
    mut visit: Option<&mut Visitor<'_>>,
    options: Option<&fvid_control::CopyOptions>,
) -> Result<Option<(DecodeStats, u64)>> {
    if let Some(options) = options {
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
    }
    let mut frame_transform = transform.clone();
    frame_transform.input_format = None;
    frame_transform.interval = None;
    frame_transform.framestep = None;
    frame_transform.reverse = None;
    frame_transform.shuffleframes = None;
    frame_transform.overlay = None;
    if transform
        .reverse
        .as_deref()
        .is_some_and(|args| !args.is_empty())
    {
        return Ok(None);
    }
    let mut shuffle = match transform
        .shuffleframes
        .as_deref()
        .map(crate::owned_shuffleframes::ShuffleFrames::parse)
        .transpose()
    {
        Ok(filter) => filter,
        Err(_) => return Ok(None),
    };
    if !crate::owned_y4m_decode::supported_request(&frame_transform)
        || !transform
            .input_format
            .as_deref()
            .is_none_or(|f| matches!(f, "matroska" | "webm"))
    {
        return Ok(None);
    }
    let lut = transform
        .lutyuv
        .as_deref()
        .map(crate::owned_lutyuv::LutYuv::parse)
        .transpose()?;
    let history = crate::owned_pixel_context::PixelContext::parse(transform)?;
    let fade = transform
        .fade
        .as_deref()
        .map(crate::owned_fade::FadeClock::parse)
        .transpose()?;
    let step = match crate::owned_framestep::FrameStep::parse(
        transform.framestep.as_deref().unwrap_or(""),
    ) {
        Ok(step) => step,
        Err(_) => return Ok(None),
    };
    if transform
        .interval
        .is_some_and(|(from, to)| from < 0 || to <= from)
    {
        return Err("decode interval requires 0 <= from < to".into());
    }
    let mut overlay_frame_len = 0usize;
    let index_bytes = reader
        .estimated_index_payload_bytes()
        .map_err(|e| e.to_string())?;
    if let Some(options) = options {
        reader.restrict_packet_bytes(options.max_packet_bytes);
        if let Some(limit) = options.max_controlled_bytes {
            if index_bytes > limit {
                return Err(
                    "controlled memory budget exceeded: Matroska index and metadata".into(),
                );
            }
            for index in 0..reader.packets.len() {
                if index_bytes.saturating_add(
                    reader
                        .packet_payload_size(index)
                        .map_err(|e| e.to_string())?,
                ) > limit
                {
                    return Err("video packet exceeds controlled memory budget".into());
                }
            }
        }
        if let Some(spec) = &transform.overlay {
            if crate::owned_y4m_decode::supports(&spec.path) {
                let mut ov_reader =
                    BufReader::new(File::open(&spec.path).map_err(|e| e.to_string())?);
                let mut ov_line = Vec::new();
                if crate::owned_y4m::line(&mut ov_reader, &mut ov_line)? {
                    let ov_header = crate::owned_y4m::Header::parse(&ov_line)?;
                    let ov_len = ov_header.frame_len()?;
                    overlay_frame_len = ov_len;
                    if ov_len > options.max_packet_bytes {
                        return Err("Y4M frame byte length exceeds packet byte limit".into());
                    }
                    if options
                        .max_controlled_bytes
                        .is_some_and(|limit| index_bytes.saturating_add(ov_len) > limit)
                    {
                        return Err("Y4M frame byte length exceeds controlled memory budget".into());
                    }
                }
            }
        }
    }
    let inferred = if visit.is_some() && crate::owned_webm_codec::video_track(&reader).is_some_and(|t| matches!(t.codec.as_str(),"V_VP9"|"V_AV1"|"V_MPEGH/ISO/HEVC"|"V_MPEG4/ISO/AVC")) {
        let Some(durations)=crate::owned_webm_codec::presentation_durations(&mut reader,options)? else {return Ok(None);};
        Some(durations)
    } else {None};
    let base_bytes = index_bytes
        .saturating_add(
            reader
                .packets
                .len()
                .saturating_mul(std::mem::size_of::<i64>()),
        )
        .saturating_add(inferred.as_ref().map_or(0, |v| {
            v.len().saturating_mul(std::mem::size_of::<Option<u64>>())
        }));
    let Some(track) = crate::owned_webm_codec::video_track(&reader) else {
        return if reader.tracks.iter().any(|t|t.kind==1 && reader.track_enabled(t.number)) {Ok(None)}
            else {Err("input has no video stream".into())};
    };
    let stored_crop=track.crop;
    let stored_rotation=track.rotation;
    let number = track.number;
    let track_hdr=track.hdr;
    let track_primaries = track.colour.primaries;
    let track_transfer = track.colour.transfer;
    let full_range = track.colour.full_range;
    let explicit_full_range = track.full_range;
    let matrix = if track.colour.matrix == 0 {6} else {track.colour.matrix};
    let default_duration = track.default_duration_ns;
    let (n,d)=track.pixel_aspect();
    let source_info = (if matches!(stored_rotation,90|270) {(d,n)} else {(n,d)}, default_duration);
    let width = u32::try_from(track.width).map_err(|_| "FFV1 width exceeds API range")?;
    let height = u32::try_from(track.height).map_err(|_| "FFV1 height exceeds API range")?;
    // No implicit policy ceiling: allocation sizes are checked by the decoder.
    let decoder_budget = options
        .and_then(|o| o.max_controlled_bytes)
        .unwrap_or(DEFAULT_DECODE_BUDGET_BYTES);
    let Some(mut decoder) = crate::owned_webm_codec::Decoder::new_with_budget(
        &track.codec,
        &track.codec_private,
        width as usize,
        height as usize,
        decoder_budget,
    )?
    else {
        return Ok(None);
    };
    let mut origin = None;
    let compressed=track.codec!="V_FFV1";
    let mut stats = DecodeStats {
        backend: if track.codec=="V_FFV1" {"owned Matroska FFV1 decode"}else{"owned WebM compressed video pipeline"},
        video_frames: 0,
        width,
        height,
        pixel_format: String::new(),
        decode_errors: 0,
    };
    let temporal = transform.reverse.is_some() || shuffle.is_some();
    let mut reverse = if transform.reverse.is_some() && visit.is_some() {
        Some(crate::owned_reverse::Reverse::new()?)
    } else {
        None
    };
    let mut overlay = None;
    let mut frame_metadata = None;
    let mut temporal_format = None;
    let mut consumed;
    let mut selected_inputs = 0u64;
    let quantum = reader.timestamp_scale_ns();
    let mut presentation = crate::owned_webm_codec::Presentation::new(&reader, number, options)?;
    loop {
        // Preserve the existing FFV1 interval boundary before reading packets.
        let stop = if !compressed && !stats.pixel_format.is_empty() {
            origin.zip(transform.interval).map(|(origin, (_, to))| i128::from(origin) + i128::from(to) * 1000)
        } else { None };
        let next = presentation.next(&mut reader, &mut decoder, number, default_duration,
            inferred.as_deref(), options, stop);
        consumed = presentation.consumed;
        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) if error.starts_with(crate::owned_ffv1_decoder::UNSUPPORTED_PREFIX)
                || error.starts_with(crate::owned_webm_codec::UNSUPPORTED_PREFIX) => return Ok(None),
            Err(error) => return Err(error),
        };
        let (pts_ns, duration_ns) = (frame.pts, frame.duration);
        let (frame_mono, frame_colour, frame_hdr) = (frame.mono, frame.colour, frame.hdr);
        let mut decoded = frame.decoded;
        if options.and_then(|o| o.max_controlled_bytes).is_some_and(|limit| {
            base_bytes
                .saturating_add(decoded.frame.data.len())
                .saturating_add(decoded.alpha.as_ref().map_or(0, Vec::len))
                > limit
        }) {
            return Err("video frame exceeds controlled memory budget".into());
        }
        let visible = true;
        if crate::owned_display_geometry::needs(&decoded.frame,stored_crop,stored_rotation) {
            let (frame,alpha)=crate::owned_display_geometry::apply(&decoded.frame,decoded.alpha.as_deref(),decoded.depth,stored_crop,stored_rotation)?;
            if options.and_then(|o| o.max_controlled_bytes).is_some_and(|limit| {
                base_bytes
                    .saturating_add(decoded.frame.data.len())
                    .saturating_add(decoded.alpha.as_ref().map_or(0, Vec::len))
                    .saturating_add(frame.data.len())
                    .saturating_add(alpha.as_ref().map_or(0, Vec::len))
                    > limit
            }) {
                return Err("video frame exceeds controlled memory budget".into());
            }
            decoded.frame=frame;decoded.alpha=alpha;
        }

        let alpha = if let Some(alpha) = decoded.alpha.as_deref() {
            let Some(alpha) = transform_alpha(
                &decoded.frame,
                alpha,
                decoded.depth,
                &frame_transform,
                base_bytes
                    .saturating_add(decoded.frame.data.len())
                    .saturating_add(alpha.len()),
                options.and_then(|o| o.max_controlled_bytes),
            )? else {
                return Ok(None);
            };
            if transform.overlay.is_some() { return Ok(None); }
            Some(alpha)
        } else { None };

        let origin=*origin.get_or_insert(pts_ns);
        let time=i128::from(pts_ns)-i128::from(origin);
        let past_end=transform.interval.is_some_and(|(_,to)|time>=i128::from(to)*1000);
        if past_end && !stats.pixel_format.is_empty() {break;}
        let selected=transform.interval.is_none_or(|(from,_)|time>=i128::from(from)*1000);
        stats.width=u32::try_from(decoded.frame.width).map_err(|_|"video width overflow")?;
        stats.height=u32::try_from(decoded.frame.height).map_err(|_|"video height overflow")?;
        let (frame_full_range, frame_matrix, frame_primaries, frame_transfer) =
            frame_colour.unwrap_or((full_range, matrix, track_primaries, track_transfer));
        let full_range = frame_full_range || full_range;
        let matrix = if matches!(frame_matrix, 0 | 2) {
            matrix
        } else {
            frame_matrix
        };
        let primaries = if matches!(frame_primaries, 0 | 2) {
            track_primaries
        } else {
            frame_primaries
        };
        let transfer = if matches!(frame_transfer, 0 | 2) {
            track_transfer
        } else {
            frame_transfer
        };
        let (full_range, matrix) = if decoded.frame.subsampling.is_none() {
            (frame_colour.map(|c|c.0).or(explicit_full_range).unwrap_or(true), 0)
        } else { (full_range, matrix) };
        let bit_hdr=frame_hdr.unwrap_or_default();
        let hdr=crate::owned_matroska::HdrMetadata{mastering:bit_hdr.mastering.or(track_hdr.mastering),light:crate::owned_matroska::ContentLight{max_cll:if bit_hdr.light.max_cll!=0.0 {bit_hdr.light.max_cll}else{track_hdr.light.max_cll},max_fall:if bit_hdr.light.max_fall!=0.0 {bit_hdr.light.max_fall}else{track_hdr.light.max_fall}}};
        if crate::owned_deband::Deband::needs_equal_planes(transform.deband.as_deref())
            && (frame_mono || decoded.frame.subsampling!=Some([1,1])) {return Ok(None);}
        let base = if frame_mono {
            "gray"
        } else {
            match decoded.frame.subsampling {
                Some([1, 1]) => "yuv444p",
                Some([2, 1]) => "yuv422p",
                Some([2, 2]) => "yuv420p",
                Some([1, 2]) => "yuv440p",
                Some([4, 1]) => "yuv411p",
                Some([4, 4]) => "yuv410p",
                None => "rgb",
                _ => return Ok(None),
            }
        };
        let timeline_index=selected_inputs;
        let emit = visible && selected && !past_end && step.emits(selected_inputs);
        if visible && selected && !past_end {
            selected_inputs = selected_inputs
                .checked_add(1)
                .ok_or("FFV1 frame count overflow")?;
        }
        let mut transformed = None;
        if frame_transform == DecodeTransform::default() && transform.overlay.is_none() {
            stats.pixel_format = if base == "rgb" {
                if decoded.depth == 8 { "rgb24".into() } else { "rgb48le".into() }
            } else if decoded.depth == 8 {
                base.into()
            } else {
                format!("{base}{}le", decoded.depth)
            };
        } else if (visible && selected && !past_end) || stats.pixel_format.is_empty() {
            if let Some(limit) = options.and_then(|o| o.max_controlled_bytes)
                && base_bytes
                    .saturating_add(decoded.frame.data.len())
                    .saturating_add(overlay_frame_len)
                    > limit
            {
                return Err("video frame exceeds controlled memory budget".into());
            }
            let Some((width, height, format, pixels)) = process_frame_with_overlay(
                &decoded.frame,
                decoded.depth,
                frame_mono,
                full_range,
                &frame_transform,
                transform.overlay.as_ref(),
                &mut overlay,
                pts_ns,
                lut.as_ref(),
                matrix,
                timeline_index,

                fade.as_ref(),
                Some(crate::owned_fade::FrameTime {
                    ticks: i128::from(pts_ns) - i128::from(origin),
                    scale: 1_000_000_000,
                    quantum: quantum,
                }),
                Some(&history),
                source_info,
            )?
            else {
                return Ok(None);
            };
            stats.width = width;
            stats.height = height;
            stats.pixel_format = format;
            transformed = Some(pixels);
        }
        if past_end {
            break;
        }
        if emit {
            let monochrome = stats.pixel_format.starts_with("gray");
            let subsampling = if stats.pixel_format.starts_with("rgb") { None } else { Some(subsampling(&stats.pixel_format)) };
            let pixels = transformed.as_deref().unwrap_or(&decoded.frame.data);
            let metadata = (
                stats.width,
                stats.height,
                decoded.depth,
                subsampling,
                monochrome,
                full_range,
                matrix,
                origin,
                primaries,
                transfer,
                hdr,
                (pixels.len(), alpha.as_ref().map(Vec::len)),
            );
            if (temporal || compressed) && frame_metadata.is_some_and(|previous| previous != metadata) {
                return Ok(None);
            }
            frame_metadata = Some(metadata);
            temporal_format = Some(stats.pixel_format.clone());
            let combined = alpha.as_ref().map(|alpha| -> Result<Vec<u8>> {
                let length = pixels.len().checked_add(alpha.len()).ok_or("alpha frame storage overflow")?;
                let mut data = crate::owned_frame::buffer(length)?;
                data[..pixels.len()].copy_from_slice(pixels);
                data[pixels.len()..].copy_from_slice(alpha);
                Ok(data)
            }).transpose()?;
            let pixels = combined.as_deref().unwrap_or(pixels);
            let working = crate::owned_lossless::estimate_transform_working_bytes(
                transform,
                pixels.len(),
                decoded.depth,
                overlay_frame_len,
            )?;
            let live_source_bytes = if transformed.is_some() {
                decoded.frame.data.len()
            } else {
                0
            };
            let live_alpha_bytes = decoded
                .alpha
                .as_ref()
                .map_or(0, Vec::len)
                .saturating_add(alpha.as_ref().map_or(0, Vec::len));
            if let Some(limit) = options.and_then(|o| o.max_controlled_bytes) {
                if base_bytes
                    .saturating_add(live_source_bytes)
                    .saturating_add(live_alpha_bytes)
                    .saturating_add(working)
                    > limit
                {
                    return Err("video frame exceeds controlled memory budget".into());
                }
            }
            let extra_working_bytes = live_source_bytes
                .saturating_add(live_alpha_bytes)
                .saturating_add(working.saturating_sub(pixels.len()));
            let retain = visit.is_some();
            let mut sink = |data: &[u8], pts: u64, duration: u64| -> Result<()> {
                if let Some(reverse) = reverse.as_mut() {
                    reverse.push(data, pts, duration)?;
                } else if let Some(callback) = visit.as_deref_mut() {
                    callback(FrameView {
                        pixels: &data[..metadata.11.0],
                        alpha: metadata.11.1.map(|_| &data[metadata.11.0..]),
                        width: metadata.0,
                        height: metadata.1,
                        depth: metadata.2,
                        subsampling: metadata.3,
                        monochrome: metadata.4,
                        full_range: metadata.5,
                        matrix: metadata.6,
                        origin_ns: metadata.7,
                        primaries: metadata.8,
                        transfer: metadata.9,
                        hdr: metadata.10,
                        pts_ns: pts as i64,
                        duration_ns: (duration != 0).then_some(duration),
                        extra_working_bytes,
                    })?;
                }
                Ok(())
            };
            // The queue only stores timestamp bits; it performs no unsigned clock arithmetic.
            let emitted = if let Some(shuffle) = shuffle.as_mut() {
                shuffle.push(
                    if retain { pixels } else { &[] },
                    pts_ns as u64,
                    duration_ns.unwrap_or(0),
                    &mut sink,
                )?
            } else {
                sink(pixels, pts_ns as u64, duration_ns.unwrap_or(0))?;
                1
            };
            std::hint::black_box(&transformed);
            stats.video_frames = stats
                .video_frames
                .checked_add(emitted)
                .ok_or("FFV1 frame count overflow")?;
        }
    }
    drop(shuffle);
    drop(decoder);
    drop(reader);
    if temporal {
        if let Some(format) = temporal_format {
            stats.pixel_format = format;
        }
    }
    if let (Some(reverse), Some(metadata)) = (reverse.as_mut(), frame_metadata) {
        reverse.flush(&mut |data, pts, duration| {
            if options
                .and_then(|o| o.cancel.as_ref())
                .is_some_and(fvid_control::CancelFlag::is_cancelled)
            {
                return Err("media operation cancelled".into());
            }
            if let Some(callback) = visit.as_deref_mut() {
                callback(FrameView {
                    pixels: &data[..metadata.11.0],
                    alpha: metadata.11.1.map(|_| &data[metadata.11.0..]),
                    width: metadata.0,
                    height: metadata.1,
                    depth: metadata.2,
                    subsampling: metadata.3,
                    monochrome: metadata.4,
                    full_range: metadata.5,
                    matrix: metadata.6,
                    origin_ns: metadata.7,
                    primaries: metadata.8,
                    transfer: metadata.9,
                    hdr: metadata.10,
                    pts_ns: pts as i64,
                    duration_ns: (duration != 0).then_some(duration),
                    extra_working_bytes: 0,
                })?;
            }
            Ok(())
        })?;
    }
    if let Some(metadata) = frame_metadata {
        if metadata.11.1.is_some() {
            stats.pixel_format = if stats.pixel_format.starts_with("rgb") {
                if metadata.2 == 8 {"rgba".into()} else {"rgba64le".into()}
            } else if stats.pixel_format.starts_with("gray") {
                if metadata.2 == 8 {"ya8".into()} else {"ya16le".into()}
            } else {stats.pixel_format.replacen("yuv", "yuva", 1)};
        }
    }
    if visit.is_none()
        && options.is_none()
        && (consumed == 0
            || (stats.video_frames == 0
                && (transform.framestep.is_some()
                    || transform.shuffleframes.is_some()
                    || transform.reverse.is_some())))
    {
        return Err("input has no decoded video frames".into());
    }
    Ok(Some((stats, consumed)))
}

// Opacity has its own geometry and is never passed through color filters.
fn transform_alpha(
    frame: &crate::owned_frame::GeometryFrame,
    alpha: &[u8],
    depth: u8,
    request: &DecodeTransform,
    live_bytes: usize,
    max_controlled_bytes: Option<usize>,
) -> Result<Option<Vec<u8>>> {
    let mut remaining = request.clone();
    remaining.crop = None;
    remaining.horizontal_flip = false;
    remaining.vertical_flip = false;
    remaining.transpose = None;
    remaining.rotate = None;
    remaining.pad = None;
    remaining.scale = None;
    remaining.negate = None;
    remaining.cas = None;
    remaining.curves = None;
    remaining.colorbalance = None;
    remaining.colorlevels = None;
    remaining.colorchannelmixer = None;
    remaining.grayworld = None;
    remaining.vibrance = None;
    remaining.exposure = None;
    remaining.colorcontrast = None;
    remaining.colorhold = None;
    if remaining != DecodeTransform::default() { return Ok(None); }
    let geometry = DecodeTransform {
        crop: request.crop, horizontal_flip: request.horizontal_flip,
        vertical_flip: request.vertical_flip, transpose: request.transpose,
        rotate: request.rotate, pad: request.pad, scale: request.scale,
        ..Default::default()
    };
    let bytes = if depth == 8 {1} else {2};
    let expected = frame.width.checked_mul(frame.height).and_then(|n| n.checked_mul(bytes))
        .ok_or("alpha geometry size overflow")?;
    if alpha.len() != expected { return Err("invalid alpha geometry storage".into()); }
    let rgb_len = expected.checked_mul(3).ok_or("alpha geometry size overflow")?;
    if max_controlled_bytes.is_some_and(|limit| {
        live_bytes
            .saturating_add(rgb_len.saturating_mul(2))
            > limit
    }) {
        return Err("video frame exceeds controlled memory budget".into());
    }
    let mut data = crate::owned_frame::buffer(rgb_len)?;
    for (sample, pixel) in alpha.chunks_exact(bytes).zip(data.chunks_exact_mut(3*bytes)) {
        for channel in pixel.chunks_exact_mut(bytes) {channel.copy_from_slice(sample);}
    }
    let input = crate::owned_frame::GeometryFrame {width: frame.width, height: frame.height, subsampling: None, data};
    let output = crate::owned_rgb_transform::process_opacity(&input, depth, &geometry, frame.subsampling.is_some())?
        .ok_or("alpha geometry was not admitted")?;
    let out_alpha_len = output.data.len() / 3;
    if max_controlled_bytes.is_some_and(|limit| {
        live_bytes
            .saturating_add(input.data.len())
            .saturating_add(output.data.len())
            .saturating_add(out_alpha_len)
            > limit
    }) {
        return Err("video frame exceeds controlled memory budget".into());
    }
    let mut alpha = crate::owned_frame::buffer(out_alpha_len)?;
    for (pixel, sample) in output.data.chunks_exact(3*bytes).zip(alpha.chunks_exact_mut(bytes)) {
        sample.copy_from_slice(&pixel[..bytes]);
    }
    if let Some(args) = request.cas.as_deref() {
        crate::owned_cas::Cas::parse(args)?.apply_alpha(&mut alpha, output.width, output.height, depth)?;
    }
    Ok(Some(alpha))
}

fn subsampling(format: &str) -> [usize; 2] {
    if format.starts_with("yuv420") {
        [2, 2]
    } else if format.starts_with("yuv422") {
        [2, 1]
    } else if format.starts_with("yuv440") {
        [1, 2]
    } else if format.starts_with("yuv411") {
        [4, 1]
    } else if format.starts_with("yuv410") {
        [4, 4]
    } else {
        [1, 1]
    }
}

#[cfg(test)]
fn process_frame(
    decoded: &crate::owned_ffv1_decoder::Decoded,
    monochrome: bool,
    full_range: bool,
    transform: &DecodeTransform,
) -> Result<Option<(u32, u32, String, Vec<u8>)>> {
    process_frame_with_overlay(
        &decoded.frame, decoded.depth, monochrome, full_range, transform, None, &mut None, 0, None, 6, 0,
     None, None, None, ((1, 1), 0),
    )
}
fn process_frame_with_overlay(
    frame: &crate::owned_frame::GeometryFrame,
    depth:u8,
    monochrome: bool,
    full_range: bool,
    transform: &DecodeTransform,
    spec: Option<&fvid_media_info::OverlaySpec>,
    overlay: &mut Option<crate::owned_y4m_overlay::OverlayReader>,
    pts_ns: i64,
    lut: Option<&crate::owned_lutyuv::LutYuv>,
    matrix: u8,
    n:u64,
    fade: Option<&crate::owned_fade::FadeClock>,
    clock: Option<crate::owned_fade::FrameTime>,
    history: Option<&crate::owned_pixel_context::PixelContext>,
    source_info: ((u32, u32), u64),
) -> Result<Option<(u32, u32, String, Vec<u8>)>> {
    if frame.subsampling.is_none() {
        if spec.is_some() { return Ok(None); }
        return crate::owned_rgb_transform::process(frame, depth, transform, n, Some(pts_ns as f64 / 1_000_000_000.0), history.and_then(|h| h.curves.as_ref())).map(|result| result.map(|frame| (
            frame.width as u32, frame.height as u32,
            if depth == 8 { "rgb24".into() } else { "rgb48le".into() }, frame.data,
        )));
    }
    use crate::owned_y4m::{Header, PixelFormat};
    if crate::owned_yuv_rgb::Matrix::from_code(matrix).is_err() && (
        transform.curves.is_some() || transform.colorbalance.is_some() || transform.colorlevels.is_some() || transform.colorchannelmixer.is_some() || transform.grayworld.is_some() || transform.vibrance.is_some() || transform.exposure.is_some() || transform.colorcontrast.is_some() || transform.colorhold.is_some()
    ) {return Ok(None);}
    if transform.eq.is_some() && !(8..=16).contains(&depth) {
        return Ok(None);
    }
    if (transform.hue.is_some() || transform.colorize.is_some() || transform.monochrome.is_some()) && (monochrome || !(8..=16).contains(&depth)) {
        return Ok(None);
    }
    if monochrome && transform.shuffleplanes.is_some() {
        return Ok(None);
    }
    let (format, layout) = match frame.subsampling {
        Some([1, 1]) => (PixelFormat::Yuv444, "444"),
        Some([2, 1]) => (PixelFormat::Yuv422, "422"),
        Some([2, 2]) => (PixelFormat::Yuv420, "420"),
        Some([1, 2]) => (PixelFormat::Yuv440, "440"),
        Some([4, 1]) => (PixelFormat::Yuv411, "411"),
        Some([4, 4]) => (PixelFormat::Yuv410, "410"),
        _ => return Ok(None),
    };
    // These source layouts cannot be transposed without a chroma conversion.
    if transform.transpose.is_some() && format == PixelFormat::Yuv411 {
        return Ok(None);
    }
    let chroma = if depth == 8 {
        layout.into()
    } else {
        format!("{layout}p{}", depth)
    };
    let mut header = Header {
        width: frame.width,
        height: frame.height,
        format,
        tokens: vec![
            format!("C{chroma}"),
            format!(
                "XCOLORRANGE={}",
                if full_range || monochrome {
                    "FULL"
                } else {
                    "LIMITED"
                }
            ),
        ],
    };
    let ((aspect_n, aspect_d), duration_ns) = source_info;
    header.tokens.push(format!("A{aspect_n}:{aspect_d}"));
    if duration_ns != 0 {
        let (mut a, mut b) = (1_000_000_000u64, duration_ns);
        while b != 0 {
            let remainder = a % b;
            a = b;
            b = remainder;
        }
        let (n, d) = (1_000_000_000 / a, duration_ns / a);
        if n <= i32::MAX as u64 && d <= i32::MAX as u64 {
            header.tokens.push(format!("F{n}:{d}"));
        }
    }
    let (width, height, _) = crate::owned_y4m_decode::requested_geometry(&header, transform)?;
    let promote = transform
        .shuffleplanes
        .as_deref()
        .map(crate::owned_shuffleplanes::ShufflePlanes::parse)
        .transpose()?
        .is_some_and(|f| f.mapping[0] != 0 || f.mapping[1] == 0 || f.mapping[2] == 0);
    let layout = if promote {
        "444"
    } else if transform.transpose.is_some() {
        match layout {
            "422" => "440",
            "440" => "422",
            layout => layout,
        }
    } else {
        layout
    };
    let base = if monochrome && transform.shuffleplanes.is_none() {
        "gray".into()
    } else {
        format!("yuv{layout}p")
    };
    let name = if depth == 8 {
        base
    } else {
        format!("{base}{}le", depth)
    };
    let pixels = if let Some(spec) = spec {
        if pts_ns < 0 || monochrome || transform.shuffleplanes.is_some() {
            return Ok(None);
        }
        let mut pixels = crate::owned_y4m_decode::transform_frame_geometry_requested(
            &header,
            &frame.data,
            transform,
        )?;
        let mut presented =
            crate::owned_y4m_decode::presented_header_after_geometry(&header, transform)?;
        // The scheduler's index represents nanoseconds, rather than frame ordinals.
        presented.tokens.retain(|t| !t.starts_with('F'));
        presented.tokens.push("F1000000000:1".into());
        if overlay.is_none() {
            *overlay = match crate::owned_y4m_overlay::OverlayReader::open(&presented, spec) {
                Ok(reader) => Some(reader),
                Err(_) => return Ok(None),
            };
        }
        overlay
            .as_mut()
            .unwrap()
            .apply(&presented, &mut pixels, pts_ns as u64)?;
        crate::owned_y4m_decode::apply_pixel_filters_clock(&header, transform, &mut pixels, lut, matrix,n,Some(pts_ns as f64/1e9),
            fade,
            clock,
            history,
        )?;
        pixels
    } else {
        crate::owned_y4m_decode::transform_frame_requested_clock(&header, &frame.data, transform, lut, matrix,n,Some(pts_ns as f64/1e9),
            fade,
            clock,
            history,
        )?
    };
    Ok(Some((
        u32::try_from(width).map_err(|_| "FFV1 output width overflow")?,
        u32::try_from(height).map_err(|_| "FFV1 output height overflow")?,
        name,
        pixels,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_matroska_ffv1_decode_and_interval_are_owned() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/playback-errors");
        for depth in [8, 10, 16] {
            let source = root.join(format!("ffv1-gray-{depth}.mkv"));
            let full = crate::decode_video(&source).unwrap();
            assert_eq!(full.backend, "owned Matroska FFV1 decode");
            assert_eq!((full.width, full.height, full.video_frames), (4, 3, 2));
            assert_eq!(
                full.pixel_format,
                if depth == 8 {
                    "gray".into()
                } else {
                    format!("gray{depth}le")
                }
            );
            let selected = crate::decode_video_transformed(
                &source,
                DecodeTransform {
                    interval: Some((40_000, 80_000)),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(selected.video_frames, 1);
        }
    }
    #[test]
    fn positive_start_uses_container_origin_and_damage_is_not_a_capability_refusal() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/playback-errors");
        let selected = crate::decode_video_transformed(
            &root.join("ffv1-positive-start.mkv"),
            DecodeTransform {
                interval: Some((40_000, 80_000)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(selected.video_frames, 1);
        assert_eq!(
            try_ffv1(
                &root.join("ffv1-invalid-range-header.mkv"),
                &Default::default()
            )
            .unwrap_err(),
            "invalid FFV1 range header"
        );
        assert!(
            try_ffv1(
                &root.join("ffv1-gray-8.mkv"),
                &DecodeTransform {
                    overlay: Some(Default::default()),
                    ..Default::default()
                }
            )
            .unwrap()
            .is_none()
        );
    }
    #[test]
    fn compressed_frames_use_owned_filters_with_exact_luma_and_source_selection() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/playback-errors");
        for depth in [8u8, 10, 16] {
            let packet = std::fs::read(root.join(format!("ffv1-gray-{depth}-0.packet"))).unwrap();
            let raw = std::fs::read(root.join(format!("ffv1-gray-{depth}-0.gray"))).unwrap();
            let mut decoder = crate::owned_ffv1_decoder::Decoder::new(4, 3, usize::MAX).unwrap();
            let frame = decoder.decode(&packet).unwrap();
            let request = DecodeTransform {
                horizontal_flip: true,
                vertical_flip: true,
                negate: Some(String::new()),
                ..Default::default()
            };
            let (w, h, format, pixels) = process_frame(&frame, true, false, &request)
                .unwrap()
                .unwrap();
            assert_eq!((w, h), (4, 3));
            assert_eq!(
                format,
                if depth == 8 {
                    "gray".into()
                } else {
                    format!("gray{depth}le")
                }
            );
            let bytes = if depth == 8 { 1 } else { 2 };
            let maximum = (1u32 << depth) - 1;
            let expected: Vec<u8> = raw
                .chunks_exact(bytes)
                .rev()
                .flat_map(|s| {
                    let value = if bytes == 1 {
                        u32::from(s[0])
                    } else {
                        u32::from(u16::from_le_bytes([s[0], s[1]]))
                    };
                    ((maximum - value) as u16).to_le_bytes()[..bytes].to_vec()
                })
                .collect();
            assert_eq!(&pixels[..raw.len()], expected);
            let (_, _, _, padded) = process_frame(
                &frame,
                true,
                false,
                &DecodeTransform {
                    pad: Some(fvid_media_info::PadRect {
                        width: 8,
                        height: 6,
                        x: 2,
                        y: 2,
                    }),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
            // Gray storage uses black zero at every depth, even without a container range tag.
            assert!(padded[..8 * bytes].iter().all(|&v| v == 0));
            assert_eq!(
                &padded[(2 * 8 + 2) * bytes..(2 * 8 + 6) * bytes],
                &raw[..4 * bytes]
            );

            let stats = crate::decode_video_transformed(
                &root.join(format!("ffv1-gray-{depth}.mkv")),
                DecodeTransform {
                    scale: Some(fvid_media_info::ScaleSize {
                        width: 8,
                        height: 6,
                    }),
                    framestep: Some("2".into()),
                    ..request
                },
            )
            .unwrap();
            assert_eq!(stats.backend, "owned Matroska FFV1 decode");
            assert_eq!((stats.width, stats.height, stats.video_frames), (8, 6, 1));
        }
        let stats = crate::decode_video_transformed(
            &root.join("ffv1-positive-start.mkv"),
            DecodeTransform {
                interval: Some((40_000, 80_000)),
                framestep: Some("2".into()),
                horizontal_flip: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(stats.video_frames, 1);
    }
}
