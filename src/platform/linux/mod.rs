pub(crate) mod clipboard;
pub(crate) mod inhibit;
pub(crate) mod send;

use std::env;
use std::path::PathBuf;

use wgpu::PresentMode;
use winit::event::KeyEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::platform::startup_notify::{
    EventLoopExtStartupNotify, WindowAttributesExtStartupNotify,
};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Fullscreen, Window, WindowAttributes};

use super::Shell;

pub const SHELL: Shell = Shell::Custom;

/// Mailbox shows each frame on the next refresh without tearing and without
/// waiting behind frames already queued.
pub const PRESENT_MODE: PresentMode = PresentMode::Mailbox;

/// The modifier held for the copy and zoom shortcuts.
pub const SHORTCUT: ModifiersState = ModifiersState::CONTROL;

/// Whether Softscreen draws the window's rounded corners itself.
pub const ROUNDS_CORNERS: bool = true;

/// Lets the compositor show the desktop through the corners Softscreen rounds.
pub fn round_corners(window: &Window, round: bool) {
    window.set_transparent(round);
}

/// Enters or leaves borderless fullscreen.
pub fn set_fullscreen(window: &Window, fullscreen: bool) {
    window.set_fullscreen(fullscreen.then_some(Fullscreen::Borderless(None)));
}

pub fn settings_path() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("softscreen/config.toml"))
}

pub fn window_attributes(
    event_loop: &ActiveEventLoop,
    attributes: WindowAttributes,
) -> WindowAttributes {
    let mut attributes = attributes
        .with_name("dev.petris.softscreen", "softscreen")
        .with_decorations(false);
    // Handing the launcher's token back ends the desktop's startup
    // sequence, so the window counts as the launched application.
    if let Some(token) = event_loop.read_token_from_env() {
        attributes = attributes.with_activation_token(token);
    }
    attributes
}

pub fn unmodified_key(event: &KeyEvent) -> Key {
    event.key_without_modifiers()
}
