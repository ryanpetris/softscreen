use std::time::Duration;

use crate::decode::{Color, Layout};
use crate::media::stats::{CastStats, Meter};
#[cfg(any(target_os = "android", test))]
pub use crate::sender::Decision as SenderDecision;
pub use crate::sender::Status as SenderStatus;
pub use crate::settings::Pin;

pub struct Frame {
    pub session: u64,
    pub layout: Layout,
    pub color: Color,
    pub bytes: Vec<u8>,
    /// Local monotonic time when the receiver gets the frame.
    pub received: Duration,
    /// Local monotonic time when the decoded planes are ready to upload.
    pub ready: Duration,
}

#[derive(Default)]
pub struct Inbox {
    session: Session,
    pub latest: Option<Frame>,
    pub spare: Vec<u8>,
    /// The meter of the latest measured session and that session's ID.
    meter: Option<(u64, Meter)>,
}

impl Inbox {
    /// The meter of session `id`, whose totals outlast its connections.
    pub(crate) fn meter(&mut self, id: u64) -> &mut Meter {
        self.meter.take_if(|(measured, _)| *measured != id);
        &mut self.meter.get_or_insert_with(|| (id, Meter::default())).1
    }

    pub(crate) fn cast_stats(&self) -> Option<CastStats> {
        let (id, meter) = self.meter.as_ref()?;
        (self.session.id() == Some(*id)).then(|| CastStats {
            // A retiring pipeline can still count packets after the last reading.
            bytes: meter.bytes(),
            ..meter.stats().clone()
        })
    }

    /// Returns true when the producer needs to wake the renderer.
    pub fn publish(&mut self, frame: Frame) -> bool {
        let id = frame.session;
        if let Some(latest) = &self.latest
            && self.session.id() == Some(latest.session)
            && latest.session != id
        {
            self.spare = frame.bytes;
            return false;
        }
        if let Some(previous) = self.latest.replace(frame) {
            self.spare = previous.bytes;
            previous.session != id
        } else {
            true
        }
    }

    pub(crate) fn take_active(&mut self) -> Option<Frame> {
        // The producer can publish before the window receives its status.
        self.latest
            .take_if(|frame| self.session == Session::Active(frame.session))
    }

    pub(crate) fn retire(&mut self, id: u64) {
        if let Some(frame) = self.latest.take_if(|frame| frame.session == id) {
            self.spare = frame.bytes;
        }
        if let Some((measured, meter)) = &mut self.meter
            && *measured == id
        {
            meter.end();
        }
    }

    pub(crate) fn set_session(&mut self, session: Session) {
        if let Some(id) = self.session.id()
            && session.id() != Some(id)
        {
            self.retire(id);
        }
        self.session = session;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Session {
    #[default]
    Waiting,
    Active(u64),
}

impl Session {
    fn id(self) -> Option<u64> {
        match self {
            Self::Waiting => None,
            Self::Active(id) => Some(id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub issuer_fingerprint: String,
    pub issuer_cert: rustls::pki_types::CertificateDer<'static>,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Status {
    pub endpoint: Option<Endpoint>,
    pub error: Option<String>,
    pub session: Session,
}

/// Live receiver policy. A revision identifies the policy used for admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessPolicy {
    pub(crate) display_resolution: Option<crate::pairing::Resolution>,
    pub(crate) max_resolution: Option<crate::pairing::Resolution>,
    pin: Option<Pin>,
    revision: u64,
}

impl AccessPolicy {
    pub(crate) fn new(pin: Option<Pin>) -> Self {
        Self {
            pin,
            revision: 0,
            display_resolution: None,
            max_resolution: None,
        }
    }

    pub fn pin(&self) -> Option<Pin> {
        self.pin
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn set_pin(&mut self, pin: Option<Pin>) -> bool {
        if self.pin == pin {
            return false;
        }
        self.pin = pin;
        self.revision += 1;
        true
    }
}

#[derive(Debug)]
pub enum Event {
    #[cfg(target_os = "android")]
    Lifecycle(i32),
    Frame,
    Status(Status),
    SenderStatus(SenderStatus),
    SenderFinished,
    #[cfg(target_os = "android")]
    BackgroundCast(BackgroundCast),
    /// The receiver's answer to `Command::Cast`: true once its listener has
    /// shut down, false when a different session keeps it receiving.
    Yielded(bool),
    #[cfg(target_os = "linux")]
    Encoded(crate::platform::clipboard::Encoded),
    #[cfg(any(target_os = "macos", target_os = "android"))]
    Encoded(u64, Vec<u8>),
    #[cfg(target_os = "windows")]
    FrameCopied(u64),
}

/// The latest report from the Android cast service.
#[cfg(any(target_os = "android", test))]
#[derive(Debug)]
pub enum BackgroundCast {
    Idle,
    Active {
        id: i64,
        status: SenderStatus,
        decide: fn(i64, SenderDecision),
    },
    Finished {
        id: i64,
        message: String,
        failed: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    #[cfg(target_os = "android")]
    Foreground(bool),
    Disconnect(u64),
    /// Stops receiving to cast, ending the incoming session the viewer
    /// confirmed. The receiver yields only while it holds that exact session,
    /// or none, and answers with `Event::Yielded`.
    Cast(Session),
    /// Starts receiving. On Android the listener stays off until the first
    /// of these, so a cast the service owns never overlaps it.
    Receive,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::decode::{PixelFormat, VideoFormat};

    pub(crate) fn frame(session: u64, y: u8) -> Frame {
        let format = VideoFormat {
            pixel: PixelFormat::Nv12,
            width: 1,
            height: 1,
        };
        Frame {
            session,
            layout: Layout::new(format, &[(0, 1), (1, 2)]).unwrap(),
            color: Color {
                kr: 0.299,
                kb: 0.114,
                full_range: false,
            },
            bytes: vec![y, 128, 128],
            received: Duration::ZERO,
            ready: Duration::ZERO,
        }
    }

    #[test]
    fn redraws_before_session_status_preserve_the_latest_frame() {
        let mut inbox = Inbox::default();
        assert!(inbox.publish(frame(7, 10)));
        assert!(inbox.take_active().is_none());
        assert!(!inbox.publish(frame(7, 20)));
        assert!(inbox.take_active().is_none());
        inbox.set_session(Session::Active(7));
        assert!(!inbox.publish(frame(2, 35)));
        assert_eq!(inbox.take_active().unwrap().bytes[0], 20);
        assert!(inbox.publish(frame(7, 40)));
    }

    #[test]
    fn measurements_last_for_one_session() {
        let mut inbox = Inbox::default();
        let count = |inbox: &mut Inbox, id, bytes| {
            let payload = inbox.meter(id).payload();
            payload.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        };
        count(&mut inbox, 7, 100);
        assert_eq!(inbox.cast_stats(), None);
        inbox.set_session(Session::Active(7));
        // Neither connection lasts until its first reading.
        inbox.retire(7);
        count(&mut inbox, 7, 50);
        inbox.retire(7);
        assert_eq!(inbox.cast_stats().unwrap().bytes, 150);
        count(&mut inbox, 7, 25);
        assert_eq!(inbox.cast_stats().unwrap().bytes, 175);
        // The next cast can be measured before the window learns of it.
        count(&mut inbox, 8, 30);
        inbox.meter(8).update(None);
        assert_eq!(inbox.cast_stats(), None);
        inbox.set_session(Session::Active(8));
        assert_eq!(inbox.cast_stats().unwrap().bytes, 30);
        inbox.set_session(Session::Waiting);
        assert_eq!(inbox.cast_stats(), None);
    }

    #[test]
    fn retired_frames_do_not_replace_the_first_frame_of_the_next_session() {
        let mut inbox = Inbox::default();
        inbox.set_session(Session::Active(2));
        assert!(inbox.publish(frame(2, 30)));
        inbox.retire(2);
        assert!(inbox.publish(frame(3, 40)));
        assert!(inbox.take_active().is_none());
        inbox.set_session(Session::Waiting);
        assert!(inbox.take_active().is_none());
        inbox.set_session(Session::Active(3));
        assert!(!inbox.publish(frame(2, 50)));
        assert_eq!(inbox.take_active().unwrap().bytes[0], 40);
    }
}
