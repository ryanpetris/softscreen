use std::cell::RefCell;
use std::sync::{Arc, Weak};

use tokio::sync::oneshot;
use windows::Win32::Foundation::{HWND, LPARAM, POINT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use winit::platform::windows::{MonitorHandleExtWindows, WindowExtWindows};
use winit::raw_window_handle::RawWindowHandle;
use winit::window::Window;

use crate::platform::casting::{Error, SourceKind};

thread_local! {
    static REQUEST: RefCell<Weak<()>> = const { RefCell::new(Weak::new()) };
}

// The capture picker pumps window messages while the sender waits on its own thread.
pub(super) async fn run(window: Arc<Window>, kind: SourceKind) -> Result<Option<isize>, Error> {
    let request = Arc::new(());
    let active = Arc::downgrade(&request);
    let (send, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("source picker".into())
        .spawn(move || {
            let picked = (|| {
                // Win32 accepts a window on another thread as the owner of a modal dialog.
                let RawWindowHandle::Win32(handle) =
                    (unsafe { window.window_handle_any_thread()? }).as_raw()
                else {
                    return Err("Cannot find the Softscreen window".into());
                };
                let owner = HWND(handle.hwnd.get() as _);
                unsafe { OleInitialize(None)? };
                REQUEST.replace(active);
                let timer = unsafe { SetTimer(None, 0, 100, Some(cancel_abandoned)) };
                let result = if timer == 0 {
                    Err(windows::core::Error::from_thread().into())
                } else {
                    let result = source(&window, owner, kind);
                    let _ = unsafe { KillTimer(None, timer) };
                    result
                };
                unsafe { OleUninitialize() };
                result
            })();
            let _ = send.send(picked);
        })?;
    let picked = result.await?;
    drop(request);
    picked
}

unsafe extern "system" fn cancel_abandoned(_: HWND, _: u32, _: usize, _: u32) {
    if REQUEST.with_borrow(|r| r.strong_count() == 0) {
        let _ = unsafe { EndMenu() };
    }
}

fn source(window: &Window, owner: HWND, kind: SourceKind) -> Result<Option<isize>, Error> {
    let (title, choices): (_, Vec<(String, isize)>) = match kind {
        SourceKind::Screen => {
            let monitors = window
                .available_monitors()
                .enumerate()
                .map(|(i, monitor)| {
                    let size = monitor.size();
                    let name = monitor
                        .name()
                        .unwrap_or_else(|| format!("Display {}", i + 1));
                    (
                        format!("{name} ({} x {})", size.width, size.height),
                        monitor.hmonitor(),
                    )
                })
                .collect();
            (w!("Choose a Display to Share"), monitors)
        }
        SourceKind::Window => {
            let mut windows = Vec::new();
            unsafe { EnumWindows(Some(add_window), LPARAM(&mut windows as *mut _ as isize))? };
            windows.retain(|(_, handle)| *handle != owner.0 as isize);
            (w!("Choose a Window to Share"), windows)
        }
        _ => return Err("Unsupported Windows capture source".into()),
    };
    if choices.is_empty() {
        return Err("No capture sources available".into());
    }
    unsafe {
        let menu = CreatePopupMenu()?;
        let result = (|| {
            // A menu has no title, so its first row says what to choose.
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, title)?;
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            for (index, (title, _)) in choices.iter().enumerate() {
                let label = HSTRING::from(title.replace('&', "&&"));
                AppendMenuW(menu, MF_STRING, index + 1, &label)?;
            }
            let mut point = POINT::default();
            GetCursorPos(&mut point)?;
            // The menu loop and its owner run on the same thread so Stop can dismiss it.
            let popup = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                point.x,
                point.y,
                0,
                0,
                Some(owner),
                None,
                None,
                None,
            )?;
            let _ = SetForegroundWindow(popup);
            let choice = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                popup,
                None,
            );
            let _ = DestroyWindow(popup);
            Ok((choice.0 as usize)
                .checked_sub(1)
                .and_then(|index| choices.get(index))
                .map(|(_, handle)| *handle))
        })();
        let _ = DestroyMenu(menu);
        result
    }
}

unsafe extern "system" fn add_window(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        );
        if IsWindowVisible(hwnd).as_bool()
            && cloaked == 0
            && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
        {
            let mut title = vec![0; GetWindowTextLengthW(hwnd) as usize + 1];
            let len = GetWindowTextW(hwnd, &mut title);
            if len > 0 {
                let windows = &mut *(data.0 as *mut Vec<(String, isize)>);
                windows.push((
                    String::from_utf16_lossy(&title[..len as usize]),
                    hwnd.0 as isize,
                ));
            }
        }
    }
    true.into()
}
