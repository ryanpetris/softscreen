mod picker;
mod wgc;

use std::sync::Arc;

use cpal::traits::HostTrait;
use gstreamer as gst;
use windows::Graphics::Capture::GraphicsCaptureSession;
use winit::window::Window;

use crate::platform::casting::{Cancelled, Capabilities, Capture, Error, SourceKind};

pub(crate) fn check_media() -> Result<(), Error> {
    gst::init()?;
    for name in ["appsrc", "wasapi2src"] {
        gst::ElementFactory::make(name).build()?;
    }
    Ok(())
}

pub(crate) async fn capabilities() -> Result<Capabilities, Error> {
    gst::init()?;
    Ok(Capabilities {
        sources: if GraphicsCaptureSession::IsSupported().unwrap_or(false)
            && wgc::has_item_interop()
        {
            vec![SourceKind::Screen, SourceKind::Window]
        } else {
            vec![]
        },
        playback_audio: gst::ElementFactory::find("wasapi2src").is_some()
            && cpal::default_host().default_output_device().is_some(),
    })
}

pub(crate) async fn open(
    window: Arc<Window>,
    kind: SourceKind,
    audio: bool,
) -> Result<Capture, Error> {
    let handle = picker::run(window, kind).await?.ok_or(Cancelled)?;
    gst::init()?;
    let audio = audio
        .then(|| {
            gst::ElementFactory::make("wasapi2src")
                .property("loopback", true)
                .build()
        })
        .transpose()?;
    wgc::open(kind, handle, audio).await
}
