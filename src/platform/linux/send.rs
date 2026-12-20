#[path = "send/portal.rs"]
mod portal;
#[path = "send/x11.rs"]
mod x11;

use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStringExt;
use std::sync::Arc;

use gstreamer::{self as gst, prelude::*};
use tokio::process::Command;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::platform::casting::{Capabilities, Capture, Error, SourceKind};

fn source_bit(kind: SourceKind) -> u32 {
    match kind {
        SourceKind::Screen => 1,
        SourceKind::Window => 2,
        SourceKind::Extend => 4,
    }
}

fn sources(mask: u32) -> Vec<SourceKind> {
    [SourceKind::Screen, SourceKind::Window, SourceKind::Extend]
        .into_iter()
        .filter(|kind| mask & source_bit(*kind) != 0)
        .collect()
}

fn output_sink() -> Option<String> {
    let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider")?;
    provider.devices().iter().find_map(|device| {
        let props = device.properties()?;
        (device.device_class() == "Audio/Sink" && props.get::<bool>("is-default").ok()?)
            .then(|| props.get::<String>("node.name").ok())?
    })
}

fn build_pipewire_source(
    builder: gst::element_factory::ElementBuilder<'_>,
) -> Result<gst::Element, Error> {
    let source = builder.property("do-timestamp", true).build()?;
    source.unset_element_flags(gst::ElementFlags::PROVIDE_CLOCK);
    Ok(source)
}

fn monitor_audio(sink: &str) -> Result<gst::Element, Error> {
    let properties = gst::Structure::builder("properties")
        .field("stream.capture.sink", "true")
        .field("node.dont-fallback", "true")
        .build();
    build_pipewire_source(
        gst::ElementFactory::make("pipewiresrc")
            .property("target-object", sink)
            .property("stream-properties", properties),
    )
}

pub(crate) fn sync_cast_capture(capture: &Capture) -> Result<(), Error> {
    let (Some(video), Some(audio)) = (capture.video.downcast_ref::<gst::Bin>(), &capture.audio)
    else {
        return Ok(());
    };
    let screen = video
        .iterate_sources()
        .next()?
        .ok_or("Missing portal source")?;
    let setup = gst::SystemClock::obtain().time();
    for source in [&screen, audio] {
        // GstBaseSrc shifts each live stream to its first buffer's arrival.
        // Keep PipeWire's monotonic timestamps and use one pipeline origin.
        let mut properties = source
            .property::<Option<gst::Structure>>("stream-properties")
            .unwrap_or_else(|| gst::Structure::new_empty("properties"));
        properties.set("stream.is-live", "false");
        source.set_property("stream-properties", properties);
        use_pipeline_time(source, setup)?;
    }
    Ok(())
}

fn use_pipeline_time(source: &gst::Element, setup: gst::ClockTime) -> Result<(), Error> {
    let pad = source
        .static_pad("src")
        .ok_or("Missing PipeWire source pad")?;
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let source = pad.parent_element().unwrap();
        // PipeWire can deliver a buffer before the pipeline starts its clock.
        let Some(base) = source.base_time().filter(|t| *t != gst::ClockTime::ZERO) else {
            return gst::PadProbeReturn::Drop;
        };
        let buffer = info.buffer_mut().unwrap();
        // A queued sample from before playback would push later timestamps
        // backwards. Timestamps older than source setup use a different origin.
        let pts = match buffer.pts() {
            Some(t) if t >= base => Some(t - base),
            Some(t) if t >= setup => return gst::PadProbeReturn::Drop,
            _ => source.current_running_time(),
        };
        let buffer = buffer.make_mut();
        buffer.set_pts(pts);
        buffer.set_dts(pts);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

pub(crate) fn check_media() -> Result<(), Error> {
    for source in [
        monitor_audio("softscreen-check")?,
        portal::video_source(-1, 0, None)?,
        portal::video_source(-1, 0, Some(0))?,
    ] {
        if source
            .element_flags()
            .contains(gst::ElementFlags::PROVIDE_CLOCK)
            || !source.property::<bool>("do-timestamp")
        {
            return Err("PipeWire capture must use pipeline timestamps".into());
        }
    }
    Ok(())
}

pub(crate) async fn capabilities() -> Result<Capabilities, Error> {
    gst::init()?;
    let mask = portal::source_types().await? | x11::source_types();
    Ok(Capabilities {
        sources: sources(mask),
        playback_audio: output_sink().is_some(),
    })
}

fn parent_window(window: &Window) -> String {
    match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Xlib(handle)) => format!("x11:{:x}", handle.window),
        Ok(RawWindowHandle::Xcb(handle)) => format!("x11:{:x}", handle.window.get()),
        _ => String::new(),
    }
}

async fn dialog(command: &mut Command) -> Result<Option<OsString>, Error> {
    let output = match command.kill_on_drop(true).output().await {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err("Install zenity to use the picker without a desktop portal".into());
        }
        result => result?,
    };
    match output.status.code() {
        Some(0) => {
            let mut bytes = output.stdout;
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            Ok(Some(OsString::from_vec(bytes)))
        }
        Some(1) => Ok(None),
        _ => Err(format!("The source picker failed: {}", output.status).into()),
    }
}

pub(crate) async fn open(
    window: Arc<Window>,
    kind: SourceKind,
    audio: bool,
) -> Result<Capture, Error> {
    gst::init()?;
    let audio = audio
        .then(|| {
            let sink = output_sink().ok_or("No default PipeWire output is available")?;
            monitor_audio(&sink)
        })
        .transpose()?;
    if portal::source_types().await? & source_bit(kind) != 0 {
        let result = portal::capture(&parent_window(&window), kind, audio.clone()).await;
        match result {
            Err(error)
                if portal::unavailable(&error) && x11::source_types() & source_bit(kind) != 0 => {}
            other => return other,
        }
    }
    if x11::source_types() & source_bit(kind) != 0 {
        return x11::capture(kind, audio).await;
    }
    Err("The selected capture source is unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_skips_queued_buffers_and_keeps_capture_time() -> Result<(), Error> {
        gst::init()?;
        let pipeline = gst::Pipeline::new();
        let src = gstreamer_app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let sink = gstreamer_app::AppSink::builder()
            .sync(false)
            .async_(false)
            .build();
        let base = gst::SystemClock::obtain().time() - gst::ClockTime::SECOND;
        use_pipeline_time(src.upcast_ref(), base - gst::ClockTime::MSECOND)?;
        pipeline.add_many([src.upcast_ref::<gst::Element>(), sink.upcast_ref()])?;
        src.link(&sink)?;
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(base);
        pipeline.set_state(gst::State::Playing)?;
        let mut queued = gst::Buffer::new();
        queued.make_mut().set_pts(base - gst::ClockTime::MSECOND);
        src.push_buffer(queued)?;
        for ms in [0, 20, 640] {
            let time = gst::ClockTime::from_mseconds(ms);
            let mut buffer = gst::Buffer::new();
            buffer.make_mut().set_pts(base + time);
            src.push_buffer(buffer)?;
            let sample = sink.try_pull_sample(gst::ClockTime::SECOND).unwrap();
            let output = sample.buffer().unwrap();
            assert_eq!(output.pts(), Some(time));
            assert_eq!(output.dts(), Some(time));
        }
        pipeline.set_state(gst::State::Null)?;
        Ok(())
    }

    #[test]
    fn a_missing_portal_allows_fallback_and_refused_permission_ends_capture() {
        let missing: Error =
            zbus::Error::from(zbus::fdo::Error::ServiceUnknown(String::new())).into();
        let denied: Error = zbus::Error::from(zbus::fdo::Error::AccessDenied(String::new())).into();
        assert!(portal::unavailable(&missing));
        assert!(!portal::unavailable(&denied));
        assert!(!portal::unavailable(
            &crate::platform::casting::Cancelled.into()
        ));
    }
}
