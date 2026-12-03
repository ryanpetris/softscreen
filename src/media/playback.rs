use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSinkCallbacks, gst_base::BaseSink, prelude::BaseSinkExt};
use gstreamer_video::{VideoInfo, VideoMeta};
use tokio::sync::mpsc::UnboundedSender;
use winit::event_loop::EventLoopProxy;

use super::stats::Reading;
use super::{Result, Signal};
use crate::audio::AudioStream;
use crate::capture::{Event, Frame, Inbox};
use crate::decode::{Color, Layout, PixelFormat, VideoFormat};
use crate::monotonic_now;
use crate::settings::PlaybackMode;

pub(super) struct Playback {
    session: u64,
    proxy: EventLoopProxy<Event>,
    inbox: Arc<Mutex<Inbox>>,
    pub(super) audio: AudioStream,
    pub events: UnboundedSender<Signal>,
    enabled: AtomicBool,
    retired: AtomicBool,
}

impl Playback {
    pub fn new(
        session: u64,
        proxy: EventLoopProxy<Event>,
        inbox: Arc<Mutex<Inbox>>,
        audio: AudioStream,
        events: UnboundedSender<Signal>,
    ) -> Self {
        Self {
            session,
            proxy,
            inbox,
            audio,
            events,
            enabled: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        }
    }

    pub fn branches(self: &Arc<Self>) -> Result<(gst::Bin, gst::Bin)> {
        // Frames can wait in the sink to match the audio. The queue lets the
        // depayloader keep reading packets, so it requests keyframes without that wait.
        let video = gst::parse::bin_from_description(
            "rtpvp8depay name=depay request-keyframe=true wait-for-keyframe=true ! queue ! vp8dec ! video/x-raw,format=(string){I420,NV12} ! appsink name=frames sync=false async=false max-buffers=1 enable-last-sample=false",
            true,
        )?;
        // Conceal up to 120 ms of loss per call to avoid gaps that reset the audio queue.
        let sound = gst::parse::bin_from_description(
            "rtpopusdepay ! opusdec plc=true ! audioconvert ! audio/x-raw,format=F32LE,rate=48000,channels=2,layout=interleaved ! appsink name=pcm sync=false async=false max-buffers=1 enable-last-sample=false",
            true,
        )?;

        // The depayloader delivers a complete VP8 frame. Carry its local arrival
        // time through the decoder even when the decoder drops an earlier frame.
        let clock = gst::Caps::new_empty_simple("timestamp/x-softscreen-received");
        let reference = clock.clone();
        video
            .by_name("depay")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buffer) = info.buffer_mut() {
                    let at = gst::ClockTime::try_from(monotonic_now()).unwrap();
                    gst::ReferenceTimestampMeta::add(buffer.make_mut(), &reference, at, None);
                }
                gst::PadProbeReturn::Ok
            });
        let frames = video
            .by_name("frames")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        let output = self.clone();
        let ended = self.clone();
        let audio = self.audio.clone();
        schedule_video(&frames, move || (audio.mode(), audio.output_latency_ns()));
        frames.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Flushing)?;
                    if !output.enabled.load(Ordering::Acquire) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    output.frame(&sample, &clock).map_err(|error| {
                        output.fail(format!("Could not read VP8 frame: {error}"));
                        gst::FlowError::Error
                    })?;
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| ended.close())
                .build(),
        );

        let pcm = sound.by_name("pcm").unwrap().downcast::<AppSink>().unwrap();
        let output = self.clone();
        let ended = self.audio.clone();
        pcm.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Flushing)?;
                    if !output.enabled.load(Ordering::Acquire) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let floats = bytemuck::try_cast_slice(map.as_slice())
                        .map_err(|_| gst::FlowError::Error)?;
                    output.audio.write_pcm(floats, buffer.pts().map(Into::into));
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| ended.stop())
                .build(),
        );
        Ok((video, sound))
    }

    fn frame(&self, sample: &gst::Sample, clock: &gst::CapsRef) -> Result<()> {
        let buffer = sample.buffer().ok_or("Missing decoded buffer")?;
        let caps = sample.caps().ok_or("Missing video caps")?;
        let info = VideoInfo::from_caps(caps)?;
        let pixel = match info.format() {
            gstreamer_video::VideoFormat::I420 => PixelFormat::I420,
            gstreamer_video::VideoFormat::Nv12 => PixelFormat::Nv12,
            _ => return Err("Unexpected decoded pixel format".into()),
        };
        let format = VideoFormat {
            pixel,
            width: info.width(),
            height: info.height(),
        };
        let meta = buffer.meta::<VideoMeta>();
        let (offsets, strides) = match &meta {
            Some(meta) => (meta.offset(), meta.stride()),
            None => (info.offset(), info.stride()),
        };
        let mut planes = [(0, 0); 3];
        let planes = planes
            .get_mut(..offsets.len())
            .ok_or("Invalid plane count")?;
        for ((plane, offset), stride) in planes.iter_mut().zip(offsets).zip(strides) {
            *plane = (*offset, u32::try_from(*stride)?);
        }
        let layout = Layout::new(format, planes).ok_or("Invalid plane layout")?;
        let map = buffer.map_readable()?;
        if !layout.fits(map.len()) {
            return Err("Decoded planes exceed the buffer".into());
        }

        let color = Color::from_caps(caps);
        let received = buffer
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|meta| meta.reference() == clock)
            .ok_or("Missing local frame timestamp")?
            .timestamp()
            .into();
        let mut bytes = std::mem::take(&mut self.inbox.lock().unwrap().spare);
        bytes.clear();
        bytes.extend_from_slice(&map);
        let frame = Frame {
            session: self.session,
            layout,
            color,
            bytes,
            received,
            ready: monotonic_now(),
        };
        let wake = {
            let mut inbox = self.inbox.lock().unwrap();
            !self.retired.load(Ordering::Acquire) && inbox.publish(frame)
        };
        if wake {
            self.proxy.send_event(Event::Frame)?;
        }
        Ok(())
    }

    /// The payload total of the session, over all its connections.
    pub fn payload(&self) -> Arc<AtomicU64> {
        self.inbox.lock().unwrap().meter(self.session).payload()
    }

    pub fn measured(&self, reading: Option<Reading>) {
        let mut inbox = self.inbox.lock().unwrap();
        if !self.retired.load(Ordering::Acquire) {
            inbox.meter(self.session).update(reading);
        }
    }

    pub fn enable(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        // Signaling enables playback after checking the current access policy.
        self.enabled.store(true, Ordering::Release);
        true
    }

    pub fn retire(&self) -> bool {
        if self.retired.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.audio.stop();
        self.inbox.lock().unwrap().retire(self.session);
        true
    }

    pub fn fail(&self, message: String) {
        if self.retire() {
            let _ = self.events.send(Signal::Error(message));
        }
    }

    pub fn close(&self) {
        if self.retire() {
            let _ = self.events.send(Signal::Closed);
        }
    }

    pub fn transport_lost(&self) {
        if self.retire() {
            let _ = self.events.send(Signal::TransportLost);
        }
    }
}

#[derive(Default)]
struct VideoTiming {
    previous: Option<(PlaybackMode, i64, i64)>,
    switching: bool,
    last_frame_was_free: bool,
}

impl VideoTiming {
    // Offsets are relative to the frame's clock deadline, including pipeline latency.
    fn offset(
        &mut self,
        mode: PlaybackMode,
        audio_delay: i64,
        deadline: i64,
        now: i64,
    ) -> Option<i64> {
        let immediate = now - deadline;
        let synced = mode != PlaybackMode::Fast && audio_delay > 0;
        let target = if synced { audio_delay } else { immediate };
        if let Some((previous_mode, previous_deadline, previous_offset)) = self.previous {
            self.switching |= (mode == PlaybackMode::Fast) != (previous_mode == PlaybackMode::Fast);
            if self.switching && audio_delay > 0 && deadline >= previous_deadline {
                let previous_offset = previous_offset.min(audio_delay);
                let step = (deadline - previous_deadline) / 10;
                let mut applied = target.clamp(
                    previous_offset.saturating_sub(step),
                    previous_offset.saturating_add(step),
                );
                let mut retained = applied.max(immediate);
                if synced {
                    self.last_frame_was_free = false;
                    self.switching = retained != target.max(immediate);
                } else {
                    // A stalled video track can already be behind audio. Let those frames catch up.
                    applied = applied.min(audio_delay);
                    retained = retained.min(audio_delay);
                    let free = applied <= immediate && immediate < audio_delay;
                    let distinct = deadline > previous_deadline;
                    self.switching = !(distinct && free && self.last_frame_was_free);
                    // Two distinct frames ready on arrival distinguish free playback from a burst.
                    if distinct {
                        self.last_frame_was_free = free;
                    }
                }
                if self.switching {
                    self.previous = Some((mode, deadline, retained));
                    return (applied > immediate).then_some(applied);
                }
            }
        }
        self.previous = Some((mode, deadline, target.max(immediate)));
        self.switching = false;
        self.last_frame_was_free = false;
        synced.then_some(target)
    }
}

fn schedule_video(
    sink: &AppSink,
    playback: impl Fn() -> (PlaybackMode, i64) + Send + Sync + 'static,
) {
    let timing = Mutex::new(VideoTiming::default());
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let sink = pad
                .parent_element()
                .unwrap()
                .downcast::<BaseSink>()
                .unwrap();
            let pts = info.buffer().and_then(|b| b.pts());
            let segment = pad.sticky_event::<gst::event::Segment>(0);
            let running = segment
                .as_ref()
                .and_then(|event| event.segment().downcast_ref::<gst::ClockTime>())
                .and_then(|segment| segment.to_running_time(pts));
            if let (Some(running), Some(now)) = (running, sink.current_running_time()) {
                let deadline = running.saturating_add(sink.latency()).nseconds();
                let (mode, audio_delay) = playback();
                let offset = timing.lock().unwrap().offset(
                    mode,
                    audio_delay,
                    i64::try_from(deadline).unwrap_or(i64::MAX),
                    i64::try_from(now.nseconds()).unwrap_or(i64::MAX),
                );
                if let Some(offset) = offset
                    && sink.ts_offset() != offset
                {
                    sink.set_ts_offset(offset);
                }
                if sink.is_sync() != offset.is_some() {
                    sink.set_sync(offset.is_some());
                }
            }
            gst::PadProbeReturn::Ok
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_switches_slew_the_deadline_even_when_frames_arrive_early() {
        let mut startup = VideoTiming::default();
        assert_eq!(startup.offset(PlaybackMode::Smooth, 0, 0, 0), None);
        assert_eq!(startup.offset(PlaybackMode::Smooth, 230, 20, 25), Some(230));
        assert_eq!(startup.offset(PlaybackMode::Smooth, 0, 40, 45), None);

        let mut timing = VideoTiming::default();
        let mut frame = |mode, deadline_ms: i64, now_ms: i64| {
            timing.offset(
                mode,
                80_000_000,
                deadline_ms * 1_000_000,
                now_ms * 1_000_000,
            )
        };
        assert_eq!(frame(PlaybackMode::Fast, 100, 60), None);
        assert_eq!(frame(PlaybackMode::Balanced, 120, 80), Some(-38_000_000));
        assert_eq!(frame(PlaybackMode::Balanced, 120, 80), Some(-38_000_000));
        assert_eq!(frame(PlaybackMode::Balanced, 140, 100), Some(-36_000_000));
        assert_eq!(frame(PlaybackMode::Fast, 160, 120), Some(-38_000_000));
        assert_eq!(frame(PlaybackMode::Fast, 180, 140), None);
        assert_eq!(frame(PlaybackMode::Smooth, 2180, 2140), Some(80_000_000));
    }

    #[test]
    fn enabling_sync_after_a_video_stall_lets_overdue_frames_catch_up() {
        let mut timing = VideoTiming::default();
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 120, 520), None);
        assert_eq!(
            timing.offset(PlaybackMode::Balanced, 80, 140, 520),
            Some(80)
        );
    }

    #[test]
    fn a_late_frame_during_the_switch_to_fast_does_not_release_a_burst() {
        let mut timing = VideoTiming::default();
        assert_eq!(
            timing.offset(PlaybackMode::Balanced, 80, 100, 100),
            Some(80)
        );
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 120, 520), None);
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 140, 520), None);
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 440, 520), None);
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 460, 520), Some(78));
        // The duplicate arrives after the first frame's scheduled wait.
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 460, 538), None);
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 480, 557), None);
        assert_eq!(timing.offset(PlaybackMode::Fast, 80, 500, 557), Some(75));
    }

    #[test]
    fn enabling_sync_on_a_clocked_sink_preserves_the_cadence_of_early_video() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let source = gstreamer_app::AppSrc::builder()
            .is_live(true)
            .format(gst::Format::Time)
            .build();
        let sink = AppSink::builder().sync(false).async_(false).build();
        let mode = Arc::new(Mutex::new(PlaybackMode::Fast));
        let selected = mode.clone();
        schedule_video(&sink, move || (*selected.lock().unwrap(), 80_000_000));
        pipeline
            .add_many([source.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        source.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let early = pipeline.current_running_time().unwrap() + gst::ClockTime::from_seconds(3);
        let push = |pts| {
            let mut buffer = gst::Buffer::new();
            buffer.get_mut().unwrap().set_pts(pts);
            source.push_buffer(buffer).unwrap();
            sink.try_pull_sample(gst::ClockTime::from_mseconds(750))
                .is_some()
        };
        let fast = push(early);
        *mode.lock().unwrap() = PlaybackMode::Balanced;
        let synced = push(early + gst::ClockTime::from_mseconds(40));
        let offset = sink.ts_offset();
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(fast && synced);
        assert!(offset < 0);
    }

    #[test]
    fn hd_vp8_uses_capture_coefficients_unless_caps_specify_colorimetry() {
        gst::init().unwrap();
        let mut caps = gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", 1920)
            .field("height", 1080)
            .build();
        let fallback = Color {
            kr: 0.299,
            kb: 0.114,
            full_range: false,
        };
        assert_eq!(Color::from_caps(&caps), fallback);
        caps.make_mut().set("colorimetry", "unknown");
        assert_eq!(Color::from_caps(&caps), fallback);
        caps.make_mut().set("colorimetry", "1:0:5:1");
        assert_eq!(
            Color::from_caps(&caps),
            Color {
                full_range: true,
                ..fallback
            }
        );
        caps.make_mut().set("colorimetry", "1:3:5:1");
        assert_eq!(
            Color::from_caps(&caps),
            Color {
                kr: 0.2126,
                kb: 0.0722,
                full_range: true
            }
        );
    }
}
