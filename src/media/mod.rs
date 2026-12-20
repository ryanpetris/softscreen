use std::error::Error;
use std::sync::Arc;

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_webrtc::{
    WebRTCBundlePolicy, WebRTCDTLSTransportState, WebRTCICEConnectionState, WebRTCKind,
    WebRTCPeerConnectionState, WebRTCRTPTransceiver, WebRTCRTPTransceiverDirection, WebRTCSDPType,
    WebRTCSessionDescription,
    gst_sdp::{SDPAttribute, SDPMessage, SDPMessageRef},
};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::pairing::{MediaCapability, ReceiveCodecs, Resolution};
use crate::settings::PlaybackMode;

mod playback;
pub(crate) mod stats;
mod worker;
use playback::Playback;
pub use worker::{Peer, Worker};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(crate) const INCOMPATIBLE_CAST: &str =
    "Incompatible cast. The receiver does not support the video or audio format.";

#[derive(Debug)]
pub(crate) struct IncompatibleFormat;
impl std::fmt::Display for IncompatibleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(INCOMPATIBLE_CAST)
    }
}
impl Error for IncompatibleFormat {}

const INVALID_OFFER: &str = "The sender provided an invalid media offer.";

fn valid_sdp_line(line: &str) -> bool {
    let [b'a'..=b'z', b'=', value @ ..] = line.as_bytes() else {
        return false;
    };
    if line.contains(['\0', '\r']) {
        return false;
    }
    // GStreamer copies tokens into an 8192-byte buffer including the terminator.
    // For candidate attributes it copies only the key. The ICE limit includes "candidate:".
    if line.starts_with("a=candidate:") {
        value.len() <= crate::pairing::ICE_CANDIDATE_LIMIT
    } else {
        value.len() < 8192
    }
}

pub(crate) fn parse_sdp(text: &str) -> Option<SDPMessage> {
    if !text.lines().all(valid_sdp_line) {
        return None;
    }
    let sdp = SDPMessage::parse_buffer(text.as_bytes()).ok()?;
    // webrtcbin expects a single session-level value for each ICE credential.
    if sdp.attribute_val_n("ice-ufrag", 1).is_some() || sdp.attribute_val_n("ice-pwd", 1).is_some()
    {
        return None;
    }
    Some(sdp)
}

pub(crate) struct Offer {
    pub version: u16,
    sdp: SDPMessage,
    codecs: Vec<gst::Caps>,
}

impl Offer {
    async fn operation(
        webrtc: &gst::Element,
        action: &str,
        argument: &dyn ToValue,
        stopped: &mut oneshot::Receiver<()>,
    ) -> Result<Option<gst::promise::PromiseReply>> {
        let (promise, result) = gst::Promise::new_future();
        webrtc.emit_by_name::<()>(action, &[argument, &promise]);
        let reply = tokio::select! {
            biased;
            _ = stopped => {
                promise.interrupt();
                return Err("Media session stopped".into());
            }
            result = result => result.map_err(|_| "WebRTC operation was interrupted")?,
        };
        if reply.as_ref().is_some_and(|s| s.has_field("error")) {
            return Err(format!("WebRTC {action} failed").into());
        }
        Ok(reply)
    }

    pub(crate) fn add_tracks(&self, webrtc: &gst::Element) -> Result<()> {
        for caps in &self.codecs {
            webrtc
                .emit_by_name::<Option<WebRTCRTPTransceiver>>(
                    "add-transceiver",
                    &[&WebRTCRTPTransceiverDirection::Recvonly, caps],
                )
                .ok_or("Could not add receive transceiver")?;
        }
        Ok(())
    }

    pub(crate) async fn answer(
        &self,
        webrtc: &gst::Element,
        stopped: &mut oneshot::Receiver<()>,
    ) -> Result<WebRTCSessionDescription> {
        let offer = WebRTCSessionDescription::new(WebRTCSDPType::Offer, self.sdp.clone());
        Self::operation(webrtc, "set-remote-description", &offer, stopped).await?;
        let mut answer = Self::operation(webrtc, "create-answer", &None::<gst::Structure>, stopped)
            .await?
            .ok_or("Missing SDP answer")?
            .get::<WebRTCSessionDescription>("answer")?;
        if answer.sdp().medias_len() != self.sdp.medias_len()
            || answer.sdp().medias().any(|media| {
                media.port() == 0 || !media.attributes().any(|attr| attr.key() == "recvonly")
            })
        {
            return Err("Could not negotiate incoming video and audio tracks".into());
        }
        prefer_stereo(answer.sdp_mut())?;
        ice_transports(answer.sdp())?;
        Self::operation(webrtc, "set-local-description", &answer, stopped).await?;
        Ok(answer)
    }

    // A live update keeps the existing ICE and DTLS transports. A fresh
    // transport goes through session recovery.
    pub(crate) fn can_replace(&self, current: &Self) -> bool {
        self.codecs == current.codecs
            && self.sdp.attribute_val("group") == current.sdp.attribute_val("group")
            && self
                .sdp
                .medias()
                .zip(current.sdp.medias())
                .all(|(next, old)| {
                    next.media() == old.media()
                        && next.attribute_val("mid") == old.attribute_val("mid")
                        && ["ice-ufrag", "ice-pwd", "fingerprint"].iter().all(|key| {
                            next.attribute_val(key)
                                .or_else(|| self.sdp.attribute_val(key))
                                == old
                                    .attribute_val(key)
                                    .or_else(|| current.sdp.attribute_val(key))
                        })
                })
    }

    #[cfg(test)]
    pub(crate) fn parse(sdp: &str) -> Result<Self> {
        Self::for_version(1, sdp)
    }

    pub(crate) fn for_version(version: u16, sdp: &str) -> Result<Self> {
        // GStreamer skips malformed lines and omits session timing from its parsed SDP.
        let mut timing = false;
        for line in sdp.lines() {
            if let Some(value) = line.strip_prefix("t=") {
                let mut fields = value.split_ascii_whitespace();
                if !(0..2).all(|_| {
                    fields
                        .next()
                        .is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit()))
                }) || fields.next().is_some()
                {
                    return Err(INVALID_OFFER.into());
                }
                timing = true;
            }
            if line.starts_with("m=") && !timing {
                return Err(INVALID_OFFER.into());
            }
        }
        if !timing {
            return Err(INVALID_OFFER.into());
        }
        let sdp = parse_sdp(sdp).ok_or(INVALID_OFFER)?;
        let codecs = offered_codecs(&sdp)?;
        if !GROUPS
            .iter()
            .any(|group| group.version == version && group.audio.is_some() == (codecs.len() == 2))
        {
            return Err(IncompatibleFormat.into());
        }
        Ok(Self {
            version,
            sdp,
            codecs,
        })
    }
}

#[derive(Debug)]
pub enum Signal {
    Answer(u16, String),
    Rejected,
    Ice { mline: u32, candidate: String },
    Connected,
    Disconnected,
    TransportLost,
    Closed,
    Error(String),
}

struct Pipeline {
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    playback: Arc<Playback>,
    connection_changed: Arc<Notify>,
}

const REQUIRED_ELEMENTS: [&str; 16] = [
    "webrtcbin",
    "nicesrc",
    "nicesink",
    "dtlssrtpdec",
    "dtlssrtpenc",
    "srtpdec",
    "srtpenc",
    "rtpbin",
    "rtpvp8depay",
    "queue",
    "vp8dec",
    "rtpopusdepay",
    "opusdec",
    "audioconvert",
    "appsink",
    "capsfilter",
];

pub fn initialize() -> Result<()> {
    gst::init().map_err(|error| {
        eprintln!("GStreamer initialization failed: {error}");
        "Could not initialize GStreamer"
    })?;
    for name in REQUIRED_ELEMENTS {
        gst::ElementFactory::find(name)
            .ok_or_else(|| format!("Missing GStreamer element {name}"))?
            .load()
            .map_err(|_| format!("Could not load GStreamer element {name}"))?;
    }

    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub fn check_media() -> Result<()> {
    initialize()?;
    let sender = [
        "videoscale",
        "videoconvert",
        "vp8enc",
        "rtpvp8pay",
        "audioresample",
        "opusenc",
        "rtpopuspay",
    ];
    for name in REQUIRED_ELEMENTS.into_iter().chain(sender) {
        let element = gst::ElementFactory::make(name).build()?;
        if name == "webrtcbin" {
            element.set_state(gst::State::Ready)?;
            element.set_state(gst::State::Null)?;
        }
    }
    crate::platform::send::check_media()?;
    for plugin in gst::Registry::get().plugins() {
        if let Some(path) = plugin.filename() {
            println!("{}", path.display());
        }
    }
    Ok(())
}

fn jitter_latency(mode: PlaybackMode) -> u32 {
    match mode {
        PlaybackMode::Fast | PlaybackMode::Balanced => 60,
        PlaybackMode::Smooth => 100,
    }
}

impl Pipeline {
    fn new(playback: &Arc<Playback>) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let webrtc = gst::ElementFactory::make("webrtcbin")
            .property("bundle-policy", WebRTCBundlePolicy::MaxBundle)
            // A lost packet holds back the packets behind it for about this long,
            // and the audio reserve grows to cover that hold.
            .property("latency", jitter_latency(playback.audio.mode()))
            .build()?;
        stats::count(&webrtc, "recv_rtp_sink_", playback.payload())?;
        let (video, sound) = playback.branches()?;
        pipeline.add_many([&webrtc, video.upcast_ref(), sound.upcast_ref()])?;
        let output = playback.clone();
        webrtc.connect_pad_added(move |_, pad| {
            if pad.direction() == gst::PadDirection::Src {
                let transceiver = pad.property::<WebRTCRTPTransceiver>("transceiver");
                let bin = match transceiver.kind() {
                    WebRTCKind::Video => {
                        // The DTLS transport can close before ICE reports a disconnect.
                        if let Some(transport) = transceiver.receiver().and_then(|r| r.transport())
                        {
                            let output = output.clone();
                            transport.connect_state_notify(move |transport| {
                                match transport.state() {
                                    WebRTCDTLSTransportState::Closed
                                    | WebRTCDTLSTransportState::Failed => output.transport_lost(),
                                    _ => (),
                                }
                            });
                        }
                        &video
                    }
                    WebRTCKind::Audio => &sound,
                    _ => return,
                };
                if let Err(error) = pad.link(&bin.static_pad("sink").unwrap()) {
                    output.fail(format!("Could not link incoming RTP: {error}"));
                }
            }
        });
        let events = playback.events.clone();
        webrtc.connect("on-ice-candidate", false, move |values| {
            let mline = values[1].get().unwrap();
            if let Some(candidate) = values[2].get::<Option<String>>().unwrap() {
                let _ = events.send(Signal::Ice { mline, candidate });
            }
            None
        });
        let connection_changed = Arc::new(Notify::new());
        let changed = connection_changed.clone();
        let output = playback.clone();
        webrtc.connect_notify(Some("connection-state"), move |element, _| {
            match element.property::<WebRTCPeerConnectionState>("connection-state") {
                WebRTCPeerConnectionState::Connected
                | WebRTCPeerConnectionState::Disconnected
                | WebRTCPeerConnectionState::Failed => changed.notify_one(),
                WebRTCPeerConnectionState::Closed => output.transport_lost(),
                _ => (),
            }
        });
        let output = playback.clone();
        pipeline.bus().unwrap().set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(error) => {
                    let cause = error.error();
                    let factory = error
                        .src()
                        .and_then(|src| src.downcast_ref::<gst::Element>())
                        .and_then(|element| element.factory());
                    let name = factory.map_or_else(|| "pipeline".into(), |f| f.name());
                    // Debug details can contain local paths and the remote SDP.
                    let reason = if let Some(kind) = cause.kind::<gst::StreamError>() {
                        format!("stream error: {kind:?}")
                    } else {
                        format!("{} {}", cause.domain().as_str(), cause.code())
                    };
                    eprintln!("GStreamer {name}: {cause}");
                    match name.as_str() {
                        "nicesrc" | "nicesink" | "dtlsdec" | "dtlsenc" | "dtlssrtpdec"
                        | "dtlssrtpenc" => output.transport_lost(),
                        _ => output.fail(format!("GStreamer {name} failed ({reason})")),
                    }
                }
                gst::MessageView::Eos(_) => output.close(),
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
        Ok(Self {
            pipeline,
            webrtc,
            playback: playback.clone(),
            connection_changed,
        })
    }

    async fn answer(
        &self,
        incoming: &Offer,
        stopped: &mut oneshot::Receiver<()>,
    ) -> Result<WebRTCSessionDescription> {
        let answer = incoming.answer(&self.webrtc, stopped).await?;
        self.playback
            .events
            .send(Signal::Answer(incoming.version, answer.sdp().as_text()?))?;
        Ok(answer)
    }

    async fn receive(
        &self,
        mut current: Offer,
        updates: &mut mpsc::Receiver<worker::Update>,
        stopped: &mut oneshot::Receiver<()>,
    ) -> Result<()> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| "Could not start the media pipeline")?;
        current.add_tracks(&self.webrtc)?;
        let answer = self.answer(&current, stopped).await?;
        let transports = ice_transports(answer.sdp())?;
        let mut ends = vec![IceEnd::Immediate; transports.len()];
        for (media, &transport) in current.sdp.medias().zip(&transports) {
            for candidate in media.attributes().filter(|a| a.key() == "candidate") {
                if let Some(value) = candidate.value() {
                    ends[transport as usize].forward(value);
                }
            }
        }
        let measured = stats::measure(&self.webrtc, None, |reading| {
            self.playback.measured(reading);
        });
        let latency = self.follow_jitter_latency();
        tokio::pin!(measured, latency);
        loop {
            tokio::select! {
                biased;
                _ = &mut *stopped => return Ok(()),
                _ = self.connection_changed.notified() => self.connection_state(&mut ends)?,
                update = updates.recv() => match update {
                    None => return Ok(()),
                    Some(worker::Update::Offer(next)) => {
                        if !next.can_replace(&current) {
                            self.playback.events.send(Signal::Rejected)?;
                            continue;
                        }
                        self.answer(&next, stopped).await?;
                        current = next;
                    }
                    Some(worker::Update::Ice(mline, candidate)) => {
                        if !crate::pairing::valid_ice(mline, &candidate, current.sdp.medias_len()) {
                            return Err("Invalid ICE candidate".into());
                        }
                        let transport = &transports[mline as usize];
                        if ends[*transport as usize].forward(&candidate) {
                            self.webrtc.emit_by_name::<()>("add-ice-candidate", &[transport, &candidate]);
                        }
                    }
                },
                _ = &mut latency => unreachable!(),
                never = &mut measured => match never {},
            }
        }
    }

    async fn follow_jitter_latency(&self) {
        let clock = gst::SystemClock::obtain();
        let mut current = self.webrtc.property::<u32>("latency");
        loop {
            let target = jitter_latency(self.playback.audio.mode());
            if current == target {
                self.playback.audio.mode_changed().await;
                continue;
            }
            // Spread a longer packet wait over time while the PCM reserve builds.
            current = if current < target {
                current + 1
            } else {
                current - 1
            };
            self.webrtc.set_property("latency", current);
            let tick = clock.new_single_shot_id(clock.time() + gst::ClockTime::from_mseconds(200));
            if let Ok(wait) = tick.wait_async_future() {
                let _ = wait.await;
            }
        }
    }

    fn connection_state(&self, ends: &mut [IceEnd]) -> Result<()> {
        match self
            .webrtc
            .property::<WebRTCPeerConnectionState>("connection-state")
        {
            WebRTCPeerConnectionState::Connected => {
                self.playback.events.send(Signal::Connected)?;
                for (transport, end) in ends.iter_mut().enumerate() {
                    if end.connected() {
                        self.webrtc
                            .emit_by_name::<()>("add-ice-candidate", &[&(transport as u32), &""]);
                    }
                }
            }
            WebRTCPeerConnectionState::Disconnected => {
                self.playback.events.send(Signal::Disconnected)?;
            }
            WebRTCPeerConnectionState::Failed => {
                // A later resolved candidate can restart checks until the setup deadline.
                let ice = self
                    .webrtc
                    .property::<WebRTCICEConnectionState>("ice-connection-state");
                if !ends.iter().any(|end| end.can_retry(ice)) {
                    self.playback.transport_lost();
                }
            }
            _ => (),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IceEnd {
    Immediate,
    Resolving,
    Pending,
    Connected,
}

impl IceEnd {
    fn resolving(&self) -> bool {
        matches!(self, Self::Resolving | Self::Pending)
    }

    fn can_retry(&self, ice: WebRTCICEConnectionState) -> bool {
        self.resolving() && ice == WebRTCICEConnectionState::Failed
    }

    fn forward(&mut self, candidate: &str) -> bool {
        // libnice can fail its last check while webrtcbin still resolves a host name.
        if candidate.is_empty() && self.resolving() {
            *self = Self::Pending;
            return false;
        }
        let mut fields = candidate.split_ascii_whitespace();
        if *self == Self::Immediate
            && let Some(address) = fields.nth(4)
            && address
                .trim_end_matches('.')
                .rsplit_once('.')
                .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case("local"))
            && fields.nth(1) == Some("typ")
            && fields.next() == Some("host")
        {
            *self = Self::Resolving;
        }
        true
    }

    fn connected(&mut self) -> bool {
        std::mem::replace(self, Self::Connected) == Self::Pending
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

// Opus stereo is the receiver's preference. webrtcbin copies the sender's fmtp
// into the answer, including its preference for the opposite direction.
fn prefer_stereo(answer: &mut SDPMessageRef) -> Result<()> {
    for audio in answer.medias_mut().filter(|m| m.media() == Some("audio")) {
        let payload = audio.format(0).ok_or("Missing Opus payload")?;
        let fmtp = audio.attributes().enumerate().find_map(|(index, attr)| {
            let (pt, params) = attr.value()?.split_once(' ')?;
            (attr.key() == "fmtp" && pt == payload).then_some((index, params))
        });
        let mut value = format!("{payload} stereo=1");
        if let Some((index, params)) = fmtp {
            for param in params.split(';').map(str::trim).filter(|p| !p.is_empty()) {
                if !param
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("stereo"))
                {
                    value.push(';');
                    value.push_str(param);
                }
            }
            audio.replace_attribute(index as u32, SDPAttribute::new("fmtp", Some(&value)))?;
        } else {
            audio.add_attribute("fmtp", Some(&value));
        }
    }
    Ok(())
}

// webrtcbin indexes ICE transports by the bundle-tag's media line. A browser
// can trickle a candidate for any of the tracks sharing that transport.
fn ice_transports(answer: &SDPMessageRef) -> Result<Vec<u32>> {
    let mut transports = vec![None; answer.medias_len() as usize];
    let mut mids = Vec::new();
    for media in answer.medias() {
        let mut identifiers = media.attributes().filter(|a| a.key() == "mid");
        let mid = identifiers.next().and_then(|a| a.value());
        if identifiers.next().is_some() || (mid.is_some() && mids.contains(&mid)) {
            return Err("Duplicate media identifier".into());
        }
        mids.push(mid);
    }
    for (index, group) in answer
        .attributes()
        .filter(|a| a.key() == "group")
        .enumerate()
    {
        let value = group.value().unwrap_or_default();
        if value.split_ascii_whitespace().next() != Some("BUNDLE") {
            continue;
        }
        // webrtcbin reads the first group and splits BUNDLE mids on literal spaces.
        if index != 0 {
            return Err("Unexpected BUNDLE group".into());
        }
        // webrtcbin uses every accepted mid when answering a BUNDLE offer.
        if !mids.iter().all(|mid| mid.is_some_and(valid_mid)) {
            return Err("Invalid media identifier".into());
        }
        let tags = value
            .strip_prefix("BUNDLE ")
            .ok_or("Invalid BUNDLE group")?
            .split(' ');
        let mut primary = None;
        for tag in tags {
            if tag.is_empty() {
                return Err("Empty BUNDLE mid".into());
            }
            let index = mids
                .iter()
                .position(|mid| *mid == Some(tag))
                .ok_or("Unknown BUNDLE mid")?;
            if transports[index]
                .replace(*primary.get_or_insert(index as u32))
                .is_some()
            {
                return Err("Duplicate BUNDLE mid".into());
            }
        }
    }
    Ok(transports
        .into_iter()
        .enumerate()
        .map(|(i, bundle)| bundle.unwrap_or(i as u32))
        .collect())
}

fn valid_mid(mid: &str) -> bool {
    // SDP identification-tags use the SDP token grammar.
    !mid.is_empty()
        && mid.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'!' | b'#'..=b'\'' | b'*'..=b'+' | b'-'..=b'.' | b'^'..=b'~')
        })
}

const VIDEO_CODEC: &str = "VP8";
const AUDIO_CODEC: &str = "OPUS";

struct FormatGroup {
    version: u16,
    video: &'static str,
    audio: Option<&'static str>,
}

const GROUPS: &[FormatGroup] = &[
    FormatGroup {
        version: 1,
        video: VIDEO_CODEC,
        audio: Some(AUDIO_CODEC),
    },
    FormatGroup {
        version: 1,
        video: VIDEO_CODEC,
        audio: None,
    },
];

pub(crate) fn capabilities(max_resolution: Option<Resolution>) -> Vec<MediaCapability> {
    vec![MediaCapability {
        version: 1,
        receive_codecs: ReceiveCodecs {
            video: vec![VIDEO_CODEC.to_ascii_lowercase()],
            audio: vec![AUDIO_CODEC.to_ascii_lowercase()],
        },
        max_resolution,
    }]
}

fn compatible<'a>(
    remote: &'a [MediaCapability],
    groups: &[FormatGroup],
    audio: bool,
) -> Option<&'a MediaCapability> {
    remote
        .iter()
        .filter(|m| {
            groups.iter().any(|g| {
                let codecs = &m.receive_codecs;
                m.version == g.version
                    && g.audio.is_some() == audio
                    && codecs
                        .video
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(g.video))
                    && g.audio.is_none_or(|codec| {
                        codecs
                            .audio
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(codec))
                    })
            })
        })
        .max_by_key(|m| m.version)
}

pub(crate) fn select(remote: &[MediaCapability], audio: bool) -> Result<&MediaCapability> {
    compatible(remote, GROUPS, audio).ok_or_else(|| IncompatibleFormat.into())
}

fn offered_codecs(sdp: &SDPMessage) -> Result<Vec<gst::Caps>> {
    if sdp.version() != Some("0")
        || sdp
            .origin()
            .and_then(|origin| origin.addr())
            .is_none_or(str::is_empty)
        || sdp.session_name().is_none()
        || sdp
            .key()
            .and_then(|k| k.data())
            .is_some_and(|d| !d.is_empty())
        || !(1..=2).contains(&sdp.medias_len())
    {
        return Err(INVALID_OFFER.into());
    }
    // webrtcbin validates session ICE and setup before media overrides.
    let session_ufrag = sdp.attribute_val("ice-ufrag");
    let session_pwd = sdp.attribute_val("ice-pwd");
    let session_setup = sdp.attribute_val("setup");
    if session_ufrag.is_some_and(|v| !valid_ice_credential(v, 4))
        || session_pwd.is_some_and(|v| !valid_ice_credential(v, 22))
        || session_setup.is_some_and(|v| !valid_setup(v))
    {
        return Err(INVALID_OFFER.into());
    }
    let mut video = false;
    let mut audio = false;
    let mut caps = Vec::new();
    for (media, transport) in sdp
        .medias()
        .zip(ice_transports(sdp).map_err(|_| INVALID_OFFER)?)
    {
        let transport = sdp.media(transport).ok_or(INVALID_OFFER)?;
        let ufrag = media.attribute_val("ice-ufrag");
        let pwd = media.attribute_val("ice-pwd");
        // The ICE transport uses a complete media pair or a complete session pair.
        let has_ice = (ufrag.is_some() && pwd.is_some())
            || (session_ufrag.is_some() && session_pwd.is_some());
        let mut directions = media
            .attributes()
            .filter(|a| matches!(a.key(), "sendonly" | "sendrecv" | "recvonly" | "inactive"));
        let can_receive = directions.next().is_some_and(|a| {
            matches!(a.key(), "sendonly" | "sendrecv") && a.value().is_none_or(str::is_empty)
        }) && directions.next().is_none();
        let bundle_only = media.attributes().any(|a| a.key() == "bundle-only");
        if media.proto() != Some("UDP/TLS/RTP/SAVPF")
            || !can_receive
            || bundle_only != (media.port() == 0)
            || (bundle_only && transport.port() == 0)
            || !has_ice
            || ufrag.is_some_and(|v| !valid_ice_credential(v, 4))
            || pwd.is_some_and(|v| !valid_ice_credential(v, 22))
            || !media
                .attribute_val("setup")
                .or(session_setup)
                .is_some_and(valid_setup)
            || !media
                .attribute_val("fingerprint")
                .or_else(|| sdp.attribute_val("fingerprint"))
                .is_some_and(valid_fingerprint)
        {
            return Err(INVALID_OFFER.into());
        }
        let (kind, codec, rate) = match media.media() {
            Some("video") if !video => {
                video = true;
                ("video", VIDEO_CODEC, 90_000)
            }
            Some("audio") if !audio => {
                audio = true;
                ("audio", AUDIO_CODEC, 48_000)
            }
            _ => return Err(INVALID_OFFER.into()),
        };
        if media.formats_len() == 0 {
            return Err(INVALID_OFFER.into());
        }
        let mut supported = None;
        let mut listed = [false; 128];
        for format in media.formats() {
            let pt = format
                .parse::<u8>()
                .ok()
                .filter(|pt| *pt < 128)
                .ok_or(INVALID_OFFER)?;
            if std::mem::replace(&mut listed[usize::from(pt)], true) {
                return Err(INVALID_OFFER.into());
            }
            let payload_caps = media.caps_from_media(i32::from(pt)).ok_or(INVALID_OFFER)?;
            let structure = payload_caps.structure(0).ok_or(INVALID_OFFER)?;
            let clock_rate = structure
                .get::<i32>("clock-rate")
                .map_err(|_| INVALID_OFFER)?;
            let name = structure.get::<&str>("encoding-name").unwrap_or_default();
            if clock_rate <= 0 || (pt >= 96 && name.is_empty()) {
                return Err(INVALID_OFFER.into());
            }
            if name.eq_ignore_ascii_case(codec)
                && clock_rate == rate
                && supported.is_none()
                && (kind != "audio" || structure.get::<&str>("encoding-params") == Ok("2"))
            {
                supported = Some(pt);
            }
        }
        if let Some(pt) = supported {
            caps.push(
                gst::Caps::builder("application/x-rtp")
                    .field("media", kind)
                    .field("encoding-name", codec)
                    .field("clock-rate", rate)
                    .field("payload", i32::from(pt))
                    .build(),
            );
        }
    }
    if !video {
        return Err(INVALID_OFFER.into());
    }
    if caps.len() != sdp.medias_len() as usize {
        return Err(IncompatibleFormat.into());
    }
    Ok(caps)
}

fn valid_ice_credential(value: &str, minimum: usize) -> bool {
    (minimum..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

fn valid_setup(value: &str) -> bool {
    matches!(value, "actpass" | "active" | "passive")
}

fn valid_fingerprint(value: &str) -> bool {
    let Some((algorithm, hex)) = value.split_once(' ') else {
        return false;
    };
    let count = match algorithm {
        "sha-1" => 20,
        "sha-224" => 28,
        "sha-256" => 32,
        "sha-384" => 48,
        "sha-512" => 64,
        _ => return false,
    };
    hex.len() == count * 3 - 1
        && hex
            .split(':')
            .all(|byte| byte.len() == 2 && byte.bytes().all(|digit| digit.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_selection_keeps_the_requested_tracks_in_one_group() {
        let mut versions = capabilities(Resolution::new(1920, 1080));
        let mut newer = capabilities(Resolution::new(3840, 2160)).pop().unwrap();
        newer.version = 2;
        versions.insert(0, newer);
        let groups = [
            FormatGroup {
                version: 1,
                video: "vp8",
                audio: Some("opus"),
            },
            FormatGroup {
                version: 2,
                video: "vp8",
                audio: None,
            },
            FormatGroup {
                version: 2,
                video: "vp8",
                audio: Some("aac"),
            },
            FormatGroup {
                version: 2,
                video: "h264",
                audio: Some("opus"),
            },
        ];
        assert_eq!(compatible(&versions, &groups, false).unwrap().version, 2);
        assert_eq!(compatible(&versions, &groups, true).unwrap().version, 1);
        versions[0].receive_codecs.audio.push("aac".to_owned());
        assert_eq!(compatible(&versions, &groups, true).unwrap().version, 2);
        assert_eq!(select(&versions, true).unwrap().version, 1);
        versions[1].receive_codecs.audio.clear();
        assert!(select(&versions, true).is_err());
    }

    #[test]
    fn sdp_line_limits_count_utf8_bytes() {
        let text = "\u{e9}".repeat(4095);
        assert!(valid_sdp_line(&format!("i=x{text}")));
        assert!(!valid_sdp_line(&format!("i=xx{text}")));
    }

    #[test]
    fn mdns_defers_only_the_end_marker_until_connected() {
        let mdns = "candidate:1 1 UDP 1 source.Local. 5000 typ host";
        let numeric = "candidate:2 1 UDP 1 192.0.2.1 5001 typ host";
        let mut end = IceEnd::Immediate;
        assert!(end.forward(numeric));
        assert!(end.forward(""));
        assert!(!end.can_retry(WebRTCICEConnectionState::Failed));
        assert!(!end.connected());

        let mut end = IceEnd::Immediate;
        assert!(end.forward(mdns));
        assert!(!end.forward(""));
        assert!(end.can_retry(WebRTCICEConnectionState::Failed));
        assert!(!end.can_retry(WebRTCICEConnectionState::Completed));
        assert!(end.forward(numeric));
        assert!(!end.forward(""));
        assert!(end.connected());
        assert!(!end.can_retry(WebRTCICEConnectionState::Failed));
        assert!(!end.connected());

        let mut end = IceEnd::Immediate;
        assert!(end.forward(mdns));
        assert!(!end.connected());
        assert!(end.forward(""));
    }

    #[test]
    fn answer_advertises_stereo_independently_of_the_senders_preference() {
        gst::init().unwrap();
        for (fmtp, expected) in [
            ("", "103 stereo=1"),
            (
                "a=fmtp:103 stereo=0;useinbandfec=1; sprop-stereo=0\r\n",
                "103 stereo=1;useinbandfec=1;sprop-stereo=0",
            ),
        ] {
            let text = format!(
                "v=0\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 103\r\na=rtpmap:103 opus/48000/2\r\n{fmtp}"
            );
            let mut sdp = SDPMessage::parse_buffer(text.as_bytes()).unwrap();
            prefer_stereo(&mut sdp).unwrap();
            assert_eq!(sdp.media(0).unwrap().attribute_val("fmtp"), Some(expected));
        }
    }

    #[tokio::test]
    async fn unsupported_video_or_audio_is_incompatible() {
        gst::init().unwrap();
        let session = "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n";
        let fingerprint = ["AB"; 32].join(":");
        let header = format!(
            "{session}a=ice-ufrag:test\r\na=ice-pwd:exampleOnlyPassword01234\r\n\
             a=fingerprint:sha-256 {fingerprint}\r\na=setup:actpass\r\n"
        );
        let vp8 = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=sendonly\r\na=rtcp-mux\r\na=rtpmap:96 VP8/90000\r\n";
        let vp9 = "m=video 9 UDP/TLS/RTP/SAVPF 98\r\na=sendonly\r\na=rtpmap:98 VP9/90000\r\n";
        let pcm = "m=audio 9 UDP/TLS/RTP/SAVPF 0\r\na=sendonly\r\n";

        for tracks in [vp9.to_owned(), format!("{vp8}{pcm}"), format!("{pcm}{vp8}")] {
            let Err(error) = Offer::parse(&format!("{header}{tracks}")) else {
                panic!("expected codec rejection");
            };
            assert_eq!(error.to_string(), INCOMPATIBLE_CAST);
        }
        let offer = Offer::parse(&format!("{header}{vp8}")).unwrap();
        assert_eq!(offer.codecs.len(), 1);

        let transport = &header[session.len()..];
        let bundle = format!(
            "{session}a=group:BUNDLE screen sound\r\n\
             {vp8}a=mid:screen\r\n{transport}{pcm}a=mid:sound\r\n"
        );
        let Err(error) = Offer::parse(&format!("{bundle}{transport}")) else {
            panic!("expected codec rejection for bundled audio");
        };
        assert_eq!(error.to_string(), INCOMPATIBLE_CAST);

        let audio = "m=audio 0 UDP/TLS/RTP/SAVPF 103\r\na=sendrecv\r\na=rtcp-mux\r\na=rtpmap:103 opus/48000/2\r\na=bundle-only\r\n";
        let bundled = format!(
            "{header}a=group:BUNDLE screen sound\r\n{vp8}a=mid:screen\r\n{audio}a=mid:sound\r\n"
        );
        let active = Offer::parse(&bundled).unwrap();
        assert!(Offer::for_version(2, &bundled).is_err());
        assert!(Offer::parse(&bundled.replace("48000/2", "48000/1")).is_err());
        assert!(Offer::parse(&bundled).unwrap().can_replace(&active));
        assert!(!offer.can_replace(&active));
        assert!(
            !Offer::parse(&bundled.replace("ice-ufrag:test", "ice-ufrag:abcd"))
                .unwrap()
                .can_replace(&active)
        );
        let video = Offer::parse(&format!(
            "{header}a=group:BUNDLE screen\r\n{vp8}a=mid:screen\r\n"
        ))
        .unwrap();
        assert!(!active.can_replace(&video));
        assert!(!video.can_replace(&active));
        check_bundle_only_answer(active).await;
        let partial_bundle = bundled
            .replace("BUNDLE screen sound", "BUNDLE screen")
            .replace("audio 0", "audio 9")
            .replace("a=bundle-only\r\n", "");
        assert_eq!(Offer::parse(&partial_bundle).unwrap().codecs.len(), 2);
        let candidate = format!(
            "candidate:{}",
            "x".repeat(crate::pairing::ICE_CANDIDATE_LIMIT - "candidate:".len())
        );
        assert!(Offer::parse(&format!("{header}{vp8}a={candidate}\r\n")).is_ok());

        for sdp in [
            "not an SDP offer".into(),
            format!("{header}{vp8}malformed line\r\n"),
            vp9.into(),
            format!("{session}{vp9}"),
            format!("{}{vp8}", header.replace("a=setup:actpass\r\n", "")),
            format!(
                "{}{vp9}",
                header.replace("exampleOnlyPassword01234", "example-onlyPassword01234")
            ),
            format!("{}{vp8}", header.replace(&fingerprint, "invalid")),
            format!("{}{vp8}", header.replace("sha-256", "sha-999")),
            format!(
                "{}{vp8}",
                header.replace(&fingerprint, &fingerprint.replacen("AB", "AZ", 1))
            ),
            format!("{header}{vp9}a=ice-ufrag:bad\r\n"),
            format!("{header}k=clear:example\r\n{vp9}"),
            format!(
                "{header}a=sendonly\r\n{}",
                vp9.replace("a=sendonly\r\n", "")
            ),
            format!("{header}{}", vp9.replace("sendonly", "recvonly")),
            format!("{header}{}", vp9.replace("sendonly", "inactive")),
            format!("{header}{vp9}a=sendrecv\r\n"),
            format!("{header}{vp9}a=sendonly\r\n"),
            format!("{header}{}", vp9.replace("sendonly", "sendonly:invalid")),
            format!("{header}{pcm}"),
            format!("{header}{vp9}{vp8}"),
            format!("{header}m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=sendonly\r\n"),
            format!("{}{vp8}", header.replace("t=0 0\r\n", "")),
            format!("{header}{}", vp9.replace("UDP/TLS/RTP/SAVPF", "RTP/AVP")),
            format!("{header}a=group:BUNDLE missing\r\n{vp8}"),
            format!("{}{vp8}", header.replace("IN IP4 0.0.0.0", "IN IP4")),
            format!("{}{vp9}", header.replace("- 1 1 IN IP4 0.0.0.0", "-")),
            format!("{}{vp9}", header.replace("t=0 0", "t=0")),
            format!("{header}{vp9}i={}\r\n", "\u{e9}".repeat(4096)),
            format!("{header}{vp8}a={candidate}x\r\n"),
            format!("{header}{vp9}a=candidate:x\0y\r\n"),
            format!("{header}a=ice-ufrag:test\r\n{vp9}"),
            bundle.clone(),
            bundle.replace(pcm, audio),
            partial_bundle.replace("a=mid:sound\r\n", ""),
            partial_bundle.replace("mid:sound", "mid:"),
            partial_bundle.replace("mid:sound", "mid:two words"),
            partial_bundle.replace("mid:sound", "mid:screen"),
            bundled.replace("a=sendrecv\r\n", ""),
            bundled.replace("a=bundle-only\r\n", ""),
            bundled.replace("audio 0", "audio 9"),
            bundled.replace("video 9", "video 0"),
            bundled.replace("BUNDLE screen sound", "BUNDLE screen"),
            bundled.replace("mid:sound", "mid:screen"),
            bundled.replace("mid:sound", "mid:sound\r\na=mid:other"),
            bundled.replace("BUNDLE screen sound", "BUNDLE screen screen"),
            bundled.replace(
                "BUNDLE screen sound",
                "BUNDLE screen\r\na=group:BUNDLE sound",
            ),
            bundled
                .replace("a=ice-ufrag:test", "a=ice-ufrag:bad")
                .replace("a=mid:screen", "a=mid:screen\r\na=ice-ufrag:good"),
        ] {
            let Err(error) = Offer::parse(&sdp) else {
                panic!("expected an SDP error");
            };
            assert!(
                matches!(crate::pairing::Reply::cast_error(error), crate::pairing::Reply::Error { code, message } if code == "generic" && message == INVALID_OFFER)
            );
        }
    }

    async fn check_bundle_only_answer(offer: Offer) {
        let peer = gst::ElementFactory::make("webrtcbin")
            .property("bundle-policy", WebRTCBundlePolicy::MaxBundle)
            .build()
            .unwrap();
        peer.set_state(gst::State::Playing).unwrap();
        let (_stop, mut stopped) = oneshot::channel();
        offer.add_tracks(&peer).unwrap();
        let answer = offer.answer(&peer, &mut stopped).await.unwrap();
        peer.set_state(gst::State::Null).unwrap();
        assert_eq!(answer.sdp().medias_len(), 2);
        assert!(
            answer
                .sdp()
                .medias()
                .all(|m| { m.port() != 0 && m.attributes().any(|a| a.key() == "recvonly") })
        );
    }

    #[test]
    fn negotiated_bundle_tag_and_dynamic_payloads_follow_the_sdp() {
        gst::init().unwrap();
        let sdp = SDPMessage::parse_buffer(
            b"v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=ice-ufrag:test\r\na=ice-pwd:exampleOnlyPassword01234\r\na=setup:actpass\r\n\
              a=fingerprint:sha-1 AB:CD:AB:CD:AB:CD:AB:CD:AB:CD:AB:CD:AB:CD:AB:CD:AB:CD:AB:CD\r\na=group:BUNDLE screen sound\r\n\
              m=audio 9 UDP/TLS/RTP/SAVPF 0 103\r\na=sendonly\r\na=mid:sound\r\na=rtpmap:103 opus/48000/2\r\n\
              m=video 9 UDP/TLS/RTP/SAVPF 96 121\r\na=sendonly\r\na=mid:screen\r\n\
              a=rtpmap:96 VP9/90000\r\na=rtpmap:121 VP8/90000\r\n",
        )
        .unwrap();
        assert_eq!(ice_transports(&sdp).unwrap(), [1, 1]);
        let payloads: Vec<_> = offered_codecs(&sdp)
            .unwrap()
            .iter()
            .map(|caps| caps.structure(0).unwrap().get::<i32>("payload").unwrap())
            .collect();
        assert_eq!(payloads, [103, 121]);
    }
}
