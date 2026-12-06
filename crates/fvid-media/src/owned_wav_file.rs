//! Owned PCM WAV writers, independent of libav.
type Result<T> = std::result::Result<T, String>;
use std::cell::Cell;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};

thread_local! {
    static IN_MEMORY_CAPTURE: Cell<Option<(PathBuf, Vec<u8>)>> = const { Cell::new(None) };
}

struct InMemoryCaptureGuard {
    previous: Option<(PathBuf, Vec<u8>)>,
}

impl Drop for InMemoryCaptureGuard {
    fn drop(&mut self) {
        IN_MEMORY_CAPTURE.with(|slot| slot.set(self.previous.take()));
    }
}

/// Execute `f` with a virtual `.wav` destination path whose RIFF WAVE payload is captured
/// directly in RAM instead of writing and unlinking a temporary file on disk.
pub(crate) fn capture_in_memory_wave<T, F: FnOnce(&Path) -> Result<T>>(
    f: F,
) -> Result<(T, Vec<u8>)> {
    static NEXT_MEM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sentinel = PathBuf::from(format!(
        "/__fvid_in_memory_wave__/{}-{}.wav",
        std::process::id(),
        NEXT_MEM.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let previous = IN_MEMORY_CAPTURE.with(|slot| slot.replace(Some((sentinel.clone(), Vec::new()))));
    let _guard = InMemoryCaptureGuard { previous };
    let out = f(&sentinel)?;
    let (_, bytes) = IN_MEMORY_CAPTURE
        .with(|slot| slot.take())
        .ok_or("in-memory WAVE capture lost")?;
    Ok((out, bytes))
}

/// True while this thread exports into an in-memory WAVE capture rather than a
/// file. The capture sink holds the whole stream, so admission has to charge
/// the output length for it.
pub(crate) fn capture_active() -> bool {
    IN_MEMORY_CAPTURE.with(|slot| {
        let held = slot.take();
        let active = held.is_some();
        slot.set(held);
        active
    })
}

/// Reserved output that is removed unless the write publishes it.
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Layout choice is independent of the sample count, so a stream can write a
/// placeholder header and rewrite it once the payload length is known.
fn wave_layout<const WIDTH: usize>(channels: i32, mask: u32) -> bool {
    mask != 0 || (WIDTH == 8 && channels > 2)
}

fn wave_header<const WIDTH: usize>(
    sample_rate: i32,
    channels: i32,
    count: usize,
    integer: bool,
    mask: u32,
    padding: u64,
    info_len: usize,
) -> Result<(Vec<u8>, u64)> {
    let data_bytes = (count as u64)
        .checked_mul(WIDTH as u64)
        .ok_or("wav data size overflow")?;
    let extensible = wave_layout::<WIDTH>(channels, mask);
    let header_bytes = if extensible { 80u64 } else { 44 };
    let riff_size = data_bytes
        .checked_add(header_bytes - 8 + padding)
        .and_then(|n| n.checked_add(info_len as u64))
        .ok_or("wav riff size overflow")?;
    if riff_size > u32::MAX as u64 || data_bytes > u32::MAX as u64 {
        return Err("wav payload exceeds 4 GiB".into());
    }
    let mut header = if extensible {
        crate::owned_wav::pcm_wav_header(
            sample_rate as u32,
            channels as u16,
            count as u64 / channels as u64,
            mask,
            (WIDTH * 8) as u16,
            integer,
        )?
    } else {
        let block_align = (channels as u16)
            .checked_mul(WIDTH as u16)
            .ok_or("wav block align overflow")?;
        let byte_rate = (sample_rate as u32)
            .checked_mul(u32::from(block_align))
            .ok_or("wav byte rate overflow")?;
        let mut header = [0u8; 44];
        header[0..4].copy_from_slice(b"RIFF");
        header[8..12].copy_from_slice(b"WAVE");
        header[12..16].copy_from_slice(b"fmt ");
        header[16..20].copy_from_slice(&16u32.to_le_bytes());
        header[20..22].copy_from_slice(&(if integer { 1u16 } else { 3 }).to_le_bytes());
        header[22..24].copy_from_slice(&(channels as u16).to_le_bytes());
        header[24..28].copy_from_slice(&(sample_rate as u32).to_le_bytes());
        header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
        header[32..34].copy_from_slice(&block_align.to_le_bytes());
        header[34..36].copy_from_slice(&((WIDTH * 8) as u16).to_le_bytes());
        header[36..40].copy_from_slice(b"data");
        header[40..44].copy_from_slice(&(data_bytes as u32).to_le_bytes());
        header.to_vec()
    };
    header[4..8].copy_from_slice(&(riff_size as u32).to_le_bytes());
    Ok((header, riff_size))
}

/// Streaming counterpart of [`write_pcm_wave`]: payload bytes reach the file as
/// the DSP produces them, so an export never holds the decoded stream in
/// memory. The header is rewritten once the frame count is known, which keeps
/// the published bytes identical to the buffered writers.
pub(crate) struct WaveStreamWriter<const WIDTH: usize, F: FnMut() -> Result<()>> {
    destination: PathBuf,
    sample_rate: i32,
    channels: i32,
    integer: bool,
    mask: u32,
    samples: usize,
    carry: [u8; 8],
    carried: usize,
    file: Option<(Temporary, std::io::BufWriter<std::fs::File>)>,
    memory: Option<Vec<u8>>,
    check: F,
}

impl<const WIDTH: usize, F: FnMut() -> Result<()>> WaveStreamWriter<WIDTH, F> {
    fn store(&mut self, bytes: &[u8]) -> Result<()> {
        if let Some(memory) = self.memory.as_mut() {
            memory.extend_from_slice(bytes);
        } else if let Some((_, file)) = self.file.as_mut() {
            file.write_all(bytes).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    fn pump(&mut self, mut bytes: &[u8]) -> Result<()> {
        if self.carried > 0 {
            let take = (WIDTH - self.carried).min(bytes.len());
            self.carry[self.carried..self.carried + take].copy_from_slice(&bytes[..take]);
            self.carried += take;
            bytes = &bytes[take..];
            if self.carried < WIDTH {
                // The sample is still incomplete; keep the carry for the next
                // write instead of dropping these bytes.
                return Ok(());
            }
            let sample = self.carry;
            self.samples += 1;
            self.poll()?;
            self.store(&sample[..WIDTH])?;
            self.carried = 0;
        }
        let whole = bytes.len() / WIDTH * WIDTH;
        for sample in bytes[..whole].chunks_exact(WIDTH) {
            self.samples += 1;
            self.poll()?;
            self.store(sample)?;
        }
        let tail = bytes.len() - whole;
        self.carry[..tail].copy_from_slice(&bytes[whole..]);
        self.carried = tail;
        Ok(())
    }
    fn poll(&mut self) -> Result<()> {
        if self.samples % 16384 == 0 {
            // `finish` can only publish a RIFF payload that fits 32 bits, so a
            // stream past that limit has to stop here rather than spill the
            // whole export into the temporary file first.
            if self.samples as u64 * WIDTH as u64 > u32::MAX as u64 {
                return Err("wav payload exceeds 4 GiB".into());
            }
            (self.check)()?;
        }
        Ok(())
    }
    pub(crate) fn finish(mut self, info_chunks: &[u8]) -> Result<u64> {
        if self.carried != 0 {
            return Err("incomplete PCM sample".into());
        }
        if self.samples % self.channels as usize != 0 {
            return Err("incomplete WAV channel frame".into());
        }
        let padding = (self.samples as u64 * WIDTH as u64) % 2;
        let (header, _) = wave_header::<WIDTH>(
            self.sample_rate,
            self.channels,
            self.samples,
            self.integer,
            self.mask,
            padding,
            info_chunks.len(),
        )?;
        (self.check)()?;
        let frames = self.samples as u64 / self.channels as u64;
        if self.memory.is_some() {
            let mut memory = self.memory.take().unwrap();
            memory[..header.len()].copy_from_slice(&header);
            if padding != 0 {
                memory.push(0);
            }
            memory.extend_from_slice(info_chunks);
            (self.check)()?;
            IN_MEMORY_CAPTURE.with(|slot| {
                if let Some((sentinel, _)) = slot.take() {
                    slot.set(Some((sentinel, memory)));
                }
            });
            return Ok(frames);
        }
        let (temporary, mut output) = self.file.take().unwrap();
        if padding != 0 {
            output.write_all(&[0]).map_err(|e| e.to_string())?;
        }
        output.write_all(info_chunks).map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        let mut file = output
            .into_inner()
            .map_err(|e| e.error().to_string())?;
        file.rewind().map_err(|e| e.to_string())?;
        file.write_all(&header).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        (self.check)()?;
        crate::owned_publish::publish_file(&temporary.0, &self.destination)
            .map_err(|e| format!("publish WAV: {e}"))?;
        Ok(frames)
    }
}

impl<const WIDTH: usize, F: FnMut() -> Result<()>> Write for WaveStreamWriter<WIDTH, F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let len = bytes.len();
        self.pump(bytes).map_err(std::io::Error::other)?;
        Ok(len)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some((_, file)) => file.flush(),
            None => Ok(()),
        }
    }
}

/// Begin a streaming WAVE export, or capture it in RAM when `destination` is the
/// active [`capture_in_memory_wave`] sentinel.
pub(crate) fn create_wave_stream_writer<const WIDTH: usize, F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    integer: bool,
    mask: u32,
    check: F,
) -> Result<WaveStreamWriter<WIDTH, F>> {
    let mut writer = WaveStreamWriter {
        destination: destination.to_path_buf(),
        sample_rate,
        channels,
        integer,
        mask,
        samples: 0,
        carry: [0u8; 8],
        carried: 0,
        file: None,
        memory: None,
        check,
    };
    (writer.check)()?;
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    if sample_rate <= 0 || !(1..=255).contains(&channels) {
        return Err("invalid wav rate/channel count".into());
    }
    if mask != 0 && mask.count_ones() > channels as u32 {
        return Err("invalid WAV channel mask".into());
    }
    let header = wave_header::<WIDTH>(sample_rate, channels, 0, integer, mask, 0, 0)?.0;
    let is_in_memory = IN_MEMORY_CAPTURE.with(|slot| {
        let current = slot.take();
        let matched = current
            .as_ref()
            .is_some_and(|(sentinel, _)| sentinel.as_path() == destination);
        slot.set(current);
        matched
    });
    if is_in_memory {
        let mut memory = Vec::new();
        memory.extend_from_slice(&header);
        writer.memory = Some(memory);
        return Ok(writer);
    }
    let directory = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut reserved = None;
    for _ in 0..100 {
        let attempt = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = directory.join(format!(".fvid-wav-{}-{attempt}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                reserved = Some((Temporary(path), file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let (temporary, mut file) = reserved.ok_or("cannot reserve temporary output")?;
    file.write_all(&header).map_err(|e| e.to_string())?;
    writer.file = Some((temporary, std::io::BufWriter::new(file)));
    Ok(writer)
}


/// Write IEEE float little-endian WAV without lavf mux overhead.
pub fn write_wav_f32le(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f32],
) -> Result<()> {
    write_wav_f32le_checked(destination, sample_rate, channels, samples, || Ok(()))
}

pub(crate) fn write_wav_f32le_checked<F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f32],
    check: F,
) -> Result<()> {
    write_pcm_wave::<4, _>(
        destination,
        sample_rate,
        channels,
        samples.len(),
        false,
        samples.iter().map(|sample| sample.to_le_bytes()),
        0,
        &[],
        check,
    )
}
/// Write IEEE float64 WAV, retaining all sample bits.
pub fn write_wav_f64le(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f64],
) -> Result<()> {
    write_wav_f64le_checked(destination, sample_rate, channels, samples, || Ok(()))
}
pub(crate) fn write_wav_f64le_checked<F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f64],
    check: F,
) -> Result<()> {
    write_pcm_wave::<8, _>(
        destination,
        sample_rate,
        channels,
        samples.len(),
        false,
        samples.iter().map(|sample| sample.to_le_bytes()),
        0,
        &[],
        check,
    )
}
pub(crate) fn write_wav_f32le_with_side_data_checked<F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f32],
    mask: u32,
    info_chunks: &[u8],
    check: F,
) -> Result<()> {
    write_pcm_wave::<4, _>(
        destination,
        sample_rate,
        channels,
        samples.len(),
        false,
        samples.iter().map(|s| s.to_le_bytes()),
        mask,
        info_chunks,
        check,
    )
}
/// Test-only fixture writer: production exports stream through
/// `create_wave_stream_writer`, so nothing in the library builds a whole f64
/// stream in memory any more.
#[cfg(test)]
pub(crate) fn write_wav_f64le_with_side_data_checked<F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    samples: &[f64],
    mask: u32,
    info_chunks: &[u8],
    check: F,
) -> Result<()> {
    write_pcm_wave::<8, _>(
        destination,
        sample_rate,
        channels,
        samples.len(),
        false,
        samples.iter().map(|s| s.to_le_bytes()),
        mask,
        info_chunks,
        check,
    )
}

/// Write packed little-endian integer PCM without changing sample bits.
/// Eight-bit samples are unsigned; 16/24/32-bit samples are signed.
pub fn write_wav_integer_le(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    bits: u16,
    samples: &[u8],
    mask: u32,
) -> Result<()> {
    write_wav_integer_le_checked(
        destination,
        sample_rate,
        channels,
        bits,
        samples,
        mask,
        &[],
        || Ok(()),
    )
}
pub(crate) fn write_wav_integer_le_checked<F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    bits: u16,
    samples: &[u8],
    mask: u32,
    info_chunks: &[u8],
    check: F,
) -> Result<()> {
    macro_rules! write {
        ($width:literal) => {{
            #[allow(clippy::modulo_one)]
            if samples.len() % $width != 0 {
                return Err("incomplete PCM sample".into());
            }
            write_pcm_wave::<$width, _>(
                destination,
                sample_rate,
                channels,
                samples.len() / $width,
                true,
                samples.chunks_exact($width).map(|s| s.try_into().unwrap()),
                mask,
                info_chunks,
                check,
            )
        }};
    }
    match bits {
        8 => write!(1),
        16 => write!(2),
        24 => write!(3),
        32 => write!(4),
        _ => Err("unsupported integer WAVE precision".into()),
    }
}

fn write_pcm_wave<const WIDTH: usize, F: FnMut() -> Result<()>>(
    destination: &Path,
    sample_rate: i32,
    channels: i32,
    count: usize,
    integer: bool,
    samples: impl Iterator<Item = [u8; WIDTH]>,
    mask: u32,
    info_chunks: &[u8],
    mut check: F,
) -> Result<()> {
    check()?;
    if destination.symlink_metadata().is_ok() {
        return Err("output already exists".into());
    }
    if sample_rate <= 0 || !(1..=255).contains(&channels) {
        return Err("invalid wav rate/channel count".into());
    }
    if count % channels as usize != 0 {
        return Err("incomplete WAV channel frame".into());
    }
    let data_bytes = (count as u64)
        .checked_mul(WIDTH as u64)
        .ok_or("wav data size overflow")?;
    if mask != 0 && mask.count_ones() > channels as u32 {
        return Err("invalid WAV channel mask".into());
    }
    let extensible = mask != 0 || (WIDTH == 8 && channels > 2);
    let padding = data_bytes % 2;
    let header_bytes = if extensible { 80u64 } else { 44 };
    let riff_size = data_bytes
        .checked_add(header_bytes - 8 + padding)
        .and_then(|n| n.checked_add(info_chunks.len() as u64))
        .ok_or("wav riff size overflow")?;
    if riff_size > u32::MAX as u64 || data_bytes > u32::MAX as u64 {
        return Err("wav payload exceeds 4 GiB".into());
    }
    let build_header = || -> Result<Vec<u8>> {
        wave_header::<WIDTH>(
            sample_rate,
            channels,
            count,
            integer,
            mask,
            padding,
            info_chunks.len(),
        )
        .map(|(header, _)| header)
    };
    let is_in_memory = IN_MEMORY_CAPTURE.with(|slot| {
        let current = slot.take();
        let matched = current
            .as_ref()
            .is_some_and(|(sentinel, _)| sentinel.as_path() == destination);
        slot.set(current);
        matched
    });
    if is_in_memory {
        let header = build_header()?;
        let total_len = usize::try_from(riff_size.saturating_add(8))
            .map_err(|_| "wav payload exceeds address space")?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(total_len)
            .map_err(|_| "WAVE output allocation failed")?;
        buf.extend_from_slice(&header);
        for (index, sample) in samples.enumerate() {
            if index % 16384 == 0 {
                check()?;
            }
            buf.extend_from_slice(&sample);
        }
        check()?;
        if padding != 0 {
            buf.push(0);
        }
        buf.extend_from_slice(info_chunks);
        check()?;
        IN_MEMORY_CAPTURE.with(|slot| {
            if let Some((sentinel, _)) = slot.take() {
                slot.set(Some((sentinel, buf)));
            }
        });
        return Ok(());
    }
    let directory = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = None;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..100 {
        let attempt = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = directory.join(format!(".fvid-wav-{}-{attempt}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                temporary = Some((Temporary(path), file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let (temporary, mut file) = temporary.ok_or("cannot reserve temporary output")?;
    let header = build_header()?;
    file.write_all(&header).map_err(|e| e.to_string())?;
    let mut output = std::io::BufWriter::new(file);
    let mut chunk = [0u8; 4096];
    let mut filled = 0usize;
    for (index, sample) in samples.enumerate() {
        if index % 16384 == 0 {
            check()?;
        }
        if filled + WIDTH > chunk.len() {
            output.write_all(&chunk[..filled]).map_err(|e| e.to_string())?;
            filled = 0;
        }
        chunk[filled..filled + WIDTH].copy_from_slice(&sample);
        filled += WIDTH;
    }
    if filled > 0 {
        output.write_all(&chunk[..filled]).map_err(|e| e.to_string())?;
    }
    check()?;
    if padding != 0 {
        output.write_all(&[0]).map_err(|e| e.to_string())?;
    }
    output.write_all(info_chunks).map_err(|e| e.to_string())?;
    let file = output.into_inner().map_err(|e| e.error().to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    check()?;
    // A hard link atomically refuses a concurrently created destination.
    // Never fall back to rename, which can overwrite it on Unix.
    crate::owned_publish::publish_file(&temporary.0, destination).map_err(|e| format!("publish WAV: {e}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn concurrent_synthetic_pcm_exports_keep_independent_payloads() {
        std::thread::scope(|scope| {
            for worker in 0..8 {
                scope.spawn(move || {
                    let path = std::env::temp_dir().join(format!(
                        "fvid-concurrent-pcm-{}-{worker}.wav",
                        std::process::id()
                    ));
                    for iteration in 0..20 {
                        let samples = [f64::from(worker), f64::from(iteration)];
                        write_wav_f64le(&path, 48000, 1, &samples).unwrap();
                        let bytes = std::fs::read(&path).unwrap();
                        let expected: Vec<u8> =
                            samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                        assert_eq!(&bytes[bytes.len() - expected.len()..], expected);
                        std::fs::remove_file(&path).unwrap();
                    }
                });
            }
        });
    }
    use super::*;
    #[test]
    fn synthetic_float_wav_preserves_bits_and_refuses_overwrite() {
        let directory = std::env::temp_dir().join(format!("fvid-owned-wav-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("stereo.wav");
        let _ = std::fs::remove_file(&path);
        let samples = [0.25, -0.5, f32::from_bits(0x7fc01234), -0.0];
        write_wav_f32le(&path, 48000, 2, &samples).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize + 8,
            bytes.len()
        );
        assert_eq!(
            &bytes[44..],
            samples
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect::<Vec<_>>()
        );
        assert!(write_wav_f32le(&path, 48000, 2, &[1., 1.]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let invalid = directory.join("invalid.wav");
        assert!(write_wav_f32le(&invalid, 48000, 2, &[1.]).is_err());
        assert!(!invalid.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod double_tests {
    use super::*;
    #[test]
    fn writer_retains_all_ieee_double_bits_and_sizes() {
        let dir =
            std::env::temp_dir().join(format!("fvid-double-wav-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("samples.wav");
        let samples = [
            0.12345678901234567,
            -0.0,
            f64::from_bits(1),
            f64::from_bits(0x7ff8000012345678),
        ];
        write_wav_f64le(&path, 48000, 2, &samples).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 44 + samples.len() * 8);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 64);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 32);
        for (sample, actual) in samples.iter().zip(bytes[44..].chunks_exact(8)) {
            assert_eq!(actual, sample.to_le_bytes());
        }
        assert!(write_wav_f64le(&path, 48000, 2, &samples).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod integer_tests {
    use super::*;
    #[test]
    fn integer_precision_padding_and_masks_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fvid-integer-writer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for bits in [8u16, 16, 24, 32] {
            for mask in [0, 4] {
                let path = dir.join(format!("{bits}-{mask}.wav"));
                let _ = std::fs::remove_file(&path);
                let payload: Vec<u8> = (0..3 * usize::from(bits / 8))
                    .map(|i| (i * 73) as u8)
                    .collect();
                write_wav_integer_le(&path, 48000, 1, bits, &payload, mask).unwrap();
                let raw = std::fs::read(&path).unwrap();
                let mut input = std::io::Cursor::new(&raw);
                let info = crate::owned_wave_inspect::inspect(&mut input, None).unwrap();
                assert!(!info.float);
                assert_eq!(info.bits_per_sample, bits);
                assert_eq!(info.valid_bits, bits);
                assert_eq!(info.channel_mask, mask);
                assert_eq!(info.sample_frames, 3);
                assert_eq!(
                    &raw[info.data_offset as usize..info.data_offset as usize + payload.len()],
                    payload
                );
                assert_eq!(raw.len() % 2, 0);
                assert_eq!(
                    u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize + 8,
                    raw.len()
                );
                assert!(write_wav_integer_le(&path, 48000, 1, bits, &payload, mask).is_err());
            }
        }
        let path = dir.join("invalid.wav");
        assert!(write_wav_integer_le(&path, 48000, 2, 16, &[1, 2], 0).is_err());
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fvid-wav-stream-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn streamed_export_stops_before_the_payload_leaves_the_4_gib_riff_limit() {
        let dir = scratch("overflow");
        let mut writer = create_wave_stream_writer::<8, _>(
            &dir.join("overflow.wav"),
            48_000,
            2,
            false,
            0,
            || Ok(()),
        )
        .unwrap();
        // One poll interval short of the limit, so the next block crosses it.
        writer.samples = (u32::MAX as usize / 8 / 16_384) * 16_384;
        let error = writer.write(&[0u8; 16_384 * 8]).unwrap_err();
        assert_eq!(error.to_string(), "wav payload exceeds 4 GiB");
        drop(writer);
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert!(leftovers.is_empty(), "temporary payload survived: {leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streamed_export_publishes_the_buffered_writer_bytes() {
        let dir = scratch("identity");
        let samples: Vec<f64> = (0..1000).map(|i| f64::from(i) * 0.25 - 100.0).collect();
        let payload: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let buffered = dir.join("buffered.wav");
        write_wav_f64le(&buffered, 48_000, 2, &samples).unwrap();

        let streamed = dir.join("streamed.wav");
        let mut writer =
            create_wave_stream_writer::<8, _>(&streamed, 48_000, 2, false, 0, || Ok(())).unwrap();
        // Unaligned writes keep the sample carry between blocks populated.
        for chunk in payload.chunks(7) {
            writer.write_all(chunk).unwrap();
        }
        assert_eq!(writer.finish(&[]).unwrap(), 500);
        let expected = std::fs::read(&buffered).unwrap();
        assert_eq!(std::fs::read(&streamed).unwrap(), expected);

        let (_, captured) = capture_in_memory_wave(|sentinel| {
            let mut writer =
                create_wave_stream_writer::<8, _>(sentinel, 48_000, 2, false, 0, || Ok(()))?;
            writer.write_all(&payload).map_err(|e| e.to_string())?;
            writer.finish(&[])
        })
        .unwrap();
        assert_eq!(captured, expected);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
