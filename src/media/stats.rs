use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_webrtc::{WebRTCPeerConnectionState, WebRTCStatsType};
use serde::{Deserialize, Serialize};

const INTERVAL: gst::ClockTime = gst::ClockTime::from_seconds(1);
const BYTES: [&str; 4] = ["B", "kB", "MB", "GB"];
const BITRATE: [&str; 4] = ["bit/s", "kbit/s", "Mbit/s", "Gbit/s"];

/// What one cast has transferred, and its latest network measurements.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastStats {
    /// RTP payload over every connection of the cast. Packet headers, padding,
    /// and encryption are not counted.
    pub bytes: u64,
    /// Payload bits per second over the latest interval.
    pub bitrate: Option<u64>,
    pub video: Option<Track>,
    pub audio: Option<Track>,
    /// What the local encoder produces. Only a sender has one.
    pub encoded: Option<Encoded>,
    pub round_trip: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub codec: String,
    /// Packets the receiver missed in this cast.
    pub lost: Option<u64>,
    /// Variation of the packets' network transit time.
    pub jitter: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Encoded {
    pub width: i32,
    pub height: i32,
    pub frames_per_second: Option<u64>,
}

impl CastStats {
    /// Label and value rows, with `total` the label of the payload bytes.
    pub fn rows(&self, total: &'static str) -> Vec<(&'static str, String)> {
        let mut bytes = scaled(self.bytes, BYTES);
        if let Some(bitrate) = self.bitrate {
            bytes += &format!(", {}", scaled(bitrate, BITRATE));
        }
        let mut rows = vec![(total, bytes)];
        if let Some(encoded) = &self.encoded {
            let mut text = format!("{}x{}", encoded.width, encoded.height);
            if let Some(rate) = encoded.frames_per_second {
                text += &format!(", {rate} fps");
            }
            rows.push(("Encoded Video", text));
        }
        for (label, track) in [("Video Stream", &self.video), ("Audio Stream", &self.audio)] {
            rows.extend(track.as_ref().map(|track| (label, track.text())));
        }
        if let Some(time) = self.round_trip {
            rows.push(("Network RTT", ms(time)));
        }
        rows
    }
}

impl Track {
    fn text(&self) -> String {
        let mut text = self.codec.clone();
        if let Some(lost) = self.lost {
            text += &format!(", {lost} lost");
        }
        if let Some(jitter) = self.jitter {
            text += &format!(", {} jitter", ms(jitter));
        }
        text
    }
}

fn ms(time: Duration) -> String {
    format!("{:.1} ms", time.as_secs_f64() * 1000.0)
}

fn scaled(value: u64, units: [&str; 4]) -> String {
    let mut scaled = value as f64;
    let mut unit = 0;
    // 999.95 rounds to 1000.0.
    while scaled >= 999.95 && unit + 1 < units.len() {
        scaled /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} {}", units[0])
    } else {
        format!("{scaled:.1} {}", units[unit])
    }
}

struct Stream {
    codec: String,
    /// Packets sent or received since the connection started.
    packets: u64,
    /// Packets lost since the connection started.
    lost: Option<u64>,
    jitter: Option<Duration>,
}

/// One reading of a connected peer, for its video and audio.
#[derive(Default)]
pub struct Reading {
    streams: [Option<Stream>; 2],
    round_trip: Option<Duration>,
    /// The size of the encoded video and the frames encoded so far.
    encoded: Option<([i32; 2], u64)>,
}

impl Reading {
    fn parse(reply: &gst::StructureRef) -> Self {
        let mut reading = Self::default();
        let entries: Vec<_> = reply
            .iter()
            .filter_map(|(_, value)| value.get::<gst::Structure>().ok())
            .collect();
        let of = |kind| {
            entries
                .iter()
                .filter(move |entry| entry.get::<WebRTCStatsType>("type") == Ok(kind))
        };
        for (kind, packets) in [
            (WebRTCStatsType::InboundRtp, "packets-received"),
            (WebRTCStatsType::OutboundRtp, "packets-sent"),
        ] {
            for entry in of(kind) {
                let (Some((index, codec)), Ok(packets)) =
                    (track(reply, entry), entry.get::<u64>(packets))
                else {
                    continue;
                };
                let mut stream = Stream {
                    codec,
                    packets,
                    lost: None,
                    jitter: None,
                };
                if kind == WebRTCStatsType::InboundRtp {
                    // With BUNDLE, `packets-lost` of every track comes from
                    // one track's jitter buffer. The RTP source counts its own.
                    stream.lost = entry
                        .get::<gst::Structure>("gst-rtpsource-stats")
                        .ok()
                        .and_then(|source| source.get::<i32>("packets-lost").ok())
                        .map(|lost| lost.max(0) as u64);
                    stream.jitter = seconds(entry, "jitter");
                }
                reading.streams[index] = Some(stream);
            }
        }
        // A sender learns about the network from the receiver's reports.
        for entry in of(WebRTCStatsType::RemoteInboundRtp) {
            if let Some((index, _)) = track(reply, entry)
                && let Some(stream) = &mut reading.streams[index]
            {
                // GStreamer 1.20 reports an `i32`.
                stream.lost = entry
                    .get::<i64>("packets-lost")
                    .or_else(|_| entry.get::<i32>("packets-lost").map(i64::from))
                    .ok()
                    .map(|lost| lost.max(0) as u64);
                stream.jitter = seconds(entry, "jitter");
                // Zero means no report has measured it.
                reading.round_trip = reading
                    .round_trip
                    .or(seconds(entry, "round-trip-time").filter(|time| !time.is_zero()));
            }
        }
        reading
    }
}

/// The index of a stream's track and the name of its codec, from a MIME type
/// such as `video/VP8`. GStreamer 1.20 gives the streams no `kind`.
fn track(reply: &gst::StructureRef, entry: &gst::StructureRef) -> Option<(usize, String)> {
    let codec = reply
        .get::<gst::Structure>(entry.get::<&str>("codec-id").ok()?)
        .ok()?;
    let (kind, name) = codec.get::<&str>("mime-type").ok()?.split_once('/')?;
    let index = match kind {
        "video" => 0,
        "audio" => 1,
        _ => return None,
    };
    let name = if name.eq_ignore_ascii_case("opus") {
        "Opus"
    } else {
        name
    };
    Some((index, name.into()))
}

fn seconds(entry: &gst::StructureRef, field: &str) -> Option<Duration> {
    Duration::try_from_secs_f64(entry.get::<f64>(field).ok()?).ok()
}

/// Measures one cast, which can take several connections.
#[derive(Default)]
pub struct Meter {
    /// Payload bytes over every connection, which `count` adds to.
    payload: Arc<AtomicU64>,
    /// Packets each track lost before the current connection.
    earlier: [Option<u64>; 2],
    /// Packets each track transferred and lost in the current connection.
    current: [(u64, Option<u64>); 2],
    /// Time, payload bytes, and encoded frames at the latest reading.
    latest: Option<(Instant, u64, u64)>,
    stats: CastStats,
}

impl Meter {
    pub fn stats(&self) -> &CastStats {
        &self.stats
    }

    pub fn payload(&self) -> Arc<AtomicU64> {
        self.payload.clone()
    }

    pub fn update(&mut self, reading: Option<Reading>) {
        match reading {
            Some(reading) => self.record(Instant::now(), reading),
            None => self.pause(),
        }
    }

    fn record(&mut self, now: Instant, reading: Reading) {
        let mut tracks = [None, None];
        for (index, stream) in reading.streams.into_iter().enumerate() {
            let Some(stream) = stream else { continue };
            // The RTP session restarts the counters of a source it timed out.
            if stream.packets < self.current[index].0 {
                self.bank(index);
            }
            self.current[index] = (stream.packets, stream.lost.or(self.current[index].1));
            tracks[index] = Some(Track {
                codec: stream.codec,
                lost: self.lost(index),
                jitter: stream.jitter,
            });
        }
        let bytes = self.bytes();
        let frames = reading.encoded.map_or(0, |(_, frames)| frames);
        let rate = |from: u64, to: u64, since: Instant| {
            let elapsed = now.saturating_duration_since(since).as_secs_f64();
            (elapsed > 0.0).then(|| (to.saturating_sub(from) as f64 / elapsed).round() as u64)
        };
        let latest = self.latest.replace((now, bytes, frames));
        let [video, audio] = tracks;
        self.stats = CastStats {
            bytes,
            bitrate: latest.and_then(|(since, from, _)| rate(from * 8, bytes * 8, since)),
            video,
            audio,
            encoded: reading.encoded.map(|([width, height], _)| Encoded {
                width,
                height,
                frames_per_second: latest.and_then(|(since, _, from)| rate(from, frames, since)),
            }),
            round_trip: reading.round_trip,
        };
    }

    /// Ends the connection. The counters of the next one start over.
    pub fn end(&mut self) {
        self.bank(0);
        self.bank(1);
        self.pause();
    }

    /// Keeps the totals and drops the measurements of a connection that does
    /// not carry media now.
    fn pause(&mut self) {
        self.latest = None;
        self.stats = CastStats {
            bytes: self.bytes(),
            ..CastStats::default()
        };
    }

    fn bank(&mut self, index: usize) {
        self.earlier[index] = self.lost(index);
        self.current[index] = Default::default();
    }

    fn lost(&self, index: usize) -> Option<u64> {
        let (earlier, (_, current)) = (self.earlier[index], self.current[index]);
        earlier.into_iter().chain(current).reduce(|a, b| a + b)
    }

    pub fn bytes(&self) -> u64 {
        self.payload.load(Ordering::Relaxed)
    }
}

/// Adds the payload of every RTP packet through the pads of `webrtc`'s RTP
/// session whose names start with `pads`. With BUNDLE, one pad carries all
/// tracks. A connection that ends before its first reading counts in full.
pub fn count(
    webrtc: &gst::Element,
    pads: &'static str,
    payload: Arc<AtomicU64>,
) -> Result<(), &'static str> {
    webrtc
        .downcast_ref::<gst::Bin>()
        .and_then(|bin| bin.by_name("rtpbin"))
        .ok_or("Missing RTP session")?
        .connect_pad_added(move |_, pad| {
            if !pad.name().starts_with(pads) {
                return;
            }
            let payload = payload.clone();
            let mask = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
            pad.add_probe(mask, move |_, info| {
                let packets = info.buffer_list().into_iter().flat_map(|list| list.iter());
                let packets = info
                    .buffer()
                    .map(|buffer| &**buffer)
                    .into_iter()
                    .chain(packets);
                let bytes = packets.map(payload_len);
                payload.fetch_add(bytes.sum(), Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        });
    Ok(())
}

/// The payload bytes of an RTP packet. Mapping the packet would copy it,
/// because its header and payload are usually separate.
fn payload_len(packet: &gst::BufferRef) -> u64 {
    let size = packet.size();
    if size < 12 {
        return 0;
    }
    let mut first = [0];
    if packet.copy_to_slice(0, &mut first).is_err() || first[0] & 0xc0 != 0x80 {
        return 0;
    }
    let flags = usize::from(first[0]);
    let mut other = 12 + 4 * (flags & 0x0f);
    if flags & 0x10 != 0 {
        let mut length = [0; 2];
        if size < other + 4 || packet.copy_to_slice(other + 2, &mut length).is_err() {
            return 0;
        }
        other += 4 + 4 * usize::from(u16::from_be_bytes(length));
    }
    if flags & 0x20 != 0 {
        let mut padding = [0];
        if size <= other || packet.copy_to_slice(size - 1, &mut padding).is_err() || padding[0] == 0
        {
            return 0;
        }
        other += usize::from(padding[0]);
    }
    size.saturating_sub(other) as u64
}

/// Counts the frames leaving a video encoder.
pub struct Encoder {
    element: gst::Element,
    frames: Arc<AtomicU64>,
}

impl Encoder {
    pub fn new(element: gst::Element) -> Self {
        let frames = Arc::new(AtomicU64::new(0));
        let count = frames.clone();
        element
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        Self { element, frames }
    }

    fn read(&self) -> Option<([i32; 2], u64)> {
        let caps = self.element.static_pad("src")?.current_caps()?;
        let caps = caps.structure(0)?;
        let size = [caps.get("width").ok()?, caps.get("height").ok()?];
        Some((size, self.frames.load(Ordering::Relaxed)))
    }
}

/// Reports a reading of the peer every second for as long as it is polled,
/// or `None` while the peer is not connected. The timer is GStreamer's because
/// the receiver's media thread has no Tokio runtime.
pub async fn measure(
    webrtc: &gst::Element,
    encoder: Option<&Encoder>,
    mut report: impl FnMut(Option<Reading>),
) -> Infallible {
    let clock = gst::SystemClock::obtain();
    loop {
        let tick = clock.new_single_shot_id(clock.time() + INTERVAL);
        let ticked = match tick.wait_async_future() {
            Ok(tick) => tick.await.is_ok(),
            Err(_) => false,
        };
        if !ticked {
            return std::future::pending().await;
        }
        report(read(webrtc, encoder).await);
    }
}

async fn read(webrtc: &gst::Element, encoder: Option<&Encoder>) -> Option<Reading> {
    if webrtc.property::<WebRTCPeerConnectionState>("connection-state")
        != WebRTCPeerConnectionState::Connected
    {
        return None;
    }
    let (promise, reply) = gst::Promise::new_future();
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    let reply = reply.await.ok()??;
    Some(Reading {
        encoded: encoder.and_then(Encoder::read),
        ..Reading::parse(&reply)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: WebRTCStatsType, media: &str) -> gst::structure::Builder {
        gst::Structure::builder("stats")
            .field("type", kind)
            .field("codec-id", format!("codec-{media}"))
    }

    fn reply(entries: impl IntoIterator<Item = gst::Structure>) -> gst::Structure {
        let codec = |mime: &str| {
            gst::Structure::builder("codec")
                .field("type", WebRTCStatsType::Codec)
                .field("mime-type", mime)
                .build()
        };
        let mut reply = gst::Structure::builder("reply")
            .field("codec-video", codec("video/VP8"))
            .field("codec-audio", codec("audio/OPUS"));
        for (index, entry) in entries.into_iter().enumerate() {
            reply = reply.field(format!("entry-{index}"), entry);
        }
        reply.build()
    }

    fn inbound(media: &str, packets: u64, lost: i32) -> gst::Structure {
        entry(WebRTCStatsType::InboundRtp, media)
            .field("packets-received", packets)
            .field("packets-lost", 70i64)
            .field("jitter", 0.0005f64)
            .field(
                "gst-rtpsource-stats",
                gst::Structure::builder("source")
                    .field("packets-lost", lost)
                    .build(),
            )
            .build()
    }

    fn outbound(packets: u64) -> gst::Structure {
        entry(WebRTCStatsType::OutboundRtp, "video")
            .field("packets-sent", packets)
            .build()
    }

    fn report(lost: impl Into<gst::glib::Value> + Send, round_trip: f64) -> gst::Structure {
        entry(WebRTCStatsType::RemoteInboundRtp, "video")
            .field("packets-lost", lost)
            .field("jitter", 0.002f64)
            .field("round-trip-time", round_trip)
            .build()
    }

    fn values(stats: &CastStats) -> Vec<String> {
        stats
            .rows("Total")
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    fn transfer(meter: &Meter, bytes: u64) {
        meter.payload.fetch_add(bytes, Ordering::Relaxed);
    }

    #[test]
    fn a_receiver_counts_each_tracks_loss() {
        gst::init().unwrap();
        let reply = reply([
            inbound("video", 90, 10),
            inbound("audio", 50, -1),
            entry(WebRTCStatsType::RemoteOutboundRtp, "video")
                .field("packets-sent", 5000u64)
                .build(),
        ]);
        let mut meter = Meter::default();
        transfer(&meter, 1000);
        meter.record(Instant::now(), Reading::parse(&reply));
        assert_eq!(
            meter.stats().rows("Media Received"),
            [
                ("Media Received", "1.0 kB".into()),
                ("Video Stream", "VP8, 10 lost, 0.5 ms jitter".into()),
                ("Audio Stream", "Opus, 0 lost, 0.5 ms jitter".into()),
            ]
        );
    }

    #[test]
    fn a_sender_omits_what_no_receiver_report_has_measured() {
        gst::init().unwrap();
        let mut meter = Meter::default();
        let start = Instant::now();
        let mut record = |seconds, bytes, entries: Vec<gst::Structure>, frames| {
            let reading = Reading {
                encoded: Some(([1920, 1080], frames)),
                ..Reading::parse(&reply(entries))
            };
            transfer(&meter, bytes);
            meter.record(start + Duration::from_secs(seconds), reading);
            values(meter.stats())
        };
        assert_eq!(
            record(0, 1000, vec![outbound(10)], 5),
            ["1.0 kB", "1920x1080", "VP8"]
        );
        assert_eq!(
            record(2, 500_000, vec![outbound(100), report(-1i64, 0.0)], 65),
            [
                "501.0 kB, 2.0 Mbit/s",
                "1920x1080, 30 fps",
                "VP8, 0 lost, 2.0 ms jitter"
            ]
        );
        // GStreamer 1.20 counts lost packets in an `i32`.
        let rows = record(3, 0, vec![outbound(100), report(1i32, 0.0042)], 65);
        assert_eq!(
            rows,
            [
                "501.0 kB, 0 bit/s",
                "1920x1080, 0 fps",
                "VP8, 1 lost, 2.0 ms jitter",
                "4.2 ms"
            ]
        );
    }

    #[test]
    fn totals_continue_over_reconnects_without_a_bitrate_spike() {
        gst::init().unwrap();
        let start = Instant::now();
        let mut meter = Meter::default();
        let mut now = 0;
        let mut record = |meter: &mut Meter, bytes, packets, lost| {
            now += 1;
            let reading = Reading::parse(&reply([inbound("video", packets, lost)]));
            transfer(meter, bytes);
            meter.record(start + Duration::from_secs(now), reading);
            let video = meter.stats.video.as_ref().unwrap();
            (meter.stats.bytes, meter.stats.bitrate, video.lost)
        };
        assert_eq!(record(&mut meter, 1000, 8, 2), (1000, None, Some(2)));
        assert_eq!(record(&mut meter, 1000, 18, 2), (2000, Some(8000), Some(2)));
        // The same connection comes back with its counters.
        meter.update(None);
        assert_eq!(values(&meter.stats), ["2.0 kB"]);
        assert_eq!(record(&mut meter, 500, 28, 2), (2500, None, Some(2)));
        // The end of a connection includes what its last reading missed.
        transfer(&meter, 100);
        meter.end();
        meter.end();
        assert_eq!(values(&meter.stats), ["2.6 kB"]);
        // The next one starts over, and can pass the old counters at once.
        assert_eq!(record(&mut meter, 4000, 60, 1), (6600, None, Some(3)));
        // A source the RTP session timed out counts from zero.
        assert_eq!(record(&mut meter, 100, 1, 0), (6700, Some(800), Some(3)));
        // A reading without a track keeps its total.
        meter.record(start + Duration::from_secs(10), Reading::default());
        assert_eq!(values(&meter.stats), ["6.7 kB, 0 bit/s"]);
    }

    #[test]
    fn missing_loss_reports_preserve_the_last_count_across_reconnect() {
        gst::init().unwrap();
        let mut meter = Meter::default();
        meter.update(Some(Reading::parse(&reply([
            outbound(100),
            report(5i32, 0.01),
        ]))));
        meter.update(Some(Reading::parse(&reply([outbound(120)]))));
        assert_eq!(meter.stats().video.as_ref().unwrap().lost, Some(5));
        meter.end();
        meter.update(Some(Reading::parse(&reply([
            outbound(10),
            report(1i32, 0.02),
        ]))));
        assert_eq!(meter.stats().video.as_ref().unwrap().lost, Some(6));
    }

    #[test]
    fn a_connection_without_a_reading_counts_its_payload() {
        gst::init().unwrap();
        // The same RTP session as in `webrtcbin`.
        let session = gst::ElementFactory::make("rtpbin")
            .name("rtpbin")
            .build()
            .unwrap();
        let webrtc = gst::Bin::new();
        webrtc.add(&session).unwrap();
        let mut meter = Meter::default();
        count(webrtc.upcast_ref(), "recv_rtp_sink_", meter.payload()).unwrap();
        let sink = session.request_pad_simple("recv_rtp_sink_0").unwrap();
        session.set_state(gst::State::Playing).unwrap();
        // The header of a packet with two sources, one extension word, and
        // three bytes of padding.
        let mut header = vec![0xb2, 96, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        header.extend([0; 8]);
        header.extend([0xbe, 0xde, 0, 1, 0x10, 0, 0, 0]);
        let mut packet = gst::Buffer::from_slice(header);
        packet.append(gst::Buffer::from_slice([7; 100]));
        packet.append(gst::Buffer::from_slice([0, 0, 3]));
        let plain = [&[0x80, 111, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2][..], &[7; 40]].concat();
        let caps = gst::Caps::new_empty_simple("application/x-rtp");
        sink.send_event(gst::event::StreamStart::new("test"));
        sink.send_event(gst::event::Caps::new(&caps));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        sink.send_event(gst::event::Segment::new(&segment));
        let _ = sink.chain(packet.clone());
        let _ = sink.chain_list(
            [packet, gst::Buffer::from_slice(plain)]
                .into_iter()
                .collect::<gst::BufferList>(),
        );
        session.set_state(gst::State::Null).unwrap();
        meter.end();
        assert_eq!(meter.stats().bytes, 240);
    }

    #[test]
    fn malformed_rtp_does_not_contribute_payload_bytes() {
        gst::init().unwrap();
        assert_eq!(payload_len(&gst::Buffer::new()), 0);
        for flags in [0x41, 0x8f, 0x90, 0x9f, 0xa0] {
            let mut header = [0; 13];
            header[0] = flags;
            let packet = gst::Buffer::from_slice(header);
            assert_eq!(payload_len(&packet), 0);
        }
    }

    #[test]
    fn quantities_round_into_the_next_unit() {
        for (value, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 kB"),
            (999_949, "999.9 kB"),
            (999_950, "1.0 MB"),
            (5_000_000_000_000, "5000.0 GB"),
        ] {
            assert_eq!(scaled(value, BYTES), text);
        }
    }
}
