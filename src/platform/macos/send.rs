mod output;
mod picker;
mod video;
mod virtual_display;

use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use gst::prelude::*;
use gstreamer as gst;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFDictionary, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsInMirrorSet, CGDisplayIsOnline,
    CGDisplayMode, CGError, CGGetActiveDisplayList, CGMainDisplayID, CGRectIntersection,
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowBounds,
};
use objc2_core_media::CMTime;
use objc2_core_video::kCVPixelFormatType_32BGRA;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamErrorCode,
    SCStreamErrorDomain, SCStreamOutputType,
};
use tokio::sync::oneshot;
use winit::window::Window;

use crate::platform::casting::{Capabilities, Capture, Error, Lifecycle, SourceKind};
use output::Output;
use video::{Video, app_source};
use virtual_display::VirtualDisplay;

pub(crate) fn check_media() -> Result<(), Error> {
    gst::ElementFactory::make("appsrc").build()?;
    Ok(())
}

// ScreenCaptureKit delivers an immutable snapshot on its callback queue. The
// oneshot transfers its retain to the worker that builds the content filter.
struct Snapshot(Retained<SCShareableContent>);
unsafe impl Send for Snapshot {}

async fn content() -> Result<Snapshot, Error> {
    let (send, result) = oneshot::channel();
    let send = Mutex::new(Some(send));
    let callback = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            if let Some(send) = send.lock().unwrap().take() {
                let snapshot = unsafe { Retained::retain(content) }
                    .map(Snapshot)
                    .ok_or_else(|| {
                        unsafe { error.as_ref() }
                            .map(ToString::to_string)
                            .unwrap_or_else(|| {
                                "Screen Recording permission is required to share a source".into()
                            })
                    });
                let _ = send.send(snapshot);
            }
        },
    );
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &callback);
    }
    Ok(result.await??)
}

#[derive(Clone, Copy)]
struct Source {
    kind: SourceKind,
    id: u32,
}

fn active_displays() -> Option<Vec<u32>> {
    let mut count = 0;
    unsafe {
        if CGGetActiveDisplayList(0, ptr::null_mut(), &mut count) != CGError::Success || count == 0
        {
            return None;
        }
        let mut displays = vec![0; count as usize];
        if CGGetActiveDisplayList(count, displays.as_mut_ptr(), &mut count) != CGError::Success {
            return None;
        }
        displays.truncate(count as usize);
        Some(displays)
    }
}

fn overlap(a: CGRect, b: CGRect) -> f64 {
    let size = CGRectIntersection(a, b).size;
    size.width * size.height
}

fn pixel_size(rect: CGRect, display: u32) -> Option<(usize, usize)> {
    let mode = CGDisplayCopyDisplayMode(display)?;
    let scale =
        CGDisplayMode::pixel_width(Some(&mode)) as f64 / CGDisplayMode::width(Some(&mode)) as f64;
    let width = (rect.size.width * scale).ceil();
    let height = (rect.size.height * scale).ceil();
    // GStreamer caps represent dimensions as signed 32-bit integers.
    let valid = 0.0..=i32::MAX as f64;
    (valid.contains(&width) && valid.contains(&height)).then_some((width as usize, height as usize))
}

impl Source {
    fn size(self) -> Option<(usize, usize)> {
        if self.kind == SourceKind::Window {
            let windows =
                CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, self.id)?;
            if windows.count() == 0 {
                return None;
            }
            // Quartz returns a dictionary for the selected window, including its
            // bounds while the window is hidden or minimized.
            unsafe {
                let info = windows.value_at_index(0).cast::<CFDictionary>().as_ref()?;
                let bounds = info
                    .value(ptr::from_ref(kCGWindowBounds).cast())
                    .cast::<CFDictionary>()
                    .as_ref()?;
                let mut rect = CGRect::default();
                if !CGRectMakeWithDictionaryRepresentation(Some(bounds), &mut rect) {
                    return None;
                }
                let display = active_displays()?
                    .into_iter()
                    .map(|id| (id, overlap(rect, CGDisplayBounds(id))))
                    .filter(|(_, area)| *area > 0.0)
                    .max_by(|(_, a), (_, b)| a.total_cmp(b))
                    .map_or_else(|| CGMainDisplayID(), |(id, _)| id);
                pixel_size(rect, display)
            }
        } else if CGDisplayIsOnline(self.id)
            && (self.kind != SourceKind::Extend || !CGDisplayIsInMirrorSet(self.id))
        {
            pixel_size(CGDisplayBounds(self.id), self.id)
        } else {
            None
        }
    }

    fn filter(self, snapshot: Snapshot) -> Option<Retained<SCContentFilter>> {
        unsafe {
            if self.kind == SourceKind::Window {
                let window = snapshot
                    .0
                    .windows()
                    .iter()
                    .find(|w| w.windowID() == self.id)?;
                Some(SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &window,
                ))
            } else {
                let display = snapshot
                    .0
                    .displays()
                    .iter()
                    .find(|d| d.displayID() == self.id)?;
                Some(SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::new(),
                ))
            }
        }
    }
}

async fn choose(window: Arc<Window>, kind: SourceKind, snapshot: &Snapshot) -> Result<u32, Error> {
    unsafe {
        match kind {
            SourceKind::Window => {
                let choices = snapshot
                    .0
                    .windows()
                    .iter()
                    .filter(|w| w.windowLayer() == 0)
                    .map(|w| {
                        let id = w.windowID();
                        let app = w
                            .owningApplication()
                            .map(|a| a.applicationName().to_string())
                            .unwrap_or_default();
                        let title = w.title().map(|s| s.to_string()).unwrap_or_default();
                        (id, format!("{app} {title} (#{id})"))
                    })
                    .collect();
                picker::source(window, "Choose a Window to Share", choices).await
            }
            SourceKind::Screen => {
                let choices = snapshot
                    .0
                    .displays()
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let id = d.displayID();
                        let name = if id == CGMainDisplayID() {
                            "Main Display".into()
                        } else {
                            format!("Display {}", i + 1)
                        };
                        let origin = d.frame().origin;
                        (
                            id,
                            format!(
                                "{name} ({} x {} at {}, {})",
                                d.width(),
                                d.height(),
                                origin.x,
                                origin.y
                            ),
                        )
                    })
                    .collect();
                picker::source(window, "Choose a Display to Share", choices).await
            }
            SourceKind::Extend => Err("A virtual display has no source picker".into()),
        }
    }
}

pub(crate) async fn capabilities() -> Result<Capabilities, Error> {
    let mut sources = vec![SourceKind::Screen, SourceKind::Window];
    if CGDisplayIsOnline(CGMainDisplayID()) && virtual_display::available() {
        sources.push(SourceKind::Extend);
    }
    Ok(Capabilities {
        sources,
        playback_audio: true,
    })
}

fn configuration((width, height): (usize, usize), audio: bool) -> Retained<SCStreamConfiguration> {
    unsafe {
        let config = SCStreamConfiguration::new();
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(kCVPixelFormatType_32BGRA);
        config.setMinimumFrameInterval(CMTime::new(1, 30));
        config.setCapturesAudio(audio);
        if audio {
            config.setSampleRate(48_000);
            config.setChannelCount(2);
            config.setExcludesCurrentProcessAudio(true);
        }
        config
    }
}

fn stream_error(error: &NSError, code: SCStreamErrorCode) -> bool {
    error.code() == code.0
        && error
            .domain()
            .isEqualToString(unsafe { SCStreamErrorDomain })
}

// The capture stays unreleased after any other stop error, which keeps the
// receiver off until ScreenCaptureKit reports that the stream stopped.
fn stop(stream: &SCStream, lifecycle: Arc<Lifecycle>) {
    let handler = RcBlock::new(move |error: *mut NSError| match unsafe { error.as_ref() } {
        Some(error) if !stream_error(error, SCStreamErrorCode::AttemptToStopStreamState) => {
            eprintln!("ScreenCaptureKit could not stop the capture: {error}");
        }
        _ => lifecycle.stopped(),
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&handler)) };
}

struct Session {
    stream: Retained<SCStream>,
    output: Retained<Output>,
    _display: Option<VirtualDisplay>,
    geometry_task: Option<tokio::task::JoinHandle<()>>,
    lifecycle: Arc<Lifecycle>,
}

// Dropping the session asks macOS to stop the capture and waits for it, so the
// source and any virtual display are released before the cast worker exits.
// ScreenCaptureKit answers on its own queues. The timeout bounds shutdown if
// it never answers, and the receiver stays off until it does.
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(task) = &self.geometry_task {
            task.abort();
        }
        if self.lifecycle.stop() {
            stop(&self.stream, self.lifecycle.clone());
        }
        if !self.lifecycle.wait(Duration::from_secs(5)) {
            eprintln!("ScreenCaptureKit did not confirm that the capture stopped");
        }
    }
}

fn monitor(
    stream: Retained<SCStream>,
    source: Source,
    mut size: (usize, usize),
    audio: bool,
    output: Retained<Output>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let next = match source.size() {
                Some(next) => next,
                None => {
                    // Geometry can disappear before ScreenCaptureKit sends its stop reason.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Some(next) = source.size() else {
                        let reason = match source.kind {
                            SourceKind::Window => "The selected window is no longer available.",
                            SourceKind::Screen | SourceKind::Extend => {
                                "The selected display is no longer available."
                            }
                        };
                        return output.end(Err(reason.into()));
                    };
                    next
                }
            };
            output.repeat_if_idle();
            if next == size || next.0 == 0 || next.1 == 0 {
                continue;
            }
            let (send, result) = oneshot::channel();
            let send = Mutex::new(Some(send));
            {
                let handler = RcBlock::new(move |error: *mut NSError| {
                    if let Some(send) = send.lock().unwrap().take() {
                        let _ = send.send(
                            unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()),
                        );
                    }
                });
                unsafe {
                    stream.updateConfiguration_completionHandler(
                        &configuration(next, audio),
                        Some(&handler),
                    )
                };
            }
            match result.await {
                Ok(None) => (),
                Ok(Some(error)) => return output.end(Err(error.into())),
                Err(_) => {
                    return output.end(Err("Capture configuration update interrupted.".into()));
                }
            }
            size = next;
        }
    })
}

pub(crate) async fn open(
    window: Arc<Window>,
    kind: SourceKind,
    audio: bool,
) -> Result<Capture, Error> {
    // Enumerating shareable content asks for Screen Recording permission before
    // creating a virtual display or showing the source picker.
    let mut snapshot = content().await?;
    let display = if kind == SourceKind::Extend {
        Some(VirtualDisplay::create()?)
    } else {
        None
    };
    let id = if let Some(display) = &display {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // WindowServer and ScreenCaptureKit publish a new display independently.
        loop {
            if CGDisplayIsOnline(display.id) && display.extend()? {
                snapshot = content().await?;
                if unsafe {
                    snapshot
                        .0
                        .displays()
                        .iter()
                        .any(|d| d.displayID() == display.id)
                } {
                    break display.id;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("The virtual display did not become available for capture".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        choose(window, kind, &snapshot).await?
    };
    let source = Source { kind, id };
    let size = source
        .size()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or("The selected source is no longer available")?;
    let video = Video::new(size)?;
    let video_source = video.source.clone();
    let playback = audio
        .then(|| {
            app_source(
                &gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("layout", "interleaved")
                    .field("channels", 2i32)
                    .field("rate", 48000i32)
                    .build(),
                8,
            )
        })
        .transpose()?;
    let (send_end, ended) = oneshot::channel();
    let filter = source
        .filter(snapshot)
        .ok_or("The selected source is no longer available")?;
    let lifecycle = Arc::new(Lifecycle::new());
    let output = Output::new(video, playback.clone(), send_end, lifecycle.clone());
    let queue = DispatchQueue::new("softscreen.capture", None);
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration(size, audio),
            Some(ProtocolObject::from_ref(&*output)),
        )
    };
    let mut session = Session {
        stream: stream.clone(),
        output,
        _display: display,
        geometry_task: None,
        lifecycle: lifecycle.clone(),
    };
    let add = |kind| unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*session.output),
                kind,
                Some(&queue),
            )
            .map_err(|e| e.to_string())
    };
    add(SCStreamOutputType::Screen)?;
    if audio {
        add(SCStreamOutputType::Audio)?;
    }
    let (send, result) = oneshot::channel();
    let send = Mutex::new(Some(send));
    let started = stream.clone();
    lifecycle.start();
    {
        // A start that completes after the session asked to stop stops the
        // stream here.
        let handler = RcBlock::new(move |error: *mut NSError| {
            let error = unsafe { error.as_ref() };
            if lifecycle.started(error.is_none()) {
                stop(&started, lifecycle.clone());
            }
            if let Some(send) = send.lock().unwrap().take() {
                let _ = send.send(error.map_or(Ok(()), |e| Err(e.to_string())));
            }
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
    }
    result.await??;
    session.geometry_task = Some(monitor(stream, source, size, audio, session.output.clone()));
    Ok(Capture {
        video: video_source.upcast(),
        audio: playback.map(|s| s.upcast()),
        ended,
        guard: Box::new(session),
    })
}
