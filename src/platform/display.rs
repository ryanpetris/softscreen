use winit::window::Window;

pub(crate) fn resolution(window: &Window) -> Option<(u32, u32)> {
    let (width, height) = current_mode(window)?;
    (width > 0 && height > 0).then_some((width, height))
}

#[cfg(target_os = "linux")]
fn current_mode(window: &Window) -> Option<(u32, u32)> {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

    let monitor = window.current_monitor()?;
    let size = monitor.size().into();
    match window.display_handle().ok()?.as_raw() {
        // wl_output reports the current mode before scaling and rotation.
        RawDisplayHandle::Wayland(_) => Some(size),
        RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_) => {
            let refresh = monitor.refresh_rate_millihertz();
            let modes = monitor
                .video_modes()
                .filter(|mode| refresh.is_none_or(|hz| mode.refresh_rate_millihertz() == hz))
                .map(|mode| mode.size().into());
            x11_mode(size, modes)
        }
        _ => None,
    }
}

// RandR rotates the desktop rectangle but leaves mode sizes unchanged.
// Use winit's cached modes to avoid a server round trip on every move.
#[cfg(target_os = "linux")]
fn x11_mode(
    (width, height): (u32, u32),
    modes: impl Iterator<Item = (u32, u32)>,
) -> Option<(u32, u32)> {
    let mut matches = modes.filter(|&size| size == (width, height) || size == (height, width));
    let first = matches.next()?;
    matches.all(|size| size == first).then_some(first)
}

#[cfg(target_os = "macos")]
fn current_mode(window: &Window) -> Option<(u32, u32)> {
    use objc2_core_graphics::{
        CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayRotation,
    };
    use winit::platform::macos::MonitorHandleExtMacOS;

    let display = window.current_monitor()?.native_id();
    let mode = CGDisplayCopyDisplayMode(display)?;
    let width = CGDisplayMode::pixel_width(Some(&mode)) as u32;
    let height = CGDisplayMode::pixel_height(Some(&mode)) as u32;
    // Desktop bounds give the orientation in points. Keep the mode's full
    // pixel count and undo a quarter turn only if the mode includes it.
    let bounds = CGDisplayBounds(display).size;
    let rotated = matches!(CGDisplayRotation(display), 90.0 | 270.0);
    let follows_desktop = (width > height) == (bounds.width > bounds.height);
    Some(unrotate(width, height, rotated && follows_desktop))
}

#[cfg(target_os = "windows")]
fn current_mode(window: &Window) -> Option<(u32, u32)> {
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, DMDO_90, DMDO_270, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
        HMONITOR, MONITORINFOEXW,
    };
    use windows::core::PCWSTR;
    use winit::platform::windows::MonitorHandleExtWindows;

    let monitor = HMONITOR(window.current_monitor()?.hmonitor() as _);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // The extended monitor record supplies the device name for this display.
    let orientation = unsafe {
        GetMonitorInfoW(monitor, (&raw mut info).cast()).ok().ok()?;
        EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .ok()
        .ok()?;
        mode.Anonymous1.Anonymous2.dmDisplayOrientation
    };
    Some(unrotate(
        mode.dmPelsWidth,
        mode.dmPelsHeight,
        matches!(orientation, DMDO_90 | DMDO_270),
    ))
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn unrotate(width: u32, height: u32, quarter_turn: bool) -> (u32, u32) {
    if quarter_turn {
        (height, width)
    } else {
        (width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_portrait_panel_stays_portrait() {
        assert_eq!(unrotate(1080, 1920, false), (1080, 1920));
        assert_eq!(unrotate(1920, 1080, true), (1080, 1920));
        assert_eq!(unrotate(1080, 1920, true), (1920, 1080));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_requires_an_unambiguous_mode() {
        let portrait = (1080, 1920);
        let landscape = (1920, 1080);
        let modes = [(3840, 2160), portrait, portrait];
        assert_eq!(x11_mode(landscape, modes.into_iter()), Some(portrait));
        assert_eq!(x11_mode(portrait, modes.into_iter()), Some(portrait));
        assert_eq!(x11_mode(portrait, [landscape, portrait].into_iter()), None);
        assert_eq!(x11_mode(portrait, [(3840, 2160)].into_iter()), None);
    }
}
