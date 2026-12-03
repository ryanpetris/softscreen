pub(crate) mod clipboard;
pub(crate) mod inhibit;
pub(crate) mod send;

use std::cell::{Cell, RefCell};
use std::env;
use std::ffi::CString;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Once, OnceLock};
use std::{mem, ptr};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{Encode, MainThreadMarker, ffi, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSButton, NSEvent, NSEventType, NSView, NSWindow, NSWindowButton,
    NSWindowDidExitFullScreenNotification, NSWindowWillCloseNotification,
    NSWindowWillEnterFullScreenNotification, NSWindowWillExitFullScreenNotification,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNotificationName, NSPoint, NSRect, NSUserDefaults,
    ns_string,
};
use wgpu::PresentMode;
use winit::event::KeyEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState};
use winit::platform::macos::WindowAttributesExtMacOS;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window, WindowAttributes};

use super::Shell;

pub const SHELL: Shell = Shell::Native;

/// Metal has no mailbox mode. The window server composites every frame, so
/// presenting immediately does not tear.
pub const PRESENT_MODE: PresentMode = PresentMode::Immediate;

/// The modifier held for the copy and zoom shortcuts.
pub const SHORTCUT: ModifiersState = ModifiersState::SUPER;

/// Whether Softscreen draws the window's rounded corners itself. The system
/// frames this window.
pub const ROUNDS_CORNERS: bool = false;

pub fn round_corners(_: &Window, _: bool) {}

pub fn settings_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| {
        PathBuf::from(home).join("Library/Application Support/dev.petris.softscreen/config.toml")
    })
}

/// Enters or leaves borderless fullscreen.
pub fn set_fullscreen(window: &Window, fullscreen: bool) {
    window.set_fullscreen(fullscreen.then_some(Fullscreen::Borderless(None)));
}

/// Draws the content under a transparent title bar, so the header takes the
/// title bar's place and the system's window buttons float over it. Dragging
/// the window background stays off, since a drag on the video pans it.
pub fn window_attributes(_: &ActiveEventLoop, attributes: WindowAttributes) -> WindowAttributes {
    attributes
        .with_fullsize_content_view(true)
        .with_titlebar_transparent(true)
        .with_title_hidden(true)
}

/// The close button's distance from the window's left edge in points.
pub const BUTTONS_LEFT: f64 = 20.0;

/// The zoom button's right edge at the standard button size and spacing, for
/// when the buttons cannot be measured.
const BUTTONS_END: f32 = 74.0;

/// The layout AppKit gives the window buttons in its own title bar.
#[derive(Clone, Copy)]
struct NativeButtons {
    container_height: f64,
    origin: NSPoint,
    /// The distance between the origins of neighbouring buttons.
    spacing: f64,
}

static NATIVE_BUTTONS: OnceLock<NativeButtons> = OnceLock::new();

thread_local! {
    /// The window's notification observers, removed as the window closes.
    static OBSERVERS: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
        const { RefCell::new(Vec::new()) };
    /// Whether the window is animating out of fullscreen. winit reports it
    /// windowed from the moment the exit is asked for.
    static EXITING_FULLSCREEN: Cell<bool> = const { Cell::new(false) };
}

/// Centers the system's window buttons in a header `height` points tall and
/// returns the zoom button's right edge in points from the window's left
/// edge. AppKit lays the buttons out again when the window resizes or changes
/// state, so this runs on every resize and header pass. `capture` lets it
/// record AppKit's own layout first, which only a header pass in a shown
/// window does, once AppKit has laid out the title bar.
pub fn place_window_buttons(window: &Window, height: f32, capture: bool) -> f32 {
    let height = height.into();
    content_view(window)
        .and_then(|view| {
            let ns_window = view.window()?;
            static SETUP: Once = Once::new();
            SETUP.call_once(|| {
                claim_title_bar(view);
                observe_window(&ns_window, height);
            });
            // In fullscreen, from the moment entry is asked for until the
            // exit animation ends, AppKit lays the buttons out in the title
            // bar that slides down from the top of the screen. winit clears
            // its state on a failed entry.
            if window.fullscreen().is_some() || EXITING_FULLSCREEN.get() {
                return None;
            }
            window_buttons(&ns_window, height, capture)
        })
        .map_or(BUTTONS_END, |end| end as f32)
}

/// The window's content view, which AppKit only allows on the main thread.
fn content_view(window: &Window) -> Option<&NSView> {
    MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: winit's handle points at the window's content view, which lives
    // as long as the window.
    Some(unsafe { handle.ns_view.cast::<NSView>().as_ref() })
}

/// The window's close, minimize, and zoom buttons.
fn buttons(window: &NSWindow) -> Option<[Retained<NSButton>; 3]> {
    Some([
        window.standardWindowButton(NSWindowButton::CloseButton)?,
        window.standardWindowButton(NSWindowButton::MiniaturizeButton)?,
        window.standardWindowButton(NSWindowButton::ZoomButton)?,
    ])
}

fn window_buttons(window: &NSWindow, height: f64, capture: bool) -> Option<f64> {
    let buttons = buttons(window)?;
    let [close, minimize, zoom] = &buttons;
    let native = match NATIVE_BUTTONS.get() {
        Some(native) => *native,
        None if capture && window.isVisible() => {
            let spacing = minimize.frame().origin.x - close.frame().origin.x;
            // Buttons that are not laid out yet report empty frames.
            if spacing <= 0.0 {
                return None;
            }
            // SAFETY: `superview` returns each view retained.
            let container = unsafe { close.superview()?.superview()? };
            *NATIVE_BUTTONS.get_or_init(|| NativeButtons {
                container_height: container.frame().size.height,
                origin: close.frame().origin,
                spacing,
            })
        }
        None => return None,
    };
    let y = ((height - close.frame().size.height) / 2.0).round();
    arrange(
        window,
        &buttons,
        height,
        NSPoint::new(BUTTONS_LEFT, y),
        native.spacing,
    )?;
    // Converting to window coordinates measures from the window's left edge.
    let zoom = zoom.convertRect_toView(zoom.bounds(), None);
    Some(zoom.origin.x + zoom.size.width)
}

/// Gives the buttons AppKit's own layout back, before AppKit moves them into
/// the fullscreen title bar.
fn restore_window_buttons(window: &NSWindow) {
    if let Some(native) = NATIVE_BUTTONS.get()
        && let Some(buttons) = buttons(window)
    {
        arrange(
            window,
            &buttons,
            native.container_height,
            native.origin,
            native.spacing,
        );
    }
}

/// Sizes the title bar container of `window` and places the buttons from
/// `origin` at `spacing` apart.
fn arrange(
    window: &NSWindow,
    buttons: &[Retained<NSButton>; 3],
    container_height: f64,
    origin: NSPoint,
    spacing: f64,
) -> Option<()> {
    // The buttons sit in the title bar view, inside the title bar container.
    // SAFETY: `superview` returns each view retained.
    let title_bar = unsafe { buttons[0].superview()? };
    let container = unsafe { title_bar.superview()? };
    let mut moved = false;
    // The container hangs from the top of the window frame, and the buttons
    // must lie within it to take clicks.
    let mut frame = container.frame();
    frame.size.height = container_height;
    frame.origin.y = window.frame().size.height - container_height;
    if container.frame() != frame {
        container.setFrame(frame);
        moved = true;
    }
    for (index, button) in buttons.iter().enumerate() {
        let origin = NSPoint::new(origin.x + index as f64 * spacing, origin.y);
        if button.frame().origin != origin {
            button.setFrameOrigin(origin);
            moved = true;
        }
    }
    // The hover highlight follows the buttons only once their tracking areas
    // update.
    if moved {
        container.updateTrackingAreas();
        title_bar.updateTrackingAreas();
        for button in buttons {
            button.updateTrackingAreas();
        }
    }
    Some(())
}

/// Hands the buttons to AppKit as the window starts entering fullscreen, puts
/// them back in a header `height` points tall once it has left, and stops
/// observing as the window closes. The exit observer lays the buttons out
/// whether or not winit has cleared its fullscreen state yet.
fn observe_window(window: &NSWindow, height: f64) {
    // SAFETY: AppKit defines these names.
    let (enter, will_exit, exit, close) = unsafe {
        (
            NSWindowWillEnterFullScreenNotification,
            NSWindowWillExitFullScreenNotification,
            NSWindowDidExitFullScreenNotification,
            NSWindowWillCloseNotification,
        )
    };
    observe(window, enter, restore_window_buttons);
    observe(window, will_exit, |_| EXITING_FULLSCREEN.set(true));
    observe(window, exit, move |window| {
        EXITING_FULLSCREEN.set(false);
        window_buttons(window, height, false);
    });
    observe(window, close, |_| {
        let center = NSNotificationCenter::defaultCenter();
        for observer in OBSERVERS.take() {
            // SAFETY: the observer came from this center.
            unsafe { center.removeObserver(observer.as_ref()) };
            // The pool drains once the notification is posted, which keeps
            // the observer whose block is running alive until it returns.
            let _ = Retained::autorelease_ptr(observer);
        }
    });
}

/// Runs `action` on the main thread each time `window` posts `name`.
fn observe(window: &NSWindow, name: &NSNotificationName, action: impl Fn(&NSWindow) + 'static) {
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        if MainThreadMarker::new().is_none() {
            return;
        }
        // SAFETY: the notification lives for the duration of the call.
        let notification = unsafe { notification.as_ref() };
        if let Some(Ok(window)) = notification.object().map(|object| object.downcast()) {
            action(&window);
        }
    });
    // SAFETY: the block takes the notification it is registered for and runs
    // on the thread that posts it, which for window notifications is the main
    // thread.
    let observer = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(name),
            Some(window.as_ref()),
            None,
            &block,
        )
    };
    OBSERVERS.with_borrow_mut(|observers| observers.push(observer));
}

/// The event AppKit is delivering now, if it is a `kind` event in `window`.
fn current_event(window: &Window, kind: NSEventType) -> Option<Retained<NSEvent>> {
    let ns_window = content_view(window)?.window()?;
    let mtm = MainThreadMarker::new()?;
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    (event.r#type() == kind && event.windowNumber() == ns_window.windowNumber()).then_some(event)
}

/// A left press AppKit delivered to the window, kept to start a window move
/// from.
pub struct Press(Retained<NSEvent>);

impl Press {
    /// The left press AppKit is delivering to `window` now, or `None` while it
    /// delivers another event.
    pub fn current(window: &Window) -> Option<Self> {
        current_event(window, NSEventType::LeftMouseDown).map(Self)
    }

    pub fn clicks(&self) -> isize {
        self.0.clickCount()
    }

    /// Moves `window` with the pointer while AppKit delivers a left drag to
    /// it, and returns whether the move started. AppKit takes the press that
    /// began the move, not the drag.
    pub fn drag(&self, window: &Window) -> bool {
        current_event(window, NSEventType::LeftMouseDragged)
            .and_then(|_| content_view(window)?.window())
            .map(|ns_window| ns_window.performWindowDragWithEvent(&self.0))
            .is_some()
    }
}

/// Applies the system's title bar double-click action.
pub fn double_click_title_bar(window: &Window) {
    let action = NSUserDefaults::standardUserDefaults()
        .stringForKey(ns_string!("AppleActionOnDoubleClick"))
        .map(|action| action.to_string());
    let fill = sel!(_zoomFill:);
    match action.as_deref() {
        Some("Minimize") => window.set_minimized(true),
        Some("None") => {}
        // AppKit fills the screen through a private method, which keeps the
        // margins the system sets for tiled windows. Older systems lack it
        // and zoom instead.
        Some("Fill") => match content_view(window).and_then(|view| view.window()) {
            Some(ns_window) if ns_window.respondsToSelector(fill) => {
                // SAFETY: the window implements the action method, which takes
                // an optional sender.
                let () = unsafe { msg_send![&ns_window, _zoomFill: None::<&AnyObject>] };
            }
            _ => window.set_maximized(!window.is_maximized()),
        },
        // "Maximize" (shown as Zoom) and anything newer zoom.
        _ => window.set_maximized(!window.is_maximized()),
    }
}

/// Reports the whole content view as title bar content the app handles.
/// Otherwise AppKit moves the window from a press anywhere in the title bar
/// strip, which takes drags meant for the header's controls, and delays clicks
/// there to tell them from double-clicks. The header moves and zooms the window
/// itself. AppKit asks views for this through a private method with no public
/// setting, so the content view's class gains it.
fn claim_title_bar(view: &NSView) {
    extern "C-unwind" fn bounds(view: &NSView, _: Sel) -> NSRect {
        view.bounds()
    }
    let types = CString::new(format!("{}@:", NSRect::ENCODING)).unwrap();
    // SAFETY: the implementation matches the types it is registered with, and
    // AppKit only calls the method on views.
    let added = unsafe {
        let imp = mem::transmute::<extern "C-unwind" fn(&NSView, Sel) -> NSRect, Imp>(bounds);
        ffi::class_addMethod(
            ptr::from_ref(view.class()).cast_mut(),
            sel!(_opaqueRectForWindowMoveWhenInTitlebar),
            imp,
            types.as_ptr(),
        )
    };
    if !added.as_bool() {
        eprintln!("Cannot claim the title bar: the view class already has its own claim");
    }
}

pub fn unmodified_key(event: &KeyEvent) -> Key {
    event.key_without_modifiers()
}
