use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(crate) mod casting;
#[cfg(not(target_os = "android"))]
pub(crate) mod display;

/// Opening a system picker backgrounds the Android receiver and ends its share.
pub(crate) const PICKER_PAUSES_RECEIVER: bool = cfg!(target_os = "android");

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use self::windows::*;

/// How the window and its controls fit the platform. Each platform module
/// sets `SHELL` to one of these, so a build uses the others only in tests.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    /// An undecorated window with a header of its own that moves, resizes,
    /// and closes it, and a layout setting that chooses the header or the
    /// immersive bar.
    Custom,
    /// A window with the platform's borders and window buttons, which float
    /// over a header that takes the title bar's place. The controls sit in
    /// the header, or in the immersive bar while fullscreen.
    Native,
    /// A surface that fills the screen. The controls always float over the
    /// video, and touch is the main input.
    Mobile,
}

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub(crate) use android::*;

#[cfg(not(target_os = "android"))]
pub(crate) fn paste_text(egui: &mut egui_winit::State) -> Result<String, casting::Error> {
    egui.clipboard_text()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| "No text on the clipboard".into())
}

#[cfg(not(target_os = "android"))]
pub(crate) async fn cast_to(
    window: std::sync::Arc<winit::window::Window>,
    destination: crate::tv::Destination,
    kind: casting::SourceKind,
    audio: bool,
    mut stopped: tokio::sync::oneshot::Receiver<()>,
    decisions: tokio::sync::mpsc::UnboundedReceiver<crate::sender::Decision>,
    status: impl Fn(crate::sender::Status),
) -> Result<(), casting::Error> {
    let capture = casting::prepare(&mut stopped, send::open(window, kind, audio)).await?;
    crate::tv::cast(destination, capture, stopped, decisions, status).await
}

#[cfg(not(target_os = "android"))]
pub(crate) fn device_name() -> String {
    gethostname::gethostname()
        .into_string()
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Softscreen".into())
}

#[cfg(not(target_os = "android"))]
pub(crate) fn identity_dir() -> std::io::Result<std::path::PathBuf> {
    dirs::data_local_dir()
        .map(|dir| dir.join("Softscreen").join("tls"))
        .ok_or_else(|| std::io::Error::other("Cannot locate the local application data directory"))
}

/// Elapsed time on the receiver's clock for timestamping and presenting frames.
pub fn monotonic_now() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}
