use axum::body::Bytes;
use futures_util::StreamExt;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;
use tokio::sync::{mpsc, oneshot};

use super::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Format {
    pub mime: &'static str,
    pub m2ts: bool,
}

impl Format {
    pub fn select(sink: &str, audio: bool) -> Result<Self, Error> {
        for entry in sink.split(',') {
            let mut fields = entry.trim().splitn(4, ':');
            let (Some(protocol), Some(_), Some(mime), Some(features)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !protocol.eq_ignore_ascii_case("http-get") {
                continue;
            }
            let (mime, m2ts) = match mime.to_ascii_lowercase().as_str() {
                "video/mpeg" | "*" => ("video/mpeg", false),
                "video/mp2t" => ("video/mp2t", false),
                "video/vnd.dlna.mpeg-tts" => ("video/vnd.dlna.mpeg-tts", true),
                _ => continue,
            };
            // An explicit DLNA profile narrows a generic MPEG container offer.
            let features = features.to_ascii_uppercase();
            if let Some(profile) = features
                .split(';')
                .find_map(|f| f.trim().strip_prefix("DLNA.ORG_PN="))
                && (!profile.starts_with("AVC_TS_")
                    || !profile.contains("_HD_")
                    || (audio && !profile.contains("_AAC"))
                    || profile.ends_with("_ISO") == m2ts)
            {
                continue;
            }
            return Ok(Self { mime, m2ts });
        }
        Err(if audio {
            "The DLNA receiver does not offer MPEG-TS with H.264 and AAC audio."
        } else {
            "The DLNA receiver does not offer MPEG-TS with H.264 video."
        }
        .into())
    }
}

pub(super) struct Media {
    pipeline: gst::Pipeline,
    sink: AppSink,
}

impl Media {
    pub fn new(
        video: gst::Element,
        audio: Option<gst::Element>,
        format: Format,
    ) -> Result<Self, Error> {
        let pipeline = gst::Pipeline::new();
        let sink = AppSink::builder().sync(false).max_buffers(1).build();
        let mux = gst::ElementFactory::make("mpegtsmux")
            .property("m2ts-mode", format.m2ts)
            .property("alignment", 7i32)
            .build()?;
        pipeline.add_many([&mux, sink.upcast_ref()])?;
        mux.link(&sink)?;
        let track = |source: gst::Element, description: &str| -> Result<(), Error> {
            let codec = gst::parse::bin_from_description(description, true)?;
            pipeline.add_many([&source, codec.upcast_ref()])?;
            gst::Element::link_many([&source, codec.upcast_ref(), &mux])?;
            Ok(())
        };
        let encoder = if gst::ElementFactory::find("openh264enc").is_some() {
            "openh264enc bitrate=4000000 rate-control=bitrate gop-size=30"
        } else if gst::ElementFactory::find("x264enc").is_some() {
            "x264enc tune=zerolatency speed-preset=veryfast bitrate=4000 key-int-max=30"
        } else {
            return Err("DLNA requires the GStreamer openh264enc or x264enc encoder.".into());
        };
        track(
            video,
            &format!(
                "videoscale ! videoconvert ! videorate ! \
                 video/x-raw,format=I420,width=1280,height=720,pixel-aspect-ratio=1/1,framerate=30/1 ! \
                 {encoder} ! video/x-h264,profile=main ! h264parse config-interval=-1 ! \
                 video/x-h264,stream-format=byte-stream,alignment=au ! queue"
            ),
        )?;
        if let Some(audio) = audio {
            let encoder = ["fdkaacenc", "voaacenc"]
                .into_iter()
                .find(|name| gst::ElementFactory::find(name).is_some())
                .ok_or("DLNA audio requires the GStreamer fdkaacenc or voaacenc encoder.")?;
            track(
                audio,
                &format!(
                    "audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! \
                     {encoder} ! aacparse ! audio/mpeg,mpegversion=4,stream-format=adts ! queue"
                ),
            )?;
        }
        Ok(Self { pipeline, sink })
    }

    pub async fn run(
        &self,
        mut requests: mpsc::Receiver<mpsc::Sender<Bytes>>,
        started: oneshot::Sender<()>,
    ) -> Result<(), Error> {
        let mut output = requests
            .recv()
            .await
            .ok_or("The DLNA media server closed.")?;
        let mut samples = self.sink.stream();
        let mut bus = self
            .pipeline
            .bus()
            .unwrap()
            .stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);
        self.pipeline.set_state(gst::State::Playing)?;
        let mut started = Some(started);
        loop {
            let stream = async {
                while let Some(sample) = samples.next().await {
                    let buffer = sample.buffer().ok_or("Missing MPEG-TS data.")?;
                    let bytes = Bytes::copy_from_slice(buffer.map_readable()?.as_slice());
                    if output.send(bytes).await.is_err() {
                        return Ok::<_, Error>(());
                    }
                    if let Some(started) = started.take() {
                        let _ = started.send(());
                    }
                }
                Err("The DLNA encoder stopped.".into())
            };
            tokio::select! {
                message = bus.next() => {
                    if let Some(gst::MessageView::Error(error)) = message.as_ref().map(|m| m.view()) {
                        return Err(error.error().into());
                    }
                    return Err("The capture source closed.".into());
                }
                Some(next) = requests.recv() => {
                    output = next;
                    continue;
                }
                _ = output.closed() => {}
                result = stream => result?,
            }
            // Some renderers close a probe GET before opening the playback GET.
            output = tokio::time::timeout(super::FETCH_TIMEOUT, requests.recv())
                .await
                .map_err(|_| "The DLNA receiver disconnected.")?
                .ok_or("The DLNA media server closed.")?;
        }
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
