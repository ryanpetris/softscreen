use crate::pairing::Resolution;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_webrtc::{
    WebRTCBundlePolicy, WebRTCICEGatheringState, WebRTCPeerConnectionState, WebRTCRTPTransceiver,
    WebRTCRTPTransceiverDirection, WebRTCSDPType, WebRTCSessionDescription,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Duration, timeout};

use super::Result;
use crate::media::stats::{self, Encoder, Reading};

pub(super) enum Signal {
    State(WebRTCPeerConnectionState),
    TransportLost,
    Error(String),
}

pub(super) struct Media {
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    encoder: Encoder,
    filter: gst::Element,
}

// BUNDLE needs each track's SSRC in the offer even before capture delivers a buffer.
// The RTP payloader reserves u32::MAX to request a random SSRC at startup.
fn track_ssrc(other: u32) -> u32 {
    loop {
        let ssrc = gst::glib::random_int();
        if ssrc != 0 && ssrc != u32::MAX && ssrc != other {
            return ssrc;
        }
    }
}

fn encoder_caps(resolution: Option<Resolution>) -> gst::Caps {
    // Convert locally to the matrix the receiver uses when VP8 over RTP loses the tag.
    let mut caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("colorimetry", "bt601")
        .build();
    if let Some(size) = resolution {
        let caps = caps.make_mut();
        for (axis, side) in [("width", size.width), ("height", size.height)] {
            let limit = i32::try_from(side.get()).unwrap_or(i32::MAX);
            if limit == 1 {
                caps.set(axis, 1i32);
            } else {
                caps.set(axis, gst::IntRange::new(1, limit));
            }
        }
        // Fix square pixels so the scaler preserves proportions in the encoded dimensions.
        caps.set("pixel-aspect-ratio", gst::Fraction::new(1, 1));
    }
    caps
}

fn encoder_input(resolution: Option<Resolution>) -> Result<[gst::Element; 3]> {
    Ok([
        gst::ElementFactory::make("videoscale")
            .property("add-borders", false)
            .build()?,
        gst::ElementFactory::make("videoconvert").build()?,
        gst::ElementFactory::make("capsfilter")
            .property("caps", encoder_caps(resolution))
            .build()?,
    ])
}

impl Media {
    pub fn new(
        video: gst::Element,
        audio: Option<gst::Element>,
        resolution: Option<Resolution>,
        events: UnboundedSender<Signal>,
        candidates: UnboundedSender<(u32, String)>,
        payload: Arc<AtomicU64>,
    ) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let webrtc = gst::ElementFactory::make("webrtcbin")
            .property("bundle-policy", WebRTCBundlePolicy::MaxBundle)
            .build()?;
        stats::count(&webrtc, "send_rtp_src_", payload)?;
        pipeline.add(&webrtc)?;
        let encoder = gst::ElementFactory::make("vp8enc")
            .property("deadline", 1i64)
            .property("cpu-used", 8i32)
            .property("threads", 4i32)
            .property("target-bitrate", 0i32)
            .build()?;
        let [scale, convert, raw] = encoder_input(resolution)?;
        let media = Self {
            filter: raw.clone(),
            pipeline,
            webrtc,
            encoder: Encoder::new(encoder.clone()),
        };
        let video_ssrc = track_ssrc(0);
        let video_caps = gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .field("encoding-name", "VP8")
            .field("clock-rate", 90_000i32)
            .field("payload", 96i32)
            .field("ssrc", video_ssrc)
            .build();
        media.track(
            &[
                video,
                scale,
                convert,
                raw,
                encoder,
                gst::ElementFactory::make("rtpvp8pay")
                    .property("pt", 96u32)
                    .property("ssrc", video_ssrc)
                    .build()?,
            ],
            &video_caps,
        )?;
        if let Some(audio) = audio {
            let raw = gst::Caps::builder("audio/x-raw")
                .field("rate", 48_000i32)
                .field("channels", 2i32)
                .build();
            let audio_ssrc = track_ssrc(video_ssrc);
            let opus = gst::Caps::builder("application/x-rtp")
                .field("media", "audio")
                .field("encoding-name", "OPUS")
                .field("clock-rate", 48_000i32)
                .field("encoding-params", "2")
                .field("sprop-stereo", "1")
                .field("payload", 97i32)
                .field("ssrc", audio_ssrc)
                .build();
            media.track(
                &[
                    audio,
                    gst::ElementFactory::make("audioconvert").build()?,
                    gst::ElementFactory::make("audioresample").build()?,
                    gst::ElementFactory::make("capsfilter")
                        .property("caps", raw)
                        .build()?,
                    gst::ElementFactory::make("opusenc").build()?,
                    gst::ElementFactory::make("rtpopuspay")
                        .property("pt", 97u32)
                        .property("ssrc", audio_ssrc)
                        .build()?,
                ],
                &opus,
            )?;
        }
        let ice = candidates.clone();
        media
            .webrtc
            .connect("on-ice-candidate", false, move |values| {
                let mline = values[1].get().unwrap();
                if let Some(candidate) = values[2].get::<Option<String>>().unwrap() {
                    let _ = ice.send((mline, candidate));
                }
                None
            });
        media
            .webrtc
            .connect_notify(Some("ice-gathering-state"), move |peer, _| {
                if peer.property::<WebRTCICEGatheringState>("ice-gathering-state")
                    == WebRTCICEGatheringState::Complete
                {
                    let _ = candidates.send((0, String::new()));
                }
            });
        let state = events.clone();
        media
            .webrtc
            .connect_notify(Some("connection-state"), move |peer, _| {
                let connection = peer.property::<WebRTCPeerConnectionState>("connection-state");
                let _ = state.send(Signal::State(connection));
            });
        media
            .pipeline
            .bus()
            .unwrap()
            .set_sync_handler(move |_, message| {
                match message.view() {
                    gst::MessageView::Error(e) => {
                        let factory = e
                            .src()
                            .and_then(|source| source.downcast_ref::<gst::Element>())
                            .and_then(|element| element.factory());
                        let signal = match factory.as_ref().map(|f| f.name()).as_deref() {
                            Some(
                                "nicesrc" | "nicesink" | "dtlsdec" | "dtlsenc" | "dtlssrtpdec"
                                | "dtlssrtpenc",
                            ) => Signal::TransportLost,
                            _ => Signal::Error(e.error().to_string()),
                        };
                        let _ = events.send(signal);
                    }
                    gst::MessageView::Eos(_) => {
                        let _ = events.send(Signal::Error("The capture source closed.".into()));
                    }
                    _ => (),
                }
                gst::BusSyncReply::Drop
            });
        Ok(media)
    }

    fn track(&self, elements: &[gst::Element], caps: &gst::Caps) -> Result<()> {
        self.pipeline.add_many(elements)?;
        gst::Element::link_many(elements)?;
        let filter = gst::ElementFactory::make("capsfilter")
            .property("caps", caps)
            .build()?;
        self.pipeline.add(&filter)?;
        elements.last().unwrap().link(&filter)?;
        let sink = self
            .webrtc
            .request_pad_simple("sink_%u")
            .ok_or("Could not add sender track.")?;
        let transceiver = sink.property::<WebRTCRTPTransceiver>("transceiver");
        transceiver.set_direction(WebRTCRTPTransceiverDirection::Sendonly);
        transceiver.set_codec_preferences(Some(caps));
        filter.static_pad("src").unwrap().link(&sink)?;
        Ok(())
    }

    async fn operation(
        &self,
        name: &str,
        value: &dyn ToValue,
    ) -> Result<Option<gst::promise::PromiseReply>> {
        let (promise, response) = gst::Promise::new_future();
        self.webrtc.emit_by_name::<()>(name, &[value, &promise]);
        let reply = timeout(Duration::from_secs(10), response)
            .await?
            .map_err(|_| format!("WebRTC {name} was interrupted."))?;
        if let Some(error) = reply
            .as_ref()
            .and_then(|r| r.get::<gst::glib::Error>("error").ok())
        {
            return Err(error.into());
        }
        Ok(reply)
    }

    pub fn resize(&self, resolution: Option<Resolution>) {
        self.filter.set_property("caps", encoder_caps(resolution));
    }

    pub async fn create_offer(&self) -> Result<WebRTCSessionDescription> {
        Ok(self
            .operation("create-offer", &None::<gst::Structure>)
            .await?
            .ok_or("Missing WebRTC offer.")?
            .get::<WebRTCSessionDescription>("offer")?)
    }

    pub async fn offer(&self) -> Result<(String, u32)> {
        self.pipeline.set_state(gst::State::Playing)?;
        let offer = self.create_offer().await?;
        self.operation("set-local-description", &offer).await?;
        Ok((offer.sdp().as_text()?, offer.sdp().medias_len()))
    }

    pub async fn answer(
        &self,
        text: String,
        media_lines: u32,
        proposal: Option<WebRTCSessionDescription>,
    ) -> Result<()> {
        const INVALID_ANSWER: &str = "The receiver sent an invalid media answer.";
        let sdp = crate::media::parse_sdp(&text).ok_or(INVALID_ANSWER)?;
        if sdp.medias_len() != media_lines
            || !sdp.medias().zip(["video", "audio"]).all(|(track, kind)| {
                track.media() == Some(kind)
                    && track.port() != 0
                    && track.attributes().any(|a| a.key() == "recvonly")
            })
        {
            return Err(INVALID_ANSWER.into());
        }
        if let Some(offer) = proposal {
            self.operation("set-local-description", &offer).await?;
        }
        let answer = WebRTCSessionDescription::new(WebRTCSDPType::Answer, sdp);
        self.operation("set-remote-description", &answer)
            .await
            .map_err(|error| match error.downcast_ref::<gst::glib::Error>() {
                Some(reason)
                    if matches!(
                        reason.kind::<gstreamer_webrtc::WebRTCError>(),
                        Some(
                            gstreamer_webrtc::WebRTCError::SdpSyntaxError
                                | gstreamer_webrtc::WebRTCError::FingerprintFailure
                        )
                    ) =>
                {
                    INVALID_ANSWER.into()
                }
                Some(_) => "Could not apply the media answer.".into(),
                None => error,
            })?;
        Ok(())
    }

    pub async fn measure(&self, report: impl FnMut(Option<Reading>)) -> std::convert::Infallible {
        stats::measure(&self.webrtc, Some(&self.encoder), report).await
    }

    pub fn ice(&self, mline: u32, candidate: &str) {
        self.webrtc
            .emit_by_name::<()>("add-ice-candidate", &[&mline, &candidate]);
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_media() -> Media {
        gst::init().unwrap();
        let source = || {
            gst::ElementFactory::make("appsrc")
                .property("is-live", true)
                .build()
                .unwrap()
        };
        let (events, _events) = tokio::sync::mpsc::unbounded_channel();
        let (ice, _ice) = tokio::sync::mpsc::unbounded_channel();
        Media::new(
            source(),
            Some(source()),
            None,
            events,
            ice,
            Default::default(),
        )
        .unwrap()
    }

    fn decoded_frames(
        limit: Option<Resolution>,
        sizes: &[(i32, i32)],
        pixel: [u8; 4],
    ) -> Vec<gst::Sample> {
        gst::init().unwrap();
        let source = gstreamer_app::AppSrc::builder()
            .format(gst::Format::Time)
            .build();
        let [scale, convert, filter] = encoder_input(limit).unwrap();
        // Limit compression error so the readback can distinguish the two color matrices.
        let codec = gst::parse::bin_from_description(
            "vp8enc deadline=1 min-quantizer=4 max-quantizer=4 ! rtpvp8pay ! rtpvp8depay ! vp8dec ! appsink name=decoded sync=false",
            true,
        ).unwrap();
        let sink = codec
            .by_name("decoded")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        let pipeline = gst::Pipeline::new();
        let elements = [
            source.upcast_ref(),
            &scale,
            &convert,
            &filter,
            codec.upcast_ref(),
        ];
        pipeline.add_many(elements).unwrap();
        gst::Element::link_many(elements).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        let mut samples = Vec::new();
        for (index, &(width, height)) in sizes.iter().enumerate() {
            let caps = gst::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .field("width", width)
                .field("height", height)
                .field("framerate", gst::Fraction::new(25, 1))
                .build();
            source.set_caps(Some(&caps));
            let mut frame = gst::Buffer::from_mut_slice(pixel.repeat((width * height) as usize));
            frame
                .get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(index as u64 * 40));
            source.push_buffer(frame).unwrap();
            samples.push(
                sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                    .expect("decoded VP8 frame"),
            );
        }
        pipeline.set_state(gst::State::Null).unwrap();
        samples
    }

    #[test]
    fn native_video_fits_the_receiver_as_the_capture_resizes() {
        let sizes = [(960, 540), (360, 640), (96, 72)];
        for (limit, expected) in [
            (None, sizes),
            (
                Resolution::new(320, 320),
                [(320, 180), (180, 320), (96, 72)],
            ),
            (
                Resolution::fit(Resolution::new(640, 160), Resolution::new(256, 360)),
                [(256, 144), (90, 160), (96, 72)],
            ),
            (Resolution::new(1, 1), [(1, 1); 3]),
        ] {
            for (sample, (width, height)) in
                decoded_frames(limit, &sizes, [255; 4]).iter().zip(expected)
            {
                let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
                assert_eq!((info.width() as i32, info.height() as i32), (width, height));
                let buffer = sample.buffer().unwrap().map_readable().unwrap();
                assert!(
                    buffer[0] > 220,
                    "white capture became black at {width}x{height}"
                );
            }
        }
    }

    #[test]
    fn native_yuv_capture_accepts_different_or_unknown_color_tags() {
        gst::init().unwrap();
        for tag in ["bt709", "unknown"] {
            let source = gst::parse::bin_from_description(&format!(
                "videotestsrc num-buffers=1 ! capsfilter caps=video/x-raw,format=I420,colorimetry={tag}"
            ), true).unwrap();
            let [scale, convert, filter] = encoder_input(None).unwrap();
            let sink = gstreamer_app::AppSink::builder().build();
            let pipeline = gst::Pipeline::new();
            let elements = [
                source.upcast_ref(),
                &scale,
                &convert,
                &filter,
                sink.upcast_ref(),
            ];
            pipeline.add_many(elements).unwrap();
            gst::Element::link_many(elements).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(3))
                .unwrap();
            pipeline.set_state(gst::State::Null).unwrap();
            assert_eq!(
                sample
                    .caps()
                    .unwrap()
                    .structure(0)
                    .unwrap()
                    .get::<&str>("colorimetry")
                    .unwrap(),
                "bt601"
            );
        }
    }

    #[test]
    fn native_sd_and_hd_colors_survive_vp8_playback() {
        use gstreamer_video::{VideoFrameRef, prelude::VideoFrameExt};

        for [r, g, b] in [[255u8, 0, 0], [32, 180, 224]] {
            for sample in decoded_frames(None, &[(640, 480), (1920, 1080)], [b, g, r, 255]) {
                let caps = sample.caps().unwrap();
                let info = gstreamer_video::VideoInfo::from_caps(caps).unwrap();
                let color = crate::decode::Color::from_caps(caps);
                assert!(!color.full_range);
                let frame =
                    VideoFrameRef::from_buffer_ref_readable(sample.buffer().unwrap(), &info)
                        .unwrap();
                let center = |plane: u32| {
                    let stride = frame.plane_stride()[plane as usize] as usize;
                    let pos = frame.comp_height(plane) as usize / 2 * stride
                        + frame.comp_width(plane) as usize / 2;
                    f32::from(frame.plane_data(plane).unwrap()[pos])
                };
                let y = (center(0) - 16.) / 219.;
                let cb = (center(1) - 128.) / 224.;
                let cr = (center(2) - 128.) / 224.;
                let red = y + 2. * (1. - color.kr) * cr;
                let blue = y + 2. * (1. - color.kb) * cb;
                let green = (y - color.kr * red - color.kb * blue) / (1. - color.kr - color.kb);
                for (actual, expected) in [red, green, blue].into_iter().zip([r, g, b]) {
                    assert!(
                        ((actual * 255.).clamp(0., 255.) - f32::from(expected)).abs() < 6.,
                        "{}p: expected {expected}, got {}",
                        info.height(),
                        actual * 255.
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn answer_errors_distinguish_invalid_sdp_from_an_operation_timeout() {
        let media = test_media();
        let (offer, lines) = media.offer().await.unwrap();
        let offer = offer
            .replace("a=sendonly", "a=recvonly")
            .replace("m=audio 0 ", "m=audio 9 ");
        for dropped in [
            offer.replace("m=audio 9 ", "m=audio 0 "),
            offer.replace("a=recvonly", "a=inactive"),
        ] {
            assert!(media.answer(dropped, lines, None).await.is_err());
        }
        let invalid = offer.replace("a=ice-pwd:", "a=x-pwd:");
        assert_eq!(
            media
                .answer(invalid, lines, None)
                .await
                .unwrap_err()
                .to_string(),
            "The receiver sent an invalid media answer."
        );
        let rejected = media
            .webrtc
            .connect("set-remote-description", false, |args| {
                args[0]
                    .get::<gst::Element>()
                    .unwrap()
                    .stop_signal_emission_by_name("set-remote-description");
                let error =
                    gst::glib::Error::new(gstreamer_webrtc::WebRTCError::InvalidState, "Closed");
                args[2].get::<gst::Promise>().unwrap().reply(Some(
                    gst::Structure::builder("reply")
                        .field("error", error)
                        .build(),
                ));
                None
            });
        assert_eq!(
            media
                .answer(offer.clone(), lines, None)
                .await
                .unwrap_err()
                .to_string(),
            "Could not apply the media answer."
        );
        media.webrtc.disconnect(rejected);
        let (held, pending) = std::sync::mpsc::channel();
        media
            .webrtc
            .connect("set-remote-description", false, move |args| {
                args[0]
                    .get::<gst::Element>()
                    .unwrap()
                    .stop_signal_emission_by_name("set-remote-description");
                held.send(args[2].get::<gst::Promise>().unwrap()).unwrap();
                None
            });
        tokio::time::pause();
        assert!(
            media
                .answer(offer, lines, None)
                .await
                .unwrap_err()
                .is::<tokio::time::error::Elapsed>()
        );
        pending.try_recv().unwrap().interrupt();
    }

    #[tokio::test]
    async fn a_rejected_proposal_leaves_both_tracks_ready_for_the_next_offer() {
        use crate::media::Offer;
        let media = test_media();
        let (sdp, count) = media.offer().await.unwrap();
        let receiver = gst::ElementFactory::make("webrtcbin")
            .property("bundle-policy", WebRTCBundlePolicy::MaxBundle)
            .build()
            .unwrap();
        receiver.set_state(gst::State::Playing).unwrap();
        let (_stop, mut stopped) = tokio::sync::oneshot::channel();
        let current = Offer::parse(&sdp).unwrap();
        current.add_tracks(&receiver).unwrap();
        let answer = current.answer(&receiver, &mut stopped).await.unwrap();
        media
            .answer(answer.sdp().as_text().unwrap(), count, None)
            .await
            .unwrap();
        let rejected = media.create_offer().await.unwrap();
        assert!(Offer::parse(&rejected.sdp().as_text().unwrap().replace("VP8", "VP9")).is_err());
        let proposal = media.create_offer().await.unwrap();
        let next = Offer::parse(&proposal.sdp().as_text().unwrap()).unwrap();
        assert!(next.can_replace(&current));
        let answer = next.answer(&receiver, &mut stopped).await.unwrap();
        media
            .answer(answer.sdp().as_text().unwrap(), count, Some(proposal))
            .await
            .unwrap();
        receiver.set_state(gst::State::Null).unwrap();
        assert_eq!(media.pipeline.current_state(), gst::State::Playing);
    }

    #[tokio::test]
    async fn offer_identifies_both_rtp_sources_before_capture_starts() {
        let media = test_media();
        let (offer, lines) = media.offer().await.unwrap();
        assert_eq!(lines, 2);
        crate::media::Offer::parse(&offer).unwrap();
        let sdp = crate::media::parse_sdp(&offer).unwrap();
        let mut sources = Vec::new();
        for (track, payloader) in sdp.medias().zip(["rtpvp8pay", "rtpopuspay"]) {
            let ssrc: u32 = track
                .attribute_val("ssrc")
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let element = media
                .pipeline
                .children()
                .into_iter()
                .find(|e| e.factory().is_some_and(|f| f.name() == payloader))
                .unwrap();
            assert_eq!(ssrc, element.property::<u32>("ssrc"));
            sources.push(ssrc);
        }
        assert_eq!(sources.len(), 2);
        assert_ne!(sources[0], sources[1]);
    }
}
