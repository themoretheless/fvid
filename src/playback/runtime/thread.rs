//! Runs a `NativeReader` on its own threads so a slow decoder never blocks the
//! window. The decode thread produces raw pictures; a converter thread turns
//! them into RGB while the next picture is being decoded, so throughput is
//! the slower of the two stages rather than their sum. Frames flow through a
//! queue sized to a span of presentation time and a budget of bytes; control
//! messages (pause, rewind, seek) go the other way. Every frame carries the
//! generation of the last rewind or seek so stale queued frames can be dropped.
use crate::color::Grade;
use crate::playback_native::{
    NativeReader, Planar8, RawFrame, avc_to_planar8, planar8_to_rgb, rotate_planar8, yuv_to_rgb,
};
use std::{
    io::{BufRead, Seek},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{
            Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError, channel,
            sync_channel,
        },
    },
    thread,
    time::{Duration, Instant},
};

/// Presentation slack the queue holds, matching the `LEAD` the audio thread
/// keeps ahead of its device so both clocks wait the same span of time.
const LEAD: Duration = Duration::from_millis(200);

/// Most and least a queue may hold for one item, whatever its rate and size.
/// The floor keeps a picture in hand while the window shows one; the ceiling
/// stops a very high frame rate from asking for an unreasonable count.
const QUEUE_MIN: usize = 2;
const QUEUE_MAX: usize = 24;

/// Most picture data a queue may hold for one item.
const QUEUE_BYTES: usize = 64 << 20;

/// Queue depth holding `LEAD` of presentation within `QUEUE_BYTES` of pictures.
///
/// A fixed count is wrong at both ends. Twenty-four pictures are 4.8 seconds of
/// slack at 5 fps and 200 ms at 120, so the same constant gives one source a
/// buffer twenty-four times the other's; and the same count holds 142 MiB of
/// 1080p RGB or 570 MiB at 4K, which the reader's own budget never covered.
/// How much the window needs is a span of time, and what the item costs is a
/// span of bytes, so depth is taken from those and not from a count.
pub fn queue_depth(period: Duration, frame_bytes: usize) -> usize {
    let frames = if period.is_zero() {
        QUEUE_MAX
    } else {
        LEAD.as_nanos()
            .div_ceil(period.as_nanos())
            .clamp(QUEUE_MIN as u128, QUEUE_MAX as u128) as usize
    };
    if frame_bytes == 0 {
        return frames;
    }
    frames.min((QUEUE_BYTES / frame_bytes).max(1))
}

/// Fill the queue's span of presentation before starting/restarting the clock,
/// so the first picture appears with the buffer as full as it ever runs.
/// The cap keeps a low-frame-rate source from waiting out a stale twelve.
pub fn startup_buffer(period: Duration) -> Duration {
    period.saturating_mul(12).min(LEAD)
}

/// Picture data as the window draws it: packed RGB through an egui texture,
/// or source-depth planes converted to RGB by the GPU shader.
#[cfg(all(target_os = "macos", feature = "videotoolbox"))]
#[derive(Clone)]
pub struct SurfacePixels {
    pub surface: fvid_vt::Surface,
    pub rotation: u16,
    pub colour: crate::playback_native::AvcColour,
    pub grade: Option<Arc<Grade>>,
}
#[derive(Clone)]
pub enum Pixels {
    #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
    Surface(SurfacePixels),
    /// Original 8..16-bit encoded planes; colour conversion remains on the GPU.
    Packed(
        Arc<crate::playback_native::PackedPlanar>,
        Option<Arc<Grade>>,
    ),
    Rgb(Vec<u8>),
    /// Unassociated display codes; alpha is composited after picture adjustments.
    Rgba(Vec<u8>),
    /// 8-bit planes, and the grade they still owe the window. A plane picture
    /// only keeps its planes when that grade is one table the fragment shader
    /// can bind — see [`Grade::shader_look`] — so the second half is never a
    /// grade the shader would have to refuse.
    Planar(Arc<Planar8>, Option<Arc<Grade>>),
}

#[derive(Clone)]
pub struct Frame {
    pub pixels: Pixels,
    pub dimensions: [usize; 2],
    pub period: Duration,
    /// `NativeReader::frame_interval` of this frame.
    pub interval: Option<(u128, u128, u32)>,
    /// Presentation timestamp in track timescale units (for A/V sync).
    pub pts: Option<(i64, u32)>,
    pub generation: u64,
    /// Increases with every frame handed to the window; the GPU uploads a
    /// frame once and skips repaints that show the same one.
    pub serial: u64,
    /// Degrees clockwise the frame is turned away from upright.
    pub rotation: u16,
}

pub enum Event {
    Frame(Frame),
    /// The stream ran out at this generation.
    Ended(u64),
    Error(String),
}

enum Command {
    Play,
    Pause,
    Rewind,
    Seek(Duration),
    Stop,
    StageReady,
}

/// What the decode thread hands to the converter, in order.
enum Stage {
    Raw {
        raw: RawFrame,
        dimensions: [usize; 2],
        period: Duration,
        interval: Option<(u128, u128, u32)>,
        pts: Option<(i64, u32)>,
        generation: u64,
        /// Degrees clockwise the picture is stored away from upright. Only the
        /// plane path is turned with it: packed RGB reaches this thread already
        /// turned, shaped that way by the reader.
        rotation: u16,
    },
    Event(Event, u64),
}

/// The picture a stage carries, in the form the window draws it.
///
/// This is where a [`Grade`] is applied, because it is the one place every
/// CPU-bound frame passes through before the window sees it, and it is applied
/// after the container's turn so the codes are looked up in the orientation
/// they are shown in. A plane picture whose grade is a single table does not
/// have to become packed RGB for it: the fragment shader reads that table, so
/// the planes travel with it and are named by the `Planar` arm's second half.
/// Anything the shader cannot carry is applied here, and a grade that turns out to be its own
/// input leaves the picture untouched, which is what a caller asking for the
/// panel's own curve gets.
fn into_pixels(
    raw: RawFrame,
    rotation: u16,
    budget: usize,
    grade: Option<&Arc<Grade>>,
) -> crate::Result<Pixels> {
    let pixels = match raw {
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        RawFrame::Surface { surface, colour } => {
            if surface.storage_bytes() > budget.min(QUEUE_BYTES) {
                return Err(crate::invalid("surface exceeds presentation budget"));
            }
            if ![0, 90, 180, 270].contains(&rotation) {
                return Err(crate::invalid("invalid surface rotation"));
            }
            if grade.is_none_or(|g| g.is_identity() || g.is_gpu_grade()) {
                return Ok(Pixels::Surface(SurfacePixels {
                    surface,
                    rotation,
                    colour,
                    grade: grade.filter(|g| !g.is_identity()).cloned(),
                }));
            }
            Pixels::Packed(
                Arc::new(crate::playback_native::surface_to_packed(&surface, colour)?),
                None,
            )
        }
        RawFrame::Rgb(rgb) => Pixels::Rgb(rgb),
        RawFrame::Planar(p) => {
            p.validate()?;
            if p.frame.data.len().checked_add(p.alpha.as_ref().map_or(0, Vec::len)).is_none_or(|n| n > budget) {
                return Err(crate::invalid(
                    "source-depth frame exceeds presentation budget",
                ));
            }
            if p.alpha.is_some() {
                let mut rgba=Vec::new();
                if rotation!=0 {p.rotated(rotation)?.to_rgba(&mut rgba,budget)?;}
                else {p.to_rgba(&mut rgba,budget)?;}
                Pixels::Rgba(rgba)
            } else if p.frame.subsampling.is_none() {
                let mut rgb = Vec::new();
                if rotation != 0 { p.rotated(rotation)?.to_rgb(&mut rgb, budget)?; }
                else { p.to_rgb(&mut rgb, budget)?; }
                Pixels::Rgb(rgb)
            } else {
                Pixels::Packed(p, None)
            }
        }
        RawFrame::Avc { picture, colour } if picture.bit_depth > 8 => Pixels::Packed(
            Arc::new(crate::playback_native::PackedPlanar::from_picture(
                &picture, colour, budget,
            )?),
            None,
        ),
        RawFrame::Avc { picture, colour } => {
            Pixels::Planar(Arc::new(avc_to_planar8(&picture, colour)), None)
        }
        // Hardware output is already 8-bit planes: no copy at all.
        RawFrame::Planar8(planes) => Pixels::Planar(planes, None),
        RawFrame::Yuv {
            data,
            luma_len,
            chroma_len,
            width,
            height,
            sx,
            sy,
        } => {
            let mut rgb = Vec::new();
            yuv_to_rgb(&data, luma_len, chroma_len, width, height, sx, sy, &mut rgb);
            Pixels::Rgb(rgb)
        }
    };
    let Some(grade) = grade.filter(|grade| !grade.is_identity()) else {
        return Ok(pixels);
    };
    match pixels {
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        Pixels::Surface(_) => unreachable!("surface path returns before CPU grading"),
        Pixels::Packed(planes, _) if grade.is_gpu_grade() => {
            Ok(Pixels::Packed(planes, Some(Arc::clone(grade))))
        }
        Pixels::Packed(planes, _) => {
            let mut rgb = Vec::new();
            if rotation != 0 {
                let packed = planes.rotated(rotation)? ;
                packed.to_rgb(&mut rgb, budget)?;
            } else {
                planes.to_rgb(&mut rgb, budget)?;
            }
            grade.apply(&mut rgb);
            Ok(Pixels::Rgb(rgb))
        }
        Pixels::Rgba(mut rgba) => {
            let count=rgba.len()/4;
            let size=count.checked_mul(3).filter(|&n|rgba.len().checked_add(n).is_some_and(|n|n<=budget))
                .ok_or_else(||crate::invalid("RGBA grade exceeds presentation budget"))?;
            let mut rgb=crate::buffer(size)?;
            for (src,dst) in rgba.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {dst.copy_from_slice(&src[..3]);}
            grade.apply(&mut rgb);
            for (src,dst) in rgb.chunks_exact(3).zip(rgba.chunks_exact_mut(4)) {dst[..3].copy_from_slice(src);}
            Ok(Pixels::Rgba(rgba))
        }
        Pixels::Rgb(mut rgb) => {
            grade.apply(&mut rgb);
            Ok(Pixels::Rgb(rgb))
        }
        // One table the shader can bind is one table the planes can travel to it
        // with, and the window's own draw reads it there. Measured in
        // `player_gpu`, the two routes then land on the same bytes.
        Pixels::Planar(planes, _) if grade.is_gpu_grade() => {
            Ok(Pixels::Planar(planes, Some(Arc::clone(grade))))
        }
        Pixels::Planar(planes, _) => {
            let turned;
            let planes_ref = if rotation != 0 {
                turned = rotate_planar8(&planes, rotation);
                &turned
            } else {
                &planes
            };
            let mut rgb = Vec::new();
            planar8_to_rgb(planes_ref, &mut rgb, budget)?;
            grade.apply(&mut rgb);
            Ok(Pixels::Rgb(rgb))
        }
    }
}

/// Handle to the decoding threads; dropping it stops them.
type CachePackets = Arc<std::sync::RwLock<Arc<[(u64, u64, Duration, Duration)]>>>;

pub struct Playback {
    seek_cache_status: Option<crate::playback_webm::SeekCacheStatus>,
    cache_packets: CachePackets,
    commands: Sender<Command>,
    events: Receiver<(u64, Event)>,
    /// How many pictures the event queue can hold; `filled` is measured against it.
    depth: usize,
    /// Pictures sitting in the queue: the converter raises it as one goes in,
    /// the window lowers it as one comes out. `Receiver::len` is not available,
    /// and a display of the buffer has to say something between the two ends.
    filled: Arc<AtomicUsize>,
    generation: u64,
    /// Set once the loss of both worker threads has been reported.
    stopped: std::cell::Cell<bool>,
    decoder: Option<thread::JoinHandle<()>>,
    converter: Option<thread::JoinHandle<()>>,
}

impl Playback {
    /// Takes a reader whose first frame is already decoded and starts decoding
    /// in the background, playing from that frame. A `grade` is applied to every
    /// picture this thread hands over, on its converter thread — or handed over
    /// with the picture for the fragment shader to apply, when it is one the
    /// shader can carry.
    pub fn start<R: BufRead + Seek + Send + 'static>(
        reader: NativeReader<R>,
        grade: Option<Grade>,
    ) -> Self {
        Self::start_impl(reader, grade, None)
    }
    /// Start with a decoded raw first frame, preserving hardware surfaces.
    pub fn start_from_frame<R: BufRead + Seek + Send + 'static>(
        reader: NativeReader<R>,
        first: RawFrame,
        grade: Option<Grade>,
    ) -> Self {
        Self::start_impl(reader, grade, Some(first))
    }
    fn start_impl<R: BufRead + Seek + Send + 'static>(
        reader: NativeReader<R>,
        grade: Option<Grade>,
        first: Option<RawFrame>,
    ) -> Self {
        let seek_cache_status = reader.seek_cache_status();
        let cache_packets = Arc::new(std::sync::RwLock::new(Arc::from(reader.cache_packets())));
        let worker_packets = cache_packets.clone();
        let budget = reader.rgb_budget();
        let [width, height] = reader.dimensions();
        #[allow(unused_mut)]
        let mut frame_bytes = width.saturating_mul(height).saturating_mul(6);
        #[cfg(all(target_os = "macos", feature = "videotoolbox"))]
        if let Some(RawFrame::Surface { surface, .. }) = &first {
            frame_bytes = frame_bytes.max(surface.storage_bytes());
        }
        let depth = queue_depth(reader.frame_period(), frame_bytes);
        let (commands, command_rx) = channel();
        let (stage_tx, stage_rx) = sync_channel::<Stage>(1);
        let (event_tx, events) = sync_channel(depth);
        let filled = Arc::new(AtomicUsize::new(0));
        let queued = filled.clone();
        let decoder = thread::Builder::new()
            .name("fvid-decode".into())
            .spawn(move || {
                #[cfg(feature = "player")]
                fvid_platform::prioritize_playback_thread();
                Worker::new(reader, command_rx, stage_tx, first, worker_packets).run()
            })
            .expect("spawn decoder thread");
        let stage_ready = commands.clone();
        let converter = thread::Builder::new()
            .name("fvid-convert".into())
            .spawn(move || {
                #[cfg(feature = "player")]
                fvid_platform::prioritize_playback_thread();
                let mut serial = 0;
                // Shared rather than moved per frame: a plane picture hands the
                // same baked table to the window with itself.
                let grade = grade.map(Arc::new);
                for stage in stage_rx {
                    // Freeing a slot wakes the producer without ever blocking.
                    let _ = stage_ready.send(Command::StageReady);
                    let generation = match &stage {
                        Stage::Raw { generation, .. } | Stage::Event(_, generation) => *generation,
                    };
                    let event = match stage {
                        Stage::Raw {
                            raw,
                            dimensions,
                            period,
                            interval,
                            pts,
                            generation,
                            rotation,
                        } => match into_pixels(raw, rotation, budget, grade.as_ref()) {
                            Ok(pixels) => {
                                serial += 1;
                                Event::Frame(Frame {
                                    pixels,
                                    dimensions,
                                    period,
                                    interval,
                                    pts,
                                    generation,
                                    serial,
                                    rotation,
                                })
                            }
                            Err(error) => Event::Error(error.to_string()),
                        },
                        Stage::Event(event, _) => event,
                    };
                    // Counted before the send: the window can take the picture
                    // out of the channel before this thread is scheduled again,
                    // and a count raised after that would leave it high forever.
                    queued.fetch_add(1, Ordering::Relaxed);
                    if event_tx.send((generation, event)).is_err() {
                        return;
                    }
                }
            })
            .expect("spawn converter thread");
        Self {
            seek_cache_status,
            cache_packets,
            commands,
            events,
            depth,
            filled,
            generation: 0,
            stopped: std::cell::Cell::new(false),
            decoder: Some(decoder),
            converter: Some(converter),
        }
    }
    pub fn prepared_frame_ranges(&self, total: Duration) -> Vec<[f32; 2]> {
        self.seek_cache_status.as_ref().map_or_else(Vec::new, |status| status.ranges(total))
    }
    pub fn preparing_seek(&self) -> bool {
        self.seek_cache_status.as_ref().is_some_and(|status| status.is_preparing())
    }
    pub fn cache_packets_if_changed(
        &self,
        known: usize,
    ) -> Option<Vec<(u64, u64, Duration, Duration)>> {
        let packets = {
            let guard = self.cache_packets.read().unwrap_or_else(|p| p.into_inner());
            (guard.len() != known).then(|| Arc::clone(&guard))?
        };
        Some(packets.to_vec())
    }

    /// How many pictures the queue can hold for this item.
    pub fn depth(&self) -> usize {
        self.depth
    }
    /// How many decoded pictures are waiting for the window right now. Empty
    /// means the producer cannot keep up, whether that is the decoder or the
    /// bytes behind it; full means presentation is the only thing in the way.
    ///
    /// A converter held at a full channel has already counted the picture it is
    /// trying to place, so the reading is kept inside the depth it is drawn against.
    pub fn buffer_counter(&self) -> Arc<AtomicUsize> {
        self.filled.clone()
    }

    pub fn filled(&self) -> usize {
        self.filled.load(Ordering::Relaxed).min(self.depth)
    }
    /// Generation of the most recent rewind or seek; frames from earlier
    /// generations are stale.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn play(&self) {
        let _ = self.commands.send(Command::Play);
    }
    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }
    pub fn rewind(&mut self) {
        self.generation += 1;
        let _ = self.commands.send(Command::Rewind);
    }
    pub fn seek(&mut self, target: Duration) {
        self.generation += 1;
        let _ = self.commands.send(Command::Seek(target));
    }
    /// Take the next event, counting it out of the queue the fill display reads.
    pub fn poll(&self) -> Option<Event> {
        loop {
            let (generation, event) = match self.events.try_recv() {
                Ok(item) => item,
                Err(TryRecvError::Empty) => return None,
                // Workers leave only on Stop, which this handle sends from Drop.
                // A closed channel while it is still polled means they panicked:
                // say so once instead of waiting for pictures that cannot come.
                Err(TryRecvError::Disconnected) => {
                    return (!self.stopped.replace(true))
                        .then(|| Event::Error("video playback worker stopped unexpectedly".into()));
                }
            };
            let _ = self
                .filled
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(1))
                });
            // A queued decoder or converter refusal belongs to its navigation
            // request. It must not terminate a newer seek or rewind.
            if generation < self.generation && matches!(&event, Event::Error(_)) {
                continue;
            }
            return Some(event);
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        let deadline = Instant::now() + Duration::from_secs(2);
        if let Some(thread) = self.decoder.take() {
            while !thread.is_finished() && Instant::now() < deadline {
                while self.events.try_recv().is_ok() {}
                thread::sleep(Duration::from_micros(200));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
            // A decoder blocked in a read from a stalled mount cannot be
            // interrupted by the stop flag. Detach it rather than hanging the
            // window/process forever; its reader is released when the read
            // finally returns.
        }
        if let Some(thread) = self.converter.take() {
            while !thread.is_finished() && Instant::now() < deadline {
                while self.events.try_recv().is_ok() {}
                thread::sleep(Duration::from_millis(1));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

struct Worker<R> {
    cache_packets: CachePackets,
    indexed_count: usize,
    reader: NativeReader<R>,
    commands: Receiver<Command>,
    stages: SyncSender<Stage>,
    playing: bool,
    ended: bool,
    generation: u64,
    pending: Option<Stage>,
}

impl<R: BufRead + Seek> Worker<R> {
    fn new(
        reader: NativeReader<R>,
        commands: Receiver<Command>,
        stages: SyncSender<Stage>,
        first: Option<RawFrame>,
        cache_packets: CachePackets,
    ) -> Self {
        let indexed_count = reader.cache_packet_count();
        let mut worker = Self {
            cache_packets,
            indexed_count,
            reader,
            commands,
            stages,
            playing: true,
            ended: false,
            generation: 0,
            pending: None,
        };
        // The reader already holds its first frame converted.
        worker.pending = Some(
            worker.stage(first.unwrap_or_else(|| RawFrame::Rgb(worker.reader.rgb().to_vec()))),
        );
        worker
    }
    fn sync_cache_packets(&mut self) {
        let current = self.reader.cache_packet_count();
        // Coalesce progressive cluster index updates geometrically so a long
        // streaming WebM with thousands of clusters does not rebuild O(C * N)
        // cache packet vectors on the decode thread.
        let fully_done = !self.reader.seekable() || self.ended;
        if current != self.indexed_count
            && (self.indexed_count == 0
                || fully_done
                || current < self.indexed_count
                || current >= self.indexed_count.saturating_add(256).max(self.indexed_count * 5 / 4))
        {
            let snapshot: Arc<[(u64, u64, Duration, Duration)]> =
                Arc::from(self.reader.cache_packets());
            *self
                .cache_packets
                .write()
                .unwrap_or_else(|p| p.into_inner()) = snapshot;
            self.indexed_count = current;
        }
    }
    fn stage(&mut self, raw: RawFrame) -> Stage {
        self.sync_cache_packets();
        Stage::Raw {
            raw,
            dimensions: self.reader.dimensions(),
            period: self.reader.frame_period(),
            interval: self.reader.frame_interval(),
            pts: self.reader.current_pts(),
            generation: self.generation,
            rotation: self.reader.rotation(),
        }
    }
    fn decode_next(&mut self) -> Stage {
        match self.reader.read_frame_raw() {
            Ok(Some(raw)) => self.stage(raw),
            Ok(None) => {
                self.sync_cache_packets();
                self.ended = true;
                Stage::Event(Event::Ended(self.generation), self.generation)
            }
            Err(error) => {
                self.sync_cache_packets();
                self.ended = true;
                Stage::Event(Event::Error(error.to_string()), self.generation)
            }
        }
    }
    /// Drain all queued commands, coalescing superseded `Seek` and `Rewind`
    /// operations so a burst of timeline scrubbing only decodes the final GOP
    /// while preserving exact `generation` and `playing` state transitions.
    fn drain_commands(&mut self, first: Option<Command>) -> bool {
        enum DeferredNav {
            Rewind,
            Seek(Duration),
        }
        let mut nav: Option<DeferredNav> = None;
        let mut next = first;
        loop {
            let cmd = match next.take() {
                Some(c) => c,
                None => match self.commands.try_recv() {
                    Ok(c) => c,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return false,
                },
            };
            match cmd {
                Command::Play => self.playing = true,
                Command::Pause => self.playing = false,
                Command::Rewind => {
                    self.generation += 1;
                    self.playing = true;
                    self.ended = false;
                    nav = Some(DeferredNav::Rewind);
                }
                Command::Seek(target) => {
                    self.generation += 1;
                    self.ended = false;
                    nav = Some(DeferredNav::Seek(target));
                }
                Command::StageReady => {}
                Command::Stop => return false,
            }
        }
        match nav {
            Some(DeferredNav::Rewind) => {
                self.pending = Some(match self.reader.rewind() {
                    Ok(()) => self.decode_next(),
                    Err(error) => {
                        self.ended = true;
                        Stage::Event(Event::Error(error.to_string()), self.generation)
                    }
                });
            }
            Some(DeferredNav::Seek(target)) => {
                // Preserve the normal GPU plane path for the target picture.
                self.pending = Some(match self.reader.seek_raw(target) {
                    Ok(Some(raw)) => self.stage(raw),
                    Ok(None) => {
                        self.sync_cache_packets();
                        self.ended = true;
                        Stage::Event(Event::Ended(self.generation), self.generation)
                    }
                    Err(error) => {
                        self.sync_cache_packets();
                        self.ended = true;
                        Stage::Event(Event::Error(error.to_string()), self.generation)
                    }
                });
            }
            None => {}
        }
        true
    }
    fn run(mut self) {
        loop {
            // Drain every waiting command before doing any more work.
            if !self.drain_commands(None) {
                return;
            }
            if let Some(stage) = self.pending.take() {
                match self.stages.try_send(stage) {
                    Ok(()) => {}
                    Err(TrySendError::Full(stage)) => {
                        // Converter is busy: keep the stage and wait for a command or a slot.
                        self.pending = Some(stage);
                        match self.commands.recv_timeout(Duration::from_millis(2)) {
                            Ok(command) => {
                                if !self.drain_commands(Some(command)) {
                                    return;
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
                continue;
            }
            if self.playing && !self.ended {
                self.pending = Some(self.decode_next());
                continue;
            }
            // Nothing to do until the window says so.
            match self.commands.recv() {
                Ok(command) => {
                    if !self.drain_commands(Some(command)) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod precision_tests {
    use super::*;
    #[test]
    fn alpha_converter_rotates_all_channels_and_counts_source_opacity_storage() {
        for layout in ["gray","420","444","rgb"] {
            for depth in [8,10,12,16] {
                let path=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/playback-errors/ffv1-alpha-{layout}-{depth}-coder1-v1.mkv"));
                let mut reader=NativeReader::software(std::io::Cursor::new(std::fs::read(path).unwrap()),32<<20).unwrap();
                let Some(RawFrame::Planar(p))=reader.read_frame_raw().unwrap() else {panic!("alpha raw frame")};
                for rotation in [0,90,180,270] {
                    let upright=p.rotated(rotation).unwrap();let mut expected=Vec::new();upright.to_rgba(&mut expected,1024).unwrap();
                    let Pixels::Rgba(actual)=into_pixels(RawFrame::Planar(p.clone()),rotation,1024,None).unwrap() else {panic!("alpha lost in converter")};
                    assert_eq!(actual,expected);
                }
                if depth==16 && layout=="rgb" {
                    let bytes=p.frame.data.len()+p.alpha.as_ref().unwrap().len();
                    assert!(bytes>p.frame.width*p.frame.height*7);
                    let error=into_pixels(RawFrame::Planar(p),0,bytes-1,None).err().unwrap();
                    assert!(error.to_string().contains("source-depth frame exceeds presentation budget"));
                }
            }
        }
    }

    #[test]
    fn identity_rgb_frames_use_rgb_presentation_without_yuv_shader() {
        for depth in [8, 10, 12] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/playback-errors/av1-rgb-depth{depth}.mp4"));
            let mut reader = NativeReader::software(
                std::io::Cursor::new(std::fs::read(path).unwrap()), 32 << 20).unwrap();
            let Some(RawFrame::Planar(packed)) = reader.read_frame_raw().unwrap() else {
                panic!("identity RGB lost its tagged precision");
            };
            for rotation in [0, 90, 180, 270] {
                let mut expected = Vec::new();
                packed.rotated(rotation).unwrap().to_rgb(&mut expected, 32 << 20).unwrap();
                let pixels = into_pixels(RawFrame::Planar(Arc::clone(&packed)), rotation, 32 << 20, None).unwrap();
                let Pixels::Rgb(actual) = pixels else { panic!("identity RGB sent to YUV shader"); };
                assert_eq!(actual, expected, "depth {depth}, rotation {rotation}");
            }
        }
    }
    #[test]
    fn source_precision_queue_honours_byte_budget_even_at_large_frames() {
        let bytes = 3840usize * 2160 * 6;
        for period in [
            Duration::ZERO,
            Duration::from_millis(8),
            Duration::from_millis(33),
        ] {
            let depth = queue_depth(period, bytes);
            assert_eq!(depth, 1);
            assert!(depth * bytes <= QUEUE_BYTES);
        }
        assert_eq!(queue_depth(Duration::from_millis(33), 3840 * 2160 * 3), 2);
    }
    #[test]
    fn playback_keeps_source_precision_and_rotation_for_gpu() {
        use crate::playback_native::{AvcColour, PackedPlanar};
        let colour = AvcColour {
            kr: 0.2126,
            kb: 0.0722,
            full: false,
        };
        for depth in [10, 12, 16] {
            let scale = 1u16 << (depth - 8);
            let mut data = Vec::new();
            for value in [
                17 * scale + 1,
                18 * scale + 2,
                19 * scale + 3,
                20 * scale + 1,
                128 * scale + 1,
                128 * scale + 2,
            ] {
                data.extend(value.to_le_bytes());
            }
            let frame = Arc::new(
                PackedPlanar::new(
                    crate::native_geometry::GeometryFrame {
                        width: 2,
                        height: 2,
                        subsampling: Some([2, 2]),
                        data,
                    },
                    depth,
                    colour,
                )
                .unwrap(),
            );
            let output = into_pixels(RawFrame::Planar(frame.clone()), 0, 1024, None).unwrap();
            let Pixels::Packed(preserved, None) = output else {
                panic!("precision was converted on CPU");
            };
            assert!(Arc::ptr_eq(&frame, &preserved));
            // GPU rotation is carried by Frame::rotation. Conversion must keep
            // the original allocation and precision for every quarter turn.
            for rotation in [90, 180, 270] {
                let output = into_pixels(RawFrame::Planar(frame.clone()), rotation, 1024, None).unwrap();
                let Pixels::Packed(preserved, None) = output else {
                    panic!("rotation narrowed samples");
                };
                assert!(Arc::ptr_eq(&frame, &preserved));
                assert_eq!(preserved.depth, depth);
                assert_eq!(preserved.frame.data, frame.frame.data);
            }
        }
    }
    #[test]
    fn decoded_main10_picture_reaches_gpu_without_narrowing() {
        let mut reader = NativeReader::software(
            std::io::Cursor::new(include_bytes!(
                "../../../tests/fixtures/hevc/main10-ipb.mp4"
            )),
            64 * 1024 * 1024,
        )
        .unwrap();
        let raw = reader.read_frame_raw().unwrap().unwrap();
        let pixels = into_pixels(raw, 0, 64 * 1024 * 1024, None).unwrap();
        let Pixels::Packed(picture, _) = pixels else {
            panic!("Main10 must stay planar at source precision");
        };
        assert_eq!(picture.depth, 10);
        assert!(
            picture
                .frame
                .data
                .as_chunks::<2>().0.iter()
                .any(|sample| u16::from_le_bytes([sample[0], sample[1]]) & 3 != 0)
        );
    }
}
