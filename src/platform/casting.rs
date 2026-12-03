use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

pub(crate) type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screen sharing cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub(crate) async fn prepare<T>(
    stopped: &mut oneshot::Receiver<()>,
    operation: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::select! {
        biased;
        _ = stopped => Err(Cancelled.into()),
        result = operation => result,
    }
}

/// Each platform constructs only the kinds its picker supports.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Screen,
    Window,
    Extend,
}

#[derive(Debug)]
pub(crate) struct Capabilities {
    pub sources: Vec<SourceKind>,
    pub playback_audio: bool,
}

pub(crate) struct Capture {
    /// Unparented sources expose timestamped raw media on static src pads.
    /// The video source updates its caps when the selection changes size.
    pub video: gstreamer::Element,
    pub audio: Option<gstreamer::Element>,
    /// Signals source loss, revoked consent, or Stop from the platform.
    pub ended: oneshot::Receiver<Result<(), Error>>,
    /// Dropping the guard releases the platform selection and its resources.
    pub guard: Box<dyn Any>,
}

/// Captures that a platform started, or may still start, and has not
/// confirmed stopping.
static UNRELEASED: AtomicUsize = AtomicUsize::new(0);

/// Whether every capture released its source. The receiver listens only then,
/// so it never runs while the screen may still be shared.
pub(crate) fn released() -> bool {
    UNRELEASED.load(Ordering::SeqCst) == 0
}

// Only platforms that start and stop capture asynchronously use the lifecycle.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting { stop: bool },
    Running,
    Stopping,
    Released,
}

#[allow(dead_code)]
impl Phase {
    fn unreleased(self) -> bool {
        matches!(self, Self::Starting { .. } | Self::Running | Self::Stopping)
    }
}

/// A capture that the platform starts and stops asynchronously. It counts as
/// unreleased from the start request until the platform reports that the
/// capture failed to start or that it stopped.
#[allow(dead_code)]
pub(crate) struct Lifecycle {
    phase: Mutex<Phase>,
    changed: Condvar,
}

#[allow(dead_code)]
impl Lifecycle {
    pub fn new() -> Self {
        Self {
            phase: Mutex::new(Phase::Idle),
            changed: Condvar::new(),
        }
    }

    /// Records the request to start the capture.
    pub fn start(&self) {
        let mut phase = self.phase.lock().unwrap();
        if *phase == Phase::Idle {
            *phase = Phase::Starting { stop: false };
            UNRELEASED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Records the platform's answer to the start, and returns whether to
    /// stop the capture now because a stop came while it was starting.
    pub fn started(&self, ok: bool) -> bool {
        let mut phase = self.phase.lock().unwrap();
        match *phase {
            Phase::Starting { .. } if !ok => self.release(&mut phase),
            Phase::Starting { stop: true } => {
                *phase = Phase::Stopping;
                return true;
            }
            Phase::Starting { stop: false } => *phase = Phase::Running,
            _ => {}
        }
        false
    }

    /// Asks to stop the capture, and returns whether to stop it now. A
    /// capture still starting stops once it starts.
    pub fn stop(&self) -> bool {
        let mut phase = self.phase.lock().unwrap();
        match *phase {
            Phase::Starting { .. } => *phase = Phase::Starting { stop: true },
            Phase::Running => {
                *phase = Phase::Stopping;
                return true;
            }
            _ => {}
        }
        false
    }

    /// Records that the platform confirmed the stop or reported that the
    /// capture ended.
    pub fn stopped(&self) {
        self.release(&mut self.phase.lock().unwrap());
    }

    fn release(&self, phase: &mut Phase) {
        if phase.unreleased() {
            *phase = Phase::Released;
            UNRELEASED.fetch_sub(1, Ordering::SeqCst);
            self.changed.notify_all();
        }
    }

    /// Waits up to `timeout` for the capture to release its source, and
    /// returns whether it did.
    pub fn wait(&self, timeout: Duration) -> bool {
        let phase = self.phase.lock().unwrap();
        let (phase, _) = self
            .changed
            .wait_timeout_while(phase, timeout, |phase| phase.unreleased())
            .unwrap();
        !phase.unreleased()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_that_never_starts_is_released() {
        let capture = Lifecycle::new();
        assert!(!capture.stop());
        assert!(capture.wait(Duration::ZERO));
    }

    #[test]
    fn a_failed_start_releases_without_a_stop() {
        let capture = Lifecycle::new();
        capture.start();
        assert!(!released());
        assert!(!capture.started(false));
        assert!(!capture.stop());
        assert!(capture.wait(Duration::ZERO));
    }

    #[test]
    fn a_late_start_stops_and_holds_until_confirmed() {
        let capture = Lifecycle::new();
        capture.start();
        assert!(!capture.stop());
        assert!(!capture.wait(Duration::from_millis(10)));
        assert!(capture.started(true));
        assert!(!released());
        assert!(!capture.wait(Duration::ZERO));
        capture.stopped();
        assert!(capture.wait(Duration::ZERO));
    }

    #[test]
    fn an_unconfirmed_stop_holds_until_the_capture_ends() {
        let capture = Lifecycle::new();
        capture.start();
        assert!(!capture.started(true));
        assert!(capture.stop());
        assert!(!capture.stop());
        assert!(!capture.wait(Duration::from_millis(10)));
        assert!(!released());
        capture.stopped();
        assert!(capture.wait(Duration::ZERO));
    }

    #[test]
    fn a_start_after_the_capture_ended_is_ignored() {
        let capture = Lifecycle::new();
        capture.start();
        capture.stopped();
        assert!(!capture.started(true));
        assert!(!capture.stop());
        assert!(capture.wait(Duration::ZERO));
    }

    #[test]
    fn a_new_capture_holds_after_the_previous_one_is_released() {
        let previous = Lifecycle::new();
        previous.start();
        let next = Lifecycle::new();
        next.start();
        previous.stopped();
        assert!(!released());
        assert!(!next.wait(Duration::ZERO));
        next.started(false);
    }

    #[test]
    fn a_wait_ends_when_the_platform_confirms() {
        let capture = std::sync::Arc::new(Lifecycle::new());
        capture.start();
        capture.started(true);
        assert!(capture.stop());
        let confirm = std::thread::spawn({
            let capture = capture.clone();
            move || capture.stopped()
        });
        assert!(capture.wait(Duration::from_secs(5)));
        confirm.join().unwrap();
    }
}
