use std::error::Error;
use std::io;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audioadapter_buffers::direct::InterleavedSlice;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, SupportedBufferSize,
};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, Resizable, SincInterpolationParameters,
    WindowFunction,
};

use crate::settings::PlaybackMode;

const INPUT_RATE: usize = 48_000;
const BUFFER_FRAMES: usize = 256;
const CUSHION_MS: usize = 10;
const RESERVE_MARGIN: Duration = Duration::from_millis(10);
const RESERVE_FLOOR: usize = INPUT_RATE * 20 / 1000;
const SMOOTH_RESERVE_FLOOR: usize = INPUT_RATE * 200 / 1000;
const RESERVE_CEILING: usize = INPUT_RATE * 250 / 1000;
const TRIM_SLACK: usize = INPUT_RATE * 100 / 1000;
const STARTUP_GRACE: Duration = Duration::from_secs(1);
const LATENESS_BUCKET_SECS: u64 = 10;
const TARGET_FALL_FRAMES_PER_SEC: i128 = INPUT_RATE as i128 * 3 / 1000;
const MAX_DRIFT: f64 = 0.005;
// Keeps video delayed during short gaps while the audio queue refills.
const VIDEO_DELAY_HOLD: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Readings {
    pub available: bool,
    pub unavailable: bool,
    pub figures: Option<Figures>,
}

#[derive(Clone, Copy)]
pub struct Figures {
    pub stream_id: usize,
    pub depth_ms: f32,
    pub underruns: u32,
}

#[derive(Default)]
struct Session {
    mode: AtomicU8,
    mode_changed: tokio::sync::Notify,
    startup_trim_reserve: AtomicUsize,
    writer: Mutex<Writer>,
    stopped: AtomicBool,
    stream_id: AtomicUsize,
    target: AtomicUsize,
    discard_before: AtomicUsize,
    depth_ms: AtomicU32,
    output_latency_ns: AtomicI64,
    underruns: AtomicU32,
    reported: AtomicBool,
}

impl Session {
    fn new(mode: PlaybackMode) -> Self {
        Self {
            mode: AtomicU8::new(mode as u8),
            ..Self::default()
        }
    }

    fn mode(&self) -> PlaybackMode {
        match self.mode.load(Relaxed) {
            n if n == PlaybackMode::Fast as u8 => PlaybackMode::Fast,
            n if n == PlaybackMode::Smooth as u8 => PlaybackMode::Smooth,
            _ => PlaybackMode::Balanced,
        }
    }

    fn reserve_floor(&self) -> usize {
        match self.mode() {
            PlaybackMode::Fast | PlaybackMode::Balanced => RESERVE_FLOOR,
            PlaybackMode::Smooth => SMOOTH_RESERVE_FLOOR,
        }
    }
}

#[derive(Default)]
struct Writer {
    producer: Option<Producer<[f32; 2]>>,
    pending: Option<Consumer<[f32; 2]>>,
    attempted: Option<Instant>,
    next_pts: Option<Duration>,
    lateness: ArrivalLateness,
    written: usize,
}

#[derive(Default)]
struct ArrivalLateness {
    start: Option<Instant>,
    bucket: u64,
    current: LatenessBucket,
    previous: LatenessBucket,
    last_elapsed: Duration,
    last_block: Option<usize>,
    block_reserve: usize,
    // Scale by nanoseconds per second to retain fractional frames between arrivals.
    target: i128,
}

struct LatenessBucket {
    min: i128,
    max: i128,
}

impl Default for LatenessBucket {
    fn default() -> Self {
        Self {
            min: i128::MAX,
            max: i128::MIN,
        }
    }
}

impl ArrivalLateness {
    fn reserve(&self, floor: usize) -> usize {
        ((self.target / 1_000_000_000) as usize)
            .max(floor + self.block_reserve)
            .min(RESERVE_CEILING)
    }

    fn observe(
        &mut self,
        arrival: Instant,
        pts: Duration,
        block_frames: usize,
        floor: usize,
    ) -> usize {
        let elapsed = arrival.saturating_duration_since(*self.start.get_or_insert(arrival));
        // Concealing a burst loss decodes one long block, which is not a longer packet size.
        let packet_frames = block_frames.min(self.last_block.unwrap_or(block_frames));
        self.last_block = Some(block_frames);
        // Playback steers the average depth, so longer blocks need more reserve at the trough.
        // At the 20 ms floor, the extra 20% keeps two 120 ms blocks below the trim threshold
        // when priming.
        self.block_reserve = packet_frames.saturating_sub(RESERVE_FLOOR) * 6 / 5;
        // The jitter buffer releases a burst of queued audio at startup.
        if elapsed < STARTUP_GRACE {
            return self.reserve(floor);
        }
        let bucket = elapsed.as_secs() / LATENESS_BUCKET_SECS;
        if bucket != self.bucket {
            let current = std::mem::take(&mut self.current);
            self.previous = if bucket == self.bucket + 1 {
                current
            } else {
                LatenessBucket::default()
            };
            self.bucket = bucket;
        }

        // The spread is independent of the offset between the arrival and PTS clocks.
        let lateness = elapsed.as_nanos() as i128 - pts.as_nanos() as i128;
        self.current.min = self.current.min.min(lateness);
        self.current.max = self.current.max.max(lateness);
        let min = self.current.min.min(self.previous.min);
        let max = self.current.max.max(self.previous.max);
        const NANOS_PER_SEC: i128 = 1_000_000_000;
        let target = ((max - min + RESERVE_MARGIN.as_nanos() as i128) * INPUT_RATE as i128)
            .max(RESERVE_FLOOR as i128 * NANOS_PER_SEC)
            + self.block_reserve as i128 * NANOS_PER_SEC;
        let target = target.min(RESERVE_CEILING as i128 * NANOS_PER_SEC);
        let fall = elapsed.saturating_sub(self.last_elapsed).as_nanos() as i128
            * TARGET_FALL_FRAMES_PER_SEC;
        self.target = target.max(self.target - fall);
        self.last_elapsed = elapsed;
        self.reserve(floor)
    }
}

enum Request {
    Open(Arc<Session>),
    Stop(Arc<Session>),
    Failed(usize, cpal::Error),
    Started(usize),
    Quit,
}

#[derive(Default)]
struct Output {
    input: Option<AudioInput>,
    suspended: bool,
    mode: PlaybackMode,
}

pub struct Audio {
    gain: Arc<AtomicU32>,
    current: Mutex<Output>,
    requests: Sender<Request>,
    worker: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn new(volume: f32, muted: bool) -> io::Result<Self> {
        Self::with_redraw(volume, muted, PlaybackMode::default(), || {})
    }

    pub(crate) fn with_redraw(
        volume: f32,
        muted: bool,
        mode: PlaybackMode,
        redraw: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, receiver) = mpsc::channel();
        let gain = Arc::new(AtomicU32::default());
        let output_gain = Arc::clone(&gain);
        let errors = requests.clone();
        let worker = thread::Builder::new()
            .name("audio".into())
            .spawn(move || run(receiver, errors, output_gain, redraw))?;
        let audio = Self {
            gain,
            current: Mutex::new(Output {
                mode,
                ..Output::default()
            }),
            requests,
            worker: Some(worker),
        };
        audio.set_gain(volume, muted);
        Ok(audio)
    }

    pub fn set_gain(&self, volume: f32, muted: bool) {
        let gain = if muted || !volume.is_finite() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.gain.store(gain.to_bits(), Relaxed);
    }

    pub(crate) fn set_mode(&self, mode: PlaybackMode) {
        let mut current = self.current.lock().unwrap();
        current.mode = mode;
        if let Some(input) = &current.input
            && input.session.mode.swap(mode as u8, Relaxed) != mode as u8
        {
            input.session.mode_changed.notify_one();
        }
    }

    /// Owns playback for one receiver session. Callbacks can clone its input.
    pub fn start(&self) -> AudioStream {
        let mut current = self.current.lock().unwrap();
        let input = AudioInput {
            session: Arc::new(Session::new(current.mode)),
            requests: self.requests.clone(),
        };
        input.session.stopped.store(current.suspended, Release);
        if let Some(previous) = current.input.replace(input.clone()) {
            previous.stop();
        }
        AudioStream(input)
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn set_suspended(&self, suspended: bool) {
        let mut current = self.current.lock().unwrap();
        current.suspended = suspended;
        if suspended && let Some(input) = &current.input {
            input.stop();
        }
    }

    pub fn readings(&self) -> Readings {
        let current = self.current.lock().unwrap();
        let Some(input) = &current.input else {
            return Readings::default();
        };
        if input.session.stopped.load(Acquire) {
            return Readings::default();
        }
        let session = &input.session;
        let stream_id = session.stream_id.load(Acquire);
        let unavailable = session.reported.load(Relaxed);
        let available = stream_id != 0 && !unavailable;
        Readings {
            available,
            unavailable,
            figures: available.then(|| Figures {
                stream_id,
                depth_ms: f32::from_bits(session.depth_ms.load(Relaxed)),
                underruns: session.underruns.load(Relaxed),
            }),
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if let Some(input) = self.current.get_mut().unwrap().input.take() {
            input.stop();
        }
        let _ = self.requests.send(Request::Quit);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Dropping the stream stops playback, including writes from outstanding input clones.
pub struct AudioStream(AudioInput);

impl std::ops::Deref for AudioStream {
    type Target = AudioInput;

    fn deref(&self) -> &AudioInput {
        &self.0
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
pub struct AudioInput {
    session: Arc<Session>,
    requests: Sender<Request>,
}

impl AudioInput {
    pub(crate) fn mode(&self) -> PlaybackMode {
        self.session.mode()
    }

    pub(crate) async fn mode_changed(&self) {
        self.session.mode_changed.notified().await;
    }

    pub(crate) fn output_latency_ns(&self) -> i64 {
        if self.session.stopped.load(Acquire) || self.session.stream_id.load(Acquire) == 0 {
            return 0;
        }
        self.session.output_latency_ns.load(Relaxed)
    }

    /// Accepts native-endian, interleaved stereo f32 PCM at 48 kHz.
    /// The PTS is the presentation time of the first frame in the buffer.
    pub fn write_pcm(&self, samples: &[f32], pts: Option<Duration>) {
        let (frames, remainder) = samples.as_chunks::<2>();
        if frames.is_empty() || !remainder.is_empty() {
            return;
        }
        let arrival = Instant::now();
        let mut writer = self.session.writer.lock().unwrap();
        if self.session.stopped.load(Acquire) {
            return;
        }
        if writer.producer.as_ref().is_none_or(Producer::is_abandoned) {
            if writer
                .attempted
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
            {
                return;
            }
            let (producer, consumer) = RingBuffer::new(INPUT_RATE);
            *writer = Writer {
                producer: Some(producer),
                pending: Some(consumer),
                attempted: Some(Instant::now()),
                ..Writer::default()
            };
            self.session.discard_before.store(0, Release);
            if self
                .requests
                .send(Request::Open(Arc::clone(&self.session)))
                .is_err()
            {
                return;
            }
        }
        writer.write(&self.session, frames, pts, arrival);
    }

    pub fn stop(&self) {
        if !self.session.stopped.swap(true, Release) {
            *self.session.writer.lock().unwrap() = Writer::default();
            let _ = self.requests.send(Request::Stop(Arc::clone(&self.session)));
        }
    }
}

impl Writer {
    fn write(
        &mut self,
        session: &Session,
        frames: &[[f32; 2]],
        pts: Option<Duration>,
        arrival: Instant,
    ) {
        // A seek or gap invalidates audio queued on the preceding timeline.
        if let (Some(expected), Some(actual)) = (self.next_pts, pts)
            && expected.abs_diff(actual) >= Duration::from_millis(CUSHION_MS as u64)
        {
            self.lateness = ArrivalLateness::default();
            session.discard_before.store(self.written, Release);
        }
        let floor = session.reserve_floor();
        let target = match pts {
            Some(pts) => self.lateness.observe(arrival, pts, frames.len(), floor),
            None => self.lateness.reserve(floor),
        };
        session.target.store(target, Relaxed);
        self.next_pts = pts.and_then(|at| {
            at.checked_add(Duration::from_secs_f64(
                frames.len() as f64 / INPUT_RATE as f64,
            ))
        });
        let producer = self.producer.as_mut().unwrap();
        let (pushed, remainder) = producer.push_partial_slice(frames);
        self.written += pushed.len();
        if session.stream_id.load(Relaxed) == 0 {
            // PCM can queue at the old target before the device calls render.
            let queued = producer.buffer().capacity() - producer.slots();
            session
                .startup_trim_reserve
                .fetch_max(target.min(queued), Relaxed);
        }
        if !remainder.is_empty() {
            // When a device wakes after the ring fills, resume with live audio.
            session.discard_before.store(self.written, Release);
        }
    }
}

fn run(
    requests: Receiver<Request>,
    errors: Sender<Request>,
    gain: Arc<AtomicU32>,
    redraw: impl Fn(),
) {
    let mut playing: Option<(Arc<Session>, Stream)> = None;
    let mut stream_id = 0;
    loop {
        let request = if playing
            .as_ref()
            .is_some_and(|(s, _)| s.stream_id.load(Acquire) == 0)
        {
            requests.recv_timeout(START_TIMEOUT)
        } else {
            requests.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match request {
            Ok(Request::Open(session)) => {
                let Some(consumer) = session.writer.lock().unwrap().pending.take() else {
                    continue;
                };
                drop(playing.take());
                stream_id += 1;
                session.underruns.store(0, Relaxed);
                match open(&session, consumer, &gain, &errors, stream_id) {
                    Ok(stream) => playing = Some((session, stream)),
                    Err(error) => report(&session, error, &redraw),
                }
            }
            Ok(Request::Stop(session)) => {
                if playing
                    .as_ref()
                    .is_some_and(|(s, _)| Arc::ptr_eq(s, &session))
                {
                    playing = None;
                }
                redraw();
            }
            Ok(Request::Failed(id, error)) if id == stream_id => {
                if let Some((session, stream)) = playing.take() {
                    drop(stream);
                    report(&session, error, &redraw);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if playing
                    .as_ref()
                    .is_some_and(|(s, _)| s.stream_id.load(Acquire) == 0)
                    && let Some((session, stream)) = playing.take()
                {
                    drop(stream);
                    report(&session, "playback did not start", &redraw);
                }
            }
            Ok(Request::Started(id)) if id == stream_id => redraw(),
            Ok(Request::Started(_) | Request::Failed(..)) => {}
            Ok(Request::Quit) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn report(session: &Session, error: impl std::fmt::Display, redraw: &impl Fn()) {
    session.stream_id.store(0, Release);
    if !session.stopped.load(Relaxed) && !session.reported.swap(true, Relaxed) {
        eprintln!("Audio output: {error}");
        redraw();
    }
}

struct Playback {
    session: Arc<Session>,
    stream_id: usize,
    consumer: Consumer<[f32; 2]>,
    gain: Arc<AtomicU32>,
    previous_gain: f32,
    started: bool,
    priming: bool,
    smoothed_depth: Option<f64>,
    trim_reserve: usize,
    pcm_ends_at: Option<cpal::StreamInstant>,
    read: usize,
    channels: usize,
    base_ratio: f64,
    resampler: Async<f32>,
    input_frames: Vec<[f32; 2]>,
    output_frames: Vec<[f32; 2]>,
}

fn open(
    session: &Arc<Session>,
    consumer: Consumer<[f32; 2]>,
    gain: &Arc<AtomicU32>,
    errors: &Sender<Request>,
    stream_id: usize,
) -> Result<Stream, Box<dyn Error>> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no default output device")?;
    let supported = device.default_output_config()?;
    let mut config = supported.config();
    if let SupportedBufferSize::Range { min, max } = *supported.buffer_size() {
        let frames =
            (u64::from(config.sample_rate) * BUFFER_FRAMES as u64 / INPUT_RATE as u64) as u32;
        config.buffer_size = BufferSize::Fixed(frames.clamp(min, max));
    }
    let mut playback = Playback::new(
        session,
        consumer,
        gain,
        stream_id,
        config.sample_rate,
        usize::from(config.channels),
    )?;
    let errors = errors.clone();
    let started = errors.clone();
    let error_session = Arc::clone(session);
    let mut failed = false;
    let error = move |error: cpal::Error| match error.kind() {
        ErrorKind::Xrun => {
            error_session.underruns.fetch_add(1, Relaxed);
        }
        ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => {}
        _ if !failed => {
            failed = true;
            let _ = errors.send(Request::Failed(stream_id, error));
        }
        _ => {}
    };
    macro_rules! build {
        ($sample:ty) => {
            device.build_output_stream(
                config,
                move |data: &mut [$sample], info| {
                    let was_started = playback.started;
                    let written = playback.render(data);
                    playback.update_output_latency(
                        info.timestamp(),
                        data.len() / playback.channels,
                        written,
                        config.sample_rate,
                    );
                    if !was_started && playback.started {
                        let _ = started.send(Request::Started(stream_id));
                    }
                },
                error,
                Some(START_TIMEOUT),
            )
        };
    }
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I24 => build!(cpal::I24),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U24 => build!(cpal::U24),
        SampleFormat::U32 => build!(u32),
        SampleFormat::U64 => build!(u64),
        format => return Err(format!("unsupported audio output format {format}").into()),
    }?;
    stream.play()?;
    Ok(stream)
}

impl Playback {
    fn new(
        session: &Arc<Session>,
        consumer: Consumer<[f32; 2]>,
        gain: &Arc<AtomicU32>,
        stream_id: usize,
        rate: u32,
        channels: usize,
    ) -> Result<Self, Box<dyn Error>> {
        let base_ratio = f64::from(rate) / INPUT_RATE as f64;
        let filter = SincInterpolationParameters::new(96, WindowFunction::BlackmanHarris2);
        let resampler = Async::<f32>::new_sinc(
            base_ratio,
            // The reciprocal limit must include the full downward correction after rounding.
            (1.0 / (1.0 - MAX_DRIFT)).next_up(),
            &filter,
            BUFFER_FRAMES,
            2,
            FixedAsync::Output,
        )?;
        Ok(Self {
            session: Arc::clone(session),
            stream_id,
            consumer,
            gain: Arc::clone(gain),
            started: false,
            previous_gain: f32::from_bits(gain.load(Relaxed)),
            priming: true,
            smoothed_depth: None,
            trim_reserve: 0,
            pcm_ends_at: None,
            read: 0,
            channels,
            base_ratio,
            input_frames: vec![[0.0; 2]; resampler.input_frames_max()],
            output_frames: vec![[0.0; 2]; resampler.output_frames_max()],
            resampler,
        })
    }

    fn skip(&mut self, count: usize) {
        self.consumer
            .read_chunk(count)
            .expect("queued frames")
            .commit(count);
        self.read += count;
        self.resampler.reset();
        self.smoothed_depth = None;
    }

    fn render<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T]) -> usize {
        data.fill(T::EQUILIBRIUM);
        let frames = data.len() / self.channels;
        if frames == 0 || self.session.stopped.load(Relaxed) {
            return 0;
        }
        let discard = self
            .session
            .discard_before
            .load(Acquire)
            .saturating_sub(self.read);
        if discard > 0 {
            self.skip(discard);
            self.priming = true;
        }
        let mut fill = self.consumer.slots();
        let expected = (frames as f64 / self.base_ratio).ceil() as usize;
        let reserve = self
            .session
            .target
            .load(Relaxed)
            .max(self.session.reserve_floor())
            .min(INPUT_RATE.saturating_sub(expected));
        let desired = reserve + expected;
        // Protect the old reserve until the resampler actually drains it.
        let depth = self.smoothed_depth.map_or_else(
            || fill.saturating_sub(expected),
            |depth| depth.ceil() as usize,
        );
        if !self.started {
            self.trim_reserve = self
                .trim_reserve
                .max(self.session.startup_trim_reserve.swap(0, Relaxed));
        }
        self.trim_reserve = reserve.max(self.trim_reserve.min(depth));
        let trim_to = self.trim_reserve + expected;
        if fill > trim_to + TRIM_SLACK {
            self.skip(fill - trim_to);
            fill = trim_to;
        }
        if self.priming && fill < desired {
            self.publish_depth();
            return 0;
        }
        self.priming = false;
        let depth = fill.saturating_sub(expected) as f64;
        let smoothed = self.smoothed_depth.get_or_insert(depth);
        let seconds = frames as f64 / (self.base_ratio * INPUT_RATE as f64);
        *smoothed += (depth - *smoothed) * (1.0 - (-seconds).exp());
        let adjustment = ratio_adjustment(*smoothed, reserve.max(1));
        let gain = f32::from_bits(self.gain.load(Relaxed));
        let gain_step = (gain - self.previous_gain) / frames as f32;
        let mut rendered = 0;
        for chunk in data.chunks_mut(BUFFER_FRAMES * self.channels) {
            let count = chunk.len() / self.channels;
            self.resampler
                .set_chunk_size(count)
                .expect("output block size");
            self.resampler
                .set_resample_ratio_relative(1.0 + adjustment, true)
                .expect("bounded drift");
            let needed = self.resampler.input_frames_next();
            if self.consumer.slots() < needed {
                self.session.underruns.fetch_add(1, Relaxed);
                self.resampler.reset();
                self.priming = true;
                self.smoothed_depth = None;
                break;
            }
            let _ = self
                .consumer
                .pop_partial_slice(&mut self.input_frames[..needed]);
            self.read += needed;
            let input = InterleavedSlice::new(self.input_frames.as_flattened(), 2, needed)
                .expect("input block size");
            let mut output =
                InterleavedSlice::new_mut(self.output_frames.as_flattened_mut(), 2, count)
                    .expect("output block size");
            let (_, written) = self
                .resampler
                .process_into_buffer(&input, &mut output, None)
                .expect("resampler buffer sizes");
            rendered += written;
            for (frame, &[left, right]) in chunk
                .chunks_exact_mut(self.channels)
                .zip(&self.output_frames[..written])
            {
                self.previous_gain += gain_step;
                if let [mono] = frame {
                    *mono = T::from_sample(
                        ((left + right) * 0.5 * self.previous_gain).clamp(-1.0, 1.0),
                    );
                } else {
                    frame[0] = T::from_sample((left * self.previous_gain).clamp(-1.0, 1.0));
                    frame[1] = T::from_sample((right * self.previous_gain).clamp(-1.0, 1.0));
                }
            }
            if !self.started {
                self.started = true;
                self.session.reported.store(false, Relaxed);
                self.session.stream_id.store(self.stream_id, Release);
            }
        }
        self.previous_gain = gain;
        self.publish_depth();
        rendered
    }

    fn update_output_latency(
        &mut self,
        stamp: cpal::OutputStreamTimestamp,
        frames: usize,
        written: usize,
        rate: u32,
    ) {
        let duration = |frames: usize| Duration::from_secs_f64(frames as f64 / f64::from(rate));
        let latency = stamp.playback - stamp.callback;
        // AAudio falls back to the current time when it has no hardware timestamp.
        if written > 0 && (!cfg!(target_os = "android") || latency >= duration(frames)) {
            self.pcm_ends_at = stamp.playback.checked_add(duration(written));
            // An underrun can clear the depth even when the callback plays some PCM.
            if let Some(depth) = self.smoothed_depth {
                let reserve = Duration::from_secs_f64(depth / INPUT_RATE as f64);
                self.session.output_latency_ns.store(
                    i64::try_from(latency.as_nanos() + reserve.as_nanos()).unwrap_or_default(),
                    Relaxed,
                );
            }
        } else if written == 0
            && self
                .pcm_ends_at
                .is_none_or(|end| stamp.callback - end >= VIDEO_DELAY_HOLD)
        {
            self.session.output_latency_ns.store(0, Relaxed);
        }
    }

    fn publish_depth(&self) {
        let depth_ms = self.consumer.slots() as f32 * 1000.0 / INPUT_RATE as f32;
        self.session.depth_ms.store(depth_ms.to_bits(), Relaxed);
    }
}

fn ratio_adjustment(depth: f64, target: usize) -> f64 {
    ((1.0 - depth / target as f64) * 0.02).clamp(-MAX_DRIFT, MAX_DRIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_arrivals_keep_the_reserve_at_the_floor() {
        let start = Instant::now();
        let mut lateness = ArrivalLateness::default();
        for ms in (0..=21_000).step_by(20) {
            let elapsed = Duration::from_millis(ms);
            let pts = Duration::MAX - Duration::from_secs(30) + elapsed;
            assert_eq!(
                lateness.observe(start + elapsed, pts, 960, RESERVE_FLOOR),
                RESERVE_FLOOR
            );
        }
    }

    #[test]
    fn the_reserve_falls_gradually_after_a_late_arrivals_bucket_expires() {
        let start = Instant::now();
        let mut lateness = ArrivalLateness::default();
        let mut observe = |arrival, pts| {
            lateness.observe(
                start + Duration::from_millis(arrival),
                Duration::from_millis(pts),
                960,
                RESERVE_FLOOR,
            )
        };
        let raised = INPUT_RATE * 70 / 1000;
        assert_eq!(observe(0, 0), RESERVE_FLOOR);
        assert_eq!(observe(1_000, 1_000), RESERVE_FLOOR);
        assert_eq!(observe(9_980, 9_920), raised);
        assert_eq!(observe(10_000, 10_000), raised);
        assert_eq!(observe(19_980, 19_980), raised);
        for ms in (20_000..=37_000).step_by(20) {
            let fall = ((ms - 19_980) * INPUT_RATE as u64 * 3).div_ceil(1_000_000);
            let expected = raised.saturating_sub(fall as usize).max(RESERVE_FLOOR);
            assert_eq!(observe(ms, ms), expected, "arrival at {ms} ms");
        }
        assert_eq!(observe(37_060, 37_000), raised);
        assert_eq!(observe(58_000, 58_000), RESERVE_FLOOR);
    }

    #[test]
    fn startup_burst_does_not_contribute_to_lateness() {
        let start = Instant::now();
        let mut lateness = ArrivalLateness::default();
        let mut observe = |arrival, pts| {
            lateness.observe(
                start + Duration::from_millis(arrival),
                Duration::from_millis(pts),
                960,
                RESERVE_FLOOR,
            )
        };
        assert_eq!(observe(0, 200), RESERVE_FLOOR);
        assert_eq!(observe(500, 400), RESERVE_FLOOR);
        assert_eq!(observe(980, 600), RESERVE_FLOOR);
        assert_eq!(observe(1_000, 1_000), RESERVE_FLOOR);
        assert_eq!(observe(1_020, 1_020), RESERVE_FLOOR);
    }

    #[test]
    fn the_reserve_uses_the_mode_floor_and_restarts_after_a_discontinuity() {
        for (mode, floor_ms) in [
            (PlaybackMode::Fast, 20),
            (PlaybackMode::Balanced, 20),
            (PlaybackMode::Smooth, 200),
        ] {
            let session = Session::new(mode);
            let (producer, _consumer) = RingBuffer::new(INPUT_RATE);
            let mut writer = Writer {
                producer: Some(producer),
                ..Writer::default()
            };
            let block = [[0.0; 2]; 960];
            let start = Instant::now();
            for (arrival_ms, pts_ms, target_ms) in [
                (0, 0, floor_ms),
                (1_000, 20, floor_ms),
                (1_020, 40, floor_ms),
                (1_320, 60, 250),
                (2_000, 3_000, floor_ms),
                (2_400, 3_020, floor_ms),
            ] {
                writer.write(
                    &session,
                    &block,
                    Some(Duration::from_millis(pts_ms)),
                    start + Duration::from_millis(arrival_ms),
                );
                assert_eq!(
                    session.target.load(Relaxed),
                    INPUT_RATE * target_ms / 1000,
                    "{mode:?} at {arrival_ms} ms"
                );
            }
            assert_eq!(session.discard_before.load(Relaxed), 4 * block.len());
        }
    }

    #[test]
    fn the_long_block_reserve_has_a_floor_a_ceiling_and_restarts_with_the_timeline() {
        let session = Session::default();
        let (producer, _consumer) = RingBuffer::new(INPUT_RATE);
        let mut writer = Writer {
            producer: Some(producer),
            ..Writer::default()
        };
        let block = [[0.0; 2]; INPUT_RATE * 120 / 1000];
        let start = Instant::now();
        let floor = INPUT_RATE * 140 / 1000;
        for (arrival_ms, pts_ms, target) in [
            (0, 0, floor),
            (1_000, 120, floor),
            (1_220, 240, INPUT_RATE * 230 / 1000),
            (1_440, 360, RESERVE_CEILING),
            (1_500, 500, floor),
            (1_900, 620, floor),
        ] {
            writer.write(
                &session,
                &block,
                Some(Duration::from_millis(pts_ms)),
                start + Duration::from_millis(arrival_ms),
            );
            assert_eq!(
                session.target.load(Relaxed),
                target,
                "arrival at {arrival_ms} ms"
            );
        }
    }

    #[test]
    fn a_live_floor_change_preserves_the_learned_jitter_reserve_without_pts() {
        let start = Instant::now();
        let mut estimate = ArrivalLateness::default();
        estimate.observe(start, Duration::ZERO, 960, RESERVE_FLOOR);
        estimate.observe(
            start + Duration::from_secs(1),
            Duration::from_secs(1),
            960,
            RESERVE_FLOOR,
        );
        let learned = estimate.observe(
            start + Duration::from_millis(1080),
            Duration::from_millis(1020),
            960,
            RESERVE_FLOOR,
        );
        assert_eq!(learned, INPUT_RATE * 70 / 1000);
        assert_eq!(estimate.reserve(SMOOTH_RESERVE_FLOOR), SMOOTH_RESERVE_FLOOR);
        assert_eq!(estimate.reserve(RESERVE_FLOOR), learned);
    }

    #[test]
    fn a_lone_long_block_adds_only_its_lateness() {
        let start = Instant::now();
        let mut lateness = ArrivalLateness::default();
        let mut target = 0;
        // A 100 ms block conceals five 20 ms packets, and the stream then continues as before.
        for (arrival_ms, pts_ms, frames) in [
            (0, 0, 960),
            (1_000, 1_000, 960),
            (1_120, 1_020, 4800),
            (1_122, 1_120, 960),
            (1_140, 1_140, 960),
        ] {
            target = lateness.observe(
                start + Duration::from_millis(arrival_ms),
                Duration::from_millis(pts_ms),
                frames,
                RESERVE_FLOOR,
            );
            assert!(
                target <= INPUT_RATE * 110 / 1000,
                "{target} at {arrival_ms} ms"
            );
        }
        assert!(target > INPUT_RATE * 109 / 1000);
    }

    #[test]
    fn smooth_adds_the_long_block_reserve_above_its_floor() {
        let start = Instant::now();
        for (frames, target) in [(1920, INPUT_RATE * 224 / 1000), (5760, RESERVE_CEILING)] {
            let mut lateness = ArrivalLateness::default();
            for elapsed in [Duration::ZERO, STARTUP_GRACE] {
                assert_eq!(
                    lateness.observe(start + elapsed, elapsed, frames, SMOOTH_RESERVE_FLOOR),
                    target
                );
            }
        }
    }

    #[test]
    fn playback_primes_at_the_target_and_trims_only_above_the_slack() {
        let target = INPUT_RATE * 30 / 1000;
        for (mode, reserve) in [
            (PlaybackMode::Balanced, target),
            (PlaybackMode::Smooth, SMOOTH_RESERVE_FLOOR),
        ] {
            let desired = BUFFER_FRAMES + reserve;
            let render = |fill| {
                let session = Arc::new(Session {
                    target: AtomicUsize::new(target),
                    ..Session::new(mode)
                });
                let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
                producer.push_entire_slice(&vec![[0.0; 2]; fill]).unwrap();
                let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
                let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
                let written = playback.render(&mut [0.0; BUFFER_FRAMES]);
                (
                    written,
                    playback.consumer.slots(),
                    playback.input_frames.len(),
                )
            };
            assert_eq!(render(desired - 1).0, 0);
            let (written, remaining_at_target, _) = render(desired);
            assert_eq!(written, BUFFER_FRAMES);
            // At the Balanced target this also drives the largest drift correction.
            let (written, remaining, max_input) = render(desired + TRIM_SLACK);
            assert_eq!(written, BUFFER_FRAMES);
            assert!(desired + TRIM_SLACK - remaining <= max_input);
            assert_eq!(render(desired + TRIM_SLACK + 1).1, remaining_at_target);
        }
    }

    #[test]
    fn video_delay_outlasts_the_last_pcm_frame_while_audio_can_re_prime() {
        let (requests, receiver) = mpsc::channel();
        let input = AudioInput {
            session: Arc::default(),
            requests,
        };
        let block = [[0.0; 2]; 960];
        input.write_pcm(block.as_flattened(), None);
        let Request::Open(session) = receiver.try_recv().unwrap() else {
            panic!("expected output request");
        };
        let consumer = session.writer.lock().unwrap().pending.take().unwrap();
        let gain = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
        let mut buffer = [0.0_f32; 1024];
        let mut callback = |at_ms: u64, latency_us: u64| {
            let at = cpal::StreamInstant::new(0, 0) + Duration::from_millis(at_ms);
            let stamp = cpal::OutputStreamTimestamp {
                callback: at,
                playback: at + Duration::from_micros(latency_us),
            };
            let written = playback.render(&mut buffer);
            playback.update_output_latency(stamp, buffer.len(), written, 48_000);
            (written, input.output_latency_ns(), playback.smoothed_depth)
        };
        let reserve_ns =
            |depth: f64| Duration::from_secs_f64(depth / INPUT_RATE as f64).as_nanos() as i64;
        let delay_for_depth = |depth| 80_000_000 + reserve_ns(depth);
        let pcm_end_ms = |at_ms, written| at_ms + 80 + (written as u64 * 1000).div_ceil(48_000);
        assert_eq!(callback(0, 80_000), (0, 0, None));
        input.write_pcm(block.as_flattened(), None);
        input.write_pcm(block.as_flattened(), None);
        let zero_device_delay = if cfg!(target_os = "android") {
            0
        } else {
            reserve_ns(1856.0)
        };
        assert_eq!(callback(22, 0), (1024, zero_device_delay, Some(1856.0)));
        let (written, delay, depth) = callback(44, 80_000);
        assert_eq!(written, 1024);
        assert_eq!(delay, delay_for_depth(depth.unwrap()));
        let (partial, partial_delay, depth) = callback(66, 80_000);
        assert!((1..1024).contains(&partial));
        assert_eq!((partial_delay, depth), (delay, None));
        let end_ms = pcm_end_ms(66, partial);
        assert_eq!(callback(end_ms - 1, 80_000), (0, delay, None));
        session.target.store(INPUT_RATE * 30 / 1000, Relaxed);
        input.write_pcm(block.as_flattened(), None);
        assert_eq!(callback(end_ms, 80_000), (0, delay, None));
        for _ in 0..2 {
            input.write_pcm(block.as_flattened(), None);
        }
        let (written, delay, depth) = callback(end_ms + 22, 80_000);
        assert_eq!(written, 1024);
        assert_eq!(delay, delay_for_depth(depth.unwrap()));

        let (written, delay, _) = callback(end_ms + 44, 80_000);
        assert_eq!(written, 1024);
        let (partial, partial_delay, _) = callback(end_ms + 66, 80_000);
        assert!((1..1024).contains(&partial));
        assert_eq!(partial_delay, delay);
        let end_ms = pcm_end_ms(end_ms + 66, partial);
        assert_eq!(callback(end_ms + 249, 80_000), (0, delay, None));
        assert_eq!(callback(end_ms + 250, 80_000), (0, 0, None));
        for _ in 0..3 {
            input.write_pcm(block.as_flattened(), None);
        }
        let (_, delay, _) = callback(end_ms + 272, 80_000);
        assert!(delay > 0);
        input.write_pcm(block.as_flattened(), None);
        let (written, short_delay, depth) = callback(end_ms + 1_000, 1);
        assert_eq!(written, 1024);
        let expected = if cfg!(target_os = "android") {
            delay
        } else {
            1000 + reserve_ns(depth.unwrap())
        };
        assert_eq!(short_delay, expected);
    }

    #[test]
    fn fast_playback_keeps_the_audio_delay_available_for_a_live_switch() {
        let session = Arc::new(Session::new(PlaybackMode::Fast));
        let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
        producer
            .push_entire_slice(&[[0.0; 2]; RESERVE_FLOOR + BUFFER_FRAMES])
            .unwrap();
        let gain = Arc::new(AtomicU32::default());
        let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
        let written = playback.render(&mut [0.0; BUFFER_FRAMES]);
        assert_eq!(written, BUFFER_FRAMES);
        let stamp = cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::from_millis(80),
        };
        playback.update_output_latency(stamp, BUFFER_FRAMES, written, 48_000);
        let input = AudioInput {
            session,
            requests: mpsc::channel().0,
        };
        assert!(input.output_latency_ns() >= 80_000_000);
    }

    #[test]
    fn a_mode_change_applies_to_the_current_and_next_session() {
        let audio = Audio::with_redraw(1.0, false, PlaybackMode::Fast, || {}).unwrap();
        let active = audio.start();
        assert_eq!(active.mode(), PlaybackMode::Fast);
        audio.set_mode(PlaybackMode::Smooth);
        assert_eq!(active.mode(), PlaybackMode::Smooth);
        assert_eq!(audio.start().mode(), PlaybackMode::Smooth);
    }

    #[test]
    fn lowering_the_reserve_during_priming_plays_the_accumulated_pcm() {
        for first_callback_pending in [true, false] {
            let audio = Audio::with_redraw(1.0, false, PlaybackMode::Smooth, || {}).unwrap();
            let input = audio.start();
            let (producer, consumer) = RingBuffer::new(INPUT_RATE);
            let mut writer = Writer {
                producer: Some(producer),
                ..Writer::default()
            };
            let mut playback =
                Playback::new(&input.session, consumer, &audio.gain, 1, 48_000, 1).unwrap();
            let mut output = [0.0; BUFFER_FRAMES];
            writer.write(
                &input.session,
                &vec![[0.0; 2]; INPUT_RATE * 160 / 1000],
                None,
                Instant::now(),
            );
            if !first_callback_pending {
                assert_eq!(playback.render(&mut output), 0);
            }
            audio.set_mode(PlaybackMode::Balanced);
            writer.write(&input.session, &[[0.0; 2]; 960], None, Instant::now());
            assert_eq!(playback.render(&mut output), BUFFER_FRAMES);
            assert!(playback.read <= playback.input_frames.len());
        }
    }

    #[test]
    fn trimming_a_burst_after_a_switch_keeps_the_reserve_that_is_still_draining() {
        let audio = Audio::with_redraw(1.0, false, PlaybackMode::Smooth, || {}).unwrap();
        let input = audio.start();
        let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
        let mut playback =
            Playback::new(&input.session, consumer, &audio.gain, 1, 48_000, 1).unwrap();
        let mut output = [0.0; BUFFER_FRAMES];
        producer
            .push_entire_slice(&vec![[0.0; 2]; SMOOTH_RESERVE_FLOOR + BUFFER_FRAMES])
            .unwrap();
        assert_eq!(playback.render(&mut output), BUFFER_FRAMES);

        audio.set_mode(PlaybackMode::Balanced);
        producer
            .push_entire_slice(&vec![[0.0; 2]; TRIM_SLACK + 2 * BUFFER_FRAMES])
            .unwrap();
        assert_eq!(playback.render(&mut output), BUFFER_FRAMES);
        assert!(playback.consumer.slots().abs_diff(SMOOTH_RESERVE_FLOOR) < BUFFER_FRAMES);
    }

    #[test]
    fn live_mode_changes_build_and_drain_the_reserve_without_skipping_pcm() {
        let audio = Audio::with_redraw(1.0, false, PlaybackMode::Smooth, || {}).unwrap();
        let input = audio.start();
        let (producer, consumer) = RingBuffer::new(INPUT_RATE);
        let mut writer = Writer {
            producer: Some(producer),
            ..Writer::default()
        };
        let mut playback =
            Playback::new(&input.session, consumer, &audio.gain, 1, 16_000, 1).unwrap();
        let start = Instant::now();
        let packet = [[0.5; 2]; 960];
        let mut next_packet = Duration::ZERO;
        let mut output = [0.0; 80];
        let mut depth_at_switch = 0;
        // 20 ms packets from a clock 0.4% faster than the output device.
        for ms in (0..70_000).step_by(5) {
            match ms {
                1_000 | 65_000 => {
                    depth_at_switch = playback.consumer.slots();
                    audio.set_mode(PlaybackMode::Balanced);
                }
                60_000 => {
                    assert!(playback.consumer.slots() + RESERVE_FLOOR < depth_at_switch);
                    depth_at_switch = playback.consumer.slots();
                    audio.set_mode(PlaybackMode::Smooth);
                }
                64_995 => assert!(playback.consumer.slots() > depth_at_switch),
                _ => {}
            }
            let elapsed = Duration::from_millis(ms);
            while elapsed >= next_packet {
                writer.write(
                    &input.session,
                    &packet,
                    Some(next_packet),
                    start + next_packet,
                );
                next_packet += Duration::from_nanos(19_920_319);
            }
            let before = playback.read;
            let written = playback.render(&mut output);
            if playback.started {
                assert_eq!(written, output.len());
                assert!(playback.read - before <= playback.input_frames.len());
            }
        }
        assert_eq!(input.session.underruns.load(Relaxed), 0);
    }

    #[test]
    fn playback_resamples_timestamped_stereo_and_applies_gain() {
        let (requests, receiver) = mpsc::channel();
        let input = AudioInput {
            session: Arc::default(),
            requests,
        };
        let block = [[0.5, -0.25]; 960];
        input.write_pcm(block.as_flattened(), Some(Duration::ZERO));
        let Request::Open(session) = receiver.try_recv().unwrap() else {
            panic!("expected output request")
        };
        let consumer = session.writer.lock().unwrap().pending.take().unwrap();
        let gain = Arc::new(AtomicU32::new(0.5_f32.to_bits()));
        let mut playback = Playback::new(&session, consumer, &gain, 1, 44_100, 2).unwrap();
        let mut data = [0.0; BUFFER_FRAMES * 2];
        playback.render(&mut data);
        assert_eq!(data, [0.0; BUFFER_FRAMES * 2]);
        input.write_pcm(block.as_flattened(), Some(Duration::from_millis(20)));
        playback.render(&mut data);
        for frame in data[256..].as_chunks::<2>().0 {
            assert!((frame[0] - 0.25_f32).abs() < 0.001);
            assert!((frame[1] + 0.125_f32).abs() < 0.001);
        }

        // A new timeline starts with a silent block; queued sound from the old one ends here.
        let silent = [[0.0; 2]; 960];
        input.write_pcm(silent.as_flattened(), Some(Duration::from_secs(3)));
        input.write_pcm(silent.as_flattened(), Some(Duration::from_millis(3020)));
        playback.render(&mut data);
        assert_eq!(data, [0.0; BUFFER_FRAMES * 2]);
        gain.store(0.0_f32.to_bits(), Relaxed);
        for t in [3040, 3060, 3080] {
            input.write_pcm(block.as_flattened(), Some(Duration::from_millis(t)));
            playback.render(&mut data);
        }
        assert_eq!(data, [0.0; BUFFER_FRAMES * 2]);
        // An underrun counts once while the output waits for its cushion.
        for _ in 0..32 {
            playback.render(&mut data);
        }
        assert_eq!(session.underruns.load(Relaxed), 1);
        assert_eq!(session.stream_id.load(Relaxed), 1);
    }

    #[test]
    fn a_full_ring_discards_audio_that_predates_the_overflow() {
        let (requests, receiver) = mpsc::channel();
        let input = AudioInput {
            session: Arc::default(),
            requests,
        };
        let old = [[1.0; 2]; 960];
        for _ in 0..=INPUT_RATE / old.len() {
            input.write_pcm(old.as_flattened(), None);
        }
        let Request::Open(session) = receiver.try_recv().unwrap() else {
            panic!("expected output request")
        };
        let consumer = session.writer.lock().unwrap().pending.take().unwrap();
        assert_eq!(consumer.slots(), INPUT_RATE);
        assert!(receiver.try_recv().is_err());
        let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
        let mut data = [0_i16; BUFFER_FRAMES];
        playback.render(&mut data);
        assert_eq!(data, [0; BUFFER_FRAMES]);
        assert_eq!(playback.consumer.slots(), 0);
        let live = [[0.25, 0.75]; 960];
        for _ in 0..2 {
            input.write_pcm(live.as_flattened(), None);
        }
        playback.render(&mut data);
        assert!(data[128..].iter().all(|v| v.abs_diff(16384) < 32));
    }

    #[test]
    fn an_idle_or_retired_session_never_opens_an_output() {
        let audio = Audio::new(0.8, false).unwrap();
        let retired = audio.start();
        let current = audio.start();
        retired.write_pcm(&[0.25, 0.25], Some(Duration::ZERO));
        current.write_pcm(&[0.25], Some(Duration::ZERO));
        assert!(retired.session.writer.lock().unwrap().producer.is_none());
        assert!(current.session.writer.lock().unwrap().producer.is_none());
        assert!(!audio.readings().available);
        audio.set_gain(0.5, true);
        assert_eq!(f32::from_bits(audio.gain.load(Relaxed)), 0.0);
        current.stop();
        current.write_pcm(&[0.25, 0.25], None);
        assert!(current.session.writer.lock().unwrap().producer.is_none());
    }

    #[test]
    fn retirement_and_suspension_stop_only_the_intended_output() {
        let audio = Audio::new(1.0, false).unwrap();
        audio.set_suspended(false);
        let retired = audio.start();
        let current = audio.start();
        drop(retired);
        assert!(!current.session.stopped.load(Acquire));

        let stale = current.clone();
        drop(current);
        assert!(stale.session.stopped.load(Acquire));
        stale.write_pcm(&[0.25; 2], None);
        assert!(stale.session.writer.lock().unwrap().producer.is_none());
        let foreground = audio.start();
        audio.set_suspended(true);
        assert!(foreground.session.stopped.load(Acquire));
        let background = audio.start();
        audio.set_suspended(false);
        assert!(background.session.stopped.load(Acquire));

        let resumed = audio.start();
        let session = resumed.session.clone();
        assert!(!session.stopped.load(Acquire));
        drop(resumed);
        assert!(session.stopped.load(Acquire));
    }

    #[test]
    fn output_failure_is_visible_before_first_playback_and_clears_on_recovery() {
        let audio = Audio::new(1.0, false).unwrap();
        audio.set_suspended(false);
        let input = audio.start();
        let redraws = std::cell::Cell::new(0);
        report(&input.session, "no device", &|| {
            redraws.set(redraws.get() + 1)
        });
        report(&input.session, "no device", &|| {
            redraws.set(redraws.get() + 1)
        });
        assert_eq!(redraws.get(), 1);
        let failed = audio.readings();
        assert!(failed.unavailable);
        assert!(!failed.available && failed.figures.is_none());

        let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
        let pcm = [[0.25; 2]; RESERVE_FLOOR + BUFFER_FRAMES];
        let (reserve, callback) = pcm.split_at(RESERVE_FLOOR);
        producer.push_entire_slice(reserve).unwrap();
        let mut playback =
            Playback::new(&input.session, consumer, &audio.gain, 8, 48_000, 2).unwrap();
        let mut data = [0.0; BUFFER_FRAMES * 2];
        assert_eq!(playback.render(&mut data), 0);
        assert!(audio.readings().unavailable);
        producer.push_entire_slice(callback).unwrap();
        assert_eq!(playback.render(&mut data), BUFFER_FRAMES);
        let recovered = audio.readings();
        assert!(recovered.available && !recovered.unavailable);
        assert_eq!(recovered.figures.unwrap().stream_id, 8);

        drop(input);
        assert!(!audio.readings().available && !audio.readings().unavailable);
    }

    #[test]
    fn ratio_correction_returns_fill_to_target() {
        for reserve in [480, 2048] {
            let depth = reserve as f64;
            assert_eq!(ratio_adjustment(depth, reserve), 0.0);
            assert!((ratio_adjustment(depth * 0.9, reserve) - 0.002).abs() < 1e-12);
            assert!((ratio_adjustment(depth * 1.1, reserve) + 0.002).abs() < 1e-12);
            assert_eq!(ratio_adjustment(depth * 2.0, reserve), -MAX_DRIFT);
            assert_eq!(ratio_adjustment(0.0, reserve), MAX_DRIFT);
        }
    }

    #[test]
    fn the_depth_average_follows_a_step_with_a_one_second_time_constant() {
        for frames in [192, 960] {
            let session = Arc::new(Session::default());
            let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
            let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
            let mut data = vec![0.0; frames];
            producer
                .push_entire_slice(&vec![[0.0; 2]; RESERVE_FLOOR + frames])
                .unwrap();
            playback.render(&mut data);
            assert_eq!(playback.smoothed_depth, Some(RESERVE_FLOOR as f64));
            producer.push_entire_slice(&[[0.0; 2]; 2400]).unwrap();
            let depth = (playback.consumer.slots() - frames) as f64;
            playback.render(&mut data);
            let weight = 1.0 - (-(frames as f64) / 48_000.0).exp();
            let expected = RESERVE_FLOOR as f64 + (depth - RESERVE_FLOOR as f64) * weight;
            assert!((playback.smoothed_depth.unwrap() - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn playback_stays_near_the_target_with_source_clock_drift() {
        let cases = [
            (PlaybackMode::Balanced, RESERVE_FLOOR, 15),
            (PlaybackMode::Smooth, SMOOTH_RESERVE_FLOOR, 30),
        ]
        .into_iter()
        .flat_map(|(mode, floor, tolerance_ms)| {
            [998_000_u64, 1_002_000].map(|source_ppm| (mode, floor, tolerance_ms, source_ppm))
        });
        for (mode, floor, tolerance_ms, source_ppm) in cases {
            let session = Arc::new(Session::new(mode));
            let (mut producer, consumer) = RingBuffer::new(INPUT_RATE);
            let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
            let block = [[0.0; 2]; 960];
            let mut data = [0.0; 192];
            let block_ns = 20_000_000 * 1_000_000 / source_ppm;
            let mut next_block = 0;
            for at_ns in (0..15_000_000_000).step_by(4_000_000) {
                if at_ns >= next_block {
                    producer.push_entire_slice(&block).unwrap();
                    next_block += block_ns;
                }
                let before = playback.read;
                let written = playback.render(&mut data);
                if playback.started {
                    assert_eq!(written, data.len(), "{source_ppm} ppm at {at_ns} ns");
                    assert!(playback.read - before <= playback.input_frames.len());
                }
                if at_ns >= 5_000_000_000 {
                    let depth = playback.consumer.slots();
                    assert!(
                        depth.abs_diff(floor) <= INPUT_RATE * tolerance_ms / 1000,
                        "{mode:?}: {depth} frames at {source_ppm} ppm and {at_ns} ns"
                    );
                }
            }
            assert_eq!(session.underruns.load(Relaxed), 0);
        }
    }

    #[test]
    fn long_blocks_play_without_underruns_after_startup() {
        let cases = [40, 60, 120].into_iter().flat_map(|block_ms| {
            [
                (block_ms, [0, 17, 4, 25, 9, 22, 2, 13]),
                (block_ms, [0, 35, 8, 60, 18, 50, 4, 27]),
            ]
        });
        for (block_ms, jitter_ms) in cases {
            let session = Arc::new(Session::default());
            let (producer, consumer) = RingBuffer::new(INPUT_RATE);
            let mut writer = Writer {
                producer: Some(producer),
                ..Writer::default()
            };
            let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let mut playback = Playback::new(&session, consumer, &gain, 1, 48_000, 1).unwrap();
            let block = vec![[0.0; 2]; INPUT_RATE * block_ms as usize / 1000];
            let mut data = [0.0; 192];
            let start = Instant::now();
            let source_ppm = 998_000;
            let mut packets = (0..)
                .map(|index| {
                    let pts = Duration::from_millis(index as u64 * block_ms);
                    let arrival =
                        Duration::from_nanos(pts.as_nanos() as u64 * 1_000_000 / source_ppm)
                            + Duration::from_millis(jitter_ms[index % jitter_ms.len()]);
                    (arrival, pts)
                })
                .peekable();
            let mut short_callbacks = 0;
            for ms in (0..6_000).step_by(4) {
                let elapsed = Duration::from_millis(ms);
                while let Some(&(arrival, pts)) = packets.peek().filter(|&&(at, _)| at <= elapsed) {
                    writer.write(&session, &block, Some(pts), start + arrival);
                    packets.next();
                }
                let written = playback.render(&mut data);
                if ms >= 3_000 && written < data.len() {
                    short_callbacks += 1;
                }
            }
            assert_eq!(
                short_callbacks, 0,
                "{block_ms} ms blocks, jitter {jitter_ms:?}"
            );
        }
    }
}
