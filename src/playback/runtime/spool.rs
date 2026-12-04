//! Serves a file from a local copy of itself so a mount slower than the item's
//! own rate cannot put its latency on the frame clock.
//!
//! A cloud drive answers in bursts of a few megabytes per second while a 4K
//! item asks for tens of them, and every read the decoder makes sits in front
//! of a picture it is waiting for. Here a background thread pulls the file into
//! a local spool as fast as the source gives it up, and the reader consumes the
//! spool instead: a read the spool already covers is a local-disk read, and the
//! reader only meets the source's latency when the spool has run out ahead of
//! it. The copier stays a span of the item ahead of the reader rather than
//! copying everything, so the disk it uses is the buffer, not the library.
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Independent cursors over one live file descriptor. The registry keeps weak
/// references only: closing playback releases the source and reopening sees a
/// fresh file. Opening a slow mount never holds the registry lock.
pub struct SharedFile { file: Arc<File>, position: u64 }
static OPEN_FILES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<File>>>> = std::sync::OnceLock::new();
pub fn open_shared(path: &Path) -> io::Result<SharedFile> {
    let registry = OPEN_FILES.get_or_init(Default::default);
    if let Some(file) = registry.lock().unwrap_or_else(|p| p.into_inner()).get(path).and_then(std::sync::Weak::upgrade) {
        return Ok(SharedFile { file, position: 0 });
    }
    let file = Arc::new(File::open(path)?);
    let mut entries = registry.lock().unwrap_or_else(|p| p.into_inner());
    entries.retain(|_, file| file.strong_count() > 0);
    let file = entries.get(path).and_then(std::sync::Weak::upgrade).unwrap_or(file);
    entries.insert(path.to_owned(), Arc::downgrade(&file));
    Ok(SharedFile { file, position: 0 })
}
impl Read for SharedFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = read_at(&self.file, out, self.position)?;
        self.position += n as u64;
        Ok(n)
    }
}
impl Seek for SharedFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::Current(by) => i128::from(self.position) + i128::from(by),
            SeekFrom::End(by) => i128::from(self.file.metadata()?.len()) + i128::from(by),
        };
        self.position = u64::try_from(next).map_err(|_| io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

/// Bytes the copier and a beyond-spool read move at a time, as an offset into
/// the item: small enough that one slow read of a cloud drive is a fraction of
/// a second rather than the several seconds a megabyte-hungry request can cost.
const CHUNK: u64 = 1 << 20;

/// The same block as a buffer length. Memory is indexed in machine words while
/// the item is counted in 64-bit offsets, and only the handful of places where
/// the two meet need this: every one of them is a `Vec` or a slice bound.
const CHUNK_BYTES: usize = CHUNK as usize;

/// How much of the source a reader buffers in front of itself, as a buffer
/// capacity: small reads are what turn a mount's latency into a stutter - eight
/// kilobytes at a time asks the question once per frame and a megabyte asks it a
/// hundred times less.
pub const READ_AHEAD: usize = CHUNK_BYTES;

/// How far ahead of the reader the copier runs, in bytes: the most a window
/// costs on disk while an item plays, and the span a source slower than its
/// item can still be caught up in. An item shorter than this gets a window of
/// its own length rather than one it cannot fill.
pub const SPOOL_LEAD: u64 = 256 << 20;

/// The shortest preroll a caller waits for, whatever the item: five seconds is
/// more than a whole group of pictures needs and little enough that a source
/// which cannot stream the item at all is known about at once.
pub const SPOOL_PREROLL: Duration = Duration::from_secs(5);

/// The longest preroll, however large the item: half a minute is as long as a
/// viewer will stand behind a window that shows nothing.
pub const SPOOL_PREROLL_CAP: Duration = Duration::from_secs(30);

/// The share of an item the first picture waits for, where that is shorter than
/// the cap. A tenth of a three-minute clip is eighteen seconds of it; a tenth
/// of an hour is six minutes of black window, which no amount of buffering is
/// worth, so the cap answers for long items and the share for short ones.
pub const SPOOL_SHARE: f64 = 0.10;

/// How long the first picture will wait for that preroll before it is shown
/// with whatever lead a very slow source has managed.
pub const SPOOL_WAIT: Duration = Duration::from_secs(30);

/// A source at or above this many megabytes per second is served directly. It
/// can answer a frame period's bytes within the frame period, which is the only
/// promise a buffer can keep; below it a spindle or a cloud drive answers in
/// bursts a decoder cannot wait inside, so the spool runs.
pub const SPOOL_UNDER: f64 = 60.0;

/// The shortest item worth asking how fast it is. A rate is measured over one
/// read, and a source that cannot fill it is being timed on the syscall rather
/// than on the mount: a few hundred bytes off a small local file came out under
/// the floor often enough to spool files that one request already covers.
pub const SPOOL_ABOVE: u64 = 1 << 20;

/// How many bytes of an item a span of buffer costs at the item's own rate. An
/// item of no stated length, or no length at all, buffers whole.
pub fn lead_bytes(item_bytes: u64, duration: Duration, lead: Duration) -> u64 {
    if duration.is_zero() {
        return item_bytes;
    }
    let lead = lead.min(duration);
    (item_bytes as u128 * lead.as_nanos() / duration.as_nanos().max(1)) as u64
}

/// How much of an item the first picture waits for: the lesser of a tenth of it
/// and half a minute of its picture, never less than five seconds of picture,
/// and never more than one window or the item itself. Both ends matter because
/// the same span of time costs wildly different amounts of bytes - five seconds
/// of a phone clip is a megabyte and of a 4K record six times the whole clip -
/// and a fixed wait is wrong at one end or the other.
pub fn preroll_bytes(item_bytes: u64, duration: Duration) -> u64 {
    let share = (item_bytes as f64 * SPOOL_SHARE) as u64;
    let longest = lead_bytes(item_bytes, duration, SPOOL_PREROLL_CAP);
    let shortest = lead_bytes(item_bytes, duration, SPOOL_PREROLL);
    share
        .min(longest)
        .max(shortest)
        .min(item_bytes)
        .min(SPOOL_LEAD)
}

/// Bytes of the local copy that lie in front of a reader standing at `read_at`,
/// for a window holding `[base, end)`: none at all while the reader is behind
/// the window, because the run of bytes it can take without asking the source
/// starts where the copy starts. The window follows the reader and the reader
/// can leave it far behind - a file whose index sits at the tail is opened by
/// seeking there, and the window goes with it - and counting the far edge from
/// the reader then reports the whole gap as a lead that has been fetched.
pub fn lead_ahead(read_at: u64, base: u64, end: u64) -> u64 {
    if read_at >= base {
        end.saturating_sub(read_at)
    } else {
        0
    }
}

/// Where a speed probe reads: just past the header, because that is where the
/// item's own bytes begin and playback goes first. A drive that has cached the
/// header says nothing about the body behind it, and the middle of a large item
/// is territory the reader has not asked for yet.
fn probe_at(size: u64) -> u64 {
    (1u64 << 23).min(size / 2)
}

/// How fast a source really is: the megabytes per second one cold read of the
/// item's body delivers, or nothing when the file cannot be read at all.
pub fn source_rate(path: &Path, probe: u64) -> Option<f64> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    if size == 0 {
        return None;
    }
    file.seek(SeekFrom::Start(probe_at(size))).ok()?;
    let mut buffer = vec![0u8; probe as usize];
    let started = Instant::now();
    let read = file.read(&mut buffer).ok()? as u64;
    let elapsed = started.elapsed();
    if read == 0 || elapsed.is_zero() {
        return None;
    }
    Some(read as f64 / elapsed.as_secs_f64() / 1e6)
}

/// The span of the item this spool holds locally, as `[base, end)`: a window
/// that follows the reader rather than a copy of the file from byte zero.
struct Window {
    /// The item offset of the first byte the spool file can answer for.
    base: u64,
    /// Upper bound of cached bytes; there may be gaps between blocks.
    end: u64,
    /// Total cached bytes across all blocks in `blocks` (maintained incrementally).
    used_bytes: u64,
    /// Where the reader stands, so the copier runs ahead of playback rather
    /// than ahead of nothing.
    read_at: u64,
    play_at: Option<u64>,
    requested: Option<u64>,
    failure: Option<(io::ErrorKind, String)>,
    blocks: BTreeMap<u64, (u64, u64)>, // source offset -> (disk slot, byte count)
}

struct Shared {
    /// Bytes held locally, mirrored from the window for whoever only watches:
    /// the user's line and a caller waiting for a lead.
    held: Arc<AtomicU64>,
    /// Bytes held locally ahead of the reader, so a lead can be asked for and
    /// shown in picture rather than in disk: the window's whole span says how
    /// much room the copier has filled, this says how much of it is still
    /// unbitten.
    slack: Arc<AtomicU64>,
    /// Bounding offsets for compatibility; exact coverage comes from `ranges`.
    from: Arc<AtomicU64>,
    to: Arc<AtomicU64>,
    /// The copier has stopped: end of file, an unmet read, or shutdown.
    finished: Arc<AtomicBool>,
    /// The offset the copier has a block in flight for, or `u64::MAX` while it
    /// works on nothing. A reader at that offset waits for the block instead of
    /// fetching it a second time from the same slow source.
    claim: AtomicU64,
    /// Blocks the temporary file is made of, enough for the window and a block
    /// to spare: the copy is written round these, so a lead costs the ring's
    /// size and never the item's. A file cannot be cut from the front, so the
    /// oldest block is given up to the newest one that overwrites it.
    slots: u64,
    stop: AtomicBool,
    terminated: AtomicBool,
    window: Mutex<Window>,
    wake: Condvar,
}

impl Shared {
    /// Publishes where the window stands for the watchers, from the window the
    /// caller already holds locked: a mirror taken outside the lock can be out
    /// of date by the time it lands, and a preroll would wait on a lead that
    /// has already been bitten.
    fn mirror(&self, window: &Window) {
        self.held.store(window.used_bytes, Ordering::Release);
        let position = window.play_at.unwrap_or(window.read_at);
        let mut end = position;
        loop {
            let at = end / CHUNK * CHUNK;
            let Some((_, bytes)) = window.blocks.get(&at) else {
                break;
            };
            let next = at + bytes;
            if next <= end {
                break;
            }
            end = next;
        }
        self.slack.store(end - position, Ordering::Release);
        self.from.store(window.base, Ordering::Release);
        self.to.store(window.end, Ordering::Release);
    }

    /// Records the reader's position and wakes the copier: the reader has just
    /// told it where to run ahead from.
    fn arrive(&self, at: u64) {
        let mut window = self.window.lock().unwrap_or_else(|p| p.into_inner());
        window.read_at = at;
        self.mirror(&window);
        self.wake.notify_all();
    }

    fn pause(&self, span: Duration) {
        let window = self.window.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self
            .wake
            .wait_timeout(window, span)
            .unwrap_or_else(|p| p.into_inner());
    }
}

/// Shared admission budget for all encoded RAM caches in this process.
static RAM_RESERVED: AtomicU64 = AtomicU64::new(0);

/// Preserve at least 512 MiB and use no more than a quarter of available RAM.
/// The ceiling prevents a large workstation from swallowing an entire library.
pub fn memory_budget(available: u64) -> u64 {
    (available / 4)
        .min(available.saturating_sub(512 << 20))
        .min(8 << 30)
}

pub fn reserved_memory() -> u64 {
    RAM_RESERVED.load(Ordering::Acquire)
}

struct Reservation(u64);
impl Reservation {
    fn acquire(bytes: u64) -> Option<Self> {
        let budget = memory_budget(available_memory()?);
        RAM_RESERVED
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|total| *total <= budget)
            })
            .ok()?;
        Some(Self(bytes))
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        RAM_RESERVED.fetch_sub(self.0, Ordering::AcqRel);
    }
}

pub struct CachedBytes {
    bytes: Vec<u8>,
    _reservation: Reservation,
}
impl AsRef<[u8]> for CachedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

static STARTUP_BUFFER: Mutex<Option<CachedBytes>> = Mutex::new(None);

pub fn startup_reserve_bytes(available: u64) -> u64 {
    (memory_budget(available) / 4).min(512 << 20) / CHUNK * CHUNK
}

/// Allocate and touch the startup buffer before playback begins. It belongs
/// to the same admission budget and is handed to the first compatible cache.
pub fn reserve_startup_buffer() -> u64 {
    let mut slot = STARTUP_BUFFER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(cache) = slot.as_ref() {
        return cache._reservation.0;
    }
    let length = available_memory().map(startup_reserve_bytes).unwrap_or(0);
    if length < 8 << 20 {
        return 0;
    }
    let Some(cache) = allocate_fresh(length) else {
        return 0;
    };
    *slot = Some(cache);
    length
}

pub fn release_startup_buffer() {
    let cache = STARTUP_BUFFER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    drop(cache);
}

fn allocate_fresh(length: u64) -> Option<CachedBytes> {
    let reservation = Reservation::acquire(length)?;
    let length = usize::try_from(length).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).ok()?;
    bytes.resize(length, 0);
    Some(CachedBytes {
        bytes,
        _reservation: reservation,
    })
}

fn take_startup_cache(slot: &Mutex<Option<CachedBytes>>, length: u64) -> Option<CachedBytes> {
    let warm = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    let mut cache = warm?;
    if length > cache._reservation.0 {
        return None;
    }
    let len_usize = usize::try_from(length).ok()?;
    cache.bytes.truncate(len_usize);
    let unused = cache._reservation.0 - length;
    if unused > 0 {
        // Release excess reservation bytes (and shrink oversize heap capacity) so
        // reserving a 512 MiB startup buffer for a small clip does not lock 511 MiB.
        if cache.bytes.capacity().saturating_sub(len_usize) > (16 << 20) {
            cache.bytes.shrink_to_fit();
        }
        RAM_RESERVED.fetch_sub(unused, Ordering::AcqRel);
        cache._reservation.0 = length;
    }
    Some(cache)
}

fn allocate_cache(length: u64) -> Option<CachedBytes> {
    take_startup_cache(&STARTUP_BUFFER, length).or_else(|| allocate_fresh(length))
}

/// A disk ring or RAM ring; independent cursors share only the byte storage.
enum Backing {
    Disk(File),
    Ram {
        data: Arc<Mutex<CachedBytes>>,
        position: u64,
    },
}
impl Read for Backing {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.read(out),
            Self::Ram { data, position } => {
                let data = data.lock().unwrap_or_else(|p| p.into_inner());
                let at = usize::try_from(*position).map_err(|_| io::ErrorKind::InvalidInput)?;
                let count = out.len().min(data.bytes.len().saturating_sub(at));
                if count > 0 {
                    out[..count].copy_from_slice(&data.bytes[at..at + count]);
                }
                *position += count as u64;
                Ok(count)
            }
        }
    }
}
impl Write for Backing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.write(bytes),
            Self::Ram { data, position } => {
                let mut data = data.lock().unwrap_or_else(|p| p.into_inner());
                let at = usize::try_from(*position).map_err(|_| io::ErrorKind::InvalidInput)?;
                let count = bytes.len().min(data.bytes.len().saturating_sub(at));
                if count > 0 {
                    data.bytes[at..at + count].copy_from_slice(&bytes[..count]);
                }
                *position += count as u64;
                Ok(count)
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Disk(file) => file.flush(),
            _ => Ok(()),
        }
    }
}
impl Seek for Backing {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Disk(file) => file.seek(from),
            Self::Ram { position, data } => {
                let next = match from {
                    SeekFrom::Start(at) => i128::from(at),
                    SeekFrom::Current(delta) => i128::from(*position) + i128::from(delta),
                    SeekFrom::End(delta) => {
                        data.lock().unwrap_or_else(|p| p.into_inner()).bytes.len() as i128
                            + i128::from(delta)
                    }
                };
                *position = u64::try_from(next).map_err(|_| io::ErrorKind::InvalidInput)?;
                Ok(*position)
            }
        }
    }
}

/// A reader of the spool's own progress, kept by whoever has to wait for it:
/// the `Spool` itself is moved into the decoder's reader and out of reach.
#[derive(Clone)]
pub struct SpoolHandle {
    memory: bool,
    shared: Arc<Shared>,
    held: Arc<AtomicU64>,
    slack: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
}

impl SpoolHandle {
    #[cfg(all(test, feature = "player"))]
    pub(crate) fn pending_lead_for_test(&self)->Self {
        Self{slack:Arc::new(AtomicU64::new(0)),finished:Arc::new(AtomicBool::new(false)),..self.clone()}
    }

    pub fn is_memory(&self) -> bool { self.memory }

    /// Bytes of the item the spool holds locally, in a window around wherever
    /// the reader has got to: the disk this spool costs.
    pub fn copied(&self) -> u64 {
        self.held.load(Ordering::Acquire)
    }

    /// Bytes of the item held locally ahead of the reader, which is the span of
    /// picture a source's next stall cannot reach: what a preroll waits for and
    /// what a user is shown. It is the window minus what has been bitten, so a
    /// copier that has fallen behind the playhead shows up here first.
    pub fn ahead(&self) -> u64 {
        self.slack.load(Ordering::Acquire)
    }

    /// Bounding offsets only. Use `ranges()` to avoid inventing cached gaps.
    pub fn covered(&self) -> (u64, u64) {
        let window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
        (window.base, window.end)
    }

    /// Anchor prefetch to media playback, independently of metadata seeks.
    pub fn prioritize(&self, offset: u64) {
        let mut window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
        window.play_at = Some(offset);
        self.shared.finished.store(
            self.shared.terminated.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.shared.mirror(&window);
        self.shared.wake.notify_all();
    }

    /// Exact cached byte ranges, including disjoint future sections.
    pub fn ranges(&self) -> Vec<(u64, u64)> {
        let window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (&at, &(_, bytes)) in &window.blocks {
            if let Some(last) = ranges.last_mut().filter(|last| last.1 == at) {
                last.1 += bytes;
            } else {
                ranges.push((at, at + bytes));
            }
        }
        ranges
    }

    /// Whether the copier has stopped, so a wait for a lead this source cannot
    /// deliver ends rather than hangs.
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Has the lead arrived ahead of the reader, or is it never going to.
    pub fn ready(&self, wanted: u64) -> bool {
        self.ahead() >= wanted || self.finished()
    }
}

/// A readable, seekable copy of a file, kept in the system's temporary
/// directory for as long as it is open.
pub struct Spool {
    shared: Arc<Shared>,
    spool: Backing,
    _source: Arc<File>,
    size: u64,
    /// The window this spool runs in: what was asked for, less what the item
    /// cannot fill.
    lead: u64,
    path: PathBuf,
    position: u64,

    copier: Option<JoinHandle<()>>,
}

impl Spool {
    /// Copies `path` into a temporary file in the background, staying `lead`
    /// bytes ahead of wherever the reader has got to.
    pub fn open(path: &Path, lead: u64) -> io::Result<Self> {
        Self::with_storage(path, lead, false)
    }

    /// Keep every fetched block for this item when the admitted RAM budget
    /// can hold it. Larger items retain the bounded rolling window.
    pub fn adaptive(path: &Path) -> io::Result<Self> {
        let opened = open_shared(path)?;
        let size = opened.file.metadata()?.len();
        let remaining = available_memory()
            .map(memory_budget)
            .unwrap_or(0)
            .saturating_sub(reserved_memory());
        let full_capacity = size.div_ceil(CHUNK).saturating_add(3).saturating_mul(CHUNK);
        let lead = if full_capacity <= remaining {
            size
        } else {
            (remaining / 2).min(2 << 30) / CHUNK * CHUNK
        };
        if (full_capacity <= remaining || lead >= 8 << 20)
            && let Ok(spool) = Self::with_storage(path, lead, true) {
                return Ok(spool);
            }
        Self::open(path, SPOOL_LEAD)
    }

    /// Explicit RAM lead, subject to the same process-wide admission budget.
    pub fn in_memory(path: &Path, lead: u64) -> io::Result<Self> {
        Self::with_storage(path, lead, true)
    }

    pub fn is_memory(&self) -> bool {
        matches!(self.spool, Backing::Ram { .. })
    }

    fn with_storage(path: &Path, lead: u64, ram: bool) -> io::Result<Self> {
        let source = open_shared(path)?.file;
        let size = source.metadata()?.len();
        // A window longer than the item is disk the copier never fills: it has
        // the whole item locally as soon as it reaches the end, which is all a
        // short item's reader was asking for.
        let lead = lead.min(size);
        let slots = lead.div_ceil(CHUNK) + 3;
        let (spool_path, spool, mut writer) = if ram {
            let capacity = slots.checked_mul(CHUNK).ok_or(io::ErrorKind::OutOfMemory)?;
            let cache = allocate_cache(capacity).ok_or(io::ErrorKind::OutOfMemory)?;
            let data = Arc::new(Mutex::new(cache));
            (
                temporary(path, size),
                Backing::Ram {
                    data: data.clone(),
                    position: 0,
                },
                Backing::Ram { data, position: 0 },
            )
        } else {
            let mut opened = None;
            for _ in 0..100 {
                let candidate = temporary(path, size);
                let mut opts = OpenOptions::new();
                opts.read(true).write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                match opts.open(&candidate) {
                    Ok(spool) => {
                        opened = Some((candidate, spool));
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            let (spool_path, spool) = opened.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "cannot reserve unique disk spool file",
                )
            })?;
            if let Err(err) = spool.set_len(slots * CHUNK) {
                let _ = std::fs::remove_file(&spool_path);
                return Err(err);
            }
            let writer = match spool.try_clone() {
                Ok(writer) => writer,
                Err(err) => {
                    let _ = std::fs::remove_file(&spool_path);
                    return Err(err);
                }
            };
            #[cfg(unix)]
            {
                // Unlink immediately after opening both file descriptors so crashes
                // or SIGKILL never leave 259 MiB spool files in /tmp.
                let _ = std::fs::remove_file(&spool_path);
            }
            (spool_path, Backing::Disk(spool), Backing::Disk(writer))
        };
        let shared = Arc::new(Shared {
            held: Arc::new(AtomicU64::new(0)),
            slack: Arc::new(AtomicU64::new(0)),
            from: Arc::new(AtomicU64::new(0)),
            to: Arc::new(AtomicU64::new(0)),
            finished: Arc::new(AtomicBool::new(false)),
            claim: AtomicU64::new(u64::MAX),
            slots,
            stop: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
            window: Mutex::new(Window {
                base: 0,
                end: 0,
                used_bytes: 0,
                read_at: 0,
                play_at: None,
                requested: None,
                failure: None,
                blocks: BTreeMap::new(),
            }),
            wake: Condvar::new(),
        });
        // Positional reads let both workers share one opened source without
        // sharing a seek cursor or reopening a latency-sensitive mount.
        let copier = {
            let shared = shared.clone();
            let from = source.clone();
            thread::Builder::new()
                .name("fvid-spool".into())
                .spawn(move || copy(from, &mut writer, size, lead, &shared))
                .map_err(|error| io::Error::other(error.to_string()))?
        };
        Ok(Self {
            shared,
            spool,
            _source: source,
            size,
            lead,
            path: spool_path,
            position: 0,

            copier: Some(copier),
        })
    }

    /// What a caller watches while this reader is busy with the item.
    pub fn handle(&self) -> SpoolHandle {
        SpoolHandle {
            memory: self.is_memory(),
            shared: self.shared.clone(),
            held: self.shared.held.clone(),
            slack: self.shared.slack.clone(),
            finished: self.shared.finished.clone(),
        }
    }

    /// Bytes of the item the spool already holds.
    pub fn copied(&self) -> u64 {
        self.shared.held.load(Ordering::Acquire)
    }

    /// How far ahead of the reader this window runs, so what the spool costs on
    /// disk can be read back rather than assumed from what was asked for.
    pub fn lead(&self) -> u64 {
        self.lead
    }

    /// Whether the copier has stopped, so a caller can stop waiting for a lead
    /// this source will never deliver.
    pub fn exhausted(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }
}

fn read_at(source: &File, out: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    { std::os::unix::fs::FileExt::read_at(source, out, offset) }
    #[cfg(windows)]
    { std::os::windows::fs::FileExt::seek_read(source, out, offset) }
    #[cfg(not(any(unix, windows)))]
    { let mut source = source; source.seek(SeekFrom::Start(offset))?; source.read(out) }
}

fn read_exact_at(source: &File, mut out: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !out.is_empty() {
        match read_at(source, out, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => { offset += n as u64; out = &mut out[n..]; }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Extends the window one block at a time, pausing while it is `lead` ahead of
/// the reader and following the reader when it moves further away than that.
fn copy(source: Arc<File>, spool: &mut Backing, size: u64, lead: u64, shared: &Arc<Shared>) {
    let mut buffer = vec![0u8; CHUNK_BYTES];
    while !shared.stop.load(Ordering::Relaxed) {
        let at = {
            let window = shared.window.lock().unwrap_or_else(|p| p.into_inner());
            let position = window.play_at.unwrap_or(window.read_at);
            let mut at = position / CHUNK * CHUNK;
            let limit = position.saturating_add(lead).min(size);
            while at < limit && window.blocks.contains_key(&at) {
                at += CHUNK;
            }
            if let Some(requested) = window.requested {
                (requested < size && !window.blocks.contains_key(&requested)).then_some(requested)
            } else { (at < limit).then_some(at) }
        };
        let Some(at) = at else {
            // EOF is an idle state, not termination: an index read at the tail
            // must not prevent the copier serving playback back at the start.
            let window = shared.window.lock().unwrap_or_else(|p| p.into_inner());
            shared.finished.store(
                window.play_at.unwrap_or(window.read_at) >= size || window.end >= size,
                Ordering::Release,
            );
            drop(window);
            shared.pause(Duration::from_millis(20));
            continue;
        };
        shared.finished.store(false, Ordering::Release);
        shared.claim.store(at, Ordering::Release);
        let bytes = CHUNK.min(size - at);
        if let Err(error) = read_exact_at(&source, &mut buffer[..bytes as usize], at) {
            shared.window.lock().unwrap_or_else(|p| p.into_inner()).failure = Some((error.kind(), error.to_string()));
            break;
        }
        let mut window = shared.window.lock().unwrap_or_else(|p| p.into_inner());
        // Allocate a free slot; when full, evict played blocks before any data
        // ahead. Among future blocks keep the closest ones to playback.
        let (slot, evicted_bytes) = if window.blocks.len() < (lead.div_ceil(CHUNK) + 1) as usize {
            // Slots are allocated consecutively until full; eviction reuses
            // its victim's slot without creating holes. Scanning every used
            // slot here made each insertion quadratic while holding the lock.
            (window.blocks.len() as u64, None)
        } else {
            let victim = window
                .blocks
                .keys()
                .copied()
                .find(|offset| {
                    offset.saturating_add(CHUNK) <= window.play_at.unwrap_or(window.read_at)
                })
                .unwrap_or_else(|| *window.blocks.keys().next_back().unwrap());
            let (slot, old_bytes) = window.blocks.remove(&victim).unwrap();
            window.used_bytes -= old_bytes;
            (slot, Some((victim, old_bytes)))
        };
        let _ = evicted_bytes;
        debug_assert!(slot < shared.slots);
        if spool
            .seek(SeekFrom::Start(slot * CHUNK))
            .and_then(|_| spool.write_all(&buffer[..bytes as usize]))
            .is_err()
        {
            break;
        }
        if let Some((_, old_bytes)) = window.blocks.insert(at, (slot, bytes)) {
            window.used_bytes -= old_bytes;
        }
        window.used_bytes += bytes;
        window.base = *window.blocks.keys().next().unwrap();
        window.end = window
            .blocks
            .iter()
            .next_back()
            .map(|(at, (_, bytes))| at + bytes)
            .unwrap();
        shared.mirror(&window);
        shared.claim.store(u64::MAX, Ordering::Release);
        shared.wake.notify_all();
    }
    shared.claim.store(u64::MAX, Ordering::Release);
    shared.terminated.store(true, Ordering::Release);
    shared.finished.store(true, Ordering::Release);
    shared.wake.notify_all();
}

impl Read for Spool {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.position >= self.size { return Ok(0); }
        let block = self.position / CHUNK * CHUNK;
        // Exactly one worker reads the source. A miss is prioritized instead
        // of issuing a competing read after a timer expires.
        {
            let mut window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
            window.requested = Some(block);
            self.shared.wake.notify_all();
            while !window.blocks.contains_key(&block) {
                if self.shared.terminated.load(Ordering::Acquire) {
                    return Err(match &window.failure {
                        Some((kind, message)) => io::Error::new(*kind, message.clone()),
                        None => io::Error::new(io::ErrorKind::UnexpectedEof, "source buffer stopped before the requested block arrived"),
                    });
                }
                window = self.shared.wake.wait(window).unwrap_or_else(|p| p.into_inner());
            }
        }
        // A local read is taken with the window held: the copier cuts the file
        // back as the window moves forward, and what it has not handed over yet
        // must not go missing under a read standing in the middle of it.
        let mut window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
        let block = self.position / CHUNK * CHUNK;
        if let Some(&(slot, bytes)) = window.blocks.get(&block) {
            let inside = self.position - block;
            if inside < bytes {
                let take = (bytes - inside).min(out.len() as u64) as usize;
                self.spool.seek(SeekFrom::Start(slot * CHUNK + inside))?;
                let done = self.spool.read(&mut out[..take])?;
                if done > 0 {
                    window.requested = None;
                    self.position += done as u64;
                    window.read_at = self.position;
                    self.shared.mirror(&window);
                    self.shared.wake.notify_all();
                    return Ok(done);
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, "source buffer returned an empty block"))
    }
}

impl Seek for Spool {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(delta) => i128::from(self.size) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
        };
        let base = u64::try_from(next).map_err(|_| io::ErrorKind::InvalidInput)?;
        self.position = base;
        self.shared.finished.store(
            self.shared.terminated.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.shared.arrive(base);
        Ok(base)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        {
            let _window = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
            self.shared.wake.notify_all();
        }
        if let Some(copier) = self.copier.take() {
            let _ = copier.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The name this item's spool goes under, distinct per process so two players
/// on one file do not write the same temporary.
fn temporary(path: &Path, size: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| {
            n.to_string_lossy()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
        })
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "fvid-spool-{}-{}-{name}-{size}.bin",
        std::process::id(),
        {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            NEXT.fetch_add(1, Ordering::Relaxed)
        }
    ))
}

/// A file, optionally standing in front of a spool of itself. A reader takes
/// this instead of a `File` so the choice of how its bytes arrive happens once,
/// on measurement, and every reader downstream keeps one type.
pub enum Source {
    Plain(File),
    Memory(std::io::Cursor<CachedBytes>),
    Spooled(Spool),
}

/// Whether a complete encoded file fits within the adaptive admission budget.
pub fn fits_memory(item_bytes: u64, _duration: Option<Duration>, available: u64) -> bool {
    item_bytes <= memory_budget(available)
}

pub fn available_memory() -> Option<u64> {
    fvid_platform::available_memory()
}

impl Source {
    /// Load eligible files completely before handing bytes to the decoder.
    /// Allocation or unknown memory availability keeps the streaming path.
    pub fn in_memory(path: &Path, duration: Option<Duration>) -> io::Result<Option<Self>> {
        Self::in_memory_cancellable(path, duration, &AtomicBool::new(false))
    }

    pub fn in_memory_cancellable(
        path: &Path,
        duration: Option<Duration>,
        cancelled: &AtomicBool,
    ) -> io::Result<Option<Self>> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if !available_memory().is_some_and(|available| fits_memory(size, duration, available)) {
            return Ok(None);
        }
        let Some(mut cache) = allocate_cache(size) else {
            return Ok(None);
        };
        let mut offset = 0;
        while offset < cache.bytes.len() {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let end = (offset + CHUNK_BYTES).min(cache.bytes.len());
            file.read_exact(&mut cache.bytes[offset..end])?;
            offset = end;
        }
        Ok(Some(Self::Memory(std::io::Cursor::new(cache))))
    }

    /// Opens `path`, copying it locally when a probe read says the source
    /// cannot keep a frame period's bytes inside a frame period. The handle
    /// comes back as well, so the caller can wait for the lead it wants.
    pub fn open(path: &Path, under: f64, lead: u64) -> io::Result<(Source, Option<SpoolHandle>)> {
        // An item shorter than a block is answered by one request whatever the
        // source, and the probe over its few hundred bytes only says what the
        // syscalls cost that run - which is how a small local file came to be
        // judged slower than a cloud one.
        let body = fs::metadata(path).is_ok_and(|meta| meta.len() >= SPOOL_ABOVE);
        let slow = body && source_rate(path, CHUNK).is_some_and(|rate| rate < under);
        if !slow {
            return Ok((Source::Plain(File::open(path)?), None));
        }
        let spool = if lead == SPOOL_LEAD {
            Spool::adaptive(path)
        } else {
            Spool::open(path, lead)
        };
        match spool {
            Ok(spool) => {
                let handle = spool.handle();
                Ok((Source::Spooled(spool), Some(handle)))
            }
            // A disk too full to spool is a disk to read from anyway.
            Err(_) => Ok((Source::Plain(File::open(path)?), None)),
        }
    }
}

impl Read for Source {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(file) => file.read(out),
            Self::Memory(bytes) => bytes.read(out),
            Self::Spooled(spool) => spool.read(out),
        }
    }
}

impl Seek for Source {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Plain(file) => file.seek(from),
            Self::Memory(bytes) => bytes.seek(from),
            Self::Spooled(spool) => spool.seek(from),
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod ram_tests {
    use super::*;

    #[test]
    fn admitted_ram_cache_keeps_loaded_start_after_seek_until_item_is_dropped() {
        let bytes = include_bytes!("../../../tests/fixtures/playback-errors/streaming-block-boundary.y4m");
        let directory = std::env::temp_dir().join(format!("fvid-retained-cache-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("streaming-block-boundary.y4m");
        fs::write(&path, bytes).unwrap();
        let mut spool = Spool::adaptive(&path).unwrap();
        assert!(spool.is_memory());
        assert_eq!(spool.lead(), bytes.len() as u64);
        let mut loaded = Vec::new(); spool.read_to_end(&mut loaded).unwrap();
        assert_eq!(loaded, bytes);
        // Make the source unreadable as video: all subsequent reads must be
        // served from retained blocks, including the beginning after a seek.
        fs::write(&path, []).unwrap();
        spool.seek(SeekFrom::Start(bytes.len() as u64 / 2)).unwrap();
        let mut middle = [0; 32]; spool.read_exact(&mut middle).unwrap();
        assert_eq!(&middle, &bytes[bytes.len()/2..bytes.len()/2+32]);
        spool.rewind().unwrap();
        let mut again = Vec::new(); spool.read_to_end(&mut again).unwrap();
        assert_eq!(again, bytes);
        drop(spool);
        let mut next = open_shared(&path).unwrap();
        assert_eq!(next.read(&mut middle).unwrap(), 0, "switching items must release the old source/cache");
        drop(next);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn single_worker_serves_uncached_tail_and_start_with_a_pinned_playhead() {
        let bytes = include_bytes!("../../../tests/fixtures/playback-errors/streaming-block-boundary.y4m");
        let directory = std::env::temp_dir().join(format!("fvid-stream-boundary-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("streaming-block-boundary.y4m");
        fs::write(&path, bytes).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| -> io::Result<()> {
                let mut spool = Spool::in_memory(&path, CHUNK)?;
                spool.handle().prioritize(0);
                spool.seek(SeekFrom::End(-6))?;
                let mut tail = [0; 6]; spool.read_exact(&mut tail)?;
                assert_eq!(&tail, &bytes[bytes.len()-6..]);
                spool.rewind()?;
                let mut actual = Vec::new(); spool.read_to_end(&mut actual)?;
                assert_eq!(actual, bytes);
                drop(spool);
                fs::remove_dir_all(directory)?;
                Ok(())
            })();
            send.send(result).unwrap();
        });
        receive.recv_timeout(Duration::from_secs(5)).expect("source block request deadlocked").unwrap();
    }

    #[test]
    fn shared_source_avoids_reopen_and_keeps_independent_cursors() {
        let directory = std::env::temp_dir().join(format!("fvid-shared-source-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("cloud-startup.y4m");
        let bytes = include_bytes!("../../../tests/fixtures/playback-errors/cloud-startup.y4m");
        fs::write(&path, bytes).unwrap();
        let mut video = open_shared(&path).unwrap();
        // Once opened, metadata/audio must not open the mount again.
        fs::remove_file(&path).unwrap();
        let mut audio = open_shared(&path).unwrap();
        let mut first = [0; 9];
        video.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"YUV4MPEG2");
        audio.seek(SeekFrom::End(-6)).unwrap();
        let mut tail = [0; 6];
        audio.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, &bytes[bytes.len()-6..]);
        let mut next = [0; 3];
        video.read_exact(&mut next).unwrap();
        assert_eq!(&next, &bytes[9..12]);
        drop(video); drop(audio);
        assert!(open_shared(&path).is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn startup_storage_is_transferred_without_a_second_allocation() {
        let cache = allocate_fresh(8 << 20).unwrap();
        let pointer = cache.bytes.as_ptr();
        let slot = Mutex::new(Some(cache));
        let reused = take_startup_cache(&slot, 1 << 20).unwrap();
        assert_eq!(reused.bytes.as_ptr(), pointer);
        assert_eq!(reused.bytes.len(), 1 << 20);
        assert_eq!(reused._reservation.0, 1 << 20);
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn dropping_a_ram_ring_releases_the_shared_allocation() {
        let path =
            std::env::temp_dir().join(format!("fvid-ram-release-{}.bin", std::process::id()));
        fs::write(&path, vec![7; CHUNK_BYTES]).unwrap();
        let spool = Spool::in_memory(&path, CHUNK).unwrap();
        let weak = match &spool.spool {
            Backing::Ram { data, .. } => Arc::downgrade(data),
            _ => panic!("expected RAM storage"),
        };
        drop(spool);
        assert!(
            weak.upgrade().is_none(),
            "copier retained its RAM allocation"
        );
        fs::remove_file(path).unwrap();
    }
}
