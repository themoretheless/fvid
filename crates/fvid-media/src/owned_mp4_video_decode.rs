//! Owned AVC/HEVC/AV1/VP9 packet decoding with shared MP4 presentation edits.
use fvid_codecs::{
    Error,
    codec::{
        av1_decoder::Decoder as Av1Decoder, avc_decoder::AvcDecoder, hevc_decoder::HevcDecoder,
    },
};
use fvid_media_info::{DecodeStats, DecodeTransform};
use std::{fs::File, io::BufReader};
#[cfg(test)]
use std::path::Path;
type Result<T> = std::result::Result<T, String>;
#[cfg(test)]
pub(crate) fn try_decode(
    source: &Path,
    transform: &DecodeTransform,
) -> Result<Option<DecodeStats>> {
    decode_presented(source, transform, None, None)
}

pub(crate) fn try_decode_from_file(
    file: File,
    transform: &DecodeTransform,
) -> Result<Option<DecodeStats>> {
    if transform
        .input_format
        .as_deref()
        .is_some_and(|v| !matches!(v, "mp4" | "mov"))
    {
        return Ok(None);
    }
    let reader = match crate::owned_mp4::Mp4Reader::open(
        BufReader::new(file),
        crate::owned_mp4::Limits::default(),
    ) {
        Ok(value) => value,
        Err(error) if error.is_unsupported() => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    decode_presented_from_reader(reader, transform, None, None)
}

pub(crate) type Visitor<'a> = dyn FnMut(&FrameMetadata, &[u8], u64, u64) -> Result<()> + 'a;
#[cfg(test)]
pub(crate) fn decode_presented(
    source: &Path,
    transform: &DecodeTransform,
    visit: Option<&mut Visitor<'_>>,
    options: Option<&fvid_control::CopyOptions>,
) -> Result<Option<DecodeStats>> {
    if options
        .and_then(|o| o.cancel.as_ref())
        .is_some_and(fvid_control::CancelFlag::is_cancelled)
    {
        return Err("media operation cancelled".into());
    }
    if options.is_some_and(|o| o.max_packet_bytes == 0) {
        return Err("packet byte limit must be positive".into());
    }
    if options.is_some_and(|o| o.max_packets == Some(0)) {
        return Err("packet work limit requires at least one packet".into());
    }
    if options.is_some_and(|o| o.max_controlled_bytes == Some(0)) {
        return Err("controlled memory limit must be positive".into());
    }
    if let Some(options) = options {
        crate::owned_budget::check_rss_budget(options)?;
    }
    if transform
        .input_format
        .as_deref()
        .is_some_and(|v| !matches!(v, "mp4" | "mov"))
    {
        return Ok(None);
    }
    let reader = match crate::owned_mp4::Mp4Reader::open(
        BufReader::new(File::open(source).map_err(|e| e.to_string())?),
        crate::owned_mp4::Limits {
            metadata_bytes: crate::owned_mp4::Limits::default().metadata_bytes.min(
                options
                    .and_then(|o| o.max_controlled_bytes)
                    .unwrap_or(usize::MAX),
            ),
            ..Default::default()
        },
    ) {
        Ok(value) => value,
        Err(error) if error.is_unsupported() => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    decode_presented_from_reader(reader, transform, visit, options)
}

pub(crate) fn decode_presented_from_reader<R: std::io::Read + std::io::Seek>(
    mut reader: crate::owned_mp4::Mp4Reader<R>,
    transform: &DecodeTransform,
    mut visit: Option<&mut Visitor<'_>>,
    options: Option<&fvid_control::CopyOptions>,
) -> Result<Option<DecodeStats>> {
    if options
        .and_then(|o| o.cancel.as_ref())
        .is_some_and(fvid_control::CancelFlag::is_cancelled)
    {
        return Err("media operation cancelled".into());
    }
    if options.is_some_and(|o| o.max_packet_bytes == 0) {
        return Err("packet byte limit must be positive".into());
    }
    if options.is_some_and(|o| o.max_packets == Some(0)) {
        return Err("packet work limit requires at least one packet".into());
    }
    if options.is_some_and(|o| o.max_controlled_bytes == Some(0)) {
        return Err("controlled memory limit must be positive".into());
    }
    if let Some(options) = options {
        crate::owned_budget::check_rss_budget(options)?;
    }
    if transform
        .input_format
        .as_deref()
        .is_some_and(|v| !matches!(v, "mp4" | "mov"))
    {
        return Ok(None);
    }
    let Some(index) = reader.automatic_track_indices(&[*b"vide"]).first().copied()
    else {
        return Ok(None);
    };
    let track = &reader.tracks()[index];
    if let Some(o) = options {
        let packet_limit = o
            .max_controlled_bytes
            .map_or(o.max_packet_bytes, |limit| o.max_packet_bytes.min(limit));
        let exceeds = match &track.samples {
            crate::owned_mp4::SampleIndex::Expanded(samples) => {
                samples.iter().any(|s| s.size as usize > packet_limit)
            }
            crate::owned_mp4::SampleIndex::Uniform(u) => {
                u.count > 0 && u.bytes_per_frame as usize > packet_limit
            }
        };
        if exceeds {
            return Err("MP4 packet exceeds budget".into());
        }
    }
    if !matches!(
        &track.codec,
        b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"av01" | b"vp09"
    ) || !matches!(track.rotation, 0 | 90 | 180 | 270)
    {
        return Ok(None);
    }
    let rotation = track.rotation;
    let edit_clock = track.resolved_edit_clock(reader.movie_timescale()).map_err(|e| e.to_string())?;
    let edit_scale = edit_clock.timescale;
    // Preserve the resolved open edit without repeating its sample-index scan.
    let open_edit = track
        .has_open_edit()
        .then(|| edit_clock.edits()[0].clone());
    match crate::owned_video_timeline::map_edits(
        edit_clock.edits().iter()
            .map(|edit| (edit.duration, edit.media_time)),
        track.timescale,
        edit_clock.timescale,
    ) {
        Ok(_) => (),
        Err(Error::Unsupported(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let scale = track.timescale;
    let container_colour = track.colour;
    let container_hdr = track.hdr;
    let mut spool = if visit.is_some() {
        Some(crate::owned_reverse::Reverse::new()?)
    } else {
        None
    };
    let mut spool_count = 0;
    let mut storage_format = None;
    let mut pixels = Vec::new();
    let configuration = track.configuration.clone();
    let samples = track.samples.len();
    let avc = matches!(&track.codec, b"avc1" | b"avc3");
    let av1 = track.codec == *b"av01";
    let vp9 = track.codec == *b"vp09";
    let mut stats = DecodeStats {
        backend: "owned MP4 compressed video decode",
        video_frames: 0,
        width: 0,
        height: 0,
        pixel_format: String::new(),
        decode_errors: 0,
    };
    let mut frames = Vec::new();
    let index_bytes = reader
        .estimated_index_payload_bytes()
        .map_err(|e| e.to_string())?;
    let table_bytes = samples
        .checked_mul(std::mem::size_of::<FrameMetadata>())
        .and_then(|n| n.checked_add(index_bytes))
        .ok_or("MP4 presentation metadata memory overflow")?;
    if let Some(limit) = options
        .and_then(|o| o.max_controlled_bytes)
        .filter(|&limit| limit > 0)
        && table_bytes > limit
    {
        return Err(
            "controlled memory budget exceeded: MP4 presentation metadata table".into(),
        );
    }
    frames
        .try_reserve_exact(samples)
        .map_err(|_| "MP4 presentation metadata allocation failed")?;
    let check_packet_budget = |packet: &[u8]| -> Result<()> {
        if let Some(limit) = options
            .and_then(|o| o.max_controlled_bytes)
            .filter(|&limit| limit > 0)
            && table_bytes.saturating_add(packet.len()) > limit
        {
            return Err("MP4 video packet exceeds controlled memory budget".into());
        }
        Ok(())
    };
    let check_decoded_pixels = |packet: &[u8], pixels: &[u8]| -> Result<()> {
        if let Some(limit) = options
            .and_then(|o| o.max_controlled_bytes)
            .filter(|&limit| limit > 0)
            && table_bytes
                .saturating_add(packet.len())
                .saturating_add(pixels.len())
                > limit
        {
            return Err("MP4 video frame exceeds controlled memory budget".into());
        }
        Ok(())
    };
    let decoder_budget = options
        .and_then(|o| o.max_controlled_bytes)
        .unwrap_or(usize::MAX);
    let mut packet = Vec::new();
    if avc {
        let mut decoder = match AvcDecoder::new(&configuration, decoder_budget) {
            Ok(value) => value,
            Err(Error::Unsupported(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let mut pending_field = None;
        for sample in 0..samples {
            check_options(options, sample)?;
            let mut timing = reader.tracks()[index]
                .samples
                .get(sample)
                .ok_or("missing MP4 sample timing")?;
            reader
                .read_packet(index, sample, &mut packet)
                .map_err(|e| e.to_string())?;
            check_packet_budget(&packet)?;
            let decoded = match decoder.decode_order(&packet) {
                Ok(value) => value,
                Err(Error::Unsupported(_)) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let mut output_sample = sample;
            if decoder.has_pending_field() {
                pending_field.get_or_insert(sample);
            }
            if decoder.output_is_field_pair() {
                output_sample = pending_field
                    .take()
                    .ok_or("missing AVC first-field timing")?;
                let first = reader.tracks()[index]
                    .samples
                    .get(output_sample)
                    .ok_or("missing AVC first-field sample")?;
                timing.pts = first.pts;
                timing.duration = timing
                    .duration
                    .checked_add(first.duration)
                    .ok_or("AVC field-pair duration overflow")?;
            }
            if let Some(picture) = decoded {
                let (width, height) = picture.dimensions();
                let chroma = picture.chroma_format().map_err(|e| e.to_string())?;
                let vui = decoder.active_vui().or_else(|| decoder.recorded_vui());
                let rgb = vui
                    .and_then(|v| v.video_signal)
                    .and_then(|(_, _, c)| c)
                    .is_some_and(|c| c[2] == 0);
                if rgb && chroma != 3 {
                    return Err("AVC identity RGB requires 4:4:4".into());
                }
                let sub = match chroma {
                    0 | 3 => [false, false],
                    1 => [true, true],
                    2 => [true, false],
                    _ => return Err("invalid AVC chroma format".into()),
                };
                let output_depth = if chroma == 0 {
                    picture.bit_depth
                } else {
                    picture.bit_depth.max(picture.chroma_bit_depth)
                };
                let mut size = [
                    u32::try_from(width).map_err(|_| "AVC width overflow")?,
                    u32::try_from(height).map_err(|_| "AVC height overflow")?,
                ];
                let mut sub = sub;
                if let Some(spool) = spool.as_mut() {
                    pixels = pack_avc_format(&picture, rgb)?;
                    check_decoded_pixels(&packet, &pixels)?;
                    rotate_packed(
                        &mut size,
                        &mut sub,
                        output_depth,
                        chroma == 0,
                        rgb,
                        rotation,
                        Some(&mut pixels),
                        table_bytes.saturating_add(packet.len()),
                        options.and_then(|o| o.max_controlled_bytes),
                    )?;
                    check_decoded_pixels(&packet, &pixels)?;
                    let current = (size, output_depth, sub, chroma == 0, rgb);
                    if storage_format.is_some_and(|previous| previous != current) {
                        return Ok(None);
                    }
                    storage_format = Some(current);
                    spool.push(&pixels, 0, 0)?;
                } else {
                    rotate_packed(
                        &mut size,
                        &mut sub,
                        output_depth,
                        chroma == 0,
                        rgb,
                        rotation,
                        None,
                        0,
                        None,
                    )?;
                }
                let mut colour = container_colour;
                if let Some((_, full, codes)) = vui.and_then(|v| v.video_signal) {
                    colour.full_range = full;
                    if let Some([primaries, transfer, matrix]) = codes {
                        let named = |sequence: u8, container: u8| {
                            if sequence == 2 && container != 0 {
                                container
                            } else {
                                sequence
                            }
                        };
                        colour.primaries = named(primaries, container_colour.primaries);
                        colour.transfer = named(transfer, container_colour.transfer);
                        colour.matrix = named(matrix, container_colour.matrix);
                    }
                }
                frames.push(FrameMetadata {
                    colour,
                    hdr: container_hdr,
                    slot: spool_count,
                    pts: timing.pts,
                    duration: i64::from(timing.duration),
                    sample: output_sample,
                    size,
                    depth: output_depth,
                    sub,
                    mono: chroma == 0,
                    rgb,
                });
                spool_count += 1;
            }
        }
        if decoder.has_pending_field() {
            return Err("unpaired AVC field at end of MP4".into());
        }
    } else if av1 {
        if configuration.is_empty() {
            return Err("MP4 AV1 configuration is absent".into());
        }
        let mut decoder = match Av1Decoder::from_configuration(&configuration, decoder_budget) {
            Ok(value) => value,
            Err(Error::Unsupported(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        for sample in 0..samples {
            check_options(options, sample)?;
            let timing = reader.tracks()[index]
                .samples
                .get(sample)
                .ok_or("missing MP4 sample timing")?;
            reader
                .read_packet(index, sample, &mut packet)
                .map_err(|e| e.to_string())?;
            check_packet_budget(&packet)?;
            let decoded = match decoder.decode_container_sample(&packet) {
                Ok(value) => value,
                Err(Error::Unsupported(_)) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let Some(decoded) = decoded else { continue };
            let picture = &decoded.picture;
            let rgb = decoded.color.matrix == 0 && !decoded.color.monochrome;
            let mut size = picture.size;
            let mut sub = decoded.color.subsampling;
            if let Some(spool) = spool.as_mut() {
                pixels = crate::owned_webm_codec::pack_av1(&decoded)?.frame.data;
                check_decoded_pixels(&packet, &pixels)?;
                rotate_packed(
                    &mut size,
                    &mut sub,
                    picture.depth,
                    decoded.color.monochrome,
                    rgb,
                    rotation,
                    Some(&mut pixels),
                    table_bytes.saturating_add(packet.len()),
                    options.and_then(|o| o.max_controlled_bytes),
                )?;
                check_decoded_pixels(&packet, &pixels)?;
                let current = (size, picture.depth, sub, decoded.color.monochrome, rgb);
                if storage_format.is_some_and(|previous| previous != current) {
                    return Ok(None);
                }
                storage_format = Some(current);
                spool.push(&pixels, 0, 0)?;
            } else {
                rotate_packed(
                    &mut size,
                    &mut sub,
                    picture.depth,
                    decoded.color.monochrome,
                    rgb,
                    rotation,
                    None,
                    0,
                    None,
                )?;
            }
            // AV1 code 2 is unspecified: an explicit nclx signal fills it.
            let named = |sequence: u8, container: u8| {
                if sequence == 2 && container != 0 {
                    container
                } else {
                    sequence
                }
            };
            let colour = crate::owned_matroska::ColourDescription {
                primaries: named(decoded.color.primaries, container_colour.primaries),
                transfer: named(decoded.color.transfer, container_colour.transfer),
                matrix: named(decoded.color.matrix, container_colour.matrix),
                full_range: decoded.color.full_range,
            };
            let mut hdr = crate::owned_webm_codec::hdr_metadata(decoder.hdr());
            hdr.mastering = hdr.mastering.or(container_hdr.mastering);
            if hdr.light.max_cll == 0.0 {
                hdr.light.max_cll = container_hdr.light.max_cll;
            }
            if hdr.light.max_fall == 0.0 {
                hdr.light.max_fall = container_hdr.light.max_fall;
            }
            frames.push(FrameMetadata {
                colour,
                hdr,
                slot: spool_count,
                pts: timing.pts,
                duration: i64::from(timing.duration),
                sample,
                size,
                depth: picture.depth,
                sub,
                mono: decoded.color.monochrome,
                rgb,
            });
            spool_count += 1;
        }
        decoder.finish().map_err(|error| error.to_string())?;
    } else if vp9 {
        if configuration.len() < 12 || configuration[..4] != [1, 0, 0, 0]
            || configuration[4] > 3
            || !matches!(configuration[6] >> 4, 8 | 10 | 12)
            || (configuration[6] >> 1) & 7 > 3
            || usize::from(u16::from_be_bytes([configuration[10], configuration[11]])) != configuration.len() - 12 {
            return Err("invalid MP4 VP9 configuration".into());
        }
        let mut decoder = fvid_codecs::codec::vp9_decoder::Decoder::new(decoder_budget);
        for sample in 0..samples {
            check_options(options, sample)?;
            let timing = reader.tracks()[index].samples.get(sample).ok_or("missing MP4 VP9 sample timing")?;
            let (pts, duration) = (timing.pts, i64::from(timing.duration));
            reader.read_packet(index, sample, &mut packet).map_err(|e| e.to_string())?;
            check_packet_budget(&packet)?;
            let mut shown = false;
            for coded in fvid_codecs::codec::vp9::frames(&packet).map_err(|e| e.to_string())? {
                let decoded = decoder.decode(coded).map_err(|e| e.to_string())?;
                if !decoded.header.show_frame { continue; }
                if shown { return Err("multiple visible VP9 pictures in one MP4 sample need distinct timestamps".into()); }
                shown = true;
                let format = decoded.header.picture.format;
                let sub = match (configuration[6] >> 1) & 7 { 0 | 1 => [true, true], 2 => [true, false], _ => [false, false] };
                if configuration[4] != format.profile || configuration[6] >> 4 != format.bit_depth
                    || sub != format.subsampling || (configuration[6] & 1 != 0) != format.full_range {
                    return Err("MP4 VP9 configuration disagrees with picture format".into());
                }
                let p = &decoded.picture;
                let rgb = format.color_space == 7;
                let mut size = p.size;
                let mut sub = p.subsampling;
                if let Some(spool) = spool.as_mut() {
                    let planes = p.planes.each_ref().map(|p| (p.width, p.height, p.samples.as_slice()));
                    pixels = if rgb { crate::owned_frame::pack_gbr(p.size, p.depth, planes)?.data }
                        else { crate::owned_webm_codec::pack(p.size, p.depth, planes, p.subsampling, false)?.frame.data };
                    check_decoded_pixels(&packet, &pixels)?;
                    rotate_packed(
                        &mut size,
                        &mut sub,
                        p.depth,
                        false,
                        rgb,
                        rotation,
                        Some(&mut pixels),
                        table_bytes.saturating_add(packet.len()),
                        options.and_then(|o| o.max_controlled_bytes),
                    )?;
                    check_decoded_pixels(&packet, &pixels)?;
                    let current = (size, p.depth, sub, false, rgb);
                    if storage_format.is_some_and(|previous| previous != current) { return Ok(None); }
                    storage_format = Some(current);
                    spool.push(&pixels, 0, 0)?;
                } else {
                    rotate_packed(&mut size, &mut sub, p.depth, false, rgb, rotation, None, 0, None)?;
                }
                let mut colour = container_colour;
                colour.full_range = format.full_range;
                if rgb { colour.matrix = 0; colour.primaries = 1; colour.transfer = 13; }
                frames.push(FrameMetadata { colour, hdr: container_hdr, slot: spool_count, pts, duration,
                    sample, size, depth: p.depth, sub, mono: false, rgb });
                spool_count += 1;
            }
        }
    } else {
        let mut decoder = match HevcDecoder::from_configuration(&configuration, decoder_budget) {
            Ok(value) => value,
            Err(Error::Unsupported(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        for sample in 0..samples {
            check_options(options, sample)?;
            let timing = reader.tracks()[index]
                .samples
                .get(sample)
                .ok_or("missing MP4 sample timing")?;
            reader
                .read_packet(index, sample, &mut packet)
                .map_err(|e| e.to_string())?;
            check_packet_budget(&packet)?;
            let decoded = match decoder.decode_packet(&packet) {
                Ok(value) => value,
                Err(Error::Unsupported(_)) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            if let Some(decoded) = decoded.filter(|value| value.output) {
                let picture = &decoded.picture;
                let mut size = [
                    picture.dimensions[0]
                        .checked_sub(picture.crop[0])
                        .and_then(|v| v.checked_sub(picture.crop[1]))
                        .ok_or("HEVC crop exceeds width")?,
                    picture.dimensions[1]
                        .checked_sub(picture.crop[2])
                        .and_then(|v| v.checked_sub(picture.crop[3]))
                        .ok_or("HEVC crop exceeds height")?,
                ];
                let chroma = decoder.parameters().0.chroma_format;
                let rgb = decoder.parameters().0.vui.as_ref()
                    .and_then(|v| v.signal.as_ref()).and_then(|s| s.colour)
                    .is_some_and(|c| c[2] == 0);
                if rgb && chroma != 3 { return Err("HEVC identity RGB requires 4:4:4".into()); }

                let mut sub = match chroma {
                    0 | 3 => [false, false],
                    1 => [true, true],
                    2 => [true, false],
                    _ => return Err("invalid HEVC chroma format".into()),
                };
                let output_depth = if chroma == 0 {
                    picture.depth[0]
                } else {
                    picture.depth[0].max(picture.depth[1])
                };
                if let Some(spool) = spool.as_mut() {
                    pixels = pack_hevc(picture, sub, chroma == 0, rgb)?;
                    check_decoded_pixels(&packet, &pixels)?;
                    rotate_packed(
                        &mut size,
                        &mut sub,
                        output_depth,
                        chroma == 0,
                        rgb,
                        rotation,
                        Some(&mut pixels),
                        table_bytes.saturating_add(packet.len()),
                        options.and_then(|o| o.max_controlled_bytes),
                    )?;
                    check_decoded_pixels(&packet, &pixels)?;
                    let current = (size, output_depth, sub, chroma == 0, rgb);
                    if storage_format.is_some_and(|previous| previous != current) {
                        return Ok(None);
                    }
                    storage_format = Some(current);
                    spool.push(&pixels, 0, 0)?;
                } else {
                    rotate_packed(
                        &mut size,
                        &mut sub,
                        output_depth,
                        chroma == 0,
                        rgb,
                        rotation,
                        None,
                        0,
                        None,
                    )?;
                }
                let mut colour = container_colour;
                if let Some(signal) = decoder.parameters().0.vui.as_ref().and_then(|v| v.signal) {
                    colour.full_range = signal.full_range;
                    if let Some([primaries, transfer, matrix]) = signal.colour {
                        let named = |sequence: u8, container: u8| {
                            if sequence == 2 && container != 0 {
                                container
                            } else {
                                sequence
                            }
                        };
                        colour.primaries = named(primaries, container_colour.primaries);
                        colour.transfer = named(transfer, container_colour.transfer);
                        colour.matrix = named(matrix, container_colour.matrix);
                    }
                }
                let mut hdr = crate::owned_webm_codec::hdr_metadata(decoder.hdr());
                hdr.mastering = hdr.mastering.or(container_hdr.mastering);
                if hdr.light.max_cll == 0.0 {
                    hdr.light.max_cll = container_hdr.light.max_cll;
                }
                if hdr.light.max_fall == 0.0 {
                    hdr.light.max_fall = container_hdr.light.max_fall;
                }
                frames.push(FrameMetadata {
                    colour,
                    hdr,
                    slot: spool_count,
                    pts: timing.pts,
                    duration: i64::from(timing.duration),
                    sample,
                    size,
                    depth: output_depth,
                    sub,
                    mono: chroma == 0,
                    rgb,
                });
                spool_count += 1;
            }
        }
    }
    normalize_presentations(&mut frames)?;
    let raw_edits = open_edit
        .as_ref()
        .map_or(reader.tracks()[index].edits.as_slice(), std::slice::from_ref);
    if raw_edits.is_empty() {
        for frame in &frames {
            let end = frame
                .pts
                .checked_add(frame.duration)
                .ok_or("video timestamp overflow")?;
            if end > 0 {
                emit(
                    frame,
                    i128::from(frame.pts.max(0)),
                    i128::from(end),
                    u64::from(scale),
                    &mut spool,
                    &mut pixels,
                    &mut visit,
                    &mut stats,
                )?;
            }
        }
    } else {
        // Keep movie and track times exact until writing the nanosecond
        // endpoints. Rounding each edit to track ticks shifts later pictures.
        let track_tick = i128::from(edit_scale);
        let movie_tick = i128::from(scale);
        let common_scale = u64::from(scale) * u64::from(edit_scale);
        let mut movie_start = 0i128;
        for edit in raw_edits.iter().skip_while(|edit| edit.media_time < 0) {
            let duration = i128::from(edit.duration) * movie_tick;
            let media_start = i128::from(edit.media_time) * track_tick;
            let media_end = media_start + duration;
            // Normalization validated every endpoint and made ends monotone.
            let first = frames.partition_point(|frame| frame.pts + frame.duration <= edit.media_time);
            for frame in &frames[first..] {
                let start = i128::from(frame.pts) * track_tick;
                if start >= media_end {
                    break;
                }
                let end = i128::from(frame.pts + frame.duration) * track_tick;
                emit(
                    frame,
                    movie_start + start.max(media_start) - media_start,
                    movie_start + end.min(media_end) - media_start,
                    common_scale,
                    &mut spool,
                    &mut pixels,
                    &mut visit,
                    &mut stats,
                )?;
            }
            movie_start += duration;
        }
    }
    if stats.video_frames == 0 {
        return Err("input has no visible decoded video frames".into());
    }
    Ok(Some(stats))
}

#[derive(Clone, Copy)]
pub(crate) struct FrameMetadata {
    pub colour: crate::owned_matroska::ColourDescription,
    pub hdr: crate::owned_matroska::HdrMetadata,
    slot: u64,
    pts: i64,
    duration: i64,
    sample: usize,
    pub size: [u32; 2],
    pub depth: u8,
    pub sub: [bool; 2],
    pub mono: bool,
    pub(super) rgb: bool,
}
impl FrameMetadata {
    fn account(&self, stats: &mut DecodeStats) -> Result<()> {
        crate::owned_compressed_video::account(
            stats, self.size, self.depth, self.sub, self.mono, self.rgb,
        )
    }
}
// Decode order determines the last equal-PTS picture. Display order determines
// intervals; the terminal equal-PTS group retains its accumulated nominal span.
fn normalize_presentations(frames: &mut Vec<FrameMetadata>) -> Result<()> {
    frames.sort_unstable_by_key(|frame| (frame.pts, frame.sample));
    let mut write = 0;
    for read in 0..frames.len() {
        let mut frame = frames[read];
        if write > 0 && frames[write - 1].pts == frame.pts {
            frame.duration = frame
                .duration
                .checked_add(frames[write - 1].duration)
                .ok_or("duplicate-PTS duration overflow")?;
            frames[write - 1] = frame;
        } else {
            frames[write] = frame;
            write += 1;
        }
    }
    frames.truncate(write);
    for index in 0..frames.len() {
        if index + 1 < frames.len() {
            frames[index].duration = frames[index + 1]
                .pts
                .checked_sub(frames[index].pts)
                .ok_or("presentation duration overflow")?;
        }
        if index + 1 == frames.len() && frames[index].duration == 0 {
            // Retain this boundary while assigning the preceding interval,
            // then omit the terminal empty presentation window below.
            continue;
        }
        if frames[index].duration <= 0 {
            return Err("invalid video duration".into());
        }
        frames[index]
            .pts
            .checked_add(frames[index].duration)
            .ok_or("video timestamp overflow")?;
    }
    if frames.last().is_some_and(|frame| frame.duration == 0) {
        frames.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(pts: i64, duration: i64, sample: usize) -> FrameMetadata {
        FrameMetadata {
            colour: Default::default(),
            hdr: Default::default(),
            slot: sample as u64,
            pts,
            duration,
            sample,
            size: [sample as u32 + 1, 1],
            depth: 8,
            sub: [true, true],
            mono: false,
            rgb: false,
        }
    }
    #[test]
    fn complementary_fields_preserve_first_timing_and_pixels() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/playback-errors");
        for name in [
            "avc-field-pcm-8bit-top-first",
            "avc-field-pcm-10bit-bottom-first-mixed-long",
            "avc-field-skip-8bit-top-first",
            "avc-field-skip-8bit-bottom-first",
            "avc-field-skip-10bit-top-first",
            "avc-field-skip-10bit-bottom-first",
            "avc-field-motion-8bit-top-first-x1-y1",
            "avc-field-motion-10bit-bottom-first-x-7-y6",
            "avc-field-partition-8bit-top-first-type3-sub3",
            "avc-field-partition-10bit-bottom-first-type4-sub2",
            "avc-field-residual-8bit-top-first-all-ac",
            "avc-field-residual-10bit-bottom-first-all-ac",
            "avc-field-transform-8bit-top-first-t8-qp40-scale24",
            "avc-field-transform-10bit-bottom-first-t4-qp18-scale24",
            "avc-field-bypass-8bit-top-first-t8-enabled-scale24",
            "avc-field-bypass-10bit-bottom-first-t4-enabled-scale24",
            "avc-field-filter-8bit-top-first-motion-filter0",
            "avc-field-filter-10bit-bottom-first-all-ac-filter2",
            "avc-field-multislice-8bit-top-first-motion-filter0-aso",
            "avc-field-multislice-10bit-bottom-first-all-ac-filter2-aso",
            "avc-field-rows-8bit-top-first-all-ac-one-filter0",
            "avc-field-rows-10bit-bottom-first-motion-rows-filter2-aso",
            "avc-field-refs-8bit-top-first-normal-coded-filter0-aso",
            "avc-field-refs-10bit-bottom-first-swap-skip-filter2-aso",
            "avc-field-opposite-8bit-top-first-normal-coded-filter0-aso",
            "avc-field-opposite-10bit-bottom-first-swap-skip-filter2-aso",
            "avc-field-multiref-8bit-top-first-type3-sub3-r0-filter0-aso",
            "avc-field-multiref-10bit-bottom-first-type1-sub0-r1-filter2-aso",
            "avc-field-b-cabac-mixed-8bit-top-first-spatial-l0-pos0-coded-v1-init0-filter0-infer1",
            "avc-field-b-cabac-mixed-10bit-bottom-first-temporal-i16-negative-pos1-skip-v1-init2-filter2-infer0",
            "avc-field-b-cabac-mixed-8bit-top-first-spatial-i4-zero-pos1-coded-v1-init1-filter1-infer0",
            "avc-field-b-cabac-mixed-10bit-bottom-first-spatial-bi-pos1-skip-v1-init2-filter2-infer1",
            "avc-field-b-cabac-residual-8bit-top-first-temporal-all-sign1-init0-filter0-infer1-aso",
            "avc-field-b-cabac-residual-10bit-bottom-first-spatial-chroma-sign1-init2-filter2-infer0-aso",
            "avc-field-b-cabac-sub-references-8bit-top-first-temporal-type12-pos0-init0-filter0-infer0",
            "avc-field-b-cabac-sub-references-10bit-bottom-first-spatial-type9-pos3-init2-filter2-infer1",
            "avc-field-b-cabac-sub-joined-8bit-top-first-temporal-type12-pos0-init0-filter0-infer0",
            "avc-field-b-cabac-sub-joined-10bit-bottom-first-spatial-type9-pos3-init2-filter2-infer1",
            "avc-field-b-cabac-sub-8bit-top-first-temporal-type12-pos0-init0-filter0-infer0",
            "avc-field-b-cabac-sub-10bit-bottom-first-spatial-type9-pos3-init2-filter2-infer1",
            "avc-field-b-gap-longterm-poc1-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-poc1-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-mixed-poc1-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-mixed-poc1-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-poc2-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-poc2-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-mixed-poc2-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-mixed-poc2-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-poc1-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-poc1-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-mixed-poc1-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-mixed-poc1-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-poc2-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-poc2-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-mixed-poc2-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-mixed-poc2-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-wrap-mixed-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-wrap-mixed-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-reset-gap-poc1-8bit-top-first-temporal-coded-cabac-init0-filter0-initiallong",
            "avc-field-b-reset-gap-poc1-10bit-bottom-first-spatial-skip-cavlc-filter2-initialshort",
            "avc-field-b-reset-gap-poc2-8bit-top-first-temporal-coded-cabac-init0-filter0-initiallong",
            "avc-field-b-reset-gap-poc2-10bit-bottom-first-spatial-skip-cavlc-filter2-initialshort",
            "avc-frame-to-field-long-8bit-top-first-coded-filter0",
            "avc-frame-to-field-long-10bit-bottom-first-skip-filter2",
            "avc-unified-explicit-b-8bit-top-init0-motion-weighted-ref1-bi16x8",
            "avc-unified-explicit-b-10bit-bottom-init1-intra-implicit-ref0-bi8x8-aso",
            "avc-unified-explicit-b-10bit-top-init2-motion-identity-ref1-l1-aso",
            "avc-unified-b-8bit-top-init0-temporal-motion-direct",
            "avc-unified-b-10bit-bottom-init1-spatial-intra-skip-aso",
            "avc-unified-b-10bit-top-init2-temporal-motion-residual-negative-aso",
            "avc-unified-weight-8bit-top-init0-frame-balanced-skip-fromframe",
            "avc-unified-weight-10bit-bottom-init1-field-negative-coded-aso",
            "avc-unified-weight-10bit-top-init2-both-negative-residual-fromframe-aso",
            "avc-unified-residual-8bit-top-init0-frame-luma-sign0-fromframe",
            "avc-unified-residual-10bit-bottom-init2-both-all-sign1-fromframe-aso",
            "avc-unified-residual-8bit-top-init0-frame-luma-sign0",
            "avc-unified-residual-10bit-bottom-init1-field-chroma-sign1-aso",
            "avc-unified-residual-10bit-top-init2-both-all-sign1-aso",
            "avc-unified-cabac-8bit-top-init0-framemotion-fieldcoded",
            "avc-unified-cabac-10bit-bottom-init1-frameskip-fieldskip-aso",
            "avc-unified-cabac-10bit-top-init2-framemotion-fieldskip-aso",
            "avc-unified-field-partial-8bit-top-motion-coded",
            "avc-unified-field-partial-10bit-bottom-motion-skip-aso",
            "avc-unified-field-mixed-8bit-top-motion-skip",
            "avc-unified-field-mixed-10bit-bottom-motion-coded-aso",
            "avc-field-frame-partial-refusal",
            "avc-field-frame-mixed-refusal",
            "avc-field-frame-paff-8bit-top-long-p-coded-motion",
            "avc-field-frame-paff-10bit-bottom-short-temporal-coded-motion",
            "avc-field-frame-mbaff-8bit-top-long-spatial-skip-motion",
            "avc-field-frame-roundtrip-mbaff-10bit-bottom-temporal-coded-motion",
            "avc-field-frame-roundtrip-paff-8bit-top-spatial-skip-motion",
            "avc-frame-field-direct-paff-8bit-top-temporal-coded-motion",
            "avc-frame-field-direct-mbaff-8bit-bottom-spatial-skip-motion",
            "avc-frame-field-direct-field-10bit-top-temporal-coded-motion",
            "avc-frame-field-direct-mixed-10bit-bottom-temporal-skip-motion",
            "avc-paff-cabac-implicit-8bit-implicit-ref0-poc2-16x16-init0-filter0-aso",
            "avc-paff-cabac-implicit-10bit-implicit-ref1-poc6-8x8-init2-filter2",
            "avc-paff-cabac-implicit-10bit-average-ref1-poc6-16x8-init1-filter1",
            "avc-paff-cabac-weight-8bit-weighted-ref0-16x16-init0-filter0-aso",
            "avc-paff-cabac-weight-10bit-weighted-ref1-8x8-init2-filter2",
            "avc-paff-cabac-weight-10bit-identity-ref1-16x8-init1-filter1",
            "avc-paff-implicit-8bit-implicit-ref0-poc2-16x16-filter0-aso",
            "avc-paff-implicit-10bit-implicit-ref1-poc6-8x8-filter2",
            "avc-paff-implicit-10bit-average-ref1-poc6-16x8-filter1",
            "avc-paff-weight-8bit-weighted-ref0-16x16-filter0-aso",
            "avc-paff-weight-10bit-weighted-ref1-8x8-filter2",
            "avc-paff-weight-10bit-identity-ref1-16x8-filter1",
            "avc-paff-fmo-residual-8bit-type0-dir0-all-ac-filter0-aso",
            "avc-paff-fmo-residual-10bit-type3-dir1-luma-ac-filter2",
            "avc-paff-fmo-residual-10bit-type6-dir0-chroma-dc-filter1",
            "avc-paff-fmo-8bit-type0-dir0-temporal-direct-filter0-aso",
            "avc-paff-fmo-10bit-type3-dir1-spatial-skip-filter2",
            "avc-paff-fmo-8bit-type6-dir0-spatial-direct-filter1",
            "avc-paff-cavlc-p-8bit-coded-filter0-aso",
            "avc-paff-cavlc-p-10bit-skip-filter2-joined",
            "avc-paff-cavlc-b-8bit-temporal-coded-filter0-joined",
            "avc-paff-cavlc-b-10bit-spatial-skip-filter2-aso",
            "avc-paff-b-joined-8bit-init0-temporal-direct-filter0",
            "avc-paff-b-joined-10bit-init2-spatial-skip-filter2",
            "avc-paff-inter-joined-8bit-init0-motion-filter0",
            "avc-paff-inter-joined-10bit-init2-skip-filter2",
            "avc-paff-b-8bit-init0-temporal-direct-filter0-aso",
            "avc-paff-b-10bit-init2-spatial-skip-filter2",
            "avc-paff-cabac-8bit-positive-filter0-aso",
            "avc-paff-cabac-10bit-negative-filter2",
            "avc-paff-inter-8bit-init0-motion-filter0-aso",
            "avc-paff-inter-10bit-init2-skip-filter2",
            "avc-paff-intra-joined-8bit-i4-bias-filter1",
            "avc-paff-intra-joined-10bit-i16-negative-filter2",
            "avc-paff-intra-8bit-i4-ac-filter0",
            "avc-paff-intra-10bit-i16-negative-filter2-aso",
            "avc-paff-frame-to-field-8bit-top-first-coded-filter0",
            "avc-paff-frame-to-field-10bit-bottom-first-skip-filter2",
            "avc-paff-frame-to-field-long-8bit-top-first-coded-filter0",
            "avc-paff-frame-to-field-long-10bit-bottom-first-skip-filter2",
            "avc-frame-to-field-8bit-top-first-coded-filter0",
            "avc-frame-to-field-10bit-bottom-first-skip-filter2",
            "avc-field-b-reset-gap-8bit-top-first-temporal-coded-cabac-init0-filter0-initiallong",
            "avc-field-b-reset-gap-10bit-bottom-first-spatial-skip-cavlc-filter2-initialshort",
            "avc-field-b-gap-longterm-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-gap-longterm-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-gap-longterm-mixed-8bit-top-first-temporal-source-long-coded-cavlc-filter0",
            "avc-field-b-gap-longterm-mixed-10bit-bottom-first-spatial-colocated-long-skip-cabac-init2-filter2",
            "avc-field-b-longterm-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-longterm-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-longterm-mixed-8bit-top-first-temporal-source-long-coded-cabac-init0-filter0",
            "avc-field-b-longterm-mixed-10bit-bottom-first-spatial-colocated-long-skip-cavlc-filter2",
            "avc-field-b-bypass8-8bit-top-first-temporal-ac-sign1-init0-filter0-scale24-enabled-aso",
            "avc-field-b-bypass8-10bit-bottom-first-spatial-ac-sign0-init2-filter2-scale16-enabled",
            "avc-field-gap-wrap-long-8bit-top-first-skip-filter1",
            "avc-field-gap-wrap-long-10bit-bottom-first-coded-filter2-aso",
            "avc-field-gap-wrap-8bit-top-first-skip-filter1",
            "avc-field-gap-wrap-10bit-bottom-first-coded-filter2-aso",
            "avc-field-gap-cabac-8bit-top-first-skip-filter1-init0",
            "avc-field-gap-cabac-10bit-bottom-first-coded-filter2-init2-aso",
            "avc-field-gap-wrap-cabac-8bit-top-first-skip-filter1-init1",
            "avc-field-gap-wrap-long-cabac-10bit-bottom-first-coded-filter2-init2-aso",
            "avc-field-gap-poc1-8bit-top-first-skip-filter1",
            "avc-field-gap-cabac-poc2-10bit-bottom-first-coded-filter2-init2-aso",
            "avc-field-gap-wrap-long-cabac-poc1-10bit-bottom-first-coded-filter2-init2-aso",
            "avc-field-gap-wrap-poc2-8bit-top-first-coded-filter0-aso",
            "avc-field-gap-8bit-top-first-skip-filter1",
            "avc-field-gap-10bit-bottom-first-coded-filter2-aso",
            "avc-field-b-transform8-8bit-top-first-temporal-ac-sign1-init0-filter0-scale24-aso",
            "avc-field-b-transform8-10bit-bottom-first-spatial-ac-sign0-init2-filter2-scale16-aso",
            "avc-field-b-residual-8bit-top-first-spatial-all-ac-pos0-sign1-filter0-infer1",
            "avc-field-b-residual-10bit-bottom-first-temporal-chroma-dc-pos1-sign1-filter2-infer0",
            "avc-field-b-mixed-8bit-top-first-spatial-adjacent-type3-pos0-v1-filter0-infer1",
            "avc-field-b-mixed-10bit-bottom-first-temporal-pcm-type0-pos0-v1-filter2-infer0",
            "avc-field-b-mixed-8bit-top-first-spatial-sub-type12-pos3-v1-filter0-infer1",
            "avc-field-b-mixed-10bit-bottom-first-temporal-sub-type9-pos1-v1-filter2-infer0",
            "avc-field-b-direct-8bit-top-first-temporal-coded-cavlc-filter0-infer0",
            "avc-field-b-direct-10bit-bottom-first-spatial-skip-cabac-init2-filter2-infer1-aso",
            "avc-field-b-direct-8bit-top-first-temporal-skip-cabac-init0-filter1-infer1",
            "avc-field-b-direct-10bit-bottom-first-spatial-coded-cavlc-filter1-infer0-aso",
            "avc-field-b-implicit-8bit-top-first-bi-cabac-init0-filter0-aso",
            "avc-field-b-implicit-10bit-bottom-first-l1-cavlc-filter2-aso",
            "avc-field-b-future-8bit-top-first-bi-cabac-init0-filter0-aso",
            "avc-field-b-future-10bit-bottom-first-l1-cavlc-filter2-aso",
            "avc-field-b-explicit-8bit-top-first-bi-cabac-init0-filter0-aso",
            "avc-field-b-explicit-10bit-bottom-first-l1-cavlc-filter2-aso",
            "avc-field-cabac-p-weight-8bit-top-first-skip-weighted-init0-filter0-aso",
            "avc-field-cabac-p-weight-10bit-bottom-first-residual-weighted-init2-filter2-aso",
            "avc-field-cabac-p-multiref-8bit-top-first-4x4-r0-list0-init0-filter0-aso",
            "avc-field-cabac-p-multiref-10bit-bottom-first-16x8-r1-list1-init2-filter2-aso",
            "avc-field-cabac-p-mixed-constrained-8bit-top-first-intra-last-i4-zero-skip-init0-filter0",
            "avc-field-cabac-p-mixed-constrained-10bit-bottom-first-intra-last-i16-negative-coded-init2-filter2",
            "avc-field-cabac-p-mixed-8bit-top-first-intra-first-i4-zero-skip-init0-filter0",
            "avc-field-cabac-p-mixed-10bit-bottom-first-intra-last-i16-negative-coded-init2-filter2",
            "avc-field-cabac-p-partition-8bit-top-first-4x4-init0-filter0-aso",
            "avc-field-cabac-p-partition-10bit-bottom-first-16x8-init2-filter2-aso",
            "avc-field-cabac-p-transform8-8bit-top-first-ac-init0-filter0-scale24-aso",
            "avc-field-cabac-p-transform8-10bit-bottom-first-ac-init2-filter2-scale16-aso",
            "avc-field-cabac-p-chroma-8bit-top-first-ac-init0-filter0-aso",
            "avc-field-cabac-p-chroma-10bit-bottom-first-ac-init2-filter2-aso",
            "avc-field-cabac-p-residual-8bit-top-first-ac-init0-filter0-aso",
            "avc-field-cabac-p-residual-10bit-bottom-first-ac-init2-filter2-aso",
            "avc-field-cabac-p-8bit-top-first-skip-init0-filter0-aso",
            "avc-field-cabac-p-10bit-bottom-first-coded-init2-filter2-aso",
            "avc-field-cabac-8bit-top-first-positive-filter0-aso",
            "avc-field-cabac-10bit-bottom-first-negative-filter2-aso",
            "avc-field-fmo-8bit-type0-dir0-top-first-dc1-filter0-aso",
            "avc-field-fmo-10bit-type3-dir1-bottom-first-dc1-filter2-aso",
            "avc-field-intra-bypass-8bit-top-first-i4-ac-filter1-scale8-enabled-aso",
            "avc-field-intra-bypass-10bit-bottom-first-i8-ac-filter1-scale16-enabled-aso",
            "avc-field-intra-bypass-10bit-bottom-first-i16-negative-filter1-scale8-control",
            "avc-field-intra8-8bit-top-first-i8-ac-filter0-scale8-aso",
            "avc-field-intra8-10bit-bottom-first-i8-ac-filter2-scale16-aso",
            "avc-field-intra-chroma-8bit-top-first-i4-ac-filter0-aso",
            "avc-field-intra-chroma-10bit-bottom-first-i16-negative-filter2-aso",
            "avc-field-intra-8bit-top-first-i4-ac-filter0-aso",
            "avc-field-intra-10bit-bottom-first-i16-negative-filter2-aso",
            "avc-field-intra-residual-8bit-top-first-intra-first-skip-i4-ac-filter0",
            "avc-field-intra-residual-10bit-bottom-first-intra-last-coded-i16-negative-filter2",
            "avc-field-mixed-intra4-8bit-top-first-intra-first-skip-filter0",
            "avc-field-mixed-intra4-10bit-bottom-first-intra-last-coded-filter2",
            "avc-field-mixed-pcm-8bit-top-first-pcm-first-skip-filter0",
            "avc-field-mixed-pcm-10bit-bottom-first-pcm-last-coded-filter2",
            "avc-field-weight-8bit-top-first-whole-skip-weighted-filter0",
            "avc-field-weight-10bit-bottom-first-residual-weighted-filter2-aso",
        ] {
            let oracle = std::fs::read(root.join(format!("{name}.yuv"))).unwrap();
            let unified_b =
                name.starts_with("avc-unified-b-") || name.starts_with("avc-unified-explicit-b-");
            let unified = name.starts_with("avc-unified-field-")
                || name.starts_with("avc-unified-cabac-")
                || name.starts_with("avc-unified-residual-")
                || name.starts_with("avc-unified-weight-");
            let former_refusal = name == "avc-field-frame-partial-refusal"
                || name == "avc-field-frame-mixed-refusal";
            let field_frame = name.starts_with("avc-field-frame-");
            let roundtrip = name.starts_with("avc-field-frame-roundtrip-");
            let field_frame_b = field_frame && !roundtrip && !name.contains("-p-");
            let field_frame_p = field_frame && !roundtrip && !field_frame_b;
            let paff_intra = name.starts_with("avc-paff-intra-")
                || name.starts_with("avc-paff-cabac-8bit-")
                || name.starts_with("avc-paff-cabac-10bit-");
            let implicit_poc = (name.starts_with("avc-paff-implicit-")
                || name.starts_with("avc-paff-cabac-implicit-")
                || name.starts_with("avc-frame-field-direct-"))
            .then(|| if name.contains("-poc6-") { 6i64 } else { 2i64 });
            let paff_inter =
                name.starts_with("avc-paff-inter-") || name.starts_with("avc-paff-cavlc-p-");
            let paff_b = name.starts_with("avc-paff-b-")
                || name.starts_with("avc-paff-cavlc-b-")
                || name.starts_with("avc-paff-fmo-")
                || name.starts_with("avc-paff-weight-")
                || name.starts_with("avc-paff-cabac-weight-")
                || implicit_poc.is_some();
            let frame_to_fields = name.starts_with("avc-frame-to-field-")
                || name.starts_with("avc-paff-frame-to-field-");
            let reset_gap = name.starts_with("avc-field-b-reset-gap-");
            let frame_gap_wrap = name.starts_with("avc-field-gap-wrap-");
            let frame_gap = name.starts_with("avc-field-gap-");
            let reordered_four = name.starts_with("avc-field-b-direct-")
                || name.starts_with("avc-field-b-mixed-")
                || name.starts_with("avc-field-b-residual-")
                || name.starts_with("avc-field-b-cabac-mixed-")
                || name.starts_with("avc-field-b-cabac-residual-")
                || name.starts_with("avc-field-b-transform8-")
                || name.starts_with("avc-field-b-bypass8-")
                || name.starts_with("avc-field-b-longterm-")
                || name.starts_with("avc-field-b-gap-")
                || name.starts_with("avc-field-b-cabac-sub-");
            let count = if unified_b {
                6
            } else if unified {
                5
            } else if former_refusal {
                3
            } else if roundtrip {
                4
            } else if field_frame_b {
                3
            } else if field_frame_p {
                2
            } else if paff_intra {
                1
            } else if paff_b {
                3
            } else if reset_gap {
                5
            } else if reordered_four {
                4
            } else if (name.starts_with("avc-field-cabac-")
                || name.starts_with("avc-field-fmo-")
                || name.starts_with("avc-field-intra-")
                || name.starts_with("avc-field-intra8-"))
                && !name.starts_with("avc-field-intra-residual-")
                && !name.starts_with("avc-field-cabac-p-")
            {
                1
            } else if frame_gap
                || name.starts_with("avc-field-b-")
                || name.contains("refs")
                || name.contains("opposite")
                || name.contains("multiref")
                || name.contains("weight")
            {
                3
            } else if name.contains("skip")
                || name.contains("motion")
                || name.contains("partition")
                || name.contains("residual")
                || name.contains("transform")
                || name.contains("bypass")
                || name.contains("filter")
                || name.contains("multislice")
                || name.contains("rows")
            {
                2
            } else {
                1
            };
            let frame_bytes = oracle.len() / count;
            let mut calls = 0usize;
            let mut visitor = |frame: &FrameMetadata, pixels: &[u8], start, duration| {
                assert_eq!(
                    (frame.sample, frame.pts, frame.duration),
                    (
                        if unified_b {
                            [0, 2, 6, 4, 7, 9][calls]
                        } else if unified {
                            [0, 2, 4, 5, 7][calls]
                        } else if former_refusal {
                            [0, 2, 4][calls]
                        } else if roundtrip {
                            [0, 2, 5, 3][calls]
                        } else if field_frame_b {
                            [0, 4, 2][calls]
                        } else if field_frame_p {
                            [0, 2][calls]
                        } else if paff_b {
                            [0, 2, 1][calls]
                        } else if frame_to_fields || paff_inter {
                            [0, 1][calls]
                        } else if reset_gap {
                            [0, 2, 4, 8, 6][calls]
                        } else if reordered_four {
                            [0, 2, 6, 4][calls]
                        } else if name.starts_with("avc-field-b-future-")
                            || name.starts_with("avc-field-b-implicit-")
                        {
                            [0, 4, 2][calls]
                        } else {
                            calls * 2
                        },
                        if unified_b {
                            [0, 4, 8, 12, 14, 16][calls]
                        } else if unified {
                            [0, 8, 12, 14, 16][calls]
                        } else if former_refusal {
                            [0, 8, 12][calls]
                        } else if roundtrip {
                            [0, 2, 4, 8][calls]
                        } else if field_frame_b {
                            [0, 4, 8][calls]
                        } else if field_frame_p {
                            [0, 2][calls]
                        } else if let Some(poc) = implicit_poc {
                            [0, poc, 8][calls]
                        } else if reordered_four {
                            [0, 4, 6, 8][calls]
                        } else if frame_gap {
                            if frame_gap_wrap {
                                [0, 2, 4][calls]
                            } else {
                                [0, 4, 6][calls]
                            }
                        } else {
                            calls as i64 * 2
                        },
                        if unified_b {
                            [4, 4, 4, 2, 2, 1][calls]
                        } else if unified {
                            [8, 4, 2, 2, 1][calls]
                        } else if former_refusal {
                            [8, 4, 1][calls]
                        } else if roundtrip {
                            [2, 2, 4, 2][calls]
                        } else if field_frame_b {
                            [4, 4, 2][calls]
                        } else if field_frame_p {
                            [2, 1][calls]
                        } else if let Some(poc) = implicit_poc {
                            [poc, 8 - poc, 1][calls]
                        } else if paff_intra || (paff_inter && calls == 1) || (paff_b && calls == 2)
                        {
                            1
                        } else if (reordered_four || (frame_gap && !frame_gap_wrap)) && calls == 0 {
                            4
                        } else {
                            2
                        }
                    )
                );
                assert_eq!(
                    (start, duration),
                    (
                        if unified_b {
                            [0, 4, 8, 12, 14, 16][calls] * 20_000_000
                        } else if unified {
                            [0, 8, 12, 14, 16][calls] * 20_000_000
                        } else if former_refusal {
                            [0, 8, 12][calls] * 20_000_000
                        } else if roundtrip {
                            [0, 2, 4, 8][calls] * 20_000_000
                        } else if field_frame_b {
                            [0, 4, 8][calls] * 20_000_000
                        } else if field_frame_p {
                            [0, 2][calls] * 20_000_000
                        } else if let Some(poc) = implicit_poc {
                            [0, poc as u64, 8][calls] * 20_000_000
                        } else if reordered_four {
                            [0, 4, 6, 8][calls] * 20_000_000
                        } else if frame_gap {
                            (if frame_gap_wrap {
                                [0, 2, 4][calls]
                            } else {
                                [0, 4, 6][calls]
                            }) * 20_000_000
                        } else {
                            calls as u64 * 40_000_000
                        },
                        if unified_b {
                            [4, 4, 4, 2, 2, 1][calls] * 20_000_000
                        } else if unified {
                            [8, 4, 2, 2, 1][calls] * 20_000_000
                        } else if former_refusal {
                            [8, 4, 1][calls] * 20_000_000
                        } else if roundtrip {
                            [2, 2, 4, 2][calls] * 20_000_000
                        } else if field_frame_b {
                            [4, 4, 2][calls] * 20_000_000
                        } else if field_frame_p {
                            [2, 1][calls] * 20_000_000
                        } else if let Some(poc) = implicit_poc {
                            [poc as u64, 8 - poc as u64, 1][calls] * 20_000_000
                        } else if paff_intra || (paff_inter && calls == 1) || (paff_b && calls == 2)
                        {
                            20_000_000
                        } else if (reordered_four || (frame_gap && !frame_gap_wrap)) && calls == 0 {
                            80_000_000
                        } else {
                            40_000_000
                        }
                    )
                );
                assert_eq!(
                    pixels,
                    &oracle[calls * frame_bytes..(calls + 1) * frame_bytes]
                );
                calls += 1;
                Ok(())
            };
            let stats = decode_presented(
                &root.join(format!("{name}.mp4")),
                &DecodeTransform::default(),
                Some(&mut visitor),
                None,
            )
            .unwrap()
            .unwrap();
            assert_eq!(stats.video_frames, count as u64);
            assert_eq!(calls, count);
        }
        assert!(
            try_decode(
                &root.join("avc-field-pcm-unpaired.mp4"),
                &DecodeTransform::default()
            )
            .unwrap_err()
            .contains("unpaired AVC field at end of MP4")
        );
    }
    #[test]
    fn duplicate_pts_replace_metadata_and_keep_terminal_nominal_span() {
        let mut frames = vec![frame(2, 1, 0), frame(0, 0, 1), frame(2, 2, 2)];
        normalize_presentations(&mut frames).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].pts, frames[0].duration), (0, 2));
        assert_eq!(
            (frames[1].pts, frames[1].duration, frames[1].size),
            (2, 3, [3, 1])
        );
        let mut empty = vec![frame(0, 0, 0)];
        normalize_presentations(&mut empty).unwrap();
        assert!(empty.is_empty());
        assert!(normalize_presentations(&mut vec![frame(0, -1, 0)]).is_err());
        assert!(normalize_presentations(&mut vec![frame(i64::MAX, 1, 0)]).is_err());
    }
}

fn check_options(options: Option<&fvid_control::CopyOptions>, sample: usize) -> Result<()> {
    if options
        .and_then(|o| o.cancel.as_ref())
        .is_some_and(fvid_control::CancelFlag::is_cancelled)
    {
        return Err("media operation cancelled".into());
    }
    if let Some(options) = options {
        crate::owned_budget::check_rss_budget(options)?;
    }
    if options
        .and_then(|o| o.max_packets)
        .is_some_and(|n| sample as u64 >= n)
    {
        return Err("MP4 input packet count exceeds limit".into());
    }
    Ok(())
}
fn rotate_packed(
    size: &mut [u32; 2],
    sub: &mut [bool; 2],
    depth: u8,
    mono: bool,
    rgb: bool,
    rotation: u16,
    pixels: Option<&mut Vec<u8>>,
    live_bytes: usize,
    max_controlled_bytes: Option<usize>,
) -> Result<()> {
    if rotation == 0 {
        return Ok(());
    }
    let quarter = matches!(rotation, 90 | 270);
    if quarter {
        *size = [size[1], size[0]];
    }
    let subsampling = if rgb {
        None
    } else if mono {
        Some([1, 1])
    } else {
        Some(sub.map(|v| if v { 2 } else { 1 }))
    };
    if let Some([sx, sy]) = subsampling {
        let out_sub = if quarter { [sy, sx] } else { [sx, sy] };
        let named = matches!(out_sub, [1, 1] | [2, 1] | [2, 2]);
        let [ox, oy] = if named { out_sub } else { [1, 1] };
        if !mono {
            *sub = [ox == 2, oy == 2];
        }
    }
    if let Some(pixels) = pixels {
        let [w, h] = if quarter {
            [size[1] as usize, size[0] as usize]
        } else {
            [size[0] as usize, size[1] as usize]
        };
        let frame = crate::owned_frame::GeometryFrame {
            width: w,
            height: h,
            subsampling,
            data: std::mem::take(pixels),
        };
        let (mut rotated, _) =
            crate::owned_display_geometry::apply(&frame, None, depth, [0; 4], rotation)?;
        if max_controlled_bytes.is_some_and(|limit| {
            limit > 0
                && live_bytes
                    .saturating_add(frame.data.len())
                    .saturating_add(rotated.data.len())
                    > limit
        }) {
            return Err("MP4 video frame exceeds controlled memory budget".into());
        }
        if let Some([sx, sy]) = rotated.subsampling {
            if !mono {
                if !matches!([sx, sy], [1, 1] | [2, 1] | [2, 2]) {
                    let bytes = if depth == 8 { 1 } else { 2 };
                    let (rw, rh) = (rotated.width, rotated.height);
                    let count = rw.checked_mul(rh).ok_or("stored display size overflow")?;
                    let (pw, ph) = (rw.div_ceil(sx), rh.div_ceil(sy));
                    let c_len = pw * ph * bytes;
                    let promoted_len = count * 3 * bytes;
                    if max_controlled_bytes.is_some_and(|limit| {
                        limit > 0
                            && live_bytes
                                .saturating_add(rotated.data.len())
                                .saturating_add(promoted_len)
                                > limit
                    }) {
                        return Err("MP4 video frame exceeds controlled memory budget".into());
                    }
                    let mut promoted = crate::owned_frame::buffer(promoted_len)?;
                    promoted[..count * bytes].copy_from_slice(&rotated.data[..count * bytes]);
                    for comp in 0..2 {
                        let src = &rotated.data[count * bytes + comp * c_len..count * bytes + (comp + 1) * c_len];
                        let dst = &mut promoted[(comp + 1) * count * bytes..(comp + 2) * count * bytes];
                        for y in 0..rh {
                            for x in 0..rw {
                                let from = ((y / sy) * pw + x / sx) * bytes;
                                let to = (y * rw + x) * bytes;
                                dst[to..to + bytes].copy_from_slice(&src[from..from + bytes]);
                            }
                        }
                    }
                    rotated.data = promoted;
                }
            }
        }
        *pixels = rotated.data;
    }
    Ok(())
}
fn emit(
    frame: &FrameMetadata,
    start: i128,
    end: i128,
    scale: u64,
    spool: &mut Option<crate::owned_reverse::Reverse>,
    pixels: &mut Vec<u8>,
    visit: &mut Option<&mut Visitor<'_>>,
    stats: &mut DecodeStats,
) -> Result<()> {
    frame.account(stats)?;
    if let (Some(spool), Some(callback)) = (spool.as_mut(), visit.as_deref_mut()) {
        if scale == 0 || start < 0 || end <= start {
            return Err("invalid MP4 presentation interval".into());
        }
        let ns = |ticks: i128| {
            u64::try_from(ticks * 1_000_000_000 / i128::from(scale))
                .map_err(|_| "MP4 timestamp exceeds nanosecond range".to_string())
        };
        let start = ns(start)?;
        let end = ns(end)?;
        if end <= start {
            return Err("MP4 interval is below nanosecond precision".into());
        }
        spool.read_at(frame.slot, pixels)?;
        callback(frame, pixels, start, end - start)?;
    }
    Ok(())
}
pub(crate) fn pack_avc_format(
    p: &fvid_codecs::codec::avc_picture::IntraPicture,
    rgb: bool,
) -> Result<Vec<u8>> {
    let format = p.chroma_format().map_err(|e| e.to_string())?;
    let mono = format == 0;
    let sub = match format {
        0 | 1 => [true, true],
        2 => [true, false],
        3 => [false, false],
        _ => return Err("invalid AVC chroma format".into()),
    };
    let planar = pack_cropped(
        [p.coded_width, p.coded_height],
        p.crop,
        p.component_depths(),
        sub,
        mono,
        [&p.y, &p.cb, &p.cr],
    )?;
    if !rgb {
        return Ok(planar);
    }
    if mono || sub != [false, false] {
        return Err("AVC identity RGB requires 4:4:4".into());
    }
    let bytes = if p.bit_depth.max(p.chroma_bit_depth) == 8 { 1 } else { 2 };
    let plane_length = planar.len() / 3;
    let mut output = crate::owned_frame::buffer(planar.len())?;
    for (index, pixel) in output.chunks_exact_mut(3 * bytes).enumerate() {
        for (channel, plane) in [2, 0, 1].into_iter().enumerate() {
            let offset = plane * plane_length + index * bytes;
            pixel[channel * bytes..(channel + 1) * bytes]
                .copy_from_slice(&planar[offset..offset + bytes]);
        }
    }
    Ok(output)
}
pub(crate) fn pack_hevc(
    p: &fvid_codecs::codec::hevc_picture::Picture,
    sub: [bool; 2],
    mono: bool,
    rgb: bool,
) -> Result<Vec<u8>> {
    let planar = pack_cropped(
        p.dimensions.map(|v| v as usize),
        p.crop.map(|v| v as usize),
        [p.depth[0], p.depth[1], p.depth[1]],
        sub,
        mono,
        p.planes.each_ref().map(|plane| plane.samples()),
    )?;
    if !rgb { return Ok(planar); }
    if mono || sub != [false, false] { return Err("invalid HEVC RGB planes".into()); }
    let bytes = if p.depth[0].max(p.depth[1]) == 8 { 1 } else { 2 };
    let plane_length = planar.len() / 3;
    let mut output = crate::owned_frame::buffer(planar.len())?;
    for (index, pixel) in output.chunks_exact_mut(3 * bytes).enumerate() {
        for (channel, plane) in [2, 0, 1].into_iter().enumerate() {
            let offset = plane * plane_length + index * bytes;
            pixel[channel * bytes..(channel + 1) * bytes].copy_from_slice(&planar[offset..offset + bytes]);
        }
    }
    Ok(output)
}
fn pack_cropped(
    coded: [usize; 2],
    crop: [usize; 4],
    depths: [u8; 3],
    sub: [bool; 2],
    mono: bool,
    planes: [&[u16]; 3],
) -> Result<Vec<u8>> {
    if depths.iter().any(|&d| !(8..=16).contains(&d)) {
        return Err("invalid component depth".into());
    }
    let depth = if mono {
        depths[0]
    } else {
        *depths.iter().max().unwrap()
    };
    let width = coded[0]
        .checked_sub(crop[0])
        .and_then(|n| n.checked_sub(crop[1]))
        .ok_or("video crop exceeds width")?;
    let height = coded[1]
        .checked_sub(crop[2])
        .and_then(|n| n.checked_sub(crop[3]))
        .ok_or("video crop exceeds height")?;
    let sub = if mono {
        [1, 1]
    } else {
        sub.map(|v| if v { 2 } else { 1 })
    };
    let chroma = width
        .div_ceil(sub[0])
        .checked_mul(height.div_ceil(sub[1]))
        .ok_or("chroma size overflow")?;
    let count = width
        .checked_mul(height)
        .and_then(|n| chroma.checked_mul(2).and_then(|c| n.checked_add(c)))
        .ok_or("video size overflow")?;
    let bytes = if depth == 8 { 1 } else { 2 };
    let mut output =
        crate::owned_frame::buffer(count.checked_mul(bytes).ok_or("video size overflow")?)?;
    let mut cursor = 0;
    for (component, plane) in planes.iter().enumerate() {
        let (sx, sy) = if component == 0 {
            (1, 1)
        } else {
            (sub[0], sub[1])
        };
        let stride = coded[0].div_ceil(sx);
        for row in 0..height.div_ceil(sy) {
            for column in 0..width.div_ceil(sx) {
                let sample = if mono && component > 0 {
                    1u16 << (depth - 1)
                } else {
                    let index = (crop[2] / sy + row)
                        .checked_mul(stride)
                        .and_then(|v| v.checked_add(crop[0] / sx + column))
                        .ok_or("video sample offset overflow")?;
                    let sample = *plane.get(index).ok_or("decoded crop exceeds plane")?;
                    if u32::from(sample) >= (1u32 << depths[component]) {
                        return Err("component sample exceeds depth".into());
                    }
                    sample << (depth - depths[component])
                };
                if depth == 8 {
                    output[cursor] = u8::try_from(sample).map_err(|_| "8-bit sample overflow")?;
                    cursor += 1;
                } else {
                    output[cursor..cursor + 2].copy_from_slice(&sample.to_le_bytes());
                    cursor += 2;
                }
            }
        }
    }
    Ok(output)
}
