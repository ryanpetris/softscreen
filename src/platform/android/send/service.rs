use super::{rgba, status_parts};
use crate::platform::casting::{Capture, Error};
use crate::sender::{Admission, Decision};
use crate::tv::Destination;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use jni::{
    EnvUnowned, JavaVM,
    errors::ThrowRuntimeExAndDefault,
    objects::{JByteBuffer, JClass, JObject, JString},
    refs::Global,
};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

struct Streams {
    id: i64,
    video: AppSrc,
    audio: Option<AppSrc>,
    size: (usize, usize),
    frame: Option<gst::Buffer>,
    stop: oneshot::Sender<()>,
    decide: mpsc::UnboundedSender<Decision>,
}
static STREAMS: Mutex<Option<Streams>> = Mutex::new(None);

fn source(max_buffers: u64) -> Result<AppSrc, Error> {
    let src: AppSrc = gst::ElementFactory::make("appsrc")
        .property("is-live", true)
        .property("format", gst::Format::Time)
        .property("max-buffers", max_buffers)
        .property_from_str("leaky-type", "downstream")
        .build()?
        .downcast()
        .map_err(|_| "Invalid appsrc")?;
    Ok(src)
}

struct Service {
    vm: JavaVM,
    object: Global<JObject<'static>>,
    id: i64,
}

impl Service {
    fn report(&self, message: &str, finished: bool, failed: bool, kind: i32) {
        let _ = self
            .vm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                let text = env.new_string(message)?;
                env.call_method(
                    &self.object,
                    jni::jni_str!("report"),
                    jni::jni_sig!("(JLjava/lang/String;ZZI)V"),
                    &[
                        self.id.into(),
                        (&text).into(),
                        finished.into(),
                        failed.into(),
                        kind.into(),
                    ],
                )?
                .v()
            });
    }
}

struct CaptureGuard {
    service: Arc<Service>,
    _source: oneshot::Sender<Result<(), Error>>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        let s = &self.service;
        let _ =
            s.vm.attach_current_thread(|env| -> jni::errors::Result<()> {
                env.call_method(
                    &s.object,
                    jni::jni_str!("releaseSource"),
                    jni::jni_sig!("(J)V"),
                    &[s.id.into()],
                )?
                .v()
            });
    }
}

fn start(service: Service, destination: Destination, audio: bool) -> Result<(), Error> {
    gst::init()?;
    let video = source(2)?;
    let audio = audio.then(|| source(5)).transpose()?;
    if let Some(src) = &audio {
        src.set_caps(Some(
            &gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("layout", "interleaved")
                .field("rate", 48000)
                .field("channels", 2)
                .build(),
        ));
    }

    let (stop, stopped) = oneshot::channel();
    let (decide, decisions) = mpsc::unbounded_channel();
    let id = service.id;
    let service = Arc::new(service);
    *STREAMS.lock().unwrap() = Some(Streams {
        id,
        video: video.clone(),
        audio: audio.clone(),
        size: (0, 0),
        frame: None,
        stop,
        decide,
    });
    std::thread::Builder::new()
        .name("projection-sender".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let result = runtime.map_err(Error::from).and_then(|runtime| {
                let (source, ended) = oneshot::channel();
                let capture = Capture {
                    video: video.upcast(),
                    audio: audio.map(|s| s.upcast()),
                    ended,
                    guard: Box::new(CaptureGuard {
                        service: service.clone(),
                        _source: source,
                    }),
                };
                runtime.block_on(crate::tv::cast(
                    destination,
                    capture,
                    stopped,
                    decisions,
                    |s| {
                        let (kind, text) = status_parts(s);
                        service.report(&text, false, false, kind);
                    },
                ))
            });
            match result {
                Ok(()) => service.report("", true, false, 0),
                Err(error) => service.report(&error.to_string(), true, true, 0),
            }
        })?;
    Ok(())
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_ProjectionService_startSender<'a>(
    mut env: EnvUnowned<'a>,
    this: JObject<'a>,
    id: i64,
    destination: JString<'a>,
    socket: i32,
    audio: bool,
) -> JString<'a> {
    // Java detaches the Softscreen socket and passes -1 for a TV.
    let socket = (socket >= 0).then(|| unsafe { OwnedFd::from_raw_fd(socket) });
    env.with_env(|env| -> jni::errors::Result<_> {
        let service = Service {
            vm: env.get_java_vm()?,
            object: env.new_global_ref(&this)?,
            id,
        };
        let encoded = zeroize::Zeroizing::new(destination.try_to_string(env)?);
        let destination = if let Some(socket) = socket {
            let Ok(admission) = Admission::from_android_transfer(&encoded, socket) else {
                return env.new_string("The cast admission is invalid.");
            };
            Destination::Softscreen(admission)
        } else {
            let Ok(target) = serde_json::from_str(&encoded) else {
                return env.new_string("The TV destination is invalid.");
            };
            Destination::Tv(target)
        };
        match start(service, destination, audio) {
            Ok(()) => Ok(JString::null()),
            Err(e) => env.new_string(e.to_string()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_ProjectionService_senderDecision(
    mut env: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
    kind: i32,
    text: JString<'_>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let decision = match kind {
            1 => Decision::PairAgain,
            2 => Decision::Pin(text.try_to_string(env)?),
            _ => return Ok(()),
        };
        let streams = STREAMS.lock().unwrap();
        if let Some(streams) = streams.as_ref().filter(|s| s.id == id) {
            let _ = streams.decide.send(decision);
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_ProjectionService_stopSender(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
) {
    let mut streams = STREAMS.lock().unwrap();
    if streams.as_ref().is_some_and(|s| s.id == id)
        && let Some(s) = streams.take()
    {
        let _ = s.stop.send(());
    }
}
fn with_bytes<T>(
    env: &jni::Env<'_>,
    buffer: &JByteBuffer<'_>,
    f: impl FnOnce(&[u8]) -> T,
) -> jni::errors::Result<T> {
    let len = env.get_direct_buffer_capacity(buffer)?;
    let ptr = env.get_direct_buffer_address(buffer)?;
    // ImageReader and AudioRecord own these direct buffers. Java holds the image
    // or audio buffer until this synchronous callback finishes copying its bytes.
    Ok(f(unsafe { std::slice::from_raw_parts(ptr, len) }))
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_ProjectionService_videoFrame(
    mut env: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
    rgba: JByteBuffer<'_>,
    width: i32,
    height: i32,
    stride: i32,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let mut active = STREAMS.lock().unwrap();
        let Some(s) = active.as_mut().filter(|r| r.id == id) else {
            return Ok(());
        };
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        let size = (width as usize, height as usize);
        if !rgba.is_null() {
            let Some(pixels) =
                with_bytes(env, &rgba, |data| rgba::pack(data, width, height, stride))?
            else {
                return Ok(());
            };
            s.frame = Some(gst::Buffer::from_mut_slice(pixels));
            if size != s.size {
                s.video.set_caps(Some(
                    &gst::Caps::builder("video/x-raw")
                        .field("format", "RGBA")
                        .field("width", width)
                        .field("height", height)
                        .field("framerate", gst::Fraction::new(30, 1))
                        .build(),
                ));
                s.size = size;
            }
        }
        if size == s.size
            && let Some(mut frame) = s.frame.clone()
            && let Some(now) = s.video.current_running_time()
        {
            frame.make_mut().set_pts(now);
            frame
                .make_mut()
                .set_duration(gst::ClockTime::from_nseconds(1_000_000_000 / 30));
            let _ = s.video.push_buffer(frame);
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_ProjectionService_audioSamples(
    mut env: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
    pcm: JByteBuffer<'_>,
    count: i32,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let active = STREAMS.lock().unwrap();
        let Some(src) = active
            .as_ref()
            .filter(|r| r.id == id)
            .and_then(|s| s.audio.as_ref())
        else {
            return Ok(());
        };
        let Some(now) = src.current_running_time() else {
            return Ok(());
        };
        with_bytes(env, &pcm, |data| {
            if let Some(samples) = data.get(..count as usize) {
                let duration = gst::ClockTime::from_nseconds(
                    samples.len() as u64 * 1_000_000_000 / (48000 * 4),
                );
                let mut buf = gst::Buffer::from_mut_slice(samples.to_vec());
                buf.make_mut().set_pts(now.saturating_sub(duration));
                buf.make_mut().set_duration(duration);
                let _ = src.push_buffer(buf);
            }
        })
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}
