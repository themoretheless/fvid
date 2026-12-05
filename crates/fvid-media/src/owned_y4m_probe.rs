//! Container-only Y4M inspection, sharing the frontend parser implementation.
use fvid_media_info::{MediaInfo, StreamInfo};
use std::{
    fs::File,
    io::{BufReader, Seek, SeekFrom},
    path::Path,
};
type Result<T> = std::result::Result<T, String>;
/// Select supported Y4M for owned inspection. Unknown signatures and
/// unsupported layouts return None; malformed recognized input returns an error.
pub fn try_y4m(source: &Path) -> Result<Option<MediaInfo>> {
    try_y4m_with_options(source, &Default::default())
}

pub fn try_y4m_with_options(
    source: &Path,
    options: &fvid_control::CopyOptions,
) -> Result<Option<MediaInfo>> {
    if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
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
    let file = File::open(source).map_err(|e| e.to_string())?;
    try_y4m_from_file_with_options(source, file, options)
}

pub fn try_y4m_from_file_with_options(
    source: &Path,
    file: File,
    options: &fvid_control::CopyOptions,
) -> Result<Option<MediaInfo>> {
    if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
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
    use std::io::BufRead;
    let mut input = BufReader::new(file);
    let prefix = input.fill_buf().map_err(|e| e.to_string())?;
    if prefix.is_empty() || !prefix.starts_with(&b"YUV4MPEG2"[..prefix.len().min(9)]) {
        return Ok(None);
    }
    let mut header = Vec::new();
    if !crate::owned_y4m::line(&mut input, &mut header).map_err(|e| e.to_string())?
        || !header.starts_with(b"YUV4MPEG2")
    {
        return Ok(None);
    }
    let text = std::str::from_utf8(&header).map_err(|_| "Y4M header is not UTF-8")?;
    for token in text.split_whitespace().skip(1) {
        if token.starts_with('C')
            && !matches!(
                token,
                "C420"
                    | "C420jpeg"
                    | "C420mpeg2"
                    | "C420paldv"
                    | "C422"
                    | "C444"
                    | "C440"
                    | "C411"
                    | "C410"
            )
            && !token
                .strip_prefix('C')
                .and_then(|v| v.split_once('p'))
                .is_some_and(|(layout, depth)| {
                    matches!(layout, "420" | "422" | "444" | "440" | "411" | "410")
                        && matches!(depth, "9" | "10" | "12" | "14" | "16")
                })
        {
            return Ok(None);
        }
        if token.starts_with('I') && !matches!(token, "Ip" | "I?") {
            return Ok(None);
        }
        if let Some(value) = token.strip_prefix("XCOLORRANGE=")
            && !matches!(value, "FULL" | "LIMITED")
        {
            return Err("invalid Y4M colour range".into());
        }
    }
    probe_y4m_after_header(source, input, header, options).map(Some)
}

pub fn probe_y4m(source: &Path) -> Result<MediaInfo> {
    probe_y4m_with_options(source, &Default::default())
}

pub fn probe_y4m_with_options(
    source: &Path,
    options: &fvid_control::CopyOptions,
) -> Result<MediaInfo> {
    if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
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
    let file = File::open(source).map_err(|e| e.to_string())?;
    probe_y4m_from_file_with_options(source, file, options)
}

pub(crate) fn probe_y4m_from_file_with_options(
    source: &Path,
    file: File,
    options: &fvid_control::CopyOptions,
) -> Result<MediaInfo> {
    if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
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
    let mut input = BufReader::new(file);
    let mut line = Vec::new();
    if !crate::owned_y4m::line(&mut input, &mut line).map_err(|e| e.to_string())? {
        return Err("empty Y4M input".into());
    }
    probe_y4m_after_header(source, input, line, options)
}

fn probe_y4m_after_header(
    source: &Path,
    mut input: BufReader<File>,
    mut line: Vec<u8>,
    options: &fvid_control::CopyOptions,
) -> Result<MediaInfo> {
    let length = input.get_ref().metadata().map_err(|e| e.to_string())?.len();
    let header = crate::owned_y4m::Header::parse(&line).map_err(|e| e.to_string())?;
    header.pixel_aspect().map_err(|e| e.to_string())?;
    header.full_range().map_err(|e| e.to_string())?;
    let frame_len = header.frame_len().map_err(|e| e.to_string())?;
    if frame_len > options.max_packet_bytes {
        return Err("Y4M frame byte length exceeds packet byte limit".into());
    }
    if options
        .max_controlled_bytes
        .is_some_and(|limit| frame_len > limit)
    {
        return Err("Y4M frame byte length exceeds controlled memory budget".into());
    }
    let frame_bytes = frame_len as u64;
    let rate = Some(header.frame_rate()?);
    let mut frames = 0i64;
    let mut frame_end = input.stream_position().map_err(|e| e.to_string())?;
    while crate::owned_y4m::line(&mut input, &mut line).map_err(|e| e.to_string())? {
        if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err("media operation cancelled".into());
        }
        crate::owned_budget::check_rss_budget(options)?;
        if line != b"FRAME\n" && !line.starts_with(b"FRAME ") {
            return Err("expected Y4M FRAME marker".into());
        }
        frame_end = frame_end
            .checked_add(line.len() as u64)
            .and_then(|position| position.checked_add(frame_bytes))
            .ok_or("Y4M offset overflow")?;
        if frame_end > length {
            return Err("truncated Y4M frame payload".into());
        }
        // A relative seek can skip payload already in the buffer without
        // discarding the next frame header or seeking the underlying file.
        match i64::try_from(frame_bytes) {
            Ok(distance) => input.seek_relative(distance),
            Err(_) => input.seek(SeekFrom::Start(frame_end)).map(|_| ()),
        }
        .map_err(|e| e.to_string())?;
        frames = frames.checked_add(1).ok_or("Y4M frame count overflow")?;
        if options
            .max_packets
            .is_some_and(|max| (frames as u64) > max)
        {
            return Err("Y4M input packet count exceeds limit".into());
        }
    }
    let duration_us = rate
        .map(|[n, d]| {
            i64::try_from(
                (i128::from(frames) * i128::from(d) * 1_000_000 + i128::from(n) / 2)
                    / i128::from(n),
            )
            .map_err(|_| "Y4M duration overflow".to_string())
        })
        .transpose()?;
    Ok(MediaInfo {
        path: source.to_path_buf(),
        format: "yuv4mpegpipe".into(),
        start_us: Some(0),
        duration_us,
        bit_rate: None,
        metadata: Default::default(),
        chapters: vec![],
        streams: vec![StreamInfo {
            index: 0,
            media_type: "video".into(),
            codec: "rawvideo".into(),
            time_base: rate.map_or([0, 1], |[n, d]| [d, n]),
            start: Some(0),
            duration: rate.map(|_| frames),
            bit_rate: None,
            average_frame_rate: rate.unwrap_or([0, 1]),
            profile: None,
            level: None,
            disposition: 0,
            metadata: Default::default(),
            width: i32::try_from(header.width).map_err(|_| "Y4M width exceeds API range")?,
            height: i32::try_from(header.height).map_err(|_| "Y4M height exceeds API range")?,
            pixel_format: -1,
            sample_rate: 0,
            channels: 0,
            video_delay: 0,
            extradata_bytes: 0,
        }],
    })
}
