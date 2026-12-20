use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use futures_util::{StreamExt, stream};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;
use gstreamer_video::UpstreamForceKeyUnitEvent;
use rtcp_types::{Compound, Packet};
use serde::Deserialize;
use tokio::net::UdpSocket;
use tokio::time::{Instant, interval};

use super::rtp::{AUDIO_BITRATE, Track, VIDEO_BITRATE};
use super::{INACTIVITY, Result, Status};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Answer {
    udp_port: std::num::NonZeroU16,
    send_indexes: Vec<usize>,
    ssrcs: Vec<u32>,
    constraints: Option<Constraints>,
}

#[derive(Deserialize)]
struct Constraints {
    audio: Option<AudioLimits>,
    video: VideoLimits,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioLimits {
    max_channels: u32,
    max_sample_rate: u32,
    max_bit_rate: i32,
    min_bit_rate: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoLimits {
    max_dimensions: Dimensions,
    max_pixels_per_second: Option<f64>,
    min_bit_rate: Option<i32>,
    max_bit_rate: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Dimensions {
    width: u32,
    height: u32,
    frame_rate: Option<Rate>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Rate {
    Fraction(String),
    Number(f64),
}

#[derive(Debug)]
pub(super) struct Profile {
    port: u16,
    fps: i32,
    low: i32,
    high: i32,
}

impl Profile {
    fn negotiate(answer: Answer, audio: bool) -> Result<Self> {
        let mut profile = Self {
            port: answer.udp_port.get(),
            fps: 30,
            low: 300_000,
            high: VIDEO_BITRATE,
        };
        let Some(limits) = answer.constraints else {
            return Ok(profile);
        };
        if audio
            && let Some(a) = limits.audio
            && (a.max_channels < 2
                || a.max_sample_rate < 48000
                || a.max_bit_rate < AUDIO_BITRATE
                || a.min_bit_rate.is_some_and(|v| v > AUDIO_BITRATE))
        {
            return Err("The receiver cannot play the offered stereo audio.".into());
        }
        let video = limits.video;
        let size = video.max_dimensions;
        let fps = match size.frame_rate {
            Some(Rate::Number(n)) => n,
            Some(Rate::Fraction(s)) => {
                let rate = gst::Fraction(s.parse().map_err(|_| "Invalid Cast frame rate.")?);
                f64::from(rate.numer()) / f64::from(rate.denom())
            }
            None => 30.0,
        };
        profile.fps = profile.fps.min(fps as i32);
        if let Some(pixels) = video.max_pixels_per_second {
            profile.fps = profile.fps.min((pixels / (1280.0 * 720.0)) as i32);
        }
        profile.low = profile.low.max(video.min_bit_rate.unwrap_or_default());
        profile.high = profile.high.min(video.max_bit_rate);
        if profile.fps < 1 || size.width < 1280 || size.height < 720 || profile.low > profile.high {
            return Err("The receiver cannot play the offered 720p video.".into());
        }
        Ok(profile)
    }
}

pub(super) fn select(tracks: &mut [Track], answer: Answer) -> Result<Profile> {
    if answer.send_indexes.len() != answer.ssrcs.len() {
        return Err("Incomplete Cast stream selection.".into());
    }
    for (&index, &ssrc) in answer.send_indexes.iter().zip(&answer.ssrcs) {
        let track = tracks.get_mut(index).ok_or("Unknown Cast stream.")?;
        if track.receiver.replace(ssrc).is_some() {
            return Err("Duplicate Cast stream selection.".into());
        }
    }
    if tracks.iter().any(|t| t.is_video() && t.receiver.is_none()) {
        return Err("The Cast receiver did not accept VP8 video.".into());
    }
    if tracks.iter().any(|t| t.receiver.is_none()) {
        return Err("The Cast receiver did not accept the requested Opus audio.".into());
    }
    Profile::negotiate(answer, tracks.iter().any(|t| !t.is_video()))
}

// RTCP reports loss in units of 1/256. Back off above 2% loss and
// recover in smaller steps during loss-free reporting intervals.
fn adjust_bitrate(current: i32, loss: u8, profile: &Profile) -> i32 {
    match loss {
        0 => (current + 100_000).min(profile.high),
        1..=5 => current,
        _ => (current * 4 / 5).max(profile.low),
    }
}

struct CapturePipeline(gst::Pipeline);

impl Drop for CapturePipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

impl CapturePipeline {
    fn add(&self, source: gst::Element, encoder: &str) -> Result<AppSink> {
        let codec = gst::parse::bin_from_description(encoder, true)?;
        let sink = AppSink::builder()
            .sync(false)
            .async_(false)
            .max_buffers(1)
            .build();
        let elements = [&source, codec.upcast_ref(), sink.upcast_ref()];
        self.0.add_many(elements)?;
        gst::Element::link_many(elements)?;
        Ok(sink)
    }

    async fn reports(&self, socket: &UdpSocket, tracks: &[Track], epoch: Duration) -> Result<()> {
        // Both RTP clocks use the same pipeline running time and NTP sample.
        let Some(time) = self.0.current_running_time() else {
            return Ok(());
        };
        let wall = epoch + Duration::from_nanos(time.nseconds());
        for track in tracks {
            socket.send(&track.report(wall, time.nseconds())?).await?;
        }
        Ok(())
    }
}

async fn handle_feedback(
    socket: &UdpSocket,
    tracks: &mut [Track],
    sinks: &[AppSink],
    packet: Packet<'_>,
    loss: &mut Option<u8>,
) -> Result<bool> {
    match packet {
        Packet::Rr(report) => {
            let Some(track) = tracks.iter().find(|t| t.receiver == Some(report.ssrc())) else {
                return Ok(false);
            };
            if track.is_video()
                && let Some(block) = report.report_blocks().find(|b| b.ssrc() == track.sender)
            {
                *loss = Some(block.fraction_lost().max(loss.unwrap_or(0)));
            }
        }
        Packet::PayloadFeedback(message) => {
            let Some((track, sink)) = tracks.iter_mut().zip(sinks).find(|(t, _)| {
                t.receiver == Some(message.sender_ssrc()) && t.sender == message.media_ssrc()
            }) else {
                return Ok(false);
            };
            if track.feedback(socket, &message).await? {
                sink.send_event(UpstreamForceKeyUnitEvent::builder().build());
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn limit_video_rate(video: &gst::Element, fps: i32) -> Result<()> {
    // Keep capture timestamps for lip sync. After an idle screen, restart the
    // cadence at the next frame so missed intervals can't cause a burst.
    let period = gst::ClockTime::SECOND / fps as u64;
    let next = Mutex::new(None);
    let pad = video.static_pad("src").ok_or("Missing raw video pad")?;
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
        let Some(pts) = probe.buffer().and_then(|b| b.pts()) else {
            return gst::PadProbeReturn::Ok;
        };
        let mut next = next.lock().unwrap();
        let due = next.unwrap_or(pts);
        // Allow capture jitter halfway between the preceding refresh and the
        // expected frame when the display runs at twice the Cast rate.
        if pts + period / 4 < due {
            return gst::PadProbeReturn::Drop;
        }
        let start = if pts >= due + period { pts } else { due };
        *next = Some(start + period);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

pub(super) async fn stream(
    mut local: SocketAddr,
    mut peer: SocketAddr,
    profile: Profile,
    mut tracks: Vec<Track>,
    video: gst::Element,
    audio: Option<gst::Element>,
    status: impl Fn(Status),
) -> Result<()> {
    local.set_port(0);
    peer.set_port(profile.port);
    let socket = UdpSocket::bind(local).await?;
    socket.connect(peer).await?;
    let pipeline = CapturePipeline(gst::Pipeline::new());
    let mut sinks = Vec::new();
    let has_audio = audio.is_some();
    if let Some(audio) = audio {
        let codec = format!(
            "audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! opusenc bitrate={AUDIO_BITRATE}"
        );
        sinks.push(pipeline.add(audio, &codec)?);
    }
    let mut bitrate = profile.high;
    limit_video_rate(&video, profile.fps)?;
    let codec = format!(
        "videoscale ! videoconvert ! \
         video/x-raw,format=I420,width=1280,height=720,pixel-aspect-ratio=1/1,colorimetry=bt601 ! \
         vp8enc name=video_encoder deadline=1 cpu-used=8 threads=4 keyframe-max-dist=60 target-bitrate={bitrate}"
    );
    sinks.push(pipeline.add(video, &codec)?);
    let encoder = pipeline
        .0
        .by_name("video_encoder")
        .ok_or("Missing Cast video encoder.")?;
    let mut interval_loss: Option<u8> = None;
    // The pipeline posts EOS only after all branches end. Stop if either
    // requested track closes so a video cast cannot silently lose audio.
    let mut samples = stream::select_all(sinks.iter().enumerate().map(|(i, sink)| {
        sink.stream()
            .map(move |s| Some((i, s)))
            .chain(stream::iter([None]))
    }));
    let mut bus = pipeline
        .0
        .bus()
        .unwrap()
        .stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);
    pipeline.0.set_state(gst::State::Playing)?;
    // Anchor once so a wall clock correction cannot move either track.
    let elapsed = pipeline
        .0
        .current_running_time()
        .unwrap_or(gst::ClockTime::ZERO);
    let epoch = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?
        - Duration::from_nanos(elapsed.nseconds());
    let mut reports = interval(Duration::from_millis(500));
    let mut feedback = vec![0; 65536];
    let mut last = Instant::now();
    let mut started = false;
    loop {
        tokio::select! {
            message = bus.next() => {
                if let Some(gst::MessageView::Error(error)) = message.as_ref().map(|m| m.view()) {
                    return Err(error.error().into());
                }
                return Err("The capture source closed.".into());
            }
            _ = reports.tick() => {
                if last.elapsed() >= INACTIVITY {
                    return Err("The receiver stopped sending Cast feedback.".into());
                }
                if let Some(loss) = interval_loss.take() {
                    let target = adjust_bitrate(bitrate, loss, &profile);
                    if target != bitrate {
                        encoder.set_property("target-bitrate", target);
                        bitrate = target;
                    }
                }
                pipeline.reports(&socket, &tracks, epoch).await?;
            }
            size = socket.recv(&mut feedback) => {
                if let Ok(compound) = Compound::parse(&feedback[..size?]) {
                    for packet in compound.flatten() {
                        if handle_feedback(&socket, &mut tracks, &sinks, packet, &mut interval_loss).await? {
                            last = Instant::now();
                        }
                    }
                }
            }
            sample = samples.next() => {
                let (i, sample) = sample.flatten().ok_or("The Cast encoder stopped.")?;
                let track = &mut tracks[i];
                let buffer = sample.buffer().ok_or("Missing Cast frame.")?;
                let time = sample.segment().and_then(|s| s.downcast_ref::<gst::ClockTime>())
                    .and_then(|s| s.to_running_time(buffer.pts())).ok_or("Missing Cast timestamp.")?;
                let key = !track.is_video() || !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                let data = buffer.map_readable()?.as_slice().to_vec();
                if data.is_empty() { continue; }
                track.send(&socket, time.nseconds(), key, data).await?;
                if track.is_video() && !started {
                    started = true;
                    let text = if has_audio { "Sharing." } else { "Sharing without audio." };
                    status(Status::Message(text.into()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{KeyIvInit, StreamCipher};
    use data_encoding::HEXLOWER;
    use rtcp_types::{
        PayloadFeedback, Pli, ReceiverReport, ReportBlock, RtcpPacketParser, RtcpPacketWriterExt,
        SenderReport,
    };
    use rtp_types::RtpPacket;
    use serde_json::json;
    use std::net::Ipv4Addr;

    #[test]
    fn requires_every_requested_stream() -> Result<()> {
        let answer = |indexes: Vec<usize>, ssrcs: Vec<u32>| {
            serde_json::from_value(json!({
                "sendIndexes":indexes, "ssrcs":ssrcs, "udpPort":2344
            }))
            .unwrap()
        };
        let tracks = || -> Result<_> { Ok([Track::audio()?, Track::video()?]) };
        let error = select(&mut tracks()?, answer(vec![1], vec![7])).unwrap_err();
        assert!(error.to_string().contains("audio"));
        assert!(select(&mut tracks()?, answer(vec![0], vec![7])).is_err());
        assert!(select(&mut tracks()?, answer(vec![0, 0], vec![7, 8])).is_err());
        assert!(select(&mut tracks()?, answer(vec![0, 1], vec![7])).is_err());
        let mut pair = tracks()?;
        assert_eq!(
            select(&mut pair, answer(vec![1, 0], vec![7, 8]))?.port,
            2344
        );
        assert_eq!(pair[0].receiver, Some(8));
        select(&mut [Track::video()?], answer(vec![0], vec![7]))?;
        Ok(())
    }

    #[test]
    fn reports_share_an_ntp_instant_across_different_rtp_rates() -> Result<()> {
        let wall = Duration::from_millis(1500);
        for (track, expected) in [(Track::video()?, 112500), (Track::audio()?, 60000)] {
            let bytes = track.report(wall, 1_250_000_000)?;
            let report = SenderReport::parse(&bytes)?;
            assert_eq!(report.ntp_timestamp(), (2_208_988_801 << 32) | 0x80000000);
            assert_eq!(report.rtp_timestamp(), expected);
            assert_eq!(report.ssrc(), track.sender);
        }
        Ok(())
    }

    #[tokio::test]
    async fn video_keeps_audio_time_across_a_capture_gap() -> Result<()> {
        gst::init()?;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let peer = socket.local_addr()?;
        let profile = Profile {
            port: peer.port(),
            fps: 25,
            low: 300_000,
            high: VIDEO_BITRATE,
        };
        let source = |caps: &str, size, times: &[u64]| -> Result<gst::Element> {
            let src = gstreamer_app::AppSrc::builder()
                .format(gst::Format::Time)
                .is_live(true)
                .caps(&caps.parse::<gst::Caps>()?)
                .build();
            for &ms in times {
                let mut buffer = gst::Buffer::from_mut_slice(vec![0u8; size]);
                buffer.make_mut().set_pts(gst::ClockTime::from_mseconds(ms));
                src.push_buffer(buffer)?;
            }
            Ok(src.upcast())
        };
        let video = source(
            "video/x-raw,format=BGRx,width=320,height=180,framerate=0/1,max-framerate=60/1",
            320 * 180 * 4,
            &[100, 120, 140, 640, 660, 679, 700, 720],
        )?;
        let audio = source(
            "audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=2",
            960 * 4,
            &[640, 660, 680],
        )?;
        let tracks = vec![Track::audio()?, Track::video()?];
        let receive = async {
            let mut buf = [0; 1500];
            let mut audio = None;
            let mut video = Vec::new();
            while audio.is_none() || video.len() < 5 {
                let n = socket.recv(&mut buf).await?;
                if buf[1] == 200 {
                    continue;
                }
                let packet = RtpPacket::parse(&buf[..n])?;
                if packet.payload_type() == 127 {
                    audio.get_or_insert(packet.timestamp());
                } else if packet.marker_bit() {
                    video.push(packet.timestamp());
                }
            }
            assert_eq!(video, [100, 140, 640, 679, 720].map(|ms| ms * 90));
            assert_eq!(audio, Some(640 * 48));
            Ok(())
        };
        tokio::select! {
            result = stream(peer, peer, profile, tracks, video, Some(audio), |_| {}) => result,
            result = tokio::time::timeout(Duration::from_secs(5), receive) => result?,
        }
    }

    #[tokio::test]
    async fn live_encoders_respond_to_loss_and_keyframe_requests() -> Result<()> {
        gst::init()?;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let peer = socket.local_addr()?;
        let video = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property_from_str("pattern", "ball")
            .build()?;
        let audio = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()?;
        let mut tracks = vec![Track::audio()?, Track::video()?];
        let profile = select(
            &mut tracks,
            serde_json::from_value(json!({
                "udpPort":peer.port(), "sendIndexes":[0,1], "ssrcs":[11,12],
                "constraints":{"video":{"maxDimensions":{"width":1920,"height":1080,"frameRate":"60/1"},
                    "maxBitRate":3000000, "maxPixelsPerSecond":23040000}}
            }))?,
        )?;
        assert_eq!((profile.high, profile.fps), (3000000, 25));
        let source = tracks[1].sender;
        let offer = tracks[1].offer(1);
        assert_eq!(tracks[0].offer(0)["rtpPayloadType"], 127);
        assert_eq!(offer["rtpPayloadType"], 96);
        let receive = async {
            let mut buf = [0; 1500];
            let mut opus = false;
            let mut keyframe = false;
            let mut requested = false;
            let mut recovered = false;
            loop {
                let (n, sender) = socket.recv_from(&mut buf).await?;
                if buf[1] == 200 {
                    continue;
                }
                let packet = RtpPacket::parse(&buf[..n])?;
                let payload = packet.payload();
                if packet.payload_type() == 127 {
                    assert_eq!(payload[0], 0xc0);
                    assert_eq!(payload[1], payload[6]);
                    opus = true;
                    continue;
                }
                assert_eq!(packet.payload_type(), 96);
                assert_eq!(packet.ssrc(), source);
                if payload[2..4] != [0, 0] {
                    continue;
                }
                let id = payload[1];
                let key = payload[0] == 0xc0;
                assert_eq!(payload[6], if key { id } else { id.wrapping_sub(1) });
                let decode = |field: &str| {
                    HEXLOWER
                        .decode(offer[field].as_str().unwrap().as_bytes())
                        .unwrap()
                };
                let mut iv = decode("aesIvMask");
                iv[11] ^= id;
                let mut data = payload[7..].to_vec();
                ctr::Ctr128BE::<aes::Aes128>::new_from_slices(&decode("aesKey"), &iv)
                    .unwrap()
                    .apply_keystream(&mut data);
                assert_eq!(data[0] & 1 == 0, key);
                if key {
                    assert_eq!(data[3..6], [0x9d, 0x01, 0x2a]);
                    keyframe = true;
                    recovered |= requested;
                } else if !requested {
                    assert!(keyframe);
                    requested = true;
                    let mut feedback = [0; 44];
                    ReceiverReport::builder(12)
                        .add_report_block(ReportBlock::builder(source).fraction_lost(64))
                        .write_into(&mut feedback[..32])?;
                    PayloadFeedback::builder(&Pli::builder())
                        .sender_ssrc(12)
                        .media_ssrc(source)
                        .write_into(&mut feedback[32..])?;
                    socket.send_to(&feedback, sender).await?;
                }
                let pipeline = video.parent().unwrap().downcast::<gst::Pipeline>().unwrap();
                let encoder = pipeline.by_name("video_encoder").unwrap();
                if opus && recovered && encoder.property::<i32>("target-bitrate") < 3_000_000 {
                    assert!(id < 60);
                    break;
                }
            }
            Ok(())
        };
        let result = tokio::select! {
            result = stream(peer,peer,profile,tracks,video.clone(),Some(audio), |_|{}) => result,
            result = tokio::time::timeout(Duration::from_secs(5), receive) => result?,
        };
        assert_eq!(video.current_state(), gst::State::Null);
        result
    }
}
