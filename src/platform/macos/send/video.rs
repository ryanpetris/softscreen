use std::sync::Mutex;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSrc;

use crate::platform::casting::Error;

pub(super) fn app_source(caps: &gst::Caps, buffers: u64) -> Result<AppSrc, Error> {
    let source = gst::ElementFactory::make("appsrc")
        .property("is-live", true)
        .property("format", gst::Format::Time)
        .property("do-timestamp", true)
        .property("max-buffers", buffers)
        .property("max-bytes", 0u64)
        .property("leaky-type", gstreamer_app::AppLeakyType::Downstream)
        .build()?
        .downcast::<AppSrc>()
        .map_err(|_| "Invalid appsrc element")?;
    source.set_caps(Some(caps));
    Ok(source)
}

fn caps((width, height): (usize, usize)) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .build()
}

struct LastFrame {
    size: (usize, usize),
    image: Option<(Instant, gst::Buffer)>,
}

pub(super) struct Video {
    pub source: AppSrc,
    last: Mutex<LastFrame>,
}

impl Video {
    pub fn new(size: (usize, usize)) -> Result<Self, Error> {
        Ok(Self {
            source: app_source(&caps(size), 2)?,
            last: Mutex::new(LastFrame { size, image: None }),
        })
    }

    pub fn push(&self, size: (usize, usize), frame: gst::Buffer) {
        let mut last = self.last.lock().unwrap();
        if size != last.size {
            self.source.set_caps(Some(&caps(size)));
            last.size = size;
        }
        last.image = Some((Instant::now(), frame.clone()));
        let _ = self.source.push_buffer(frame);
    }

    pub fn blank(&self) -> Result<(), Error> {
        let mut last = self.last.lock().unwrap();
        let (width, height) = last.size;
        let len = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or("The blank video frame is too large")?;
        let mut frame = gst::Buffer::with_size(len)?;
        {
            let mut pixels = frame.get_mut().unwrap().map_writable()?;
            pixels.as_chunks_mut::<4>().0.fill([0, 0, 0, 255]);
        }
        last.image = Some((Instant::now(), frame.clone()));
        self.source.push_buffer(frame)?;
        Ok(())
    }

    pub fn suspend(&self) {
        self.last.lock().unwrap().image = None;
    }

    pub fn repeat_if_idle(&self) {
        // An unchanged window may deliver its only frame before ICE connects.
        // Repeat it on the pipeline clock so the peer can acquire a keyframe.
        let last = self.last.lock().unwrap();
        if let Some((time, image)) = &last.image
            && time.elapsed() >= Duration::from_millis(500)
            && let Some(now) = self.source.current_running_time()
        {
            let mut repeat = image.clone();
            repeat.make_mut().set_pts(now);
            let _ = self.source.push_buffer(repeat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_replaces_the_resized_frame_and_its_idle_repeat() {
        gst::init().unwrap();
        let video = Video::new((3, 2)).unwrap();
        let pipe = gst::Pipeline::new();
        let sink = gstreamer_app::AppSink::builder().sync(false).build();
        pipe.add_many([video.source.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        video.source.link(&sink).unwrap();
        pipe.set_state(gst::State::Playing).unwrap();
        let assert_frame = |bytes: &[u8]| {
            let sample = sink.try_pull_sample(gst::ClockTime::SECOND).unwrap();
            assert_eq!(sample.caps().unwrap(), caps((2, 2)).as_ref());
            let buffer = sample.buffer().unwrap();
            assert!(buffer.pts().is_some());
            assert_eq!(buffer.map_readable().unwrap().as_slice(), bytes);
        };
        let repeat = || {
            video.last.lock().unwrap().image.as_mut().unwrap().0 -= Duration::from_secs(1);
            video.repeat_if_idle();
        };

        let bytes = vec![27; 16];
        video.push((2, 2), gst::Buffer::from_mut_slice(bytes.clone()));
        assert_frame(&bytes);
        repeat();
        assert_frame(&bytes);

        let black = [0, 0, 0, 255].repeat(4);
        video.blank().unwrap();
        assert_frame(&black);
        repeat();
        assert_frame(&black);
        video.suspend();
        video.repeat_if_idle();
        assert!(
            sink.try_pull_sample(gst::ClockTime::from_mseconds(20))
                .is_none()
        );
        pipe.set_state(gst::State::Null).unwrap();
    }
}
