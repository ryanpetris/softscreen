use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use aes::cipher::{KeyIvInit, StreamCipher};
use data_encoding::HEXLOWER;
use rtcp_types::{
    FciFeedbackPacketType, FciParser, PayloadFeedback, Pli, RtcpPacketWriterExt, RtcpParseError,
    SenderReport,
};
use rtp_types::RtpPacketBuilder;
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use zeroize::Zeroizing;

use super::{Result, random};

pub(super) const VIDEO_BITRATE: i32 = 4_000_000;
pub(super) const AUDIO_BITRATE: i32 = 128_000;
// Use the payload types Chrome advertises to Android TV receivers.
const VP8: u8 = 96;
const OPUS: u8 = 127;
// Leave room for RTP, Cast, UDP, and IPv6 within the minimum IPv6 MTU.
const CHUNK: usize = 1200;

struct Frame {
    id: u8,
    reference: u8,
    key: bool,
    timestamp: u32,
    encrypted: Vec<u8>,
}

pub(super) struct Track {
    payload: u8,
    pub(super) sender: u32,
    pub(super) receiver: Option<u32>,
    key: Zeroizing<[u8; 16]>,
    mask: Zeroizing<[u8; 16]>,
    next: u32,
    sequence: u16,
    packets: u32,
    octets: u32,
    history: VecDeque<Frame>,
}

impl Track {
    pub fn video() -> Result<Self> {
        Self::new(VP8, 50001)
    }
    pub fn audio() -> Result<Self> {
        Self::new(OPUS, 1)
    }

    fn new(payload: u8, base: u32) -> Result<Self> {
        Ok(Self {
            payload,
            sender: base + u32::from_be_bytes(random()?) % 50000,
            receiver: None,
            key: Zeroizing::new(random()?),
            mask: Zeroizing::new(random()?),
            next: 0,
            sequence: u16::from_be_bytes(random()?),
            packets: 0,
            octets: 0,
            history: VecDeque::new(),
        })
    }

    pub fn is_video(&self) -> bool {
        self.payload == VP8
    }

    fn rate(&self) -> u64 {
        if self.is_video() { 90000 } else { 48000 }
    }

    pub fn offer(&self, index: usize) -> Value {
        let mut fields = if self.is_video() {
            json!({"type":"video_source", "codecName":"vp8", "maxBitRate":VIDEO_BITRATE,
                "maxFrameRate":"30/1", "channels":1, "resolutions":[{"width":1280,"height":720}]})
        } else {
            json!({"type":"audio_source", "codecName":"opus", "channels":2, "bitRate":AUDIO_BITRATE})
        };
        fields["index"] = json!(index);
        fields["ssrc"] = json!(self.sender);
        fields["rtpProfile"] = json!("cast");
        fields["rtpPayloadType"] = json!(self.payload);
        fields["timeBase"] = json!(format!("1/{}", self.rate()));
        fields["targetDelay"] = json!(400);
        fields["aesKey"] = json!(HEXLOWER.encode(self.key.as_slice()));
        fields["aesIvMask"] = json!(HEXLOWER.encode(self.mask.as_slice()));
        fields
    }

    fn ticks(&self, running_ns: u64) -> u32 {
        (u128::from(running_ns) * u128::from(self.rate()) / 1_000_000_000) as u32
    }

    pub fn report(&self, wall: Duration, running_ns: u64) -> Result<[u8; 28]> {
        let seconds = wall.as_secs() + 2_208_988_800;
        let fraction = (u64::from(wall.subsec_nanos()) << 32) / 1_000_000_000;
        let mut data = [0; 28];
        SenderReport::builder(self.sender)
            .ntp_timestamp((seconds << 32) | fraction)
            .rtp_timestamp(self.ticks(running_ns))
            .packet_count(self.packets)
            .octet_count(self.octets)
            .write_into(&mut data)?;
        Ok(data)
    }

    fn encrypt(&mut self, timestamp: u32, key: bool, mut data: Vec<u8>) -> Result<Frame> {
        let id = self.next as u8;
        // Only the low byte travels on the wire. The IV uses the full frame ID.
        let mut iv = *self.mask;
        for (byte, counter) in iv[8..12].iter_mut().zip(self.next.to_be_bytes()) {
            *byte ^= counter;
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or("Cast stream key exhausted.")?;
        ctr::Ctr128BE::<aes::Aes128>::new(&(*self.key).into(), &iv.into())
            .apply_keystream(&mut data);
        Ok(Frame {
            id,
            reference: if key { id } else { id.wrapping_sub(1) },
            key,
            timestamp,
            encrypted: data,
        })
    }

    pub async fn send(
        &mut self,
        socket: &UdpSocket,
        running_ns: u64,
        key: bool,
        data: Vec<u8>,
    ) -> Result<()> {
        let frame = self.encrypt(self.ticks(running_ns), key, data)?;
        let count = u16::try_from(frame.encrypted.len().div_ceil(CHUNK))?;
        // A Cast checkpoint can disambiguate at most 120 outstanding IDs.
        if self.history.len() == 120 {
            self.history.pop_front();
        }
        self.history.push_back(frame);
        let index = self.history.len() - 1;
        for packet in 0..count {
            self.packet(socket, index, packet as usize).await?;
        }
        Ok(())
    }

    async fn packet(&mut self, socket: &UdpSocket, frame: usize, packet: usize) -> Result<()> {
        let frame = &self.history[frame];
        let last = (frame.encrypted.len() - 1) / CHUNK;
        let start = packet * CHUNK;
        let data = &frame.encrypted[start..(start + CHUNK).min(frame.encrypted.len())];
        let [a, b] = (packet as u16).to_be_bytes();
        let [c, d] = (last as u16).to_be_bytes();
        let header = [
            if frame.key { 0xc0 } else { 0x40 },
            frame.id,
            a,
            b,
            c,
            d,
            frame.reference,
        ];
        let mut bytes = [0; CHUNK + 19];
        let len = RtpPacketBuilder::new()
            .ssrc(self.sender)
            .payload_type(self.payload)
            .sequence_number(self.sequence)
            .timestamp(frame.timestamp)
            .marker_bit(packet == last)
            .payload(header.as_slice())
            .payload(data)
            .write_into(&mut bytes)?;
        socket.send(&bytes[..len]).await?;
        self.sequence = self.sequence.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(data.len() as u32);
        Ok(())
    }

    pub async fn feedback(
        &mut self,
        socket: &UdpSocket,
        message: &PayloadFeedback<'_>,
    ) -> Result<bool> {
        if message.parse_fci::<Pli>().is_ok() {
            return Ok(self.is_video());
        }
        let Ok(feedback) = message.parse_fci::<Feedback>() else {
            return Ok(false);
        };
        if let Some(i) = self
            .history
            .iter()
            .position(|f| f.id == feedback.checkpoint)
        {
            self.history.drain(..=i);
        }
        // CST2 bit zero acknowledges the second frame after the checkpoint.
        self.history.retain(|frame| {
            let offset = frame.id.wrapping_sub(feedback.checkpoint.wrapping_add(2)) as usize;
            !feedback
                .acks
                .get(offset / 8)
                .is_some_and(|b| b & (1 << (offset % 8)) != 0)
        });
        let mut missing = BTreeSet::new();
        for &[id, hi, lo, bits] in feedback.losses {
            let Some(index) = self.history.iter().position(|f| f.id == id) else {
                continue;
            };
            let count = self.history[index].encrypted.len().div_ceil(CHUNK);
            let first = u16::from_be_bytes([hi, lo]);
            if first == u16::MAX {
                missing.extend((0..count).map(|p| (index, p)));
            } else {
                let first = usize::from(first);
                for offset in 0..=8 {
                    if first + offset < count && (offset == 0 || bits & (1 << (offset - 1)) != 0) {
                        missing.insert((index, first + offset));
                    }
                }
            }
        }
        for (index, packet) in missing {
            self.packet(socket, index, packet).await?;
        }
        Ok(false)
    }
}

struct Feedback<'a> {
    checkpoint: u8,
    losses: &'a [[u8; 4]],
    acks: &'a [u8],
}

impl<'a> FciParser<'a> for Feedback<'a> {
    const PACKET_TYPE: FciFeedbackPacketType = FciFeedbackPacketType::PAYLOAD;
    const FCI_FORMAT: u8 = 15;

    fn parse(data: &'a [u8]) -> std::result::Result<Self, RtcpParseError> {
        let [b'C', b'A', b'S', b'T', checkpoint, count, _, _, rest @ ..] = data else {
            return Err(RtcpParseError::WrongImplementation);
        };
        let end = 4 * usize::from(*count);
        let losses = rest.get(..end).ok_or(RtcpParseError::Truncated {
            expected: end,
            actual: rest.len(),
        })?;
        let acks = match &rest[end..] {
            [b'C', b'S', b'T', b'2', _, len, bits @ ..] => {
                bits.get(..usize::from(*len))
                    .ok_or(RtcpParseError::Truncated {
                        expected: usize::from(*len),
                        actual: bits.len(),
                    })?
            }
            _ => &[],
        };
        Ok(Self {
            acks,
            checkpoint: *checkpoint,
            losses: losses.as_chunks().0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtcp_types::RtcpPacketParser;
    use rtp_types::RtpPacket;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn feedback_retransmits_requested_ciphertext_and_releases_acked_frames() -> Result<()> {
        let bind = (Ipv4Addr::LOCALHOST, 0);
        let sender = UdpSocket::bind(bind).await?;
        let receiver = UdpSocket::bind(bind).await?;
        sender.connect(receiver.local_addr()?).await?;
        let mut video = Track::video()?;
        video.receiver = Some(7);
        video.next = 255;
        video.send(&sender, 0, true, vec![1; 10]).await?;
        video
            .send(&sender, 1_000_000_000, false, vec![2; CHUNK * 2 + 7])
            .await?;
        video
            .send(&sender, 2_000_000_000, false, vec![3; 10])
            .await?;
        let read = async || -> Result<Vec<u8>> {
            let mut packet = vec![0; 1500];
            let len =
                tokio::time::timeout(Duration::from_secs(1), receiver.recv(&mut packet)).await??;
            packet.truncate(len);
            Ok(packet)
        };
        read().await?;
        let originals = [read().await?, read().await?, read().await?];
        read().await?;
        let first = RtpPacket::parse(&originals[0])?;
        assert_eq!(first.timestamp(), 90000);
        assert_eq!(first.payload()[..7], [0x40, 0, 0, 0, 0, 2, 255]);
        assert!(!first.marker_bit());
        assert!(RtpPacket::parse(&originals[2])?.marker_bit());
        let mut request = vec![0x8f, 206, 0, 7, 0, 0, 0, 7];
        request.extend(video.sender.to_be_bytes());
        request.extend(b"CAST");
        request.extend([255, 1, 1, 144, 0, 0, 0, 2]);
        request.extend(b"CST2");
        request.extend([0, 2, 1, 0]);
        video
            .feedback(&sender, &PayloadFeedback::parse(&request)?)
            .await?;
        assert_eq!(video.history.len(), 1);
        for i in [0, 2] {
            let old = RtpPacket::parse(&originals[i])?;
            let bytes = read().await?;
            let new = RtpPacket::parse(&bytes)?;
            assert_eq!(old.payload(), new.payload());
            assert_ne!(old.sequence_number(), new.sequence_number());
        }
        assert!(Feedback::parse(b"CAST\0\x01\0\0").is_err());
        Ok(())
    }
}
