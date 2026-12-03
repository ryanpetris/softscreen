pub(crate) mod clipboard;
pub(crate) mod inhibit;
pub(crate) mod send;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use wgpu::PresentMode;
use winit::event::KeyEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::platform::windows::{
    CornerPreference, IconExtWindows, WindowAttributesExtWindows, WindowExtWindows,
};
use winit::window::{Fullscreen, Icon, Window, WindowAttributes};

use super::Shell;

pub const SHELL: Shell = Shell::Custom;
pub const PRESENT_MODE: PresentMode = PresentMode::Mailbox;
pub const SHORTCUT: ModifiersState = ModifiersState::CONTROL;

/// Whether Softscreen draws the window's rounded corners itself. Windows
/// surfaces cannot show the desktop through them, so Windows rounds them.
pub const ROUNDS_CORNERS: bool = false;

/// Lets Windows round the window's corners as it rounds other windows, or
/// keeps them square. Windows 10 keeps them square.
pub fn round_corners(window: &Window, round: bool) {
    window.set_corner_preference(if round {
        CornerPreference::Default
    } else {
        CornerPreference::DoNotRound
    });
}

/// Whether leaving fullscreen maximizes the window again.
static MAXIMIZE_AFTER_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// Enters or leaves borderless fullscreen. winit keeps a maximized
/// undecorated window clear of the taskbar even in fullscreen, so the window
/// leaves the maximized state while fullscreen and returns to it afterwards.
/// winit also moves the client area of a shadowed undecorated window down a
/// pixel, so the shadow stays off while fullscreen.
pub fn set_fullscreen(window: &Window, fullscreen: bool) {
    if fullscreen {
        // The restored window can sit on another monitor.
        let monitor = window.current_monitor();
        MAXIMIZE_AFTER_FULLSCREEN.store(window.is_maximized(), Ordering::Relaxed);
        window.set_maximized(false);
        window.set_undecorated_shadow(false);
        window.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
    } else {
        window.set_fullscreen(None);
        window.set_undecorated_shadow(true);
        if MAXIMIZE_AFTER_FULLSCREEN.swap(false, Ordering::Relaxed) {
            window.set_maximized(true);
        }
    }
}

pub fn settings_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(|base| PathBuf::from(base).join("Softscreen").join("config.toml"))
}

pub fn window_attributes(_: &ActiveEventLoop, attributes: WindowAttributes) -> WindowAttributes {
    let icon = Icon::from_resource(1, None).ok();
    attributes
        .with_decorations(false)
        .with_undecorated_shadow(true)
        // The window shows once the renderer draws its first frame.
        .with_visible(false)
        // The renderer rounds the corners on its first framed frame.
        .with_corner_preference(CornerPreference::DoNotRound)
        .with_window_icon(icon.clone())
        .with_taskbar_icon(icon)
}

pub fn unmodified_key(event: &KeyEvent) -> Key {
    event.key_without_modifiers()
}
