use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use egui::containers::menu::{MenuButton, MenuConfig};
use egui::{
    Align, Align2, Atom, Button, Color32, CornerRadius, CursorIcon, Event, FontData,
    FontDefinitions, FontFamily, FontId, Frame, Id, LayerId, Margin, Order, PointerButton, Popup,
    PopupCloseBehavior, Rect, RichText, Sense, Shadow, Slider, Stroke, StrokeKind, TextStyle, pos2,
    vec2,
};
use egui_wgpu::ScreenDescriptor;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::{ResizeDirection, Window};

use crate::audio::{Audio, Readings};
#[cfg(any(test, target_os = "android"))]
use crate::capture::BackgroundCast;
use crate::capture::{Command, Session, Status};
use crate::decode::VideoFormat;
use crate::icon;
use crate::orientation::{Orientation, Rotation};
use crate::platform::{self, Shell, monotonic_now};
use crate::render::{STALE, Sample, Stats, WINDOW};
use crate::scale::{Geometry, Scale, View};
use crate::settings::{Access, Layout, Pin, PlaybackMode, Role, Settings};

mod send;
use send::SendPanel;

const HIDE_AFTER: Duration = Duration::from_secs(2);
/// How long the copy button shows a check after a frame reaches the clipboard.
const COPIED_FOR: Duration = Duration::from_secs(1);
const SLIDE_SECONDS: f32 = 0.18;
const BAR_MARGIN: f32 = 20.0;
const BAR_HEIGHT: f32 = 44.0;
const BAR_TRAVEL: f32 = 80.0;
/// Height of the framed layout's header bar, in points.
const HEADER_HEIGHT: f32 = 40.0;
/// Width of the band along the window border that resizes the window, in points.
const EDGE: f64 = 6.0;
/// How far in points the pointer may travel between a press and its release
/// for them to make a click.
#[cfg(target_os = "macos")]
const CLICK_DISTANCE: f32 = 4.0;
/// Width of the immersive settings panel in points.
const PANEL_WIDTH: f32 = 300.0;
/// Width of the cast card and the confirmation dialogs in points.
const DIALOG_WIDTH: f32 = 400.0;
const PANEL_MARGIN: f32 = 12.0;
const PANEL_PADDING: f32 = 12.0;
const DIALOG_PADDING: f32 = 20.0;
/// Height of the buttons that act on a card or dialog, tall enough for a
/// fingertip.
const ACTION_HEIGHT: f32 = 40.0;
const ACTION_PADDING: f32 = 16.0;
const ROW_ACTION_PADDING: f32 = 12.0;
/// Space between the actions of a card or dialog.
const ACTION_GAP: f32 = 8.0;
const MENU_WIDTH: f32 = 140.0;
/// Width of the options menu's content, which fits the playback choices on
/// one row.
const OPTIONS_WIDTH: f32 = 214.0;
const ROW_HEIGHT: f32 = 30.0;
const LIST_MARGIN: i8 = 3;
const TRAY_MARGIN: i8 = 2;
const VOLUME_WIDTH: f32 = 96.0;
const ICON_SIZE: f32 = 18.0;
/// How far a touch can move, in points, and still count as a tap. A
/// fingertip drifts further during a tap than egui's mouse default allows.
const TAP_SLOP: f32 = 16.0;
/// Font family of the icons. Icons stay out of the text families because the
/// text font has glyphs of its own at some of the icon code points.
const ICON_FONT: &str = "Phosphor";
/// Phosphor's Regular warning-circle glyph.
const WARNING: &str = "\u{E4E2}";
const READOUT_SIZE: f32 = 12.0;
const READOUT_LEFT: f32 = 12.0;
const READOUT_MARGIN: f32 = 10.0;
/// Indent of the parts of the latency under it in the readout.
const INDENT: f32 = 10.0;
const GRAPH_HEIGHT: f32 = 36.0;

const SURFACE: Color32 = Color32::from_rgba_premultiplied(16, 17, 20, 225);
const TEXT: Color32 = Color32::from_rgb(226, 228, 233);
const WEAK: Color32 = Color32::from_rgb(140, 145, 155);
/// Body text that reads below a title.
const MUTED: Color32 = Color32::from_rgb(181, 186, 196);
const ACCENT: Color32 = Color32::from_rgb(110, 168, 255);
/// Text on an accent fill.
const ON_ACCENT: Color32 = Color32::from_rgb(16, 17, 20);
/// Why an entry failed.
const ERROR: Color32 = Color32::from_rgb(255, 143, 128);
/// Fill of actions that end something and of the close button on hover.
const DANGER: Color32 = Color32::from_rgb(196, 43, 28);
/// The opaque fill of a dialog, a step above the floating surfaces.
const RAISED: Color32 = Color32::from_rgb(30, 32, 38);
const BORDER: Stroke = Stroke {
    width: 1.0,
    color: Color32::from_rgba_premultiplied(18, 18, 18, 18),
};
const HAIRLINE: Stroke = Stroke {
    width: 1.0,
    color: Color32::from_rgba_premultiplied(14, 14, 14, 14),
};
const INSET: Color32 = Color32::from_rgba_premultiplied(8, 8, 8, 8);
const SHADOW: Shadow = Shadow {
    offset: [0, 4],
    blur: 18,
    spread: 0,
    color: Color32::from_black_alpha(90),
};

/// A role switch that waits for the viewer to confirm ending a share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    /// Casting ends this incoming session.
    EndSession(Session),
    /// Receiving stops the outbound cast.
    StopCast,
}

/// A left press on empty header space, handled by the window instead of egui.
#[cfg(target_os = "macos")]
struct TitleBarPress {
    origin: egui::Pos2,
    /// Whether the press is the second click of a double-click.
    double: bool,
    /// Whether the pointer has left `CLICK_DISTANCE` of `origin`, so the
    /// press is no click.
    moved: bool,
    /// AppKit's press, until the window starts moving from it.
    native: Option<platform::Press>,
}

/// The input that requested a frame copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyInput {
    Shortcut,
    Pointer,
    Keyboard,
}

pub struct Ui {
    shell: Shell,
    pub(crate) send: SendPanel,
    role: Role,
    confirm: Option<Confirm>,
    /// The session a switch to Cast ends, until the receiver answers whether
    /// it stopped listening. The roles stay put until it does.
    yielding: Option<Session>,
    /// Switches to Receive once the stopping sender work winds down.
    receive_after_stop: bool,
    /// Whether the app knows if the platform service is casting. Until it
    /// does, the receiver stays off so the two never overlap.
    observed: bool,
    status: Status,
    issuer_export: Option<String>,
    pub(super) access: Access,
    /// The receiver's PIN as the viewer types it. It applies once it holds
    /// six digits, and goes back to the PIN in use when the field loses
    /// focus.
    pin_draft: String,
    pin_error: Option<Cow<'static, str>>,
    /// Shows the PIN over incoming video until the session ends.
    show_pin: bool,
    window_size: Option<[u32; 2]>,
    pub settings: Settings,
    pub view: View,
    pub video_limit: Option<u32>,
    volume_dirty: bool,
    dragging_volume: bool,
    video_input: VideoInput,
    pub quit: bool,
    /// Requests a copy of the frame on screen. Set by the copy button and the
    /// copy shortcut.
    pub copy: Option<CopyInput>,
    pub frame_clipboard: bool,
    pub clipboard_revision: u64,
    copied_at: Option<Instant>,
    send_command: Box<dyn Fn(Command) -> bool>,
    save: Sender<Settings>,
    inhibition: Sender<bool>,
    panel: bool,
    last_activity: Instant,
    /// The border under the pointer. A press there resizes the window
    /// instead of reaching the interface. Only a window with a frame of its
    /// own has one.
    pub edge: Option<ResizeDirection>,
    /// The pointer in points, for telling where a press lands before egui
    /// sees it.
    #[cfg(target_os = "macos")]
    pointer: Option<egui::Pos2>,
    /// A left press on empty header space that egui never saw. Moving the
    /// pointer away moves the window, and releasing it in place completes the
    /// click.
    #[cfg(target_os = "macos")]
    title_bar_press: Option<TitleBarPress>,
    /// Whether the last left click was pressed and released on empty header
    /// space, so a second click there makes a double-click.
    #[cfg(target_os = "macos")]
    title_bar_click: bool,
    /// The right edge of the system's window buttons. A double-click on the
    /// header must not be released over the buttons.
    #[cfg(target_os = "macos")]
    window_buttons_end: f32,
    /// State from the latest pass, read by code that runs between passes.
    over_controls: bool,
    /// The header and the rects of its controls. The rest of the header is
    /// empty space, where a press moves the window.
    title_bar: Option<(Rect, [Rect; 2])>,
    menu_open: bool,
    shown: f32,
}

impl Ui {
    pub fn new(
        send_command: impl Fn(Command) -> bool + 'static,
        settings: Settings,
        save: Sender<Settings>,
        inhibition: Sender<bool>,
        access: Access,
    ) -> Self {
        let mut ui = Self {
            shell: platform::SHELL,
            send: SendPanel::default(),
            role: settings.role(),
            confirm: None,
            yielding: None,
            receive_after_stop: false,
            // Only Android's service casts without the app, and it reports
            // whether it does once the app attaches.
            observed: cfg!(not(target_os = "android")),
            status: Status::default(),
            issuer_export: None,
            pin_draft: active_pin(&access),
            pin_error: None,
            show_pin: false,
            access,
            window_size: None,
            settings,
            view: View::default(),
            video_limit: None,
            volume_dirty: false,
            dragging_volume: false,
            video_input: VideoInput::default(),
            quit: false,
            copy: None,
            frame_clipboard: false,
            clipboard_revision: 0,
            copied_at: None,
            send_command: Box::new(send_command),
            save,
            inhibition,
            panel: false,
            last_activity: Instant::now(),
            edge: None,
            #[cfg(target_os = "macos")]
            pointer: None,
            #[cfg(target_os = "macos")]
            title_bar_press: None,
            #[cfg(target_os = "macos")]
            title_bar_click: false,
            #[cfg(target_os = "macos")]
            window_buttons_end: 0.0,
            over_controls: false,
            title_bar: None,
            menu_open: false,
            shown: 0.0,
        };
        if ui.observed {
            match ui.role {
                Role::Cast => ui.send.discover(),
                Role::Receive => ui.receive(),
            }
        }
        ui.update_inhibition();
        ui
    }

    fn save_settings(&mut self) {
        let _ = self.save.send(self.settings.clone());
        self.volume_dirty = false;
    }

    fn save_pending_volume(&mut self) {
        if self.volume_dirty {
            self.save_settings();
        }
    }

    fn finish_volume_pass(&mut self) {
        if !std::mem::take(&mut self.dragging_volume) {
            self.save_pending_volume();
        }
    }

    pub fn session(&self) -> Session {
        self.status.session
    }

    fn can_open_picker(&self) -> bool {
        !platform::PICKER_PAUSES_RECEIVER || self.session() == Session::Waiting
    }

    pub fn set_status(&mut self, status: Status) -> bool {
        let changed = self.status.session != status.session;
        if changed {
            self.save_pending_volume();
            self.video_limit = None;
            self.view = View::default();
            self.show_pin = false;
            self.activity();
        }
        if self.status.endpoint != status.endpoint {
            self.issuer_export = None;
        }
        self.status = status;
        // A confirmation covers only the session it named. A sender that
        // replaces it needs a decision of its own.
        if matches!(self.confirm, Some(Confirm::EndSession(session)) if session != self.session()) {
            self.confirm = None;
        }
        changed
    }

    pub(crate) fn role(&self) -> Role {
        self.role
    }

    /// Shows why a paste into the focused text field failed: in Cast's
    /// card, or under Receive's PIN field, its only text field.
    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn paste_failed(&mut self, error: crate::platform::casting::Error) {
        match self.role {
            Role::Cast => self.send.pasted(Err(error)),
            Role::Receive => self.pin_error = Some(error.to_string().into()),
        }
    }

    /// Takes the latest receivers discovery found nearby.
    pub(crate) fn set_nearby(
        &mut self,
        nearby: Vec<crate::discovery::NearbyReceiver>,
        own: Option<std::net::SocketAddr>,
    ) {
        self.send.set_nearby(nearby, own);
    }

    /// Whether Cast shows the nearby receivers to choose from, so discovery
    /// should look for them.
    pub(crate) fn browsing_nearby(&self) -> bool {
        self.role == Role::Cast && self.can_select_role() && self.send.browsing()
    }

    fn can_select_role(&self) -> bool {
        self.observed && self.yielding.is_none()
    }

    /// Acts on a press of Receive or Cast, asking first when the switch
    /// would end a share.
    fn select_role(&mut self, role: Role) {
        if !self.can_select_role() {
            return;
        }
        match (self.role, role) {
            (Role::Receive, Role::Cast) => match self.session() {
                Session::Waiting => self.cast(Session::Waiting),
                session => self.confirm = Some(Confirm::EndSession(session)),
            },
            // A stop under way cannot be taken back, so Receive waits for it.
            (Role::Cast, Role::Receive) if self.send.stopping() => self.receive_after_stop = true,
            (Role::Cast, Role::Receive) if self.send.casting() => {
                self.confirm = Some(Confirm::StopCast);
            }
            (Role::Cast, Role::Receive) => self.stop_and_receive(),
            // Pressing Cast again stays in Cast after a stop asked to
            // receive, and checks the sources again once the stop ends.
            (Role::Cast, Role::Cast) => {
                self.settings.set_role(Role::Cast);
                self.save_settings();
                if std::mem::take(&mut self.receive_after_stop) {
                    self.send.discover();
                }
            }
            (Role::Receive, Role::Receive) => {}
        }
        self.activity();
    }

    /// Asks the receiver to stop listening, ending `confirmed`, and shows
    /// the cast setup once it has.
    fn cast(&mut self, confirmed: Session) {
        self.role = Role::Cast;
        self.confirm = None;
        self.panel = false;
        self.yielding = Some(confirmed);
        if !(self.send_command)(Command::Cast(confirmed)) {
            // The receiver closes the channel after it stops listening.
            self.yielded(true);
        }
    }

    /// Takes the receiver's answer to the latest switch to Cast. A receiver
    /// that kept a different session goes back to Receive, where the viewer
    /// decides about that session.
    pub fn yielded(&mut self, yields: bool) {
        if self.yielding.take().is_none() {
            return;
        }
        if yields {
            // Cast on a desktop has the header, so the window is framed again
            // when it returns to Receive.
            if self.shell == Shell::Custom && self.settings.layout() == Layout::Immersive {
                self.settings.set_layout(Layout::Framed);
            }
            self.settings.set_role(Role::Cast);
            self.save_settings();
            self.send.discover();
        } else {
            self.role = Role::Receive;
        }
        self.activity();
    }

    fn stop_and_receive(&mut self) {
        self.confirm = None;
        if self.send.cancel() {
            self.receive_after_stop = true;
        } else {
            self.receive();
        }
    }

    /// Starts the listener after the platform confirms no cast is active.
    fn receive(&mut self) {
        self.role = Role::Receive;
        if self.settings.role() != Role::Receive {
            self.settings.set_role(Role::Receive);
            self.save_settings();
        }
        self.receive_after_stop = false;
        (self.send_command)(Command::Receive);
    }

    /// Switches to Receive if a stop asked for it and the sender is idle.
    /// A cast that ended on its own leaves nothing to confirm stopping.
    fn sender_idle(&mut self) {
        if !self.send.casting() && self.confirm == Some(Confirm::StopCast) {
            self.confirm = None;
        }
        if self.receive_after_stop && !self.send.busy() {
            self.stop_and_receive();
        }
    }

    pub fn sender_finished(&mut self) {
        self.send.finish();
        self.sender_idle();
    }

    /// Takes the state of a cast owned by the platform service. A running
    /// one opens Cast, since the app cannot receive while it casts. The
    /// first report decides whether the receiver starts at all.
    #[cfg(any(test, target_os = "android"))]
    pub fn set_background(&mut self, cast: BackgroundCast) {
        let running = matches!(cast, BackgroundCast::Active { .. });
        let first = !std::mem::replace(&mut self.observed, true);
        self.send.set_background(cast);
        let receiving = self.role == Role::Receive && self.yielding.is_none();
        if running {
            if receiving && first {
                // The receiver never started, so there is nothing to stop.
                self.role = Role::Cast;
                self.panel = false;
            } else if receiving {
                // Only an idle receiver yields to a cast it did not start.
                self.cast(Session::Waiting);
            }
        } else if first && receiving {
            self.receive();
        }
        if !running && !self.send.busy() {
            self.sender_idle();
            if self.role == Role::Cast {
                self.send.discover();
            }
        }
    }

    /// Returns whether Back should close the app after menus and dialogs close.
    #[cfg(target_os = "android")]
    pub fn back(&mut self) -> bool {
        if !self.send.casting() || self.send.stopping() {
            return true;
        }
        if let Err(error) = platform::background_cast() {
            self.send
                .progress(crate::sender::Status::Message(error.to_string()));
        }
        false
    }

    #[cfg(target_os = "android")]
    pub fn set_foreground(&self, active: bool) {
        (self.send_command)(Command::Foreground(active));
    }

    /// Inhibits screen blanking for as long as the option is on.
    fn update_inhibition(&self) {
        let _ = self.inhibition.send(self.settings.inhibit());
    }

    pub fn orientation(&self) -> Orientation {
        self.settings.orientation()
    }

    pub fn close_receiver(&mut self) {
        self.send_command = Box::new(|_| false);
    }

    /// Ends the settings thread once it writes what is queued. Later saves
    /// go nowhere.
    pub fn close_settings(&mut self) {
        self.save_pending_volume();
        self.save = mpsc::channel().0;
    }

    pub fn save_window_size(&mut self) {
        if let Some(size) = self.window_size
            && self.settings.window_size() != Some(size)
        {
            self.settings.set_window_size(size);
            self.save_settings();
        }
    }

    pub fn resize(&mut self, window: &Window, size: PhysicalSize<u32>) {
        #[cfg(target_os = "macos")]
        platform::place_window_buttons(window, HEADER_HEIGHT, false);
        let size = size.to_logical::<u32>(window.scale_factor());
        let size = [size.width, size.height];
        if window.fullscreen().is_none() && !window.is_maximized() && !size.contains(&0) {
            self.window_size = Some(size);
        }
    }

    /// Whether the controls float over the view instead of sitting in a
    /// header above it. Cast on a desktop always has the header.
    fn immersive(&self, fullscreen: bool) -> bool {
        match self.shell {
            Shell::Mobile => true,
            _ if self.role == Role::Cast => false,
            Shell::Custom => self.settings.layout() == Layout::Immersive || fullscreen,
            Shell::Native => fullscreen,
        }
    }

    /// Whether the window's corners are rounded. Only a window with a
    /// frame of its own rounds them, and the immersive layout keeps them
    /// square so no video is clipped.
    pub fn rounded_corners(&self, window: &Window) -> bool {
        self.shell == Shell::Custom
            && window.fullscreen().is_none()
            && !self.immersive(false)
            && !window.is_maximized()
    }

    /// When the immersive controls hide. An open menu or panel keeps them
    /// up until it closes, and closing it restarts the timeout. Cast keeps
    /// them up throughout.
    fn hide_at(&self) -> Option<Instant> {
        let pinned = self.over_controls
            || self.menu_open
            || self.confirm.is_some()
            || self.panel
            || self.role == Role::Cast;
        (!pinned).then(|| self.last_activity + HIDE_AFTER)
    }

    fn awake(&self) -> bool {
        self.hide_at().is_none_or(|at| at > Instant::now())
    }

    /// Whether the next frame draws any interface.
    pub fn visible(&self, window: &Window) -> bool {
        !self.immersive(window.fullscreen().is_some())
            || self.settings.stats()
            || self.pin_shown()
            || self.shown > 0.0
            || self.awake()
    }

    /// Top of the video area in points.
    pub fn video_top(&self, window: &Window) -> f32 {
        if self.immersive(window.fullscreen().is_some()) {
            0.0
        } else {
            HEADER_HEIGHT
        }
    }

    pub fn video_geometry(
        &self,
        top: f32,
        screen: &ScreenDescriptor,
        mode: VideoFormat,
    ) -> Option<Geometry> {
        Geometry::new(
            self.settings.scale(),
            video_area(top, screen),
            self.orientation().size([mode.width, mode.height]),
        )
    }

    pub fn activity(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Forgets the pointer and any drag or pinch in progress. Suspending
    /// drops input that egui has not handled yet, so the release that ends
    /// them may never arrive.
    pub fn forget_input(&mut self) {
        self.save_pending_volume();
        self.video_input = VideoInput::default();
    }

    /// Shows a frame reaching the clipboard on the copy button, revealing
    /// the immersive bar so the check is seen.
    pub fn copied(&mut self) {
        self.copied_at = Some(Instant::now());
        self.activity();
    }

    /// Records pointer motion and which window border, if any, is under the
    /// pointer.
    pub fn pointer_moved(&mut self, window: &Window, position: PhysicalPosition<f64>) {
        self.activity();
        #[cfg(target_os = "macos")]
        {
            let pointer = position.to_logical(window.scale_factor());
            let pointer = egui::pos2(pointer.x, pointer.y);
            self.pointer = Some(pointer);
            if let Some(press) = &mut self.title_bar_press
                && pointer.distance(press.origin) > CLICK_DISTANCE
            {
                press.moved = true;
                // The release still belongs to the press after the window
                // starts moving, so egui never sees it.
                if press
                    .native
                    .as_ref()
                    .is_some_and(|native| native.drag(window))
                {
                    press.native = None;
                }
            }
        }
        let size = window.inner_size();
        let edge = EDGE * window.scale_factor();
        let resizable =
            self.shell == Shell::Custom && window.fullscreen().is_none() && !window.is_maximized();
        let north = position.y < edge;
        let south = position.y >= f64::from(size.height) - edge;
        let west = position.x < edge;
        let east = position.x >= f64::from(size.width) - edge;
        self.edge = match (north, south, west, east) {
            _ if !resizable => None,
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (true, _, _, true) => Some(ResizeDirection::NorthEast),
            (_, true, true, _) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, ..) => Some(ResizeDirection::North),
            (_, true, ..) => Some(ResizeDirection::South),
            (.., true, _) => Some(ResizeDirection::West),
            (.., true) => Some(ResizeDirection::East),
            _ => None,
        };
    }

    pub fn pointer_left(&mut self) {
        self.edge = None;
        #[cfg(target_os = "macos")]
        {
            self.pointer = None;
        }
    }

    /// Whether `pos` is on empty header space.
    fn on_title_bar(&self, pos: egui::Pos2) -> bool {
        self.title_bar.is_some_and(|(header, controls)| {
            header.contains(pos) && controls.iter().all(|rect| !rect.contains(pos))
        })
    }

    /// Takes the left press AppKit is delivering if it lands on empty header
    /// space with no menu open, and returns whether it did. egui never sees a
    /// press it takes, since the window, not the interface, handles it.
    #[cfg(target_os = "macos")]
    pub fn press_title_bar(&mut self, window: &Window) -> bool {
        self.title_bar_press = None;
        let first_click = std::mem::take(&mut self.title_bar_click);
        let Some(origin) = self
            .pointer
            .filter(|&pos| !self.menu_open && self.on_title_bar(pos))
        else {
            return false;
        };
        let Some(native) = platform::Press::current(window) else {
            return false;
        };
        self.activity();
        self.title_bar_press = Some(TitleBarPress {
            origin,
            double: first_click && native.clicks() == 2,
            moved: false,
            native: Some(native),
        });
        true
    }

    /// Ends a press taken by `press_title_bar` and returns whether there was
    /// one. A double-click acts as on a title bar the system draws when both
    /// of its clicks are pressed and released on empty header space.
    #[cfg(target_os = "macos")]
    pub fn release_title_bar(&mut self, window: &Window) -> bool {
        let Some(press) = self.title_bar_press.take() else {
            return false;
        };
        self.activity();
        let click = !press.moved
            && self.pointer.is_some_and(|pos| {
                let buttons = platform::BUTTONS_LEFT as f32..=self.window_buttons_end;
                self.on_title_bar(pos) && !buttons.contains(&pos.x)
            });
        if click && press.double {
            platform::double_click_title_bar(window);
        }
        self.title_bar_click = click && !press.double;
        true
    }

    /// Closes an open menu or the panel, or otherwise leaves fullscreen, and
    /// returns whether it did any of these.
    pub fn escape(&mut self, ctx: &egui::Context, window: &Window) -> bool {
        if Popup::is_any_open(ctx) {
            Popup::close_all(ctx);
        } else if self.confirm.take().is_some() {
        } else if self.panel {
            self.panel = false;
        } else if window.fullscreen().is_some() {
            platform::set_fullscreen(window, false);
        } else {
            return false;
        }
        self.activity();
        true
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        window: &Window,
        mode: Option<VideoFormat>,
        stats: &Stats,
        audio: &Audio,
        screen: &ScreenDescriptor,
    ) {
        // A window that went fullscreen or maximized under a resting pointer
        // no longer resizes from the edge the pointer was on.
        if window.fullscreen().is_some() || window.is_maximized() {
            self.edge = None;
        }
        // Cast on a desktop shows in a window.
        if self.role == Role::Cast
            && self.yielding.is_none()
            && self.shell != Shell::Mobile
            && window.fullscreen().is_some()
        {
            platform::set_fullscreen(window, false);
        }
        self.title_bar = None;
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        let mut over_controls = false;
        let top = self.video_top(window);
        let geometry = mode.and_then(|mode| self.video_geometry(top, screen, mode));
        let [_, area_height] = video_area(top, screen);
        let top_px = screen.size_in_pixels[1] - area_height;
        let video_rect = Rect::from_min_max(
            rect.min + vec2(0.0, top_px as f32 / screen.pixels_per_point),
            rect.max,
        );
        let pinch = self.shell == Shell::Mobile;
        self.video_input
            .apply(ui, video_rect, geometry, &mut self.view, pinch);
        let mut bar = None;
        if top == 0.0 {
            let bar_layer = egui::LayerId::new(Order::Foreground, Id::unique("bar"));
            let bar_focused = ctx
                .memory(|memory| memory.focused())
                .and_then(|id| ctx.read_response(id))
                .is_some_and(|response| response.layer_id == bar_layer);
            let awake = bar_focused
                || self.hide_at().is_none_or(|at| {
                    let delay = at.saturating_duration_since(Instant::now());
                    if delay.is_zero() {
                        return false;
                    }
                    ctx.request_repaint_after(delay);
                    true
                });
            self.shown = ctx.animate_bool_with_time(Id::unique("bar"), awake, SLIDE_SECONDS);
            let panel = ctx.animate_bool_with_time(Id::unique("panel"), self.panel, SLIDE_SECONDS);
            if self.shown == 0.0 && self.role == Role::Receive {
                ctx.set_cursor_icon(CursorIcon::None);
            }
            let pointer = ctx.input(|input| input.pointer.hover_pos());
            bar = (self.shown > 0.0).then(|| {
                self.bar(&ctx, mode.is_some(), |this, ui| {
                    this.window_controls(ui, window)
                })
            });
            if let Some(rect) = bar {
                let resting = rect.translate(vec2(0.0, -(1.0 - self.shown) * BAR_TRAVEL));
                over_controls |= pointer.is_some_and(|pointer| resting.contains(pointer));
            }
            if panel > 0.0 {
                let rect = self.panel(&ctx, panel, audio, geometry, bar);
                over_controls |= pointer.is_some_and(|pointer| rect.contains(pointer));
                // A click or tap outside the panel and the bar closes the
                // panel, as one outside a menu closes the menu.
                let outside = ctx.input(|input| {
                    let release = input.events.iter().rev().find_map(|event| match event {
                        egui::Event::PointerButton {
                            pos,
                            button: PointerButton::Primary,
                            pressed: false,
                            ..
                        } => Some(*pos),
                        _ => None,
                    });
                    input.pointer.any_click()
                        && !self.video_input.multi_touch
                        && release.is_some_and(|pos| {
                            !rect.contains(pos) && !bar.is_some_and(|bar| bar.contains(pos))
                        })
                });
                if outside {
                    self.panel = false;
                    self.activity();
                }
            }
        } else {
            // The header has no panel, so one left open in immersive closes,
            // and it does not slide out when the controls float again.
            self.panel = false;
            ctx.animate_bool_with_time(Id::unique("panel"), false, 0.0);
            self.header(ui, window, audio, mode.is_some(), geometry);
        }
        if self.role == Role::Cast {
            self.cast_card(ui, top == 0.0);
        } else if mode.is_none() {
            self.idle_card(ui, top == 0.0);
        } else if self.settings.stats()
            && let Some(mode) = mode
            && let Some(toggled) =
                readout(&ctx, top, mode, stats, &audio.readings(), &self.settings)
        {
            match toggled {
                Breakdown::Latency => self.settings.set_breakdown(!self.settings.breakdown()),
                Breakdown::Audio => self
                    .settings
                    .set_audio_breakdown(!self.settings.audio_breakdown()),
            }
            self.save_settings();
        }
        if self.pin_shown() {
            self.pin_overlay(&ctx, bar);
        }
        if let Some(confirm) = self.confirm {
            self.confirm_dialog(&ctx, top, confirm);
        }
        if let Some(edge) = self.edge {
            ctx.set_cursor_icon(resize_cursor(edge));
        }
        self.over_controls = over_controls;
        self.menu_open = Popup::is_any_open(&ctx);
        self.finish_volume_pass();
    }

    fn header(
        &mut self,
        ui: &mut egui::Ui,
        window: &Window,
        audio: &Audio,
        video: bool,
        geometry: Option<Geometry>,
    ) {
        let frame = Frame::new()
            .fill(SURFACE)
            .inner_margin(Margin::symmetric(8, 0));
        egui::Panel::top("header")
            .exact_size(HEADER_HEIGHT)
            .resizable(false)
            .frame(frame)
            .show(ui, |ui| {
                // The header is the window's title bar. A window with a frame
                // of its own moves, maximizes, and closes from it here. The
                // native shell's window buttons float over its left end, and
                // a press on empty header space moves the window or completes
                // a double-click there before egui sees it.
                // A fullscreen window has no title bar to act on.
                let windowed = window.fullscreen().is_none();
                let custom = self.shell == Shell::Custom && windowed;
                // Sensing clicks as well makes egui wait for pointer movement
                // before the drag starts, so a press on a header button stays
                // a click.
                let sense = Sense::click_and_drag();
                let drag = custom.then(|| ui.interact(ui.max_rect(), Id::unique("header"), sense));
                // Reserve space for the window buttons so the volume slider
                // can shrink to the width left by the menus.
                let controls = ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if custom {
                        if close_button(ui).clicked() {
                            self.quit = true;
                        }
                        let maximized = window.is_maximized();
                        let maximize = if maximized { icon::COPY } else { icon::SQUARE };
                        let label = if maximized { "Restore" } else { "Maximize" };
                        if icon_button(ui, maximize, label).clicked() {
                            window.set_maximized(!maximized);
                        }
                        if icon_button(ui, icon::MINUS, "Minimize").clicked() {
                            window.set_minimized(true);
                        }
                        ui.add_space(8.0);
                    }
                    // The rest of the header belongs to the app, which a
                    // confirmation holds until the viewer answers it.
                    if self.confirm.is_some() {
                        hold(ui);
                    }
                    if self.role == Role::Receive {
                        let (glyph, label) = fullscreen_icon(window);
                        if icon_button(ui, glyph, label).clicked() {
                            toggle_fullscreen(window);
                        }
                        if self.shell == Shell::Custom
                            && icon_button(ui, icon::MONITOR_PLAY, "Immersive Layout").clicked()
                        {
                            self.settings.set_layout(Layout::Immersive);
                            self.save_settings();
                        }
                        ui.add_space(8.0);
                        self.copy_button(ui, video);
                    }
                    let buttons = ui.min_rect();

                    // Justifying the menu row to the header height keeps its buttons centered.
                    let layout =
                        egui::Layout::left_to_right(Align::Center).with_cross_justify(true);
                    let menus = ui
                        .with_layout(layout, |ui| {
                            // The menus start clear of the system's window buttons.
                            #[cfg(target_os = "macos")]
                            {
                                let end =
                                    platform::place_window_buttons(window, HEADER_HEIGHT, true);
                                self.window_buttons_end = end;
                                if windowed {
                                    ui.add_space(end + 8.0 - ui.cursor().left());
                                }
                            }
                            self.header_menus(ui, audio, geometry)
                        })
                        .inner;
                    [menus, buttons]
                });
                let header = ui.max_rect() + frame.inner_margin;
                // A hairline parts the header from the video and the menus
                // that open over it.
                ui.painter().hline(
                    header.x_range(),
                    header.bottom() - HAIRLINE.width / 2.0,
                    HAIRLINE,
                );
                if windowed {
                    self.title_bar = Some((header, controls.inner));
                }
                // Only a press on empty header space moves the window, not
                // one that starts on a control and drags off it.
                let origin = ui.input(|input| input.pointer.press_origin());
                if let Some(drag) = &drag
                    && drag.drag_started_by(PointerButton::Primary)
                    && origin.is_some_and(|pos| self.on_title_bar(pos))
                    && window.drag_window().is_ok()
                {
                    ui.ctx().stop_dragging();
                }
                // A secondary click opens the window menu, as on a title bar
                // the system draws.
                if let Some(drag) = &drag
                    && drag.secondary_clicked()
                    && let Some(pos) = drag.interact_pointer_pos()
                {
                    let scale = ui.ctx().pixels_per_point();
                    window.show_window_menu(PhysicalPosition::new(pos.x * scale, pos.y * scale));
                }
                // egui pairs two clicks only when they release within the
                // click distance of each other, so a second release that far
                // from every control keeps both releases off the controls,
                // including disabled ones that egui does not hit-test.
                let margin = ui
                    .ctx()
                    .options(|options| options.input_options.max_click_dist);
                if let Some(drag) = drag
                    && drag.double_clicked()
                    && drag.interact_pointer_pos().is_some_and(|pos| {
                        controls
                            .inner
                            .iter()
                            .all(|rect| !rect.expand(margin).contains(pos))
                    })
                {
                    window.set_maximized(!window.is_maximized());
                }
            });
    }

    fn header_menus(
        &mut self,
        ui: &mut egui::Ui,
        audio: &Audio,
        geometry: Option<Geometry>,
    ) -> Rect {
        // The theme already styles menus, so egui's menu style is not applied.
        let config = MenuConfig::new().style(|_: &mut egui::Style| {});
        egui::MenuBar::new()
            .style(|_: &mut egui::Style| {})
            .config(config)
            .ui(ui, |ui| {
                self.role_selector(ui);
                ui.add_space(8.0);
                if self.role == Role::Receive {
                    self.receive_menus(ui, audio, geometry);
                } else {
                    icon_menu(ui, icon::GEAR_SIX, "Options", |ui| {
                        ui.set_width(OPTIONS_WIDTH);
                        rows(ui, |ui| self.options(ui));
                    });
                }
                // The cursor marks the end of the controls within the full-width menu bar.
                ui.min_rect()
                    .with_max_x(ui.cursor().left() - ui.spacing().item_spacing.x)
            })
            .inner
    }

    fn receive_menus(&mut self, ui: &mut egui::Ui, audio: &Audio, geometry: Option<Geometry>) {
        icon_menu(ui, icon::ARROW_SQUARE_IN, "Receiver", |ui| {
            let margin = PANEL_PADDING - f32::from(ui.spacing().menu_margin.left);
            Frame::new().inner_margin(margin).show(ui, |ui| {
                ui.set_width(PANEL_WIDTH - 2.0 * (PANEL_PADDING + HAIRLINE.width));
                self.receiver(ui);
            });
        });
        icon_menu(ui, icon::RESIZE, "Scale", |ui| {
            ui.set_min_width(MENU_WIDTH);
            self.scales(ui, geometry, None);
            self.reset_zoom(ui, geometry);
        });
        ui.add_enabled_ui(matches!(self.session(), Session::Active(_)), |ui| {
            icon_menu(ui, icon::DEVICE_ROTATE, "Orientation", |ui| {
                self.orientations(ui, None);
            });
        });
        icon_menu(ui, icon::GEAR_SIX, "Options", |ui| {
            self.playback(ui, audio, OPTIONS_WIDTH);
            ui.add_space(4.0);
            ui.set_width(OPTIONS_WIDTH);
            rows(ui, |ui| self.options(ui));
        });
        let readings = audio.readings();
        if readings.available || readings.unavailable {
            ui.add_space(8.0);
            self.audio_controls(ui, audio, VOLUME_WIDTH, readings.unavailable);
        }
    }

    /// Shows the button bar centred at the bottom of the window, with the
    /// controls of a desktop window from `window_controls` at its end.
    fn bar(
        &mut self,
        ctx: &egui::Context,
        video: bool,
        window_controls: impl FnOnce(&mut Self, &mut egui::Ui),
    ) -> egui::Rect {
        let y = -BAR_MARGIN + (1.0 - self.shown) * BAR_TRAVEL;
        egui::Area::new(Id::unique("bar"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, y))
            .constrain(false)
            .show(ctx, |ui| {
                raised_frame().inner_margin(6).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.shell == Shell::Mobile {
                            // The panel and copy buttons flank the tabs. Cast
                            // keeps the copy button's space empty, so the tabs
                            // keep their place.
                            ui.spacing_mut().item_spacing.x = 8.0;
                            self.panel_button(ui);
                            self.role_selector(ui);
                            if self.role == Role::Receive {
                                self.copy_button(ui, video);
                            } else {
                                ui.add_visible(false, glyph_button(icon::IMAGES, false));
                            }
                        } else {
                            self.role_selector(ui);
                            if self.role == Role::Receive {
                                ui.add_space(4.0);
                                self.panel_button(ui);
                                self.copy_button(ui, video);
                            }
                            // A rule sets the window's actions apart from the
                            // app's.
                            ui.separator();
                            window_controls(self, ui);
                        }
                    });
                });
            })
            .response
            .rect
    }

    fn panel_button(&mut self, ui: &mut egui::Ui) {
        let button = ui
            .add(glyph_button(icon::SLIDERS_HORIZONTAL, self.panel))
            .on_hover_text("Panel");
        button.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), self.panel, "Panel")
        });
        if button.clicked() {
            self.panel = !self.panel;
            // Closing the panel restarts the timeout.
            self.activity();
        }
    }

    /// Shows the bar's layout, fullscreen, and close buttons. The native
    /// bar shows only while fullscreen, so its one button leaves fullscreen,
    /// which also brings back the header.
    fn window_controls(&mut self, ui: &mut egui::Ui, window: &Window) {
        if self.shell == Shell::Custom {
            if icon_button(ui, icon::APP_WINDOW, "Framed Layout").clicked() {
                self.settings.set_layout(Layout::Framed);
                self.save_settings();
                platform::set_fullscreen(window, false);
            }
            let (glyph, label) = fullscreen_icon(window);
            if icon_button(ui, glyph, label).clicked() {
                toggle_fullscreen(window);
            }
        } else if icon_button(ui, icon::CORNERS_IN, "Exit Fullscreen").clicked() {
            platform::set_fullscreen(window, false);
        }
        if close_button(ui).clicked() {
            self.quit = true;
        }
    }

    fn panel(
        &mut self,
        ctx: &egui::Context,
        shown: f32,
        audio: &Audio,
        geometry: Option<Geometry>,
        bar: Option<Rect>,
    ) -> egui::Rect {
        let screen = ctx.content_rect();
        let width = PANEL_WIDTH.min(screen.width() - 2.0 * PANEL_MARGIN);
        let x = screen.right() - (width + PANEL_MARGIN) * shown;
        // The panel stops above the bar wherever the two would overlap.
        let bottom = bar
            .filter(|bar| bar.right() > x && bar.left() < screen.right())
            .map_or(screen.bottom(), |bar| bar.top().min(screen.bottom()));
        egui::Area::new(Id::unique("panel"))
            .order(Order::Foreground)
            .fixed_pos(pos2(x, screen.top() + PANEL_MARGIN))
            .constrain(false)
            .show(ctx, |ui| {
                raised_frame().inner_margin(PANEL_PADDING).show(ui, |ui| {
                    ui.set_width(width - 2.0 * PANEL_PADDING);
                    ui.set_max_height((bottom - screen.top() - 2.0 * PANEL_MARGIN - 24.0).max(0.0));
                    // The panel shrinks as far as needed to stay clear of the bar.
                    egui::ScrollArea::vertical()
                        .min_scrolled_height(0.0)
                        .show(ui, |ui| {
                            if self.role == Role::Receive {
                                heading(ui, "Receiver");
                                self.receiver(ui);
                                heading(ui, "Scale");
                                let width = ui.available_width();
                                self.scales(ui, geometry, Some(width));
                                self.reset_zoom(ui, geometry);
                                heading(ui, "Orientation");
                                self.orientations(ui, Some(width));
                                let readings = audio.readings();
                                if readings.available || readings.unavailable {
                                    heading(ui, "Audio");
                                    ui.horizontal(|ui| {
                                        self.audio_controls(
                                            ui,
                                            audio,
                                            f32::INFINITY,
                                            readings.unavailable,
                                        );
                                    });
                                }
                                self.playback(ui, audio, width);
                            }
                            heading(ui, "Options");
                            list(ui, |ui| self.options(ui));
                        });
                });
            })
            .response
            .rect
    }

    /// Shows Cast and Receive as two text tabs, one always selected.
    fn role_selector(&mut self, ui: &mut egui::Ui) {
        let mut picked = None;
        Frame::new()
            .fill(INSET)
            .corner_radius(10)
            .inner_margin(TRAY_MARGIN)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                // Tabs as tall as the icon buttons beside them, less the margin.
                ui.spacing_mut().button_padding = vec2(10.0, 4.0);
                if !self.can_select_role() {
                    ui.disable();
                }
                for (role, label) in [(Role::Cast, "Cast"), (Role::Receive, "Receive")] {
                    if segment(ui, self.role == role, label, vec2(0.0, 26.0)) {
                        picked = Some(role);
                    }
                }
            });
        if let Some(role) = picked {
            self.select_role(role);
        }
    }

    /// Shows the cast setup, or the cast in progress, in a `card`.
    fn cast_card(&mut self, ui: &mut egui::Ui, immersive: bool) {
        let readout =
            (self.settings.stats() && self.send.casting() && !self.send.stopping()).then(|| {
                self.send.stats().map_or_else(
                    || vec![("Media Sent", "-".to_owned())],
                    |stats| stats.rows("Media Sent"),
                )
            });
        let (send, shell) = (&mut self.send, self.shell);
        let yielding = self.yielding.is_some();
        let held = self.confirm.is_some();
        card(ui, Id::unique("cast"), immersive, readout, held, |ui| {
            if yielding {
                status_title(ui, Mark::Busy, "Stopping the receiver");
            } else {
                if !self.observed {
                    ui.disable();
                }
                send.controls(ui, shell);
            }
        });
    }

    /// Asks before a role switch ends a share, with the way back first and
    /// the action that ends the share last and in red. Nothing has focus
    /// when the dialog opens, so the first Tab lands on the way back. The
    /// header, whose height is `top`, stays clear of the backdrop so the
    /// window can still move, resize, and close.
    fn confirm_dialog(&mut self, ctx: &egui::Context, top: f32, confirm: Confirm) {
        let (title_text, message, keep, proceed) = match confirm {
            Confirm::EndSession(_) => (
                "Disconnect the Sender?",
                "Switching to Cast ends the screen shared to this device.".to_owned(),
                "Keep Receiving",
                "Disconnect and Cast",
            ),
            Confirm::StopCast => (
                "Stop Casting?",
                match self.send.cast_receiver() {
                    Some(receiver) => {
                        format!("Switching to Receive ends the cast to {receiver}.")
                    }
                    None => "Switching to Receive ends the cast from this device.".to_owned(),
                },
                "Keep Casting",
                "Stop and Receive",
            ),
        };
        let screen = ctx.content_rect();
        let bounds = screen.with_min_y(screen.top() + top);
        // The dialog's border lies outside its padding.
        let inset = 2.0 * (DIALOG_PADDING + HAIRLINE.width);
        let width = DIALOG_WIDTH.min(bounds.width() - 2.0 * PANEL_MARGIN) - inset;
        // The dialog covers the bar and the panel, which are foreground areas.
        let area = egui::Area::new(Id::unique("confirm"))
            .order(Order::Tooltip)
            .sense(Sense::hover())
            .anchor(Align2::CENTER_CENTER, vec2(0.0, top / 2.0));
        // Tab moves only between the dialog's buttons.
        ctx.memory_mut(|memory| memory.set_modal_layer(area.layer()));
        let dialog = area.show(ctx, |ui| {
            // The backdrop and the dialog take the pointer but not focus.
            let sense = Sense::CLICK | Sense::DRAG;
            let mut backdrop = ui.new_child(egui::UiBuilder::new().max_rect(bounds).sense(sense));
            backdrop.set_min_size(bounds.size());
            ui.painter()
                .rect_filled(bounds, 0.0, Color32::from_black_alpha(140));
            ctx.accesskit_node_builder(ui.unique_id(), |node| {
                node.set_role(egui::Role::AlertDialog);
                node.set_modal();
                node.set_label(title_text);
                node.set_description(message.as_str());
            });
            let pressed = ui
                .scope_builder(egui::UiBuilder::new().sense(sense), |ui| {
                    dialog_frame().show(ui, |ui| {
                        ui.set_width(width.max(0.0));
                        // An area's content starts each pass at the area's
                        // last size, so the height is set rather than
                        // inherited.
                        ui.set_max_height((bounds.height() - inset).max(0.0));
                        let choices = [(keep, Emphasis::Secondary), (proceed, Emphasis::Danger)];
                        let above = 16.0;
                        // Only the text scrolls, so the buttons stay in view.
                        let reserved = inset
                            + 2.0 * PANEL_MARGIN
                            + above
                            + 2.0 * ui.spacing().item_spacing.y
                            + actions_height(ui, &choices);
                        egui::ScrollArea::vertical()
                            .max_height((bounds.height() - reserved).max(0.0))
                            .min_scrolled_height(0.0)
                            .show(ui, |ui| {
                                title(ui, title_text);
                                ui.add_space(4.0);
                                let message = RichText::new(&message).color(MUTED);
                                ui.add(egui::Label::new(message).wrap());
                            });
                        ui.add_space(above);
                        actions(ui, choices).map(|pressed| pressed == 1)
                    })
                })
                .inner
                .inner;
            pressed.or_else(|| backdrop.response().clicked().then_some(false))
        });
        let rect = dialog.response.rect;
        // egui anchors the dialog using its size from the previous pass.
        if rect.width() <= bounds.width()
            && rect.height() <= bounds.height()
            && rect.center().distance(bounds.center()) > 1.0
        {
            ctx.request_discard("Recenter the resized confirmation");
        }
        let choice = dialog.inner;
        match (choice, confirm) {
            (Some(true), Confirm::EndSession(session)) => self.cast(session),
            (Some(true), Confirm::StopCast) => self.stop_and_receive(),
            (Some(false), _) => self.confirm = None,
            (None, _) => {}
        }
        if choice.is_some() {
            self.activity();
        }
    }

    /// Shows the copy button, disabled without `video` and showing a check
    /// for a moment after a copy.
    fn copy_button(&mut self, ui: &mut egui::Ui, video: bool) {
        let left = self
            .copied_at
            .and_then(|at| COPIED_FOR.checked_sub(at.elapsed()));
        if let Some(left) = left {
            ui.ctx().request_repaint_after(left);
        }
        let glyph = if left.is_some() {
            icon::CHECK
        } else {
            icon::IMAGES
        };
        let button = ui
            .add_enabled_ui(video && self.frame_clipboard, |ui| {
                icon_button(ui, glyph, "Copy Frame")
            })
            .inner;
        if button.clicked() {
            self.copy = Some(if button.clicked_by(PointerButton::Primary) {
                CopyInput::Pointer
            } else {
                CopyInput::Keyboard
            });
        }
    }

    /// Shows in a `card` what the receiver shows without video: its name,
    /// address, and PIN while it waits, with why the last session ended
    /// below them, or why no video shows.
    fn idle_card(&self, ui: &mut egui::Ui, immersive: bool) {
        let held = self.confirm.is_some();
        card(ui, Id::unique("idle"), immersive, None, held, |ui| {
            match (self.session(), self.video_limit) {
                (Session::Active(_), Some(limit)) => {
                    status_title(ui, Mark::Warning, "Reduce sharing resolution");
                    let detail = muted(ui, &format!("Maximum {limit} px per side"));
                    announce(ui, &detail, egui::accesskit::Live::Polite);
                }
                (Session::Active(_), None) => status_title(ui, Mark::Busy, "Waiting for video"),
                (Session::Waiting, _) => match (&self.status.error, &self.status.endpoint) {
                    (Some(error), None) => status_title(ui, Mark::Warning, error),
                    (None, None) => status_title(ui, Mark::Busy, "Waiting for a sender"),
                    (error, Some(endpoint)) => {
                        ui.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            title(ui, self.access.device_name());
                            let address = RichText::new(receiver_address(&endpoint.url));
                            ui.add(egui::Label::new(address.color(WEAK)).wrap());
                            if let Some(pin) = self.access.active_pin() {
                                ui.add_space(16.0);
                                ui.label(RichText::new("Connection PIN").size(12.0).color(WEAK));
                                // As large as fits the card.
                                let pin = spaced(pin);
                                let font = FontId::proportional(72.0);
                                let natural = ui.painter().layout_no_wrap(pin.clone(), font, TEXT);
                                let scale = (ui.available_width() / natural.size().x).min(1.0);
                                let size = (72.0 * scale).floor();
                                ui.label(RichText::new(pin).size(size).color(TEXT));
                            }
                        });
                        if let Some(error) = error {
                            ui.add_space(12.0);
                            error_note(ui, error);
                        }
                    }
                },
            }
        });
    }

    /// Whether the PIN shows over incoming video. It stays after the menu
    /// that turned it on closes, until the session ends.
    fn pin_shown(&self) -> bool {
        self.role == Role::Receive
            && self.show_pin
            && matches!(self.session(), Session::Active(_))
            && self.access.active_pin().is_some()
    }

    /// Shows the receiver's name, address, and PIN over the video, above the
    /// bar when it floats.
    fn pin_overlay(&self, ctx: &egui::Context, bar: Option<Rect>) {
        let Some(pin) = self.access.active_pin() else {
            return;
        };
        let screen = ctx.content_rect();
        let bottom = bar.map_or(screen.bottom(), |bar| bar.top().min(screen.bottom()));
        egui::Area::new(Id::unique("pin"))
            .order(Order::Middle)
            .interactable(false)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(screen.left() + PANEL_MARGIN, bottom - PANEL_MARGIN))
            .show(ctx, |ui| {
                overlay_frame()
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_max_width(screen.width() - 2.0 * PANEL_MARGIN - 24.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        let weak = |text: &str| {
                            egui::Label::new(RichText::new(text).small().color(WEAK)).wrap()
                        };
                        ui.add(weak(self.access.device_name()));
                        if let Some(endpoint) = &self.status.endpoint {
                            ui.add(weak(receiver_address(&endpoint.url)));
                        }
                        ui.add(weak("Connection PIN"));
                        ui.label(RichText::new(spaced(pin)).size(26.0).color(TEXT));
                    });
            });
    }

    /// Shows the receiver's name and address, then its session with
    /// Disconnect or why none runs, the PIN, and what a browser needs to
    /// connect.
    fn receiver(&mut self, ui: &mut egui::Ui) {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let name = RichText::new(self.access.device_name()).heading();
            ui.add(egui::Label::new(name).wrap());
            if let Some(endpoint) = &self.status.endpoint {
                let address = RichText::new(receiver_address(&endpoint.url)).color(MUTED);
                ui.add(egui::Label::new(address).wrap());
            }
        });
        match self.session() {
            Session::Waiting => match &self.status.error {
                Some(error) => error_note(ui, error),
                None => {
                    let shown = muted(ui, "Waiting for a sender");
                    announce(ui, &shown, egui::accesskit::Live::Polite);
                }
            },
            Session::Active(id) => {
                ui.add_space(4.0);
                let disconnect = inset_frame()
                    .inner_margin(Margin {
                        left: 10,
                        right: 5,
                        top: 5,
                        bottom: 5,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
                        ui.horizontal(|ui| {
                            paint_mark(ui, Mark::Live, 16.0);
                            ui.label(RichText::new("Session active").color(MUTED));
                            let layout = egui::Layout::right_to_left(Align::Center);
                            ui.with_layout(layout, |ui| {
                                row_action(ui, "Disconnect", Emphasis::Danger).clicked()
                            })
                            .inner
                        })
                        .inner
                    })
                    .inner;
                if disconnect {
                    (self.send_command)(Command::Disconnect(id));
                    close_menu(ui);
                }
            }
        }
        self.pin_controls(ui);
        let Some(endpoint) = &self.status.endpoint else {
            return;
        };
        let can_export = self.can_open_picker();
        heading(ui, "Browser Setup");
        list(ui, |ui| {
            disclosure(ui, "Issuer Certificate", |ui| {
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    section(ui, "Issuer Fingerprint (SHA-256)");
                    selectable(ui, &endpoint.issuer_fingerprint);
                });
                let export = ui.add_enabled_ui(can_export, |ui| {
                    row_action(ui, "Export Issuer", Emphasis::Secondary)
                });
                if export.inner.clicked() {
                    self.issuer_export = match crate::identity::export_issuer(&endpoint.issuer_cert)
                    {
                        Ok(Some(path)) => Some(format!("Saved to\n{}", path.display())),
                        Ok(None) => None,
                        Err(error) => Some(format!("Cannot export issuer: {error}")),
                    };
                }
                if let Some(message) = &self.issuer_export {
                    let message = RichText::new(message).color(MUTED);
                    let shown = ui.add(egui::Label::new(message).wrap());
                    announce(ui, &shown, egui::accesskit::Live::Polite);
                }
            });
            disclosure(ui, "Browser Link", |ui| selectable(ui, &endpoint.url));
        });
    }

    /// Shows the PIN editor with New PIN, and the switches for the PIN.
    /// Without Require PIN the editor is dimmed and empty.
    fn pin_controls(&mut self, ui: &mut egui::Ui) {
        let required = self.settings.require_pin();
        let mut changed = false;
        let label = heading(ui, "Connection PIN");
        ui.add_enabled_ui(required, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = ACTION_GAP;
                let width = ui.available_width() - action_width(ui, "New PIN") - ACTION_GAP;
                let field = pin_field(
                    ui,
                    &mut self.pin_draft,
                    PinField::Receive,
                    width,
                    self.pin_error.as_deref(),
                    |edit| edit,
                )
                .labelled_by(label.id);
                if field.changed() {
                    self.pin_error = match Pin::parse(&self.pin_draft) {
                        Some(pin) => {
                            if self.access.active_pin() != Some(pin) {
                                self.access.set_pin(&mut self.settings, pin);
                                changed = true;
                            }
                            None
                        }
                        None => Some("Enter six digits.".into()),
                    };
                } else if !field.has_focus() {
                    self.pin_draft = active_pin(&self.access);
                    self.pin_error = None;
                }
                if action(ui, "New PIN", Emphasis::Secondary).clicked() {
                    self.pin_error = match self.access.new_pin(&mut self.settings) {
                        Ok(()) => {
                            self.pin_draft = active_pin(&self.access);
                            changed = true;
                            None
                        }
                        Err(_) => Some("Cannot make a new PIN.".into()),
                    };
                }
            });
        });
        if let Some(error) = &self.pin_error {
            failure(ui, error);
        }
        ui.add_space(4.0);
        list(ui, |ui| {
            if switch(ui, required, "Require PIN") {
                self.access.set_required(&mut self.settings, !required);
                self.pin_draft = active_pin(&self.access);
                self.pin_error = None;
                changed = true;
            }
            let keep = self.settings.saved_pin().is_some();
            if switch(ui, keep, "Keep This PIN") {
                self.access.set_keep(&mut self.settings, !keep);
                changed = true;
            }
            if matches!(self.session(), Session::Active(_))
                && self.access.active_pin().is_some()
                && switch(ui, self.show_pin, "Show PIN on Screen")
            {
                self.show_pin = !self.show_pin;
            }
        });
        if changed {
            self.save_settings();
        }
    }

    /// Shows the playback choices under their heading in a tray `width` wide.
    fn playback(&mut self, ui: &mut egui::Ui, audio: &Audio, width: f32) {
        const MODES: [PlaybackMode; 3] = [
            PlaybackMode::Fast,
            PlaybackMode::Balanced,
            PlaybackMode::Smooth,
        ];
        heading(ui, "Playback");
        let current = self.settings.playback();
        let selected = MODES.iter().position(|&mode| mode == current);
        let picked = segments(ui, &["Fast", "Balanced", "Smooth"], selected, width);
        if let Some(mode) = picked.map(|index| MODES[index]) {
            self.settings.set_playback(mode);
            if mode != current {
                audio.set_mode(mode);
            }
            self.save_settings();
        }
    }

    fn options(&mut self, ui: &mut egui::Ui) {
        if switch(ui, self.settings.stats(), "Show Stats") {
            self.settings.set_stats(!self.settings.stats());
            self.save_settings();
        }
        if switch(ui, self.settings.inhibit(), "Keep Screen Awake") {
            self.settings.set_inhibit(!self.settings.inhibit());
            self.save_settings();
            self.update_inhibition();
        }
    }

    fn audio_controls(&mut self, ui: &mut egui::Ui, audio: &Audio, width: f32, unavailable: bool) {
        let mut volume = self.settings.volume();
        let glyph = if unavailable {
            icon::SPEAKER_X
        } else if self.settings.muted() {
            icon::SPEAKER_SLASH
        } else if volume == 0.0 {
            icon::SPEAKER_NONE
        } else if volume < 0.5 {
            icon::SPEAKER_LOW
        } else {
            icon::SPEAKER_HIGH
        };
        ui.add_enabled_ui(!unavailable, |ui| {
            let label = if self.settings.muted() {
                "Unmute"
            } else {
                "Mute"
            };
            let clicked = icon_button(ui, glyph, label).clicked();
            if clicked {
                self.settings.set_muted(!self.settings.muted());
            }
            ui.visuals_mut().selection.bg_fill = ACCENT;
            ui.spacing_mut().slider_width = width.min(ui.available_width());
            let slider = ui.add(
                Slider::new(&mut volume, 0.0..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            );
            slider.widget_info(|| {
                let volume = f64::from(volume);
                egui::WidgetInfo::slider(ui.is_enabled(), volume, "Volume")
            });
            self.dragging_volume = !unavailable && slider.dragged();
            if slider.changed() {
                self.volume_dirty = true;
                self.settings.set_volume(volume);
                if self.settings.muted() {
                    self.settings.set_muted(false);
                }
            }
            if clicked || slider.changed() {
                audio.set_gain(self.settings.volume(), self.settings.muted());
            }
            if clicked {
                self.save_settings();
            }
        });
    }

    fn scales(&mut self, ui: &mut egui::Ui, geometry: Option<Geometry>, tray: Option<f32>) {
        let zoom = geometry.and_then(|geometry| geometry.zoom_label(self.view));
        let current = self.settings.scale();
        let labels = Scale::ALL.map(|scale| match &zoom {
            Some(zoom) if scale == current => zoom.as_str(),
            _ => scale.name(),
        });
        let selected = Scale::ALL.iter().position(|&scale| scale == current);
        let picked = match tray {
            Some(width) => segments(ui, &labels, selected, width),
            None => {
                let mut picked = None;
                for (index, label) in labels.into_iter().enumerate() {
                    if choice(ui, selected == Some(index), label) {
                        close_menu(ui);
                        picked = Some(index);
                    }
                }
                picked
            }
        };
        if let Some(scale) = picked.map(|index| Scale::ALL[index]) {
            self.settings.set_scale(scale);
            if scale != current {
                self.view = View::default();
            }
            self.save_settings();
        }
    }

    fn reset_zoom(&mut self, ui: &mut egui::Ui, geometry: Option<Geometry>) {
        if geometry
            .and_then(|geometry| geometry.zoom_label(self.view))
            .is_some()
            && ui.button("Reset Zoom").clicked()
        {
            close_menu(ui);
            self.view = View::default();
        }
    }

    fn orientations(&mut self, ui: &mut egui::Ui, tray: Option<f32>) {
        let current = self.orientation();
        let mut orientation = current;
        let mut horizontal = current.flip_horizontal();
        let mut vertical = current.flip_vertical();
        ui.add_enabled_ui(matches!(self.session(), Session::Active(_)), |ui| {
            let rotations = Rotation::ALL.map(Rotation::label);
            let selected = Rotation::ALL
                .iter()
                .position(|&rotation| rotation == orientation.rotation());
            let flips = [
                ("Flip Horizontal", &mut horizontal),
                ("Flip Vertical", &mut vertical),
            ];
            let gap = ui.spacing().item_spacing.x;
            let flip_width = flips
                .iter()
                .map(|(label, _)| button_width(ui, label))
                .fold(0.0, f32::max);
            let width = tray.unwrap_or_else(|| MENU_WIDTH.max(2.0 * flip_width + gap));
            if let Some(index) = segments(ui, &rotations, selected, width) {
                close_menu(ui);
                orientation.set_rotation(Rotation::ALL[index]);
            }
            ui.horizontal_wrapped(|ui| {
                ui.visuals_mut().widgets.inactive.weak_bg_fill = INSET;
                let size = vec2(((width - gap) / 2.0).max(flip_width), ROW_HEIGHT);
                for (label, flipped) in flips {
                    let flip = ui.add(Button::new(label).selected(*flipped).min_size(size));
                    focus_ring(ui, &flip, 0.0);
                    if flip.clicked() {
                        close_menu(ui);
                        *flipped = !*flipped;
                    }
                }
            });
        });
        if horizontal != current.flip_horizontal() {
            orientation.set_flip_horizontal(horizontal);
        }
        if vertical != current.flip_vertical() {
            orientation.set_flip_vertical(vertical);
        }
        if orientation != current {
            if orientation.rotation() != current.rotation()
                || horizontal != current.flip_horizontal()
                || vertical != current.flip_vertical()
            {
                self.view = View::default();
            }
            self.settings.set_orientation(orientation);
            self.save_settings();
        }
    }
}

pub fn video_area(top: f32, screen: &ScreenDescriptor) -> [u32; 2] {
    let [width, height] = screen.size_in_pixels;
    let top = (top * screen.pixels_per_point).round() as u32;
    [width, height.saturating_sub(top)]
}

#[derive(Default)]
struct VideoInput {
    pointer: Option<egui::Pos2>,
    dragging: bool,
    /// The fingers down, each with whether it landed on uncovered video.
    touches: Vec<(egui::TouchId, bool, egui::Pos2)>,
    /// The two-finger gesture in progress: whether it zooms the video, the
    /// view when it began, and the factor pinched since.
    gesture: Option<(bool, View, f64)>,
    /// Whether a second finger joined since the first one landed. egui
    /// reads the first finger's lift as a tap even when it ends a pinch.
    multi_touch: bool,
}

impl VideoInput {
    /// Pans and zooms the video from this pass's input. With `pinch`, two
    /// fingers never pan, and a pinch whose fingers land on the video zooms
    /// it.
    fn apply(
        &mut self,
        ui: &egui::Ui,
        rect: Rect,
        geometry: Option<Geometry>,
        view: &mut View,
        pinch: bool,
    ) {
        use egui::{MouseWheelUnit, TouchPhase};

        let events = ui.input(|input| input.raw.events.clone());
        if events.is_empty() {
            return;
        }
        let ctx = ui.ctx();
        let video_layer = ui.layer_id();
        let uncovered =
            |pos| rect.contains(pos) && ctx.layer_id_at(pos).is_none_or(|top| top == video_layer);
        let pixels = ctx.pixels_per_point();
        let physical = |delta: egui::Vec2| [delta.x * pixels, delta.y * pixels];
        let points_per_step =
            f64::from(ctx.options(|options| options.input_options.line_scroll_speed));
        // Video zoom shares the ScrollArea's frame-level hover check.
        let wheel_pos = ctx
            .pointer_latest_pos()
            .filter(|_| ui.rect_contains_pointer(rect));

        for event in events {
            match event {
                Event::Touch { id, phase, pos, .. } if pinch => {
                    if phase == TouchPhase::Move {
                        let single = self.touches.len() == 1;
                        if let Some((_, video, last)) = self.touches.iter_mut().find(|t| t.0 == id)
                        {
                            if single
                                && *video
                                && let Some(geometry) = geometry.filter(|g| g.can_pan())
                            {
                                geometry.pan(view, physical(pos - *last));
                            }
                            *last = pos;
                        }
                        continue;
                    }
                    self.touches.retain(|t| t.0 != id);
                    if phase == TouchPhase::Start {
                        if self.touches.is_empty() {
                            self.multi_touch = false;
                        }
                        self.touches.push((id, uncovered(pos), pos));
                        self.multi_touch |= self.touches.len() >= 2;
                    }
                    self.dragging = false;
                    self.gesture = (self.touches.len() >= 2)
                        .then(|| (self.touches.iter().all(|t| t.1), *view, 1.0));
                }
                Event::PointerMoved(pos) | Event::PointerButton { pos, .. } => {
                    // The first finger of a pinch also moves the pointer,
                    // which would pan the video away from the pinch center.
                    if let Some(previous) = self.pointer.replace(pos)
                        && self.dragging
                        && self.touches.is_empty()
                        && let Some(geometry) = geometry
                    {
                        geometry.pan(view, physical(pos - previous));
                    }
                    if let Event::PointerButton {
                        button: PointerButton::Primary,
                        pressed,
                        ..
                    } = event
                    {
                        self.dragging = pressed
                            && self.touches.is_empty()
                            && geometry.is_some_and(Geometry::can_pan)
                            && uncovered(pos);
                    }
                }
                Event::PointerGone => {
                    self.pointer = None;
                    self.dragging = false;
                }
                Event::MouseWheel { unit, delta, .. } => {
                    let (Some(geometry), Some(pos)) = (geometry, wheel_pos) else {
                        continue;
                    };
                    let delta = f64::from(if delta.y.abs() >= delta.x.abs() {
                        delta.y
                    } else {
                        delta.x
                    });
                    let anchor = physical(pos - rect.min);
                    match unit {
                        MouseWheelUnit::Line => geometry.zoom(view, delta, anchor),
                        MouseWheelUnit::Point => {
                            geometry.scroll(view, delta, points_per_step, anchor)
                        }
                        MouseWheelUnit::Page => geometry.scroll(
                            view,
                            delta * f64::from(rect.height()),
                            points_per_step,
                            anchor,
                        ),
                    }
                }
                _ => {}
            }
        }
        let touch = ctx.input(egui::InputState::multi_touch);
        if let (Some(touch), Some((true, start, total)), Some(geometry)) =
            (touch, &mut self.gesture, geometry)
        {
            let factor = f64::from(touch.zoom_delta);
            *total *= factor;
            let anchor = physical(touch.center_pos - rect.min);
            geometry.pinch(view, factor, *start, *total, anchor);
        }
    }
}

pub fn toggle_fullscreen(window: &Window) {
    platform::set_fullscreen(window, window.fullscreen().is_none());
}

fn resize_cursor(edge: ResizeDirection) -> CursorIcon {
    match edge {
        ResizeDirection::North => CursorIcon::ResizeNorth,
        ResizeDirection::South => CursorIcon::ResizeSouth,
        ResizeDirection::West => CursorIcon::ResizeWest,
        ResizeDirection::East => CursorIcon::ResizeEast,
        ResizeDirection::NorthWest => CursorIcon::ResizeNorthWest,
        ResizeDirection::NorthEast => CursorIcon::ResizeNorthEast,
        ResizeDirection::SouthWest => CursorIcon::ResizeSouthWest,
        ResizeDirection::SouthEast => CursorIcon::ResizeSouthEast,
    }
}

/// The glyph and name of the button that enters or leaves fullscreen.
fn fullscreen_icon(window: &Window) -> (&'static str, &'static str) {
    if window.fullscreen().is_some() {
        (icon::CORNERS_IN, "Exit Fullscreen")
    } else {
        (icon::CORNERS_OUT, "Fullscreen")
    }
}

/// Disables the rest of `ui` while a confirmation holds the app. Controls
/// that also disable themselves keep the same dimming rather than fading
/// twice, so everything held looks alike.
fn hold(ui: &mut egui::Ui) {
    ui.disable();
    ui.visuals_mut().disabled_alpha = 1.0;
}

/// Shows an icon button named `label` in its tooltip and to assistive
/// technology.
fn icon_button(ui: &mut egui::Ui, glyph: &str, label: &str) -> egui::Response {
    let response = ui.add(glyph_button(glyph, false)).on_hover_text(label);
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
}

/// Shows an icon button, named `label` in its tooltip and to assistive
/// technology, that opens a menu of `contents`. The menu scrolls where it
/// would pass the bottom of the window.
fn icon_menu(ui: &mut egui::Ui, glyph: &str, label: &str, contents: impl FnOnce(&mut egui::Ui)) {
    let id = ui.next_auto_id();
    let config = MenuConfig::find(ui)
        .style(|style: &mut egui::Style| {
            style.visuals.window_fill = RAISED;
            style.visuals.window_stroke = HAIRLINE;
            style.spacing.scroll.floating = false;
        })
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside);
    let (button, _) = MenuButton::from_button(glyph_button(glyph, false))
        .config(config)
        .ui(ui, |ui| {
            let top = ui
                .ctx()
                .read_response(id)
                .map_or(0.0, |button| button.rect.bottom());
            let frame = Frame::popup(ui.style()).total_margin().sum().y;
            let bottom = ui.ctx().content_rect().bottom() - PANEL_MARGIN;
            ui.set_max_height((bottom - top - frame).max(ROW_HEIGHT));
            egui::ScrollArea::vertical()
                .min_scrolled_height(0.0)
                .show(ui, contents);
        });
    let enabled = ui.is_enabled();
    let button = button.on_hover_text(label);
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
}

fn close_menu(ui: &egui::Ui) {
    if egui::containers::menu::is_in_menu(ui) {
        ui.close_kind(egui::UiKind::Menu);
    }
}

/// Rings a control while it has keyboard focus, `gap` points outside it.
fn focus_ring(ui: &egui::Ui, response: &egui::Response, gap: f32) {
    if response.has_focus() {
        // Controls in trays and lists have no room around them.
        let kind = if gap > 0.0 {
            StrokeKind::Outside
        } else {
            StrokeKind::Inside
        };
        ui.painter().rect_stroke(
            response.rect.expand(gap),
            8.0 + gap,
            Stroke::new(2.0, ACCENT),
            kind,
        );
    }
}

/// Has assistive technology speak a text when it changes.
fn announce(ui: &egui::Ui, shown: &egui::Response, live: egui::accesskit::Live) {
    if ui.ctx().has_accesskit_node(shown.id) {
        ui.ctx()
            .accesskit_node_builder(shown.id, |node| node.set_live(live));
    }
}

/// Shows rows as wide as `ui` and tall enough for a fingertip.
fn rows(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    ui.spacing_mut().interact_size.y = ROW_HEIGHT;
    ui.with_layout(egui::Layout::top_down_justified(Align::Min), contents);
}

fn inset_frame() -> Frame {
    Frame::new().fill(INSET).corner_radius(10)
}

/// Shows rows in one rounded inset.
fn list(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    inset_frame().inner_margin(LIST_MARGIN).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 2.0;
        rows(ui, contents);
    });
}

/// Shows a list row that opens `body` in place under it.
fn disclosure(ui: &mut egui::Ui, label: &str, body: impl FnOnce(&mut egui::Ui)) {
    ui.scope(|ui| {
        ui.visuals_mut().collapsing_header_frame = true;
        ui.visuals_mut().indent_has_left_vline = false;
        ui.spacing_mut().indent = 23.0;
        let shown = egui::CollapsingHeader::new(label).show(ui, |ui| {
            let margin = Margin {
                left: 0,
                right: 10,
                top: 4,
                bottom: 8,
            };
            Frame::new().inner_margin(margin).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                body(ui);
            });
        });
        focus_ring(ui, &shown.header_response, 0.0);
    });
}

/// Shows a long value the viewer can select and copy.
fn selectable(ui: &mut egui::Ui, text: &str) {
    let text = RichText::new(text).size(13.0).color(MUTED);
    ui.add(egui::Label::new(text).selectable(true).wrap());
}

/// Shows one of several exclusive choices as a row, checked while
/// `selected`. Returns whether it was pressed.
fn choice(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let mut button = Button::selectable(selected, label);
    if selected {
        let font = FontId::new(ICON_SIZE - 4.0, FontFamily::Name(ICON_FONT.into()));
        button = button.right_text(RichText::new(icon::CHECK).font(font));
    }
    radio(ui, button, selected, label)
}

/// Shows one of several exclusive choices as part of a tray. Returns whether
/// it was pressed.
fn segment(ui: &mut egui::Ui, selected: bool, label: &str, size: egui::Vec2) -> bool {
    let button = Button::selectable(selected, label).min_size(size);
    radio(ui, button, selected, label)
}

fn radio(ui: &mut egui::Ui, button: Button<'_>, selected: bool, label: &str) -> bool {
    let response = ui.add(button);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), selected, label)
    });
    focus_ring(ui, &response, 0.0);
    response.clicked()
}

/// Shows an option as a row with a switch at its end. Returns whether the row
/// was pressed.
fn switch(ui: &mut egui::Ui, on: bool, label: &str) -> bool {
    let knob = egui::IdSalt::new("switch");
    let row = Button::new(label)
        .right_text(Atom::custom(knob, vec2(28.0, 16.0)))
        .gap(8.0)
        .atom_ui(ui);
    row.response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), on, label));
    if let Some(rect) = row.rect(knob) {
        let shown = ui.ctx().animate_bool(row.response.id, on);
        let track = Color32::from_white_alpha(40).lerp_to_gamma(ACCENT, shown);
        let radius = rect.height() / 2.0;
        let x = egui::lerp(rect.left() + radius..=rect.right() - radius, shown);
        let painter = ui.painter();
        painter.rect_filled(rect, radius, track);
        painter.circle_filled(pos2(x, rect.center().y), radius - 2.5, TEXT);
    }
    focus_ring(ui, &row.response, 0.0);
    row.response.clicked()
}

/// Lays out a tray of choices, wrapping if their labels do not fit on one row.
fn segments<const N: usize>(
    ui: &mut egui::Ui,
    labels: &[&str; N],
    selected: Option<usize>,
    width: f32,
) -> Option<usize> {
    let mut picked = None;
    Frame::new()
        .fill(INSET)
        .corner_radius(10)
        .inner_margin(TRAY_MARGIN)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let widths = labels.map(|label| button_width(ui, label));
            let gaps = (N as f32 - 1.0) * ui.spacing().item_spacing.x;
            let inner_width = width - 2.0 * f32::from(TRAY_MARGIN);
            let spare = inner_width - gaps - widths.iter().sum::<f32>();
            let extra = (spare / N as f32).max(0.0);
            let height = ROW_HEIGHT - 2.0 * f32::from(TRAY_MARGIN);
            ui.set_min_width(inner_width);
            let layout = egui::Layout::left_to_right(Align::Center).with_main_wrap(spare < 0.0);
            ui.allocate_ui_with_layout(vec2(inner_width, height), layout, |ui| {
                for (index, (label, width)) in labels.iter().zip(widths).enumerate() {
                    let size = vec2(width + extra, height);
                    if segment(ui, selected == Some(index), label, size) {
                        picked = Some(index);
                    }
                }
            });
        });
    picked
}

fn button_width(ui: &egui::Ui, label: &str) -> f32 {
    let font = TextStyle::Button.resolve(ui.style());
    let text = ui.painter().layout_no_wrap(label.into(), font, TEXT);
    text.size().x + 2.0 * ui.spacing().button_padding.x
}

fn glyph_button(glyph: &str, selected: bool) -> Button<'_> {
    let font = FontId::new(ICON_SIZE, FontFamily::Name(ICON_FONT.into()));
    Button::selectable(selected, RichText::new(glyph).font(font)).min_size(vec2(34.0, 30.0))
}

fn close_button(ui: &mut egui::Ui) -> egui::Response {
    ui.scope(|ui| {
        let hovered = &mut ui.visuals_mut().widgets.hovered;
        hovered.weak_bg_fill = DANGER;
        hovered.fg_stroke.color = Color32::WHITE;
        let active = &mut ui.visuals_mut().widgets.active;
        active.weak_bg_fill = DANGER.gamma_multiply(0.8);
        active.fg_stroke.color = Color32::WHITE;
        icon_button(ui, icon::X, "Close")
    })
    .inner
}

/// The PIN in use, or nothing while the receiver is open.
fn active_pin(access: &Access) -> String {
    access
        .active_pin()
        .map_or_else(String::new, |pin| pin.as_str().to_owned())
}

/// The PIN in two groups of three digits, as the receiver displays it.
fn spaced(pin: Pin) -> String {
    let (first, last) = pin.as_str().split_at(3);
    format!("{first} {last}")
}

/// How far an action stands out from those beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emphasis {
    /// The step the card leads to.
    Primary,
    /// An action that ends a share.
    Danger,
    /// The way back, or an action beside the main one.
    Secondary,
}

/// Shows a filled button for an action on a card or dialog, ringed while it
/// has keyboard focus.
fn action(ui: &mut egui::Ui, label: &str, emphasis: Emphasis) -> egui::Response {
    sized_action(ui, label, emphasis, vec2(ACTION_PADDING, ACTION_HEIGHT))
}

/// Shows an `action` small enough to sit inside a row.
fn row_action(ui: &mut egui::Ui, label: &str, emphasis: Emphasis) -> egui::Response {
    sized_action(ui, label, emphasis, vec2(ROW_ACTION_PADDING, ROW_HEIGHT))
}

/// Shows an action with `size.x` of padding on either side, `size.y` tall.
fn sized_action(
    ui: &mut egui::Ui,
    label: &str,
    emphasis: Emphasis,
    size: egui::Vec2,
) -> egui::Response {
    let (fill, text) = match emphasis {
        Emphasis::Primary => (ACCENT, ON_ACCENT),
        Emphasis::Danger => (DANGER, Color32::WHITE),
        Emphasis::Secondary => (Color32::from_white_alpha(20), TEXT),
    };
    ui.scope(|ui| {
        ui.spacing_mut().button_padding.x = size.x;
        let widgets = &mut ui.visuals_mut().widgets;
        for (state, fill) in [
            (&mut widgets.inactive, fill),
            (
                &mut widgets.hovered,
                fill.lerp_to_gamma(Color32::WHITE, 0.12),
            ),
            (
                &mut widgets.active,
                fill.lerp_to_gamma(Color32::BLACK, 0.12),
            ),
        ] {
            state.weak_bg_fill = fill;
            state.fg_stroke.color = text;
        }
        let response = ui.add(Button::new(label).min_size(vec2(0.0, size.y)));
        focus_ring(ui, &response, 2.0);
        response
    })
    .inner
}

/// The width of the `action` labelled `label`.
fn action_width(ui: &egui::Ui, label: &str) -> f32 {
    let font = TextStyle::Button.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(label.into(), font, TEXT);
    galley.size().x + 2.0 * ACTION_PADDING
}

/// The width of `actions` side by side.
fn actions_width(ui: &egui::Ui, actions: &[(&str, Emphasis)]) -> f32 {
    let widths = actions.iter().map(|(label, _)| action_width(ui, label));
    widths.sum::<f32>() + ACTION_GAP * actions.len().saturating_sub(1) as f32
}

/// The height `actions` take in `ui`.
fn actions_height(ui: &egui::Ui, actions: &[(&str, Emphasis)]) -> f32 {
    if actions_width(ui, actions) <= ui.available_width() {
        ACTION_HEIGHT
    } else {
        (ACTION_HEIGHT + ACTION_GAP) * actions.len() as f32 - ACTION_GAP
    }
}

/// Shows a card's actions at its end, the most important last. They sit
/// side by side at the right edge when they fit, and otherwise stack at full
/// width in the same order, so Tab visits them as they read. Returns the
/// index of the pressed action.
fn actions<const N: usize>(ui: &mut egui::Ui, actions: [(&str, Emphasis); N]) -> Option<usize> {
    let row = actions_width(ui, &actions);
    let width = ui.available_width();
    let fits = row <= width;
    let show = |ui: &mut egui::Ui| {
        ui.spacing_mut().item_spacing = vec2(ACTION_GAP, ACTION_GAP);
        if fits {
            ui.add_space(width - row);
        }
        let mut pressed = None;
        for (index, (label, emphasis)) in actions.into_iter().enumerate() {
            if action(ui, label, emphasis).clicked() {
                pressed = Some(index);
            }
        }
        pressed
    };
    if fits {
        ui.horizontal(show).inner
    } else {
        ui.vertical_centered_justified(show).inner
    }
}

/// Shows a text field as tall as the actions beside it and `width` wide,
/// outlined in the error color while what it holds is `wrong`.
fn field(ui: &mut egui::Ui, edit: egui::TextEdit<'_>, width: f32, wrong: bool) -> egui::Response {
    ui.scope(|ui| {
        let stroke = if wrong {
            Stroke::new(1.5, ERROR)
        } else {
            Stroke::new(1.0, Color32::from_white_alpha(36))
        };
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.bg_stroke = stroke;
        widgets.hovered.bg_stroke = stroke;
        ui.add(
            edit.margin(Margin::symmetric(12, 0))
                .min_size(vec2(0.0, ACTION_HEIGHT))
                .align(Align2::LEFT_CENTER)
                .desired_width(width),
        )
    })
    .inner
}

#[derive(Clone, Copy)]
pub(crate) enum PinField {
    Receive,
    Cast,
}

impl PinField {
    fn id(self) -> Id {
        match self {
            Self::Receive => Id::unique("receiver_pin"),
            Self::Cast => Id::unique("cast_pin"),
        }
    }
}

/// Shows a `field` for a PIN with its digits spaced apart, and the fourth
/// further from the third, as the receiver shows its PIN. The field keeps
/// only digits, up to six, so a PIN pasted as the receiver shows it, with a
/// space in the middle, fits. While the PIN is wrong, the field is outlined
/// in the error color and describes the `error` to assistive technology.
fn pin_field(
    ui: &mut egui::Ui,
    pin: &mut String,
    kind: PinField,
    width: f32,
    error: Option<&str>,
    setup: impl FnOnce(egui::TextEdit<'_>) -> egui::TextEdit<'_>,
) -> egui::Response {
    // The spacing goes before a glyph.
    let mut digits = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _: f32| {
        let mut job = egui::text::LayoutJob::default();
        let text = text.as_str();
        for (index, digit) in text.char_indices() {
            let format = egui::TextFormat {
                font_id: FontId::proportional(22.0),
                color: TEXT,
                extra_letter_spacing: if index == 3 { 18.0 } else { 6.0 },
                ..Default::default()
            };
            job.append(&text[index..index + digit.len_utf8()], 0.0, format);
        }
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };
    let id = kind.id();
    let before = pin.clone();
    let before_cursor = matches!(kind, PinField::Receive)
        .then(|| {
            egui::TextEdit::load_state(ui.ctx(), id).and_then(|state| state.cursor.char_range())
        })
        .flatten();
    let edit = egui::TextEdit::singleline(pin)
        .id(id)
        .char_limit(32)
        .layouter(&mut digits);
    let response = field(ui, setup(edit), width, error.is_some());
    if response.changed() {
        let typed = pin.len();
        pin.retain(|c| c.is_ascii_digit());
        if matches!(kind, PinField::Receive) && before.len() == 6 && pin.len() > 6 {
            *pin = before;
            if let Some(range) = before_cursor
                && let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id)
            {
                state.cursor.set_char_range(Some(range));
                state.store(ui.ctx(), id);
            }
        } else {
            pin.truncate(6);
        }
        if pin.len() != typed {
            // The field drew what was typed, so it draws again without what
            // it dropped.
            ui.ctx().request_repaint();
        }
    }
    if let Some(error) = error
        && ui.ctx().has_accesskit_node(response.id)
    {
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_description(error));
    }
    #[cfg(target_os = "android")]
    ui.ctx()
        .data_mut(|data| data.insert_temp(response.id, kind));
    response
}

#[cfg(target_os = "android")]
pub(crate) fn focused_pin_field(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.focused())
        .is_some_and(|id| ctx.data(|data| data.get_temp::<PinField>(id).is_some()))
}

/// Shows why an entry failed.
fn failure(ui: &mut egui::Ui, text: &str) {
    ui.horizontal_top(|ui| {
        let icon = FontId::new(15.0, FontFamily::Name(ICON_FONT.into()));
        ui.label(RichText::new(WARNING).font(icon).color(ERROR));
        let shown = ui.add(egui::Label::new(RichText::new(text).color(ERROR)).wrap());
        announce(ui, &shown, egui::accesskit::Live::Assertive);
    });
}

/// What the mark before a card's title says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    /// Something is pending.
    Busy,
    /// Media is flowing.
    Live,
    /// The viewer has to decide.
    Warning,
}

/// Shows the title of a card or dialog.
fn title(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).size(20.0).color(TEXT)).wrap())
}

/// Shows a card's title after `mark`.
fn status_title(ui: &mut egui::Ui, mark: Mark, text: &str) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        paint_mark(ui, mark, 24.0);
        let shown = title(ui, text);
        announce(ui, &shown, egui::accesskit::Live::Polite);
    });
}

/// Shows `mark` centered in a space `height` tall.
fn paint_mark(ui: &mut egui::Ui, mark: Mark, height: f32) {
    let width = if mark == Mark::Warning { 20.0 } else { 16.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    match mark {
        Mark::Busy => egui::Spinner::new().color(ACCENT).paint_at(
            ui,
            Rect::from_center_size(rect.center(), vec2(width, width)),
        ),
        Mark::Live => {
            ui.painter().circle_filled(rect.center(), 5.0, ACCENT);
        }
        Mark::Warning => {
            let font = FontId::new(width, FontFamily::Name(ICON_FONT.into()));
            let center = Align2::CENTER_CENTER;
            ui.painter()
                .text(rect.center(), center, WARNING, font, ERROR);
        }
    }
}

/// Shows `contents` in a rounded banner under a card's title.
fn note_frame(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(4.0);
    Frame::new()
        .fill(Color32::from_black_alpha(70))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui);
        });
}

/// Shows the result of the last attempt, if any, under a card's title.
fn note(ui: &mut egui::Ui, message: &str) {
    if message.is_empty() {
        return;
    }
    note_frame(ui, |ui| {
        let shown = ui.add(egui::Label::new(message).wrap());
        announce(ui, &shown, egui::accesskit::Live::Polite);
    });
}

/// Shows why the receiver's last session ended in a `note`, with a warning
/// for a cast the receiver cannot play.
fn error_note(ui: &mut egui::Ui, error: &str) {
    match incompatible_cast(error) {
        Some((heading, detail)) => note_frame(ui, |ui| {
            status_title(ui, Mark::Warning, heading);
            let shown = muted(ui, detail);
            announce(ui, &shown, egui::accesskit::Live::Polite);
        }),
        None => note(ui, error),
    }
}

fn muted(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).color(MUTED)).wrap())
}

/// Centers the card and any cast statistics between the header and the
/// immersive bar. A confirmation disables the whole group.
fn card(
    ui: &mut egui::Ui,
    id: Id,
    immersive: bool,
    readout: Option<Vec<(&str, String)>>,
    held: bool,
    contents: impl FnOnce(&mut egui::Ui),
) {
    let mut area = ui.available_rect_before_wrap();
    if immersive {
        area.max.y = (area.max.y - BAR_MARGIN - BAR_HEIGHT).max(area.min.y);
    }
    let card_width = DIALOG_WIDTH.min(area.width() - 2.0 * PANEL_MARGIN);
    let offset = area.center() - ui.ctx().content_rect().center();
    egui::Area::new(id)
        .order(Order::Middle)
        .anchor(Align2::CENTER_CENTER, offset)
        .show(ui.ctx(), |ui| {
            if held {
                hold(ui);
            }
            let frame = dialog_frame().shadow(SHADOW);
            let inset = frame.total_margin().sum();
            let width = (card_width - inset.x).max(0.0);
            // The area starts each pass at its last size.
            let Some(rows) = readout else {
                frame.show(ui, |ui| {
                    ui.set_width(width);
                    ui.set_max_height((area.height() - 2.0 * PANEL_MARGIN - inset.y).max(0.0));
                    egui::ScrollArea::vertical().show(ui, contents);
                });
                return;
            };

            // Keep the layout stable as readings arrive and values change width.
            let wide = card_width + PANEL_MARGIN + PANEL_WIDTH;
            let beside = wide + 2.0 * PANEL_MARGIN <= area.width();
            let group_width = if beside { wide } else { card_width };
            ui.set_width(group_width + 2.0 * PANEL_MARGIN);
            ui.set_max_height(area.height());
            let controls = |ui: &mut egui::Ui| {
                frame.show(ui, |ui| {
                    ui.set_width(width);
                    contents(ui);
                });
            };
            egui::ScrollArea::vertical().show(ui, |ui| {
                Frame::new().inner_margin(PANEL_MARGIN).show(ui, |ui| {
                    if beside {
                        ui.horizontal_top(|ui| {
                            ui.vertical(controls);
                            ui.add_space(PANEL_MARGIN - ui.spacing().item_spacing.x);
                            ui.vertical(|ui| cast_readout(ui, rows));
                        });
                    } else {
                        controls(ui);
                        ui.add_space(PANEL_MARGIN - ui.spacing().item_spacing.y);
                        cast_readout(ui, rows);
                    }
                });
            });
        });
}

/// This receiver's `host:port`, with the port even when it is the default
/// because browsers need it.
fn receiver_address(url: &str) -> &str {
    url.strip_prefix("https://").unwrap_or(url)
}

/// The receiver at `endpoint` as `host:port`, the way `receiver_address`
/// shows it. Anything else shows as given.
fn short_address(endpoint: &str) -> String {
    let endpoint = endpoint.trim();
    if let Ok(addr) = crate::sender::address(endpoint) {
        return addr.to_string();
    }
    match endpoint.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => {
            rest.strip_suffix('/').unwrap_or(rest)
        }
        _ => endpoint,
    }
    .to_owned()
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).small().color(WEAK));
}

/// Titles a group of controls, apart from the group above it.
fn heading(ui: &mut egui::Ui, title: &str) -> egui::Response {
    if ui.cursor().top() > ui.max_rect().top() {
        ui.add_space(8.0);
    }
    ui.label(RichText::new(title).size(12.0).color(MUTED))
}

/// Returns the heading and detail of the notice for the error of a cast the
/// receiver cannot play.
fn incompatible_cast(error: &str) -> Option<(&str, &str)> {
    (error == crate::media::INCOMPATIBLE_CAST)
        .then(|| error.split_once(". "))
        .flatten()
        .map(|(_, detail)| ("Incompatible Cast", detail))
}

fn overlay_frame() -> Frame {
    Frame::new()
        .fill(SURFACE)
        .stroke(BORDER)
        .corner_radius(12)
        .shadow(SHADOW)
}

/// The opaque raised frame of the panel and the bar.
fn raised_frame() -> Frame {
    Frame::new()
        .fill(RAISED)
        .stroke(HAIRLINE)
        .corner_radius(14)
        .shadow(SHADOW)
}

/// The frame of a dialog or of the cast card, opaque so the screen behind it
/// does not show through its text.
fn dialog_frame() -> Frame {
    Frame::new()
        .fill(RAISED)
        .stroke(HAIRLINE)
        .corner_radius(16)
        .shadow(Shadow {
            offset: [0, 12],
            blur: 40,
            spread: 0,
            color: Color32::from_black_alpha(140),
        })
        .inner_margin(DIALOG_PADDING)
}

/// A readout row whose label and arrow show or hide the rows under it.
enum Breakdown {
    Latency,
    Audio,
}

/// Returns the timing or audio row the viewer clicked to expand or collapse.
fn readout(
    ctx: &egui::Context,
    top: f32,
    mode: VideoFormat,
    stats: &Stats,
    audio: &Readings,
    settings: &Settings,
) -> Option<Breakdown> {
    // Figures from a source that stopped sending frames show as placeholders.
    let fresh = stats
        .last_present
        .is_some_and(|at| monotonic_now().saturating_sub(at) < STALE);
    let fps = stats.fps.filter(|_| fresh);
    let summary = stats.summary.as_ref().filter(|_| fresh);
    let audio_figures = stats.audio.filter(|sample| {
        fresh
            && audio
                .figures
                .is_some_and(|live| live.stream_id == sample.stream_id)
    });
    let mut toggle = Rect::NOTHING;
    let mut audio_toggle = None;
    let readout = readout_area(ctx, top, |ui| {
        let number = text_width(ui, "999.9");
        ui.horizontal(|ui| {
            ui.label(format!(
                "{} {}x{}",
                mode.pixel.name(),
                mode.width,
                mode.height
            ));
            ui.add_space(16.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            let fps = figure(fps.map(|fps| fps as f32));
            cell(ui, &fps, number, Align2::RIGHT_TOP, TEXT);
            ui.label("fps presented");
        });
        ui.add_space(4.0);
        let rows = [
            (
                "Local Playback",
                0.0,
                summary.map(|summary| &summary.latency),
            ),
            ("Prepare", INDENT, summary.map(|summary| &summary.prepare)),
            ("Render", INDENT, summary.map(|summary| &summary.render)),
            (
                "Frame Time",
                0.0,
                summary.map(|summary| &summary.frame_time),
            ),
        ];
        // The label column fits every row, shown or not, and the
        // arrows after "Local Playback" and "Audio", so toggling the parts
        // changes only the height.
        let gap = 4.0;
        let arrow = gap + READOUT_SIZE;
        let label = rows
            .iter()
            .map(|&(name, indent, _)| indent + text_width(ui, name))
            .chain(["Volume", "Mute"].map(|name| INDENT + text_width(ui, name)))
            .chain(["Local Playback", "Audio"].map(|name| text_width(ui, name) + arrow))
            .chain([text_width(ui, "Media Received")])
            .fold(0.0, f32::max);
        let spacing = ui.spacing().item_spacing.x;
        // Reserve room for audio figures when the readout opens without audio.
        let audio_figures_width = 2.0 * number
            + text_width(ui, "ms buffer")
            + text_width(ui, "underruns")
            + 3.0 * spacing;
        let width = label + spacing + audio_figures_width;
        ui.set_min_width(width.min(ui.available_width()));
        ui.horizontal(|ui| {
            // Room for the label cell of the rows below and the item
            // spacing after it.
            ui.add_space(label + ui.spacing().item_spacing.x);
            for name in ["avg", "99%", "max"] {
                cell(ui, name, number, Align2::RIGHT_TOP, WEAK);
            }
        });
        for (name, indent, spread) in rows {
            if indent > 0.0 && !settings.breakdown() {
                continue;
            }
            ui.horizontal(|ui| {
                ui.add_space(indent);
                let rect = cell(ui, name, label - indent, Align2::LEFT_TOP, WEAK);
                if name == "Local Playback" {
                    let right = rect.left() + text_width(ui, name) + arrow;
                    toggle = Rect::from_min_max(rect.min, pos2(right, rect.bottom()));
                }
                for value in [
                    spread.map(|spread| spread.avg),
                    spread.map(|spread| spread.p99),
                    spread.map(|spread| spread.max),
                ] {
                    cell(ui, &figure(value), number, Align2::RIGHT_TOP, TEXT);
                }
                if indent == 0.0 {
                    ui.label(RichText::new("ms").color(WEAK));
                }
            });
        }
        if audio.available || audio.unavailable {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let rect = cell(ui, "Audio", label, Align2::LEFT_TOP, WEAK);
                let right = rect.left() + text_width(ui, "Audio") + arrow;
                audio_toggle = Some(Rect::from_min_max(rect.min, pos2(right, rect.bottom())));
                if audio.unavailable {
                    cell(
                        ui,
                        "unavailable",
                        audio_figures_width,
                        Align2::LEFT_TOP,
                        WEAK,
                    );
                    return;
                }
                let depth = figure(audio_figures.map(|sample| sample.depth_ms));
                cell(ui, &depth, number, Align2::RIGHT_TOP, TEXT);
                ui.label(RichText::new("ms buffer").color(WEAK));
                let underruns =
                    audio_figures.map_or_else(|| "-".into(), |sample| sample.underruns.to_string());
                cell(ui, &underruns, number, Align2::RIGHT_TOP, TEXT);
                ui.label(RichText::new("underruns").color(WEAK));
            });
            if settings.audio_breakdown() {
                for (label_text, value) in [
                    ("Volume", format!("{:.0}%", settings.volume() * 100.0)),
                    (
                        "Mute",
                        if settings.muted() { "on" } else { "off" }.to_owned(),
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_space(INDENT);
                        cell(ui, label_text, label - INDENT, Align2::LEFT_TOP, WEAK);
                        if audio.unavailable {
                            ui.label(RichText::new("unavailable").color(WEAK));
                        } else {
                            ui.label(value);
                        }
                    });
                }
            }
        }
        if let Some(cast) = &stats.cast {
            ui.add_space(4.0);
            for (name, value) in cast.rows("Media Received") {
                ui.horizontal_top(|ui| {
                    cell(ui, name, label, Align2::LEFT_TOP, WEAK);
                    ui.add(egui::Label::new(value).wrap());
                });
            }
        }
        // The graphs span the width of the text above them.
        let width = ui.min_rect().width();
        let samples = summary.map(|_| &stats.samples);
        let latency_top = summary.map(|summary| summary.latency_top);
        let graph_top = ui.cursor().top();
        graph(
            ui,
            "Local Playback",
            width,
            latency_top,
            samples,
            |sample| sample.latency,
        );
        // The smallest window has room for one graph while every row is
        // shown.
        let bottom = 2.0 * ui.cursor().top() - graph_top;
        if bottom + READOUT_MARGIN <= ctx.content_rect().bottom() {
            let frame_top = summary.map(|summary| (2.0 * summary.frame_time.avg).max(1.0));
            graph(ui, "Frame Time", width, frame_top, samples, |sample| {
                sample.frame_time
            });
        }
    });
    // The readout takes no input, so it never covers the controls and menus
    // around it. Only the "Local Playback" and "Audio" labels and the arrows after
    // them, in areas of their own drawn just above the readout, take clicks.
    let layer = readout.response.layer_id;
    let latency = arrow_toggle(ctx, "breakdown", toggle, settings.breakdown(), layer);
    let audio = audio_toggle.is_some_and(|rect| {
        arrow_toggle(
            ctx,
            "audio_breakdown",
            rect,
            settings.audio_breakdown(),
            layer,
        )
    });
    if latency {
        Some(Breakdown::Latency)
    } else if audio {
        Some(Breakdown::Audio)
    } else {
        None
    }
}

fn cast_readout(ui: &mut egui::Ui, rows: Vec<(&str, String)>) {
    overlay_frame().inner_margin(READOUT_MARGIN).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(10.0, 2.0);
        ui.spacing_mut().interact_size.y = 0.0;
        ui.style_mut().override_font_id = Some(FontId::proportional(READOUT_SIZE));
        let label = rows
            .iter()
            .map(|(name, _)| text_width(ui, name))
            .fold(0.0, f32::max);
        for (name, value) in rows {
            ui.horizontal_top(|ui| {
                cell(ui, name, label, Align2::LEFT_TOP, WEAK);
                ui.add(egui::Label::new(value).wrap());
            });
        }
    });
}

/// Shows a readout in the window's top left corner below `top`. The readout
/// stays below foreground menus and panels and takes no input.
fn readout_area(
    ctx: &egui::Context,
    top: f32,
    contents: impl FnOnce(&mut egui::Ui),
) -> egui::InnerResponse<()> {
    egui::Area::new(Id::unique("readout"))
        .order(Order::Middle)
        .fixed_pos(pos2(READOUT_LEFT, top + 12.0))
        .interactable(false)
        .show(ctx, |ui| {
            overlay_frame().inner_margin(READOUT_MARGIN).show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(10.0, 2.0);
                // A phone held upright can be too narrow for some rows, which
                // wrap there.
                let edges = 2.0 * (READOUT_LEFT + READOUT_MARGIN);
                ui.set_max_width(ctx.content_rect().width() - edges);
                // Rows take the height of their text rather than of a button,
                // which keeps the readout inside the smallest window.
                ui.spacing_mut().interact_size.y = 0.0;
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.style_mut().override_font_id = Some(FontId::proportional(READOUT_SIZE));
                contents(ui);
            });
        })
}

/// Covers a readout label in `rect` with a clickable area above the
/// readout's `layer`, draws the arrow at its right, pointing down while
/// `open`, and returns whether it was clicked.
fn arrow_toggle(ctx: &egui::Context, id: &str, rect: Rect, open: bool, layer: LayerId) -> bool {
    let toggle = egui::Area::new(Id::unique(id))
        .order(Order::Middle)
        .fixed_pos(rect.min)
        .movable(false)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(rect.size(), Sense::click());
            // A drawn triangle, since the text font has its own glyphs at
            // the icon font's caret code points.
            let center = pos2(rect.right() - READOUT_SIZE / 2.0, rect.center().y);
            let mark = Rect::from_center_size(center, vec2(7.0, 7.0));
            let points = if open {
                vec![mark.left_top(), mark.right_top(), mark.center_bottom()]
            } else {
                vec![mark.left_top(), mark.right_center(), mark.left_bottom()]
            };
            let color = if response.hovered() { TEXT } else { WEAK };
            ui.painter()
                .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
            response.clicked()
        });
    ctx.set_sublayer(layer, toggle.response.layer_id);
    toggle.inner
}

/// A readout number with one decimal, or `-` while there is none.
fn figure(value: Option<f32>) -> String {
    value.map_or_else(|| "-".into(), |value| format!("{value:.1}"))
}

fn text_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = FontId::proportional(READOUT_SIZE);
    let galley = ui.painter().layout_no_wrap(text.into(), font, TEXT);
    galley.size().x
}

/// Draws text placed by `anchor` in a cell of a fixed width, so the cells
/// around it stay put whatever the text, and returns the cell.
fn cell(ui: &mut egui::Ui, text: &str, width: f32, anchor: Align2, color: Color32) -> Rect {
    let font = FontId::proportional(READOUT_SIZE);
    let galley = ui.painter().layout_no_wrap(text.into(), font, color);
    let (rect, _) = ui.allocate_exact_size(vec2(width, galley.size().y), Sense::hover());
    let pos = anchor.align_size_within_rect(galley.size(), rect).min;
    ui.painter().galley(pos, galley, color);
    rect
}

/// Plots one value per frame across the statistics window, newest on the
/// right, scaled from zero to `top` and clipped there. Without a scale or
/// samples, it draws the empty box with its marks.
fn graph(
    ui: &mut egui::Ui,
    name: &str,
    width: f32,
    top: Option<f32>,
    samples: Option<&VecDeque<Sample>>,
    value: fn(&Sample) -> f32,
) {
    ui.add_space(4.0);
    section(ui, name);
    let (rect, _) = ui.allocate_exact_size(vec2(width, GRAPH_HEIGHT), Sense::hover());
    let painter = ui.painter_at(rect);
    let marks = ui.visuals().widgets.noninteractive.bg_stroke;
    painter.rect_filled(rect, 4, marks.color);
    painter.hline(rect.x_range(), rect.center().y, marks);
    let (Some(top), Some(samples)) = (top, samples) else {
        return;
    };
    let now = monotonic_now();
    let window = WINDOW.as_secs_f32();
    let points = samples
        .iter()
        .map(|sample| {
            let age = now.saturating_sub(sample.at).as_secs_f32() / window;
            pos2(
                rect.right() - age * rect.width(),
                rect.bottom() - (value(sample) / top).min(1.0) * rect.height(),
            )
        })
        .collect();
    painter.line(points, Stroke::new(1.0, ACCENT));
}

pub fn theme(ctx: &egui::Context) {
    ctx.options_mut(|options| options.zoom_with_keyboard = false);
    let mut fonts = FontDefinitions::empty();
    fonts.font_data.insert(
        "Inter".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/Inter-Regular.ttf"
        ))),
    );
    fonts.font_data.insert(
        ICON_FONT.into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/Phosphor-Regular.ttf"
        ))),
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.insert(family, vec!["Inter".into()]);
    }
    fonts
        .families
        .insert(FontFamily::Name(ICON_FONT.into()), vec![ICON_FONT.into()]);
    ctx.set_fonts(fonts);
    if platform::SHELL == Shell::Mobile {
        ctx.options_mut(|options| options.input_options.max_click_dist = TAP_SLOP);
    }
    ctx.all_styles_mut(|style| {
        style.visuals = egui::Visuals::dark();
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::proportional(18.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
        style.spacing.item_spacing = vec2(4.0, 4.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
        style.spacing.menu_margin = Margin::same(6);
        style.interaction.selectable_labels = false;
        let visuals = &mut style.visuals;
        visuals.panel_fill = SURFACE;
        visuals.window_fill = SURFACE;
        visuals.window_stroke = BORDER;
        visuals.window_corner_radius = CornerRadius::same(12);
        visuals.menu_corner_radius = CornerRadius::same(12);
        visuals.popup_shadow = SHADOW;
        visuals.selection.bg_fill = ACCENT.gamma_multiply(0.3);
        visuals.selection.stroke = Stroke::new(1.0, ACCENT);
        let widgets = &mut visuals.widgets;
        for state in [
            &mut widgets.noninteractive,
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.open,
        ] {
            state.corner_radius = CornerRadius::same(8);
            state.bg_stroke = Stroke::NONE;
            state.expansion = 0.0;
            state.fg_stroke.color = TEXT;
        }
        widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        widgets.hovered.weak_bg_fill = Color32::from_white_alpha(22);
        widgets.active.weak_bg_fill = Color32::from_white_alpha(36);
        widgets.open.weak_bg_fill = Color32::from_white_alpha(28);
        widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(16));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sender::Decision;
    use egui::{Modifiers, MouseWheelSource, MouseWheelUnit, TouchPhase};

    #[test]
    fn wheel_follows_frame_hover_and_drag_follows_press_position() {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 240.0));
        let rect = Rect::from_min_max(pos2(0.0, 40.0), screen.max);
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let mut view = View::default();
        let mut input = VideoInput::default();
        let ctx = egui::Context::default();
        let mut pass = |events| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut scrolled = 0.0;
            ctx.run_ui(raw, |root| {
                input.apply(root, rect, Some(geometry), &mut view, false);
                egui::Area::new(Id::unique("panel"))
                    .fixed_pos(pos2(220.0, 65.0))
                    .order(Order::Foreground)
                    .movable(false)
                    .show(root.ctx(), |ui| {
                        ui.set_max_height(110.0);
                        let area = egui::ScrollArea::vertical().show(ui, |ui| {
                            ui.allocate_space(vec2(60.0, 220.0));
                        });
                        scrolled = area.state.clamped_offset().y;
                    });
            })
            .drop_without_applying_deltas();
            (geometry.place(view), scrolled)
        };
        let wheel = |unit, y| Event::MouseWheel {
            unit,
            delta: vec2(0.0, y),
            phase: TouchPhase::Move,
            source: MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };

        pass(vec![]);
        pass(vec![]);
        let control = pos2(240.0, 90.0);
        let video = pos2(140.0, 140.0);
        let (zoomed, scrolled) = pass(vec![
            Event::PointerMoved(video),
            wheel(MouseWheelUnit::Line, 1.0),
        ]);
        let mut expected = View::default();
        let anchor = video - rect.min;
        geometry.zoom(&mut expected, 1.0, [anchor.x, anchor.y]);
        assert_eq!(zoomed, geometry.place(expected));
        assert_eq!(scrolled, 0.0);

        let (placed, scrolled) = pass(vec![
            Event::PointerMoved(video),
            wheel(MouseWheelUnit::Line, -1.0),
            Event::PointerMoved(control),
        ]);
        assert_eq!(placed, zoomed);
        assert!(scrolled > 0.0);

        let (smooth_zoom, panel_offset) = pass(vec![
            wheel(MouseWheelUnit::Point, 20.0),
            Event::PointerMoved(video),
        ]);
        geometry.scroll(&mut expected, 20.0, 40.0, [anchor.x, anchor.y]);
        assert_eq!(smooth_zoom, geometry.place(expected));
        assert_eq!(panel_offset, scrolled);

        let (placed, _) = pass(vec![
            Event::PointerMoved(pos2(140.0, 20.0)),
            wheel(MouseWheelUnit::Line, 1.0),
        ]);
        assert_eq!(placed, smooth_zoom);

        assert_eq!(
            pass(vec![button(control, true), Event::PointerMoved(video)]).0,
            smooth_zoom
        );
        let next = video + vec2(1.0, 1.0);
        assert_eq!(pass(vec![Event::PointerMoved(next)]).0, smooth_zoom);
        pass(vec![button(next, false)]);

        let (panned, _) = pass(vec![button(video, true), Event::PointerMoved(next)]);
        assert!((panned[0] - smooth_zoom[0] - 1.0).abs() < 1e-9);
        assert!((panned[1] - smooth_zoom[1] - 1.0).abs() < 1e-9);
        let (panned_over_panel, _) =
            pass(vec![Event::PointerMoved(control), button(control, false)]);
        assert!(panned_over_panel[0] > panned[0]);
        assert!(panned_over_panel[1] < panned[1]);

        let (zoomed, _) = pass(vec![
            Event::PointerMoved(video),
            Event::WindowFocused(false),
            wheel(MouseWheelUnit::Line, 1.0),
        ]);
        assert!(zoomed[2] > panned_over_panel[2]);
        assert_eq!(
            pass(vec![Event::PointerGone, wheel(MouseWheelUnit::Line, 1.0)]).0,
            zoomed
        );
    }

    fn touch(id: u64, phase: TouchPhase, pos: egui::Pos2) -> Event {
        Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: None,
        }
    }

    fn press(pos: egui::Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    /// Runs each pass of events through `VideoInput` over a 300 by 200 point
    /// video below a 40 point header, and returns the view. From the second
    /// pass on, controls cover (100, 100) to (180, 140) as if they slid in
    /// when the first finger touched.
    fn touch_passes(geometry: Geometry, pinch: bool, passes: Vec<Vec<Event>>) -> View {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 240.0));
        let rect = Rect::from_min_max(pos2(0.0, 40.0), screen.max);
        let mut view = View::default();
        let mut input = VideoInput::default();
        let ctx = egui::Context::default();
        for (pass, events) in passes.into_iter().enumerate() {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |root| {
                input.apply(root, rect, Some(geometry), &mut view, pinch);
                if pass > 0 {
                    egui::Area::new(Id::unique("bar"))
                        .fixed_pos(pos2(100.0, 100.0))
                        .order(Order::Foreground)
                        .show(root.ctx(), |ui| {
                            ui.allocate_space(vec2(80.0, 40.0));
                        });
                }
            })
            .drop_without_applying_deltas();
        }
        view
    }

    /// Touches as egui-winit reports them: the first finger, `id`, also
    /// drives the pointer, and the second, `id + 1`, lands once controls
    /// cover the first. egui hit-tests a new area from its second pass.
    fn land(id: u64, first: egui::Pos2, second: egui::Pos2) -> [Vec<Event>; 4] {
        [
            vec![
                touch(id, TouchPhase::Start, first),
                Event::PointerMoved(first),
                press(first, true),
            ],
            vec![],
            vec![],
            vec![touch(id + 1, TouchPhase::Start, second)],
        ]
    }

    /// Moves both fingers of a pinch, the first also moving the pointer.
    fn spread(ids: [u64; 2], to: [egui::Pos2; 2]) -> Vec<Event> {
        vec![
            touch(ids[0], TouchPhase::Move, to[0]),
            Event::PointerMoved(to[0]),
            touch(ids[1], TouchPhase::Move, to[1]),
        ]
    }

    /// Lifts both fingers, the pointer's first.
    fn lift(ids: [u64; 2], at: [egui::Pos2; 2]) -> Vec<Event> {
        vec![
            touch(ids[0], TouchPhase::End, at[0]),
            press(at[0], false),
            Event::PointerGone,
            touch(ids[1], TouchPhase::End, at[1]),
        ]
    }

    #[test]
    fn pinch_zooms_around_its_center_only_on_the_mobile_shell() {
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let first = pos2(140.0, 120.0);
        let second = pos2(140.0, 160.0);
        let pinch = |pinch| {
            let mut passes = land(0, first, second).to_vec();
            passes.push(spread([0, 1], [pos2(140.0, 100.0), pos2(140.0, 180.0)]));
            geometry.place(touch_passes(geometry, pinch, passes))
        };

        let mut expected = View::default();
        let center = pos2(140.0, 140.0) - pos2(0.0, 40.0);
        geometry.pinch(
            &mut expected,
            2.0,
            View::default(),
            2.0,
            [center.x, center.y],
        );
        assert_ne!(expected, View::default());
        assert_eq!(pinch(true), geometry.place(expected));
        let unzoomed = geometry.place(View::default());
        assert_eq!(pinch(false)[2..], unzoomed[2..]);
    }

    #[test]
    fn each_integer_pinch_snaps_from_the_view_it_starts_on() {
        // The video starts at twice its size, and pinching 1.7 times takes
        // it to three times. A later 2 times pinch from there takes it to
        // six times, where carrying on the first pinch would give seven.
        let geometry = Geometry::new(Scale::Integer, [300, 200], [100, 100]).unwrap();
        let width = |passes| geometry.place(touch_passes(geometry, true, passes))[2];
        let far = [pos2(140.0, 106.0), pos2(140.0, 174.0)];
        let mut first = land(0, pos2(140.0, 120.0), pos2(140.0, 160.0)).to_vec();
        first.push(spread([0, 1], far));
        assert_eq!(width(first.clone()), 300.0);

        // The next pinch lands clear of the controls.
        let mut again = first.clone();
        again.push(lift([0, 1], far));
        again.extend(land(2, pos2(40.0, 150.0), pos2(40.0, 190.0)));
        again.push(spread([2, 3], [pos2(40.0, 130.0), pos2(40.0, 210.0)]));
        assert_eq!(width(again), 600.0);

        // A finger that lifts and another that lands in the same pass start
        // a new pinch as well.
        let mut replaced = first;
        replaced.push(vec![
            touch(1, TouchPhase::End, far[1]),
            touch(4, TouchPhase::Start, pos2(140.0, 146.0)),
        ]);
        replaced.push(spread([0, 4], [far[0], pos2(140.0, 186.0)]));
        assert_eq!(width(replaced), 600.0);
    }

    #[test]
    fn a_finger_moved_with_another_lifting_in_the_same_pass_does_not_pan() {
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let first = pos2(140.0, 120.0);
        let moved = pos2(140.0, 90.0);
        let mut passes = land(0, first, pos2(140.0, 160.0)).to_vec();
        passes.push(vec![
            touch(0, TouchPhase::Move, moved),
            Event::PointerMoved(moved),
            touch(1, TouchPhase::End, pos2(140.0, 160.0)),
        ]);
        assert_eq!(
            touch_passes(geometry, true, passes.clone()),
            View::default()
        );

        // The finger left down pans again.
        let next = moved + vec2(0.0, 10.0);
        passes.push(vec![
            touch(0, TouchPhase::Move, next),
            Event::PointerMoved(next),
        ]);
        let mut expected = View::default();
        geometry.pan(&mut expected, [0.0, 10.0]);
        assert_ne!(expected, View::default());
        assert_eq!(touch_passes(geometry, true, passes), expected);
    }

    #[test]
    fn surviving_finger_pans_after_the_pointer_disappears() {
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let first = pos2(60.0, 160.0);
        let second = pos2(60.0, 180.0);
        let mut passes = land(0, first, second).to_vec();
        passes.push(vec![
            touch(0, TouchPhase::End, first),
            press(first, false),
            Event::PointerGone,
        ]);
        let next = second + vec2(0.0, 8.0);
        passes.push(vec![
            touch(1, TouchPhase::Move, next),
            Event::PointerMoved(next),
        ]);
        let mut expected = View::default();
        geometry.pan(&mut expected, [0.0, 8.0]);
        assert_eq!(touch_passes(geometry, true, passes), expected);
    }

    #[test]
    fn a_third_finger_over_controls_prevents_video_zoom() {
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let mut passes = land(0, pos2(40.0, 160.0), pos2(60.0, 190.0)).to_vec();
        passes.push(vec![touch(2, TouchPhase::Start, pos2(140.0, 120.0))]);
        passes.push(spread([0, 1], [pos2(30.0, 150.0), pos2(75.0, 210.0)]));
        assert_eq!(touch_passes(geometry, true, passes), View::default());
    }

    #[test]
    fn reused_touch_id_still_pans_as_one_finger() {
        let geometry = Geometry::new(Scale::Fill, [300, 200], [200, 200]).unwrap();
        let point = pos2(20.0, 100.0);
        let passes = vec![
            vec![touch(0, TouchPhase::Start, point)],
            vec![touch(0, TouchPhase::Start, point)],
            vec![touch(0, TouchPhase::Move, point + vec2(0.0, 8.0))],
        ];
        let mut expected = View::default();
        geometry.pan(&mut expected, [0.0, 8.0]);
        assert_eq!(touch_passes(geometry, true, passes), expected);
    }

    fn test_ui() -> Ui {
        let (save, _) = std::sync::mpsc::channel();
        let (inhibition, _) = std::sync::mpsc::channel();
        let access = Access::test("Meeting Room", Pin::parse("048213"));
        let mut settings = Settings::default();
        settings.set_role(Role::Receive);
        Ui::new(|_| false, settings, save, inhibition, access)
    }

    /// A report that the service casts `id` with `status`.
    pub(super) fn active(id: i64, status: &str, decide: fn(i64, Decision)) -> BackgroundCast {
        BackgroundCast::Active {
            id,
            status: crate::sender::Status::Message(status.into()),
            decide,
        }
    }

    fn failed(message: &str) -> BackgroundCast {
        BackgroundCast::Finished {
            id: 0,
            message: message.into(),
            failed: true,
        }
    }

    #[test]
    fn open_menu_grows_with_content_and_available_height() {
        let ctx = egui::Context::default();
        theme(&ctx);
        let menu_height = |height, rows| {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, height));
            let mut popup = Id::NULL;
            for _ in 0..2 {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        popup = ui.next_auto_id().with("popup");
                        if !Popup::is_id_open(&ctx, popup) {
                            Popup::open_id(&ctx, popup);
                        }
                        icon_menu(ui, icon::GEAR_SIX, "Options", |ui| {
                            for index in 0..rows {
                                ui.label(format!("Option {index}"));
                            }
                        });
                    },
                )
                .drop_without_applying_deltas();
            }
            let rect = ctx.memory(|memory| memory.area_rect(popup)).unwrap();
            assert!(screen.contains_rect(rect), "{rect:?} in {screen:?}");
            rect.height()
        };
        let one = menu_height(360.0, 1);
        let many = menu_height(360.0, 40);
        let taller = menu_height(720.0, 40);
        assert!(many > one * 3.0, "{one} -> {many}");
        assert!(taller > many * 1.5, "{many} -> {taller}");
    }

    #[test]
    fn portrait_panel_stays_above_the_mobile_bar() {
        let mut ui = test_ui();
        ui.shell = Shell::Mobile;
        let ctx = egui::Context::default();
        let audio = Audio::new(0.0, true).unwrap();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(320.0, 440.0));
        let bar = Rect::from_min_size(pos2(12.0, 370.0), vec2(90.0, 50.0));
        for _ in 0..2 {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |root| {
                    let panel = ui.panel(root.ctx(), 1.0, &audio, None, Some(bar));
                    assert!(panel.bottom() <= bar.top(), "{panel:?}");
                },
            )
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn controls_float_over_the_video_by_shell_layout_and_fullscreen() {
        let mut ui = test_ui();
        for (shell, layout, fullscreen, immersive) in [
            (Shell::Custom, Layout::Framed, false, false),
            (Shell::Custom, Layout::Immersive, false, true),
            (Shell::Custom, Layout::Framed, true, true),
            (Shell::Native, Layout::Framed, false, false),
            (Shell::Native, Layout::Immersive, false, false),
            (Shell::Native, Layout::Framed, true, true),
            (Shell::Mobile, Layout::Framed, false, true),
        ] {
            ui.shell = shell;
            ui.settings.set_layout(layout);
            for role in [Role::Receive, Role::Cast] {
                ui.role = role;
                // Cast on a desktop always has the header.
                let immersive = immersive && (role == Role::Receive || shell == Shell::Mobile);
                assert_eq!(
                    ui.immersive(fullscreen),
                    immersive,
                    "{shell:?} {layout:?} fullscreen {fullscreen} {role:?}"
                );
            }
        }
    }

    #[test]
    fn the_mobile_bar_hides_when_idle_and_its_tabs_keep_their_place() {
        let (mut ui, sent) = role_ui();
        ui.shell = Shell::Mobile;
        ui.shown = 1.0;
        let size = vec2(320.0, 640.0);
        let ctx = egui::Context::default();
        theme(&ctx);
        let tabs = |ui: &mut Ui| {
            // An area takes a pass to size itself before it shows.
            mobile_pass(&ctx, ui, size, vec![]);
            let (texts, bar, _) = mobile_pass(&ctx, ui, size, vec![]);
            let at = |label| texts.iter().find(|(text, _)| text == label).unwrap().1;
            (at("Receive"), at("Cast"), bar)
        };
        let (receive, cast, bar) = tabs(&mut ui);
        assert!(cast.right() < receive.left());
        // Areas snap to whole pixels.
        assert!((bar.center().x - size.x / 2.0).abs() <= 0.5, "{bar:?}");
        assert_eq!(bar.bottom(), size.y - BAR_MARGIN);
        for status in [Session::Waiting, Session::Active(3)] {
            ui.set_status(session(status));
            ui.last_activity = Instant::now().checked_sub(10 * HIDE_AFTER).unwrap();
            assert!(!ui.awake());
            ui.activity();
            assert!(ui.awake());
            assert_eq!(tabs(&mut ui), (receive, cast, bar), "{status:?}");
        }

        // Tapping Cast in the bar switches roles without moving the tabs.
        ui.set_status(Status::default());
        let button = |pressed| press(cast.center(), pressed);
        mobile_pass(
            &ctx,
            &mut ui,
            size,
            vec![Event::PointerMoved(cast.center()), button(true)],
        );
        mobile_pass(&ctx, &mut ui, size, vec![button(false)]);
        assert_eq!(ui.role, Role::Cast);
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Waiting)));
        ui.yielded(true);
        // Cast keeps the bar shown when idle.
        ui.last_activity = Instant::now().checked_sub(10 * HIDE_AFTER).unwrap();
        assert!(ui.awake());
        let (in_cast, _, cast_bar) = tabs(&mut ui);
        assert_eq!(in_cast, receive);
        assert_eq!(tabs(&mut ui).1, cast);
        // Cast keeps the panel button and the copy button's space.
        assert_eq!(cast_bar, bar);
    }

    #[test]
    fn the_mobile_cast_card_stays_clear_above_the_bar() {
        let mut ui = test_ui();
        ui.shell = Shell::Mobile;
        ui.shown = 1.0;
        ui.role = Role::Cast;
        ui.send.offer_sources();
        let url = "https://[2001:db8::1234:5678]:8443";
        // The address, the paired receiver's sources, and the active cast,
        // each with its last action.
        for (stage, last) in [
            ("address", "Connect"),
            ("source", "Start Sharing"),
            ("active", "Stop"),
        ] {
            match stage {
                "source" => ui.send.pair(url),
                "active" => drop(ui.send.share(url)),
                _ => {}
            }
            for (width, height, fits) in [
                (320.0, 640.0, true),
                (640.0, 320.0, stage != "source"),
                (320.0, 240.0, false),
            ] {
                let ctx = egui::Context::default();
                theme(&ctx);
                let size = vec2(width, height);
                for _ in 0..2 {
                    mobile_pass(&ctx, &mut ui, size, vec![]);
                }
                let (texts, bar, card) = mobile_pass(&ctx, &mut ui, size, vec![]);
                let case = format!("{width}x{height} {stage}");
                assert!(card.top() >= PANEL_MARGIN, "{case}: {card:?}");
                assert!(
                    card.bottom() <= bar.top() - PANEL_MARGIN,
                    "{case}: {card:?} {bar:?}"
                );
                assert!(
                    card.left() >= PANEL_MARGIN && card.right() <= width - PANEL_MARGIN,
                    "{case}: {card:?}"
                );
                if stage == "address" && fits {
                    assert!(texts.iter().any(|(text, _)| text == "Paste"), "{case}");
                }
                let shown = texts.iter().find(|(text, _)| text == last);
                assert_eq!(
                    shown.is_some_and(|(_, rect)| card.contains_rect(*rect)),
                    fits,
                    "{case}: {texts:?}"
                );
                ui.shown = 0.0;
                let (_, _, hidden_card) = mobile_pass(&ctx, &mut ui, size, vec![]);
                assert_eq!(card, hidden_card, "{case}");
                ui.shown = 1.0;
            }
        }
    }

    #[test]
    fn the_expanded_readout_with_cast_stats_fits_small_windows_and_phones() {
        use crate::media::stats::{CastStats, Track};
        let ctx = egui::Context::default();
        theme(&ctx);
        let track = |codec: &str| {
            Some(Track {
                codec: codec.into(),
                lost: Some(12_345_678),
                jitter: Some(Duration::from_millis(1234)),
            })
        };
        let mut stats = Stats::default();
        stats.cast = Some(CastStats {
            bytes: 1_234_000_000,
            bitrate: Some(12_300_000),
            video: track("VP8"),
            audio: track("Opus"),
            ..CastStats::default()
        });
        let mut settings = Settings::default();
        settings.set_breakdown(true);
        settings.set_audio_breakdown(true);
        let audio = Readings {
            available: true,
            ..Readings::default()
        };
        let mode = VideoFormat {
            pixel: crate::decode::PixelFormat::I420,
            width: 1920,
            height: 1080,
        };
        for (size, graphs) in [
            (vec2(640.0, 360.0), 1),
            (vec2(640.0, 720.0), 2),
            (vec2(360.0, 640.0), 2),
            (vec2(320.0, 568.0), 2),
        ] {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, size);
            let input = || egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let pass = || {
                ctx.run_ui(input(), |_| {
                    readout(&ctx, HEADER_HEIGHT, mode, &stats, &audio, &settings);
                })
            };
            pass().drop_without_applying_deltas();
            let texts = visible_texts(pass());
            let shown = |name| texts.iter().filter(|(text, _)| text == name).count();
            assert_eq!(shown("1.2 GB, 12.3 Mbit/s"), 1);
            // Each name also labels a row of figures.
            assert_eq!(shown("Local Playback"), 2);
            assert_eq!(shown("Frame Time"), graphs);
            let rect = ctx.memory(|memory| memory.area_rect(Id::unique("readout")));
            let rect = rect.unwrap();
            assert!(screen.contains_rect(rect), "{size}: {rect:?}");
            for name in ["VP8", "Opus"] {
                let name = format!("{name}, 12345678 lost, 1234.0 ms jitter");
                let (_, value) = texts.iter().find(|(text, _)| *text == name).unwrap();
                assert!(rect.contains_rect(*value), "{size}: {value:?}");
                for (text, other) in &texts {
                    assert!(
                        other == value || !other.intersects(*value),
                        "{size}: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_cast_readout_shows_a_placeholder_until_the_first_figures() {
        use crate::media::stats::CastStats;
        let ctx = egui::Context::default();
        let mut ui = test_ui();
        ui.settings.set_stats(true);
        drop(ui.send.share("https://192.0.2.7:8443"));
        let (shown, _) = card_pass(&ctx, &mut ui, 320.0, 568.0);
        let names: Vec<_> = shown.iter().map(|(text, _)| text.as_str()).collect();
        assert!(names.ends_with(&["Media Sent", "-"]), "{names:?}");
        ui.send
            .progress(crate::sender::Status::Stats(Box::new(CastStats {
                bytes: 1500,
                ..CastStats::default()
            })));
        let (shown, rect) = card_pass(&ctx, &mut ui, 320.0, 568.0);
        let at = |name| shown.iter().find(|(text, _)| text == name).unwrap().1;
        let (label, value) = (at("Media Sent"), at("1.5 kB"));
        assert!(value.left() > label.right() && rect.contains_rect(value));
    }

    #[test]
    fn cast_options_show_in_the_desktop_header_and_the_mobile_panel() {
        let mut ui = test_ui();
        ui.role = Role::Cast;
        let audio = Audio::new(0.0, true).unwrap();
        let ctx = egui::Context::default();
        theme(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(320.0, 640.0));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |root| {
                ui.panel(root.ctx(), 1.0, &audio, None, None);
            });
            texts = visible_texts(output);
        }
        let names: Vec<_> = texts.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(names, ["Options", "Show Stats", "Keep Screen Awake"]);

        // The header's Options menu ends the row after the tabs.
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(960.0, 400.0));
        let mut pass = |events| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut menus = Rect::NOTHING;
            let output = ctx.run_ui(input, |root| menus = ui.header_menus(root, &audio, None));
            (visible_texts(output), menus)
        };
        let (texts, menus) = pass(vec![]);
        assert!(!texts.iter().any(|(text, _)| text == "Show Stats"));
        let options = pos2(menus.right() - 10.0, menus.center().y);
        pass(vec![Event::PointerMoved(options), press(options, true)]);
        pass(vec![press(options, false)]);
        let (texts, _) = pass(vec![]);
        let names: Vec<_> = texts.iter().map(|(text, _)| text.as_str()).collect();
        for name in ["Show Stats", "Keep Screen Awake"] {
            assert!(names.contains(&name), "{names:?}");
        }
        assert!(!names.contains(&"Playback"), "{names:?}");
    }

    #[test]
    fn cast_stats_fit_beside_or_below_the_card_and_scroll_with_it() {
        use crate::media::stats::{CastStats, Encoded, Track};
        let stats = CastStats {
            bytes: 1_234_000,
            bitrate: Some(4_500_000),
            encoded: Some(Encoded {
                width: 1920,
                height: 1080,
                frames_per_second: Some(60),
            }),
            video: Some(Track {
                codec: "VP8".into(),
                lost: Some(0),
                jitter: Some(Duration::from_millis(1)),
            }),
            audio: Some(Track {
                codec: "Opus".into(),
                lost: Some(0),
                jitter: Some(Duration::from_millis(1)),
            }),
            round_trip: Some(Duration::from_millis(3)),
        };
        let audio = Audio::new(0.0, true).unwrap();
        for (shell, size, top, beside) in [
            (Shell::Custom, vec2(640.0, 360.0), HEADER_HEIGHT, false),
            (Shell::Custom, vec2(1280.0, 720.0), HEADER_HEIGHT, true),
            (Shell::Mobile, vec2(320.0, 640.0), 0.0, false),
            (Shell::Mobile, vec2(800.0, 360.0), 0.0, true),
        ] {
            let mut ui = test_ui();
            ui.shell = shell;
            ui.role = Role::Cast;
            ui.settings.set_stats(true);
            ui.panel = top == 0.0;
            drop(ui.send.share("https://192.0.2.7:8443"));
            ui.send
                .progress(crate::sender::Status::Stats(Box::new(stats.clone())));
            let ctx = egui::Context::default();
            theme(&ctx);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, size);
            let mut pass = |events| {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                let mut panel = Rect::NOTHING;
                let output = ctx.run_ui(input, |root| {
                    if top > 0.0 {
                        root.add_space(top);
                    } else {
                        panel = ui.panel(root.ctx(), 1.0, &audio, None, None);
                    }
                    ui.cast_card(root, top == 0.0);
                });
                (visible_texts(output), panel)
            };
            pass(vec![]);
            pass(vec![]);
            let (texts, panel) = pass(vec![]);
            let group = card_rect(&ctx);
            let at = |name| texts.iter().find(|(text, _)| text == name).unwrap().1;
            let stop = at("Stop");
            let media = at("Media Sent");
            let bottom = if top == 0.0 {
                size.y - BAR_MARGIN - BAR_HEIGHT
            } else {
                size.y
            };
            assert!((group.center().x - screen.center().x).abs() <= 1.0);
            assert!((group.center().y - (top + bottom) / 2.0).abs() <= 1.0);
            assert!(group.contains_rect(stop), "{size:?}: {texts:?}");
            if beside {
                assert!(media.left() > stop.right());
                assert!(media.top() < stop.top());
            } else {
                assert!(media.top() > stop.bottom());
            }
            assert!(group.bottom() <= bottom);
            if top == 0.0 && beside {
                assert!(panel.intersects(media));
                assert_eq!(
                    ctx.layer_id_at(media.center()).map(|layer| layer.id),
                    Some(Id::unique("panel"))
                );
            }
            if !beside && top > 0.0 {
                assert!(
                    !texts.iter().any(|(text, _)| text == "Network RTT"),
                    "{texts:?}"
                );
                pass(vec![
                    Event::PointerMoved(group.center()),
                    Event::MouseWheel {
                        unit: MouseWheelUnit::Point,
                        delta: vec2(0.0, -200.0),
                        phase: TouchPhase::Move,
                        source: MouseWheelSource::Unknown,
                        modifiers: Modifiers::NONE,
                    },
                ]);
                let (after, _) = pass(vec![]);
                let at = |name| after.iter().find(|(text, _)| text == name).unwrap().1;
                assert!(at("Stop").top() < stop.top());
                assert!(group.contains_rect(at("Network RTT")), "{after:?}");
            } else {
                assert!(group.contains_rect(at("Network RTT")));
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn startup_defaults_to_cast_and_restores_the_saved_role() {
        let (commands, sent) = mpsc::channel();
        let (save, saved) = mpsc::channel();
        let open = |settings| {
            let commands = commands.clone();
            Ui::new(
                move |command| commands.send(command).is_ok(),
                settings,
                save.clone(),
                mpsc::channel().0,
                Access::test("Meeting Room", None),
            )
        };
        let mut ui = open(toml::from_str("volume = 0.5").unwrap());
        assert_eq!(ui.role, Role::Cast);
        assert!(sent.try_recv().is_err());
        assert!(card_text(&mut ui, 960.0, 540.0).contains(&"Checking capture sources".into()));

        assert!(saved.try_recv().is_err());
        let mut expected = ui.settings.clone();
        ui.select_role(Role::Cast);
        expected.set_role(Role::Cast);
        assert_eq!(saved.try_recv().unwrap(), expected);

        ui.select_role(Role::Receive);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));
        let config = toml::to_string(&saved.try_recv().unwrap()).unwrap();
        let ui = open(toml::from_str(&config).unwrap());
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(ui.settings.volume(), 0.5);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));
        assert!(saved.try_recv().is_err());
    }

    #[test]
    fn casting_from_the_immersive_layout_frames_the_window() {
        let (mut ui, _sent) = role_ui();
        let (save, saved) = mpsc::channel();
        ui.save = save;
        ui.shell = Shell::Custom;
        ui.settings.set_layout(Layout::Immersive);
        // A rejected switch returns to Receive without overwriting the saved layout.
        ui.select_role(Role::Cast);
        assert_eq!(ui.role, Role::Cast);
        assert!(!ui.immersive(false));
        assert!(saved.try_recv().is_err());
        ui.yielded(false);
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(ui.settings.layout(), Layout::Immersive);
        assert!(saved.try_recv().is_err());
        // An accepted switch saves Framed as the layout.
        ui.select_role(Role::Cast);
        ui.yielded(true);
        assert_eq!(ui.role, Role::Cast);
        assert_eq!(ui.settings.layout(), Layout::Framed);
        let settings = saved.try_recv().unwrap();
        assert_eq!(
            (settings.role(), settings.layout()),
            (Role::Cast, Layout::Framed)
        );
        ui.select_role(Role::Receive);
        assert_eq!(saved.try_recv().unwrap().role(), Role::Receive);
        ui.select_role(Role::Cast);
        ui.yielded(true);
        assert_eq!(saved.try_recv().unwrap().role(), Role::Cast);
        assert!(saved.try_recv().is_err());
    }

    #[test]
    fn choosing_balanced_saves_the_default_playback_mode() {
        let (mut ui, saved) = saving_ui();
        let mut expected = ui.settings.clone();
        let audio = Audio::new(1.0, false).unwrap();
        let ctx = egui::Context::default();
        let mut pass = |events| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            texts_of(ctx.run_ui(input, |root| ui.playback(root, &audio, OPTIONS_WIDTH)))
        };
        let balanced = pass(vec![])
            .into_iter()
            .find(|(text, _)| text == "Balanced")
            .unwrap()
            .1
            .center();
        assert!(saved.try_recv().is_err());
        pass(vec![Event::PointerMoved(balanced), press(balanced, true)]);
        pass(vec![press(balanced, false)]);
        expected.set_playback(PlaybackMode::Balanced);
        assert_eq!(saved.try_recv().unwrap(), expected);
    }

    #[test]
    fn volume_saves_on_release_mute_and_when_the_slider_disappears_during_a_drag() {
        let mut ui = test_ui();
        ui.set_status(Status {
            session: Session::Active(7),
            ..Default::default()
        });
        let (save, changes) = mpsc::channel();
        ui.save = save;
        let mut expected = ui.settings.clone();
        let audio = Audio::new(ui.settings.volume(), false).unwrap();
        let ctx = egui::Context::default();
        let mut pass = |events, enabled: Option<bool>| {
            let mut area = Rect::NOTHING;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 60.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |root| {
                area = root
                    .horizontal(|root| {
                        if let Some(enabled) = enabled {
                            ui.audio_controls(root, &audio, VOLUME_WIDTH, !enabled);
                        }
                    })
                    .response
                    .rect;
                ui.finish_volume_pass();
            })
            .drop_without_applying_deltas();
            area
        };
        let enabled = Some(true);
        let disabled = Some(false);
        let area = pass(vec![], enabled);
        let point = |offset| pos2(area.left() + offset, area.center().y);
        let start = point(65.0);
        let end = point(100.0);
        let full = area.right_center();
        pass(vec![Event::PointerMoved(end), press(end, true)], enabled);
        pass(vec![Event::PointerMoved(full)], enabled);
        assert!(changes.try_recv().is_err());
        pass(vec![press(full, false)], enabled);
        expected.set_volume(1.0);
        assert_eq!(changes.try_recv().unwrap(), expected);

        pass(
            vec![Event::PointerMoved(start), press(start, true)],
            enabled,
        );
        pass(vec![Event::PointerMoved(end)], enabled);
        assert!(changes.try_recv().is_err());
        pass(vec![press(end, false)], enabled);
        let volume = changes.try_recv().unwrap().volume();
        assert!(volume > 0.0 && volume < 1.0);
        assert!(changes.try_recv().is_err());

        let mute = point(15.0);
        pass(vec![Event::PointerMoved(mute), press(mute, true)], enabled);
        pass(vec![press(mute, false)], enabled);
        assert!(changes.try_recv().unwrap().muted());
        pass(vec![press(mute, true)], disabled);
        pass(vec![press(mute, false)], disabled);
        pass(vec![], enabled);
        pass(vec![Event::PointerMoved(end), press(end, true)], enabled);
        pass(vec![Event::PointerMoved(start)], enabled);
        assert!(changes.try_recv().is_err());
        pass(vec![], None);
        let saved = changes.try_recv().unwrap();
        assert!(saved.volume() < volume);
        assert!(!saved.muted());
        pass(vec![press(start, false)], None);
        assert!(changes.try_recv().is_err());

        pass(vec![], enabled);
        pass(vec![Event::PointerMoved(end), press(end, true)], enabled);
        assert!(changes.try_recv().is_err());
        ui.set_status(Status::default());
        assert_eq!(changes.try_recv().unwrap().volume(), volume);
    }

    #[test]
    fn disconnect_sends_the_displayed_session_id() {
        for (session, button, expected) in [
            (Session::Active(56), "Disconnect", Command::Disconnect(56)),
            (Session::Active(78), "Disconnect", Command::Disconnect(78)),
        ] {
            let mut ui = test_ui();
            let (commands, requests) = mpsc::channel();
            ui.send_command = Box::new(move |command| commands.send(command).is_ok());
            ui.set_status(Status {
                session,
                ..Default::default()
            });
            let ctx = egui::Context::default();
            let mut pass = |events| {
                let input = egui::RawInput {
                    events,
                    ..Default::default()
                };
                ctx.run_ui(input, |root| ui.receiver(root))
            };
            let output = pass(vec![]);
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == button => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .unwrap();
            output.drop_without_applying_deltas();
            pass(vec![Event::PointerMoved(pos), press(pos, true)]).drop_without_applying_deltas();
            pass(vec![press(pos, false)]).drop_without_applying_deltas();
            assert_eq!(requests.try_recv(), Ok(expected));
            assert!(requests.try_recv().is_err());
        }
    }

    /// A `test_ui` whose receiver commands the returned channel collects.
    pub(super) fn role_ui() -> (Ui, mpsc::Receiver<Command>) {
        let mut ui = test_ui();
        ui.observed = true;
        let (commands, sent) = mpsc::channel();
        ui.send_command = Box::new(move |command| commands.send(command).is_ok());
        (ui, sent)
    }

    fn session(session: Session) -> Status {
        Status {
            session,
            ..Default::default()
        }
    }

    fn confirm_pass(
        ctx: &egui::Context,
        ui: &mut Ui,
        screen: Rect,
        events: Vec<Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |root| {
            if let Some(confirm) = ui.confirm {
                ui.confirm_dialog(root.ctx(), 0.0, confirm);
            }
        })
    }

    #[test]
    fn confirmations_name_the_choice_and_put_the_way_back_first() {
        for (confirm, title, keep_label, proceed_label) in [
            (
                Confirm::StopCast,
                "Stop Casting?",
                "Keep Casting",
                "Stop and Receive",
            ),
            (
                Confirm::EndSession(Session::Active(5)),
                "Disconnect the Sender?",
                "Keep Receiving",
                "Disconnect and Cast",
            ),
        ] {
            let ctx = egui::Context::default();
            theme(&ctx);
            ctx.all_styles_mut(|style| style.animation_time = 0.0);
            let mut ui = test_ui();
            ui.confirm = Some(confirm);
            for (width, height, stacked, font_size, settle_passes) in [
                (220.0, 640.0, true, None, 2),
                (390.0, 844.0, false, None, 2),
                (220.0, 640.0, true, None, 2),
                // Inspect the first side-by-side frame after widening the
                // stacked dialog.
                (960.0, 540.0, false, None, 0),
                (768.0, 1024.0, false, None, 2),
                (320.0, 180.0, true, None, 2),
                (320.0, 360.0, true, Some(22.0), 2),
            ] {
                let case = format!("{confirm:?} at {width}x{height}, font size {font_size:?}");
                if let Some(size) = font_size {
                    ctx.all_styles_mut(|style| {
                        style
                            .text_styles
                            .insert(TextStyle::Body, FontId::proportional(size));
                        style
                            .text_styles
                            .insert(TextStyle::Button, FontId::proportional(size));
                    });
                }
                let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(width, height));
                for _ in 0..settle_passes {
                    confirm_pass(&ctx, &mut ui, screen, vec![]).drop_without_applying_deltas();
                }
                let output = confirm_pass(&ctx, &mut ui, screen, vec![]);
                let fills: Vec<_> = output
                    .shapes
                    .iter()
                    .flat_map(|shape| match &shape.shape {
                        egui::Shape::Vec(shapes) => shapes.as_slice(),
                        shape => std::slice::from_ref(shape),
                    })
                    .filter_map(|shape| match shape {
                        egui::Shape::Rect(rect) => Some((rect.fill, rect.rect)),
                        _ => None,
                    })
                    .collect();
                let popup = fills
                    .iter()
                    .find_map(|&(fill, rect)| (fill == RAISED).then_some(rect))
                    .unwrap_or_else(|| panic!("{case}: missing popup frame"));
                assert!(
                    screen.contains_rect(popup),
                    "{case}: popup exceeds the screen"
                );
                assert!(
                    popup.center().distance(screen.center()) <= 1.0,
                    "{case}: confirmation is off center at {:?}",
                    popup.center()
                );
                assert!(popup.width() <= DIALOG_WIDTH, "{case}");
                if height < 200.0 {
                    // Too short for the dialog, which scrolls inside the
                    // screen.
                    output.drop_without_applying_deltas();
                    continue;
                }
                let [title, message, keep, proceed] =
                    [Some(title), None, Some(keep_label), Some(proceed_label)].map(|label| {
                        let (text, clip) = output
                            .shapes
                            .iter()
                            .filter_map(|shape| match &shape.shape {
                                egui::Shape::Text(text) => Some((text, shape.clip_rect)),
                                _ => None,
                            })
                            .find(|(text, _)| match label {
                                Some(label) => text.galley.text() == label,
                                None => text.galley.text().starts_with("Switching to"),
                            })
                            .unwrap_or_else(|| panic!("{case}: missing {label:?}"));
                        let ink = text.visual_bounding_rect();
                        assert!(
                            !text.galley.elided
                                && popup.contains_rect(ink)
                                && clip.contains_rect(ink),
                            "{case}: clipped {}",
                            text.galley.text()
                        );
                        text.galley.rect.translate(text.pos.to_vec2())
                    });
                assert_eq!(title.left(), message.left(), "{case}: text edge");
                assert!(title.bottom() <= message.top(), "{case}: title first");
                let button = |label: Rect| {
                    fills
                        .iter()
                        .find(|(fill, rect)| {
                            ![RAISED, Color32::TRANSPARENT].contains(fill)
                                && popup.contains_rect(*rect)
                                && rect.contains_rect(label)
                        })
                        .copied()
                        .unwrap_or_else(|| panic!("{case}: unfilled action"))
                };
                let ((keep_fill, keep), (proceed_fill, proceed)) = (button(keep), button(proceed));
                assert_eq!(proceed_fill, DANGER, "{case}: ending the share is red");
                assert_ne!(keep_fill, DANGER, "{case}: the way back is not");
                assert!(message.bottom() < keep.top().min(proceed.top()), "{case}");
                // The actions end at the text's far edge.
                let inner = popup.shrink(DIALOG_PADDING + BORDER.width);
                assert!((proceed.right() - inner.right()).abs() <= 1.0, "{case}");
                assert!((proceed.bottom() - inner.bottom()).abs() <= 1.0, "{case}");
                if stacked {
                    assert_eq!(keep.x_range(), proceed.x_range(), "{case}: full width");
                    assert_eq!(keep.left(), title.left(), "{case}: full width");
                    assert!(keep.bottom() < proceed.top(), "{case}: action order");
                } else {
                    assert_eq!(keep.top(), proceed.top(), "{case}: adjacent alignment");
                    assert!(keep.right() < proceed.left(), "{case}: action order");
                }
                output.drop_without_applying_deltas();
            }
        }
    }

    /// Shows the confirmation dialog and presses the button labelled `label`.
    fn answer(ui: &mut Ui, label: &str) {
        let ctx = egui::Context::default();
        theme(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(220.0, 640.0));
        let pass = |ui: &mut Ui, events| confirm_pass(&ctx, ui, screen, events);
        let mut pos = None;
        for _ in 0..2 {
            let output = pass(ui, vec![]);
            pos = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            });
            output.drop_without_applying_deltas();
        }
        let pos = pos.unwrap_or_else(|| panic!("no {label}"));
        pass(ui, vec![Event::PointerMoved(pos), press(pos, true)]).drop_without_applying_deltas();
        pass(ui, vec![press(pos, false)]).drop_without_applying_deltas();
    }

    #[test]
    fn casting_ends_only_the_incoming_session_the_viewer_confirmed() {
        let (mut ui, sent) = role_ui();
        ui.select_role(Role::Cast);
        assert_eq!(ui.role, Role::Cast);
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Waiting)));
        // The setup waits for the listener to shut down.
        assert_eq!(card_text(&mut ui, 960.0, 540.0), ["Stopping the receiver"]);
        ui.select_role(Role::Receive);
        assert_eq!(ui.role, Role::Cast);
        ui.yielded(true);
        assert!(card_text(&mut ui, 960.0, 540.0).contains(&"Checking capture sources".into()));
        ui.select_role(Role::Receive);
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));

        ui.set_status(session(Session::Active(5)));
        ui.select_role(Role::Cast);
        assert_eq!(ui.confirm, Some(Confirm::EndSession(Session::Active(5))));
        answer(&mut ui, "Keep Receiving");
        assert_eq!((ui.role, ui.confirm), (Role::Receive, None));
        assert!(sent.try_recv().is_err());

        // A replacement sender closes the dialog instead of inheriting it.
        ui.select_role(Role::Cast);
        ui.set_status(session(Session::Active(6)));
        assert_eq!(ui.confirm, None);
        ui.select_role(Role::Cast);
        answer(&mut ui, "Disconnect and Cast");
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Active(6))));
        ui.set_status(Status::default());
        ui.yielded(true);
        assert_eq!((ui.role, ui.yielding), (Role::Cast, None));
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn a_receiver_that_kept_a_new_sender_returns_to_receive_without_retrying() {
        let (mut ui, sent) = role_ui();
        ui.set_status(session(Session::Active(6)));
        ui.select_role(Role::Cast);
        answer(&mut ui, "Keep Receiving");
        assert_eq!((ui.role, ui.confirm), (Role::Receive, None));
        assert_eq!(ui.session(), Session::Active(6));
        assert!(sent.try_recv().is_err());

        ui.select_role(Role::Cast);
        answer(&mut ui, "Disconnect and Cast");
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Active(6))));
        // Statuses from before the receiver answers, whether stale or showing
        // the session replaced, change nothing on their own.
        for status in [Session::Active(6), Session::Active(7)] {
            ui.set_status(session(status));
            assert_eq!(
                (ui.role, ui.yielding),
                (Role::Cast, Some(Session::Active(6)))
            );
        }
        ui.yielded(false);
        assert_eq!(
            (ui.role, ui.yielding, ui.confirm),
            (Role::Receive, None, None)
        );
        // An answer nobody waits for changes nothing either.
        ui.yielded(true);
        assert_eq!(ui.role, Role::Receive);
        ui.set_status(session(Session::Active(7)));
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn casting_proceeds_when_the_receiver_channel_is_already_closed() {
        let (mut ui, sent) = role_ui();
        drop(sent);

        ui.select_role(Role::Cast);

        assert_eq!((ui.role, ui.yielding), (Role::Cast, None));
        assert!(card_text(&mut ui, 960.0, 540.0).contains(&"Checking capture sources".into()));
    }

    #[test]
    fn a_confirmation_dismisses_on_backdrop_and_tab_reaches_the_way_back_first() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static STOPPED: AtomicI64 = AtomicI64::new(0);
        let (mut ui, sent) = role_ui();
        ui.observed = false;
        ui.set_background(active(41, "Sharing", |id, decision| {
            if matches!(decision, Decision::EndCast) {
                STOPPED.store(id, Ordering::SeqCst);
            }
        }));
        ui.select_role(Role::Receive);
        assert_eq!(ui.confirm, Some(Confirm::StopCast));

        let ctx = egui::Context::default();
        theme(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(220.0, 640.0));
        let pass = |ui: &mut Ui, events| {
            confirm_pass(&ctx, ui, screen, events).drop_without_applying_deltas();
        };
        for _ in 0..2 {
            pass(&mut ui, vec![]);
        }
        let backdrop = screen.min + vec2(1.0, 1.0);
        pass(
            &mut ui,
            vec![Event::PointerMoved(backdrop), press(backdrop, true)],
        );
        pass(&mut ui, vec![press(backdrop, false)]);
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        assert!(ui.send.casting() && !ui.send.stopping());
        assert_eq!(STOPPED.load(Ordering::SeqCst), 0);
        assert!(sent.try_recv().is_err());

        let keys = |ui: &mut Ui, keys: &[egui::Key]| {
            for &key in keys {
                pass(
                    ui,
                    vec![Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                );
            }
        };
        // Nothing has focus at first, so Enter alone does nothing, and the
        // first Tab lands on the way back.
        ui.select_role(Role::Receive);
        assert_eq!(ui.confirm, Some(Confirm::StopCast));
        keys(&mut ui, &[egui::Key::Enter]);
        assert_eq!(ui.confirm, Some(Confirm::StopCast));
        keys(&mut ui, &[egui::Key::Tab, egui::Key::Enter]);
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        assert_eq!(STOPPED.load(Ordering::SeqCst), 0);

        // A pass without the dialog lets go of its focus, and the reopened
        // dialog takes a pass to place itself.
        pass(&mut ui, vec![]);
        ui.select_role(Role::Receive);
        pass(&mut ui, vec![]);
        keys(&mut ui, &[egui::Key::Tab, egui::Key::Tab, egui::Key::Enter]);
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        assert_eq!(STOPPED.load(Ordering::SeqCst), 41);
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn a_confirmation_leaves_the_header_to_the_pointer_but_not_to_tab() {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, 360.0));
        let below = screen.with_min_y(HEADER_HEIGHT);
        let header = Rect::from_min_size(pos2(600.0, 5.0), vec2(30.0, 30.0));
        let body = Rect::from_min_size(pos2(5.0, 320.0), vec2(30.0, 30.0));
        let ctx = egui::Context::default();
        theme(&ctx);
        let mut ui = test_ui();
        ui.role = Role::Cast;
        let _decisions = ui.send.share("https://192.0.2.24:62374");
        ui.confirm = Some(Confirm::StopCast);
        let pass = |ui: &mut Ui, events| {
            let mut clicked = [false; 2];
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |root| {
                for (rect, clicked) in [header, body].into_iter().zip(&mut clicked) {
                    *clicked = root.put(rect, Button::new("")).clicked();
                }
                if let Some(confirm) = ui.confirm {
                    ui.confirm_dialog(root.ctx(), HEADER_HEIGHT, confirm);
                }
            });
            (clicked, visible_texts(output))
        };
        pass(&mut ui, vec![]);
        let (_, texts) = pass(&mut ui, vec![]);
        // The question names the receiver the app knows.
        let message = "Switching to Receive ends the cast to 192.0.2.24:62374.";
        assert!(texts.iter().any(|(text, _)| text == message), "{texts:?}");
        let dialog = ctx
            .memory(|memory| memory.area_rect(Id::unique("confirm")))
            .unwrap();
        assert!(dialog.center().distance(below.center()) <= 1.0);

        let click = |ui: &mut Ui, pos| {
            pass(ui, vec![Event::PointerMoved(pos)]);
            pass(ui, vec![press(pos, true)]);
            pass(ui, vec![press(pos, false)]).0
        };
        assert_eq!(click(&mut ui, header.center()), [true, false]);
        assert_eq!(ui.confirm, Some(Confirm::StopCast));
        for tabs in 1..=3 {
            pass(
                &mut ui,
                vec![Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
            );
            pass(&mut ui, vec![]);
            let focused = ctx
                .memory(|memory| memory.focused())
                .and_then(|id| ctx.read_response(id));
            assert!(
                focused.is_none_or(|focused| dialog.contains_rect(focused.rect)),
                "{tabs} tabs"
            );
        }
        // A click on the backdrop keeps the cast and reaches nothing below.
        assert_eq!(click(&mut ui, body.center()), [false, false]);
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        assert!(!ui.send.stopping());
    }

    #[test]
    fn receiving_waits_for_a_confirmed_stop_of_the_cast() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static STOPPED: AtomicI64 = AtomicI64::new(0);
        let stop = |id, decision| {
            if matches!(decision, Decision::EndCast) {
                STOPPED.store(id, Ordering::SeqCst);
            }
        };
        let (mut ui, sent) = role_ui();
        // A service cast the receiver did not start takes Cast only from an
        // idle receiver.
        ui.set_background(active(41, "Sharing", stop));
        assert_eq!(ui.role, Role::Cast);
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Waiting)));
        ui.yielded(true);

        ui.select_role(Role::Receive);
        assert_eq!(ui.confirm, Some(Confirm::StopCast));
        answer(&mut ui, "Keep Casting");
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        assert_eq!(STOPPED.load(Ordering::SeqCst), 0);

        ui.select_role(Role::Receive);
        answer(&mut ui, "Stop and Receive");
        assert_eq!(STOPPED.load(Ordering::SeqCst), 41);
        assert_eq!(ui.role, Role::Cast);
        // The stop cannot be taken back, so Receive waits without asking.
        ui.select_role(Role::Receive);
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
        // The service reports progress until the projection is released.
        ui.set_background(active(41, "Stopping", stop));
        ui.select_role(Role::Receive);
        assert_eq!(ui.confirm, None);
        assert!(sent.try_recv().is_err());
        ui.set_background(BackgroundCast::Idle);
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));

        // Pressing Cast while the stop winds down stays in Cast.
        ui.set_background(active(42, "Sharing", stop));
        sent.try_recv().unwrap();
        ui.yielded(true);
        ui.select_role(Role::Receive);
        answer(&mut ui, "Stop and Receive");
        ui.select_role(Role::Cast);
        ui.set_background(BackgroundCast::Idle);
        assert_eq!(ui.role, Role::Cast);
        assert!(!ui.send.busy());
        assert!(sent.try_recv().is_err());

        // A cast that ends while the viewer decides closes the question.
        ui.set_background(active(43, "Sharing", stop));
        ui.select_role(Role::Receive);
        ui.set_background(failed("Screen sharing service closed"));
        assert_eq!((ui.role, ui.confirm), (Role::Cast, None));
    }

    #[test]
    fn the_receiver_waits_for_the_first_report_on_the_service() {
        let stop = |_, _| {};
        // Cast waits to check sources until the service reports that it is idle.
        let (mut ui, sent) = role_ui();
        ui.observed = false;
        ui.role = Role::Cast;
        ui.settings.set_role(Role::Cast);
        assert!(!ui.browsing_nearby());
        assert!(!ui.can_select_role());
        ui.set_background(BackgroundCast::Idle);
        assert!(card_text(&mut ui, 960.0, 540.0).contains(&"Checking capture sources".into()));
        assert!(sent.try_recv().is_err());

        // Reattaching to a running cast keeps the receiver off.
        let (mut ui, sent) = role_ui();
        ui.observed = false;
        ui.set_background(active(7, "Sharing", stop));
        assert_eq!((ui.role, ui.yielding), (Role::Cast, None));
        assert!(sent.try_recv().is_err());
        ui.set_background(active(7, "Sharing", stop));
        assert!(sent.try_recv().is_err());
        ui.select_role(Role::Receive);
        answer(&mut ui, "Stop and Receive");
        assert!(sent.try_recv().is_err());
        ui.set_background(BackgroundCast::Idle);
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));

        // An idle service starts the receiver once.
        let (mut ui, sent) = role_ui();
        ui.observed = false;
        ui.set_background(BackgroundCast::Idle);
        assert_eq!(ui.role, Role::Receive);
        assert_eq!(sent.try_recv(), Ok(Command::Receive));
        ui.set_background(BackgroundCast::Idle);
        assert!(sent.try_recv().is_err());

        // A new local cast cannot consume the initial service observation.
        let (mut ui, sent) = role_ui();
        ui.observed = false;
        ui.select_role(Role::Cast);
        assert_eq!((ui.role, ui.yielding), (Role::Receive, None));
        assert!(sent.try_recv().is_err());
        ui.set_background(failed("Screen sharing service closed"));
        assert_eq!(sent.try_recv(), Ok(Command::Receive));
        ui.select_role(Role::Cast);
        assert_eq!(sent.try_recv(), Ok(Command::Cast(Session::Waiting)));
    }

    #[test]
    fn the_cast_header_leaves_the_space_after_the_tabs_to_the_window() {
        let mut ui = test_ui();
        ui.role = Role::Cast;
        let audio = Audio::new(0.0, true).unwrap();
        let ctx = egui::Context::default();
        let header = Rect::from_min_size(egui::Pos2::ZERO, vec2(960.0, HEADER_HEIGHT));
        let mut menus = Rect::NOTHING;
        for _ in 0..2 {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(header),
                    ..Default::default()
                },
                |root| menus = ui.header_menus(root, &audio, None),
            )
            .drop_without_applying_deltas();
        }
        assert!(menus.width() > 80.0 && menus.right() < 200.0, "{menus:?}");
        ui.title_bar = Some((header, [menus, Rect::NOTHING]));
        assert!(!ui.on_title_bar(menus.center()));
        assert!(ui.on_title_bar(pos2(480.0, HEADER_HEIGHT / 2.0)));
    }

    #[test]
    fn the_cast_card_fits_its_form_and_scrolls_only_when_short() {
        let mut ui = test_ui();
        ui.role = Role::Cast;
        ui.send.offer_sources();
        for (width, height, fits, last) in [
            (960.0, 580.0, true, "Connect"),
            (320.0, 640.0, true, "Connect"),
            (960.0, 580.0, true, "Start Sharing"),
            (320.0, 640.0, true, "Start Sharing"),
            (320.0, 180.0, false, "Start Sharing"),
        ] {
            if last == "Start Sharing" {
                ui.send.pair("https://192.0.2.24:8443");
            }
            let ctx = egui::Context::default();
            // The card first shows a single line while the receiver stops,
            // and then grows to the form.
            ui.yielding = Some(Session::Waiting);
            card_pass(&ctx, &mut ui, width, height);
            ui.yielding = None;
            let (texts, card) = card_pass(&ctx, &mut ui, width, height);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(width, height));
            let below = Rect::from_min_max(pos2(0.0, HEADER_HEIGHT), screen.max);
            assert!(below.contains_rect(card), "{width}x{height}: {card:?}");
            let shown = texts.iter().find(|(text, _)| text == last);
            assert_eq!(
                shown.is_some_and(|(_, rect)| card.contains_rect(*rect)),
                fits,
                "{width}x{height} {last}: {texts:?}"
            );
        }
    }

    /// Draws the cast card below a header in a window of the given size for a
    /// few passes, returning the visible texts and the card's rect.
    fn card_pass(
        ctx: &egui::Context,
        ui: &mut Ui,
        width: f32,
        height: f32,
    ) -> (Vec<(String, Rect)>, Rect) {
        theme(ctx);
        let mut result = (Vec::new(), Rect::NOTHING);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, height))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |root| {
                root.allocate_space(vec2(width, HEADER_HEIGHT));
                ui.cast_card(root, false);
            });
            result = (visible_texts(output), card_rect(ctx));
        }
        result
    }

    /// Draws the mobile bar, and the cast card in Cast, for one pass in a
    /// window of `size`, returning the visible texts, the bar, and the card.
    fn mobile_pass(
        ctx: &egui::Context,
        ui: &mut Ui,
        size: egui::Vec2,
        events: Vec<Event>,
    ) -> (Vec<(String, Rect)>, Rect, Rect) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        };
        let mut bar = Rect::NOTHING;
        let output = ctx.run_ui(input, |root| {
            if ui.shown > 0.0 {
                bar = ui.bar(root.ctx(), false, |_, _| unreachable!("no window controls"));
            }
            if ui.role == Role::Cast {
                ui.cast_card(root, true);
            }
        });
        (visible_texts(output), bar, card_rect(ctx))
    }

    fn visible_texts(output: egui::FullOutput) -> Vec<(String, Rect)> {
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => {
                    let rect = text.visual_bounding_rect();
                    shape
                        .clip_rect
                        .intersects(rect)
                        .then(|| (text.galley.text().to_owned(), rect))
                }
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        texts
    }

    fn card_rect(ctx: &egui::Context) -> Rect {
        ctx.memory(|memory| memory.area_rect(Id::unique("cast")))
            .unwrap_or(Rect::NOTHING)
    }

    fn card_text(ui: &mut Ui, width: f32, height: f32) -> Vec<String> {
        let ctx = egui::Context::default();
        card_pass(&ctx, ui, width, height)
            .0
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    fn waiting(url: &str) -> Status {
        Status {
            endpoint: Some(crate::capture::Endpoint {
                url: url.into(),
                issuer_fingerprint: "ab".repeat(32),
                issuer_cert: Vec::new().into(),
            }),
            ..Default::default()
        }
    }

    /// The texts a pass draws, top to bottom.
    fn texts_of(output: egui::FullOutput) -> Vec<(String, Rect)> {
        let mut texts = visible_texts(output);
        texts.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
        texts
    }

    /// Draws the idle card for a few passes in a window of `size`, below the
    /// header or above the immersive bar, returning the visible texts top to
    /// bottom, without the marks before titles, and the card's rect.
    fn idle_pass(ui: &Ui, size: egui::Vec2, immersive: bool) -> (Vec<(String, Rect)>, Rect) {
        let ctx = egui::Context::default();
        theme(&ctx);
        let mut result = (Vec::new(), Rect::NOTHING);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |root| {
                if !immersive {
                    root.allocate_space(vec2(size.x, HEADER_HEIGHT));
                }
                ui.idle_card(root, immersive);
            });
            let mut texts = texts_of(output);
            texts.retain(|(text, _)| text != WARNING);
            let card = ctx.memory(|memory| memory.area_rect(Id::unique("idle")));
            result = (texts, card.unwrap_or(Rect::NOTHING));
        }
        result
    }

    fn idle_texts(ui: &Ui) -> Vec<String> {
        let (texts, card) = idle_pass(ui, vec2(640.0, 480.0), false);
        for (text, rect) in &texts {
            assert!(card.contains_rect(*rect), "{text}: {rect:?} {card:?}");
        }
        texts.into_iter().map(|(text, _)| text).collect()
    }

    #[test]
    fn the_waiting_receiver_shows_its_name_address_and_pin_unless_open() {
        let mut ui = test_ui();
        ui.set_status(waiting("https://192.0.2.24:62374"));
        assert_eq!(
            idle_texts(&ui),
            [
                "Meeting Room",
                "192.0.2.24:62374",
                "Connection PIN",
                "048 213"
            ]
        );
        // An open receiver shows no PIN and nothing in its place.
        ui.access.set_required(&mut ui.settings, false);
        ui.set_status(waiting("https://192.0.2.24:8443"));
        assert_eq!(idle_texts(&ui), ["Meeting Room", "192.0.2.24:8443"]);
        for shown in ["[2001:db8::24]:62374", "[fe80::24%3]:62374"] {
            ui.set_status(waiting(&format!("https://{shown}")));
            assert_eq!(idle_texts(&ui), ["Meeting Room", shown]);
        }
    }

    #[test]
    fn the_receiver_card_centers_a_pin_that_fits_desktop_and_mobile() {
        let mut ui = test_ui();
        ui.set_status(waiting("https://192.0.2.24:62374"));
        let mut sizes = Vec::new();
        for (shell, size, immersive) in [
            (Shell::Custom, vec2(1280.0, 720.0), false),
            (Shell::Mobile, vec2(360.0, 640.0), true),
            (Shell::Mobile, vec2(320.0, 568.0), true),
        ] {
            ui.shell = shell;
            let case = format!("{shell:?} {size:?}");
            let (texts, card) = idle_pass(&ui, size, immersive);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, size);
            let bar = size.y - BAR_MARGIN - BAR_HEIGHT;
            assert!(screen.contains_rect(card), "{case}: {card:?}");
            if immersive {
                assert!(card.bottom() <= bar, "{case}: {card:?}");
            } else {
                assert!(card.top() >= HEADER_HEIGHT, "{case}: {card:?}");
            }
            let inside = card.shrink(DIALOG_PADDING);
            for (text, rect) in &texts {
                assert!(inside.contains_rect(*rect), "{case} {text}: {rect:?}");
                assert!(
                    (rect.center().x - card.center().x).abs() < 2.0,
                    "{case} {text}"
                );
            }
            let pin = texts.iter().find(|(text, _)| text == "048 213").unwrap().1;
            sizes.push(pin.height());
        }
        // The PIN shrinks only where the card is too narrow for it.
        assert!(sizes[0] > sizes[2], "{sizes:?}");
    }

    #[test]
    fn a_reachable_receiver_keeps_its_details_above_a_session_error() {
        let url = "https://[2001:db8::24]:8443";
        let shown = "[2001:db8::24]:8443";
        let error = "The sender disconnected.";
        let mut ui = test_ui();
        ui.set_status(Status {
            error: Some(error.into()),
            ..waiting(url)
        });
        assert_eq!(
            idle_texts(&ui),
            ["Meeting Room", shown, "Connection PIN", "048 213", error]
        );
        ui.access.set_required(&mut ui.settings, false);
        assert_eq!(idle_texts(&ui), ["Meeting Room", shown, error]);
    }

    #[test]
    fn the_receiver_card_says_why_no_video_shows() {
        let mut ui = test_ui();
        assert_eq!(idle_texts(&ui), ["Waiting for a sender"]);
        ui.set_status(Status {
            error: Some("Cannot listen on port 8443".into()),
            ..Default::default()
        });
        assert_eq!(idle_texts(&ui), ["Cannot listen on port 8443"]);
        ui.set_status(Status {
            session: Session::Active(4),
            ..waiting("https://192.0.2.24:62374")
        });
        assert_eq!(idle_texts(&ui), ["Waiting for video"]);
        ui.video_limit = Some(1920);
        assert_eq!(
            idle_texts(&ui),
            ["Reduce sharing resolution", "Maximum 1920 px per side"]
        );
    }

    #[test]
    fn an_incompatible_cast_shows_a_warning_note_below_the_details() {
        let (heading, detail) = incompatible_cast(crate::media::INCOMPATIBLE_CAST).unwrap();
        assert_eq!(heading, "Incompatible Cast");
        assert_eq!(
            detail,
            "The receiver does not support the video or audio format."
        );
        let mut ui = test_ui();
        ui.set_status(Status {
            error: Some(crate::media::INCOMPATIBLE_CAST.into()),
            ..waiting("https://192.0.2.24:62374")
        });
        for (shell, size, immersive) in [
            (Shell::Mobile, vec2(360.0, 640.0), true),
            (Shell::Custom, vec2(1280.0, 720.0), false),
        ] {
            ui.shell = shell;
            for required in [true, false] {
                let case = format!("{shell:?} {size:?} PIN {required}");
                ui.access.set_required(&mut ui.settings, required);
                let (texts, card) = idle_pass(&ui, size, immersive);
                let shown: Vec<_> = texts.iter().map(|(text, _)| text.as_str()).collect();
                let details = if required { 4 } else { 2 };
                assert_eq!(shown.len(), details + 2, "{case}: {shown:?}");
                assert_eq!(shown[details..], [heading, detail], "{case}");
                for (text, rect) in &texts {
                    assert!(card.contains_rect(*rect), "{case} {text}");
                }
            }
        }

        // A long name wraps, and a short window scrolls the card, which
        // stays clear of the header.
        ui.shell = Shell::Mobile;
        ui.access = Access::test(&"Long meeting room name ".repeat(12), Pin::parse("048213"));
        let size = vec2(640.0, 220.0);
        let (texts, card) = idle_pass(&ui, size, false);
        let screen = Rect::from_min_size(pos2(0.0, HEADER_HEIGHT), size);
        assert!(screen.contains_rect(card), "{card:?}");
        let name = &texts[0];
        assert!(
            name.1.width() <= card.width() && name.1.height() > 40.0,
            "{name:?}"
        );
        assert!(!texts.iter().any(|(text, _)| text == detail), "{texts:?}");
    }

    #[test]
    fn addresses_show_the_host_and_port_without_the_scheme() {
        for (endpoint, shown) in [
            ("https://192.0.2.24:62374", "192.0.2.24:62374"),
            ("https://192.0.2.24:62374/", "192.0.2.24:62374"),
            ("HTTPS://192.0.2.24:8443", "192.0.2.24:8443"),
            ("https://[2001:db8::24]:62374", "[2001:db8::24]:62374"),
            ("https://[2001:db8::24]:8443", "[2001:db8::24]:8443"),
            ("https://screen.example:62374", "screen.example:62374"),
            ("https://screen.example:8443", "screen.example:8443"),
            ("192.0.2.24:62374", "192.0.2.24:62374"),
            ("192.0.2.24", "192.0.2.24:62374"),
            ("2001:db8::24", "[2001:db8::24]:62374"),
            ("[2001:db8::24]", "[2001:db8::24]:62374"),
            ("https://[fe80::24%3]:62374", "[fe80::24%3]:62374"),
            ("https://[fe80::24%3]:8443", "[fe80::24%3]:8443"),
            ("http://192.0.2.24:62374", "http://192.0.2.24:62374"),
        ] {
            assert_eq!(short_address(endpoint), shown, "{endpoint}");
        }
    }

    /// A `test_ui` whose saved settings the returned channel collects.
    fn saving_ui() -> (Ui, mpsc::Receiver<Settings>) {
        let mut ui = test_ui();
        let (save, saved) = mpsc::channel();
        ui.save = save;
        ui.set_status(waiting("https://192.0.2.24:8443"));
        (ui, saved)
    }

    fn menu_pass(ctx: &egui::Context, ui: &mut Ui, events: Vec<Event>) -> Vec<(String, Rect)> {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(320.0, 640.0))),
            events,
            ..Default::default()
        };
        texts_of(ctx.run_ui(input, |root| ui.receiver(root)))
    }

    fn menu_click(ctx: &egui::Context, ui: &mut Ui, pos: egui::Pos2) {
        menu_pass(ctx, ui, vec![Event::PointerMoved(pos), press(pos, true)]);
        menu_pass(ctx, ui, vec![press(pos, false)]);
    }

    fn menu_press(ctx: &egui::Context, ui: &mut Ui, label: &str) {
        let texts = menu_pass(ctx, ui, vec![]);
        let pos = texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("no {label} in {texts:?}"))
            .1
            .center();
        menu_click(ctx, ui, pos);
    }

    #[test]
    fn frame_copy_uses_the_activating_input() {
        let ctx = egui::Context::default();
        let mut ui = test_ui();
        ui.frame_clipboard = true;
        let mut pass = |events| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |root| ui.copy_button(root, true))
                .drop_without_applying_deltas();
            ui.copy.take()
        };
        let key = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        pass(vec![]);
        pass(vec![key(egui::Key::Tab)]);
        assert_eq!(pass(vec![key(egui::Key::Enter)]), Some(CopyInput::Keyboard));
        let id = ctx.memory(|m| m.focused()).unwrap();
        let pos = ctx.read_response(id).unwrap().rect.center();
        assert_eq!(
            pass(vec![
                Event::PointerMoved(pos),
                press(pos, true),
                press(pos, false)
            ]),
            Some(CopyInput::Pointer)
        );
    }

    fn keys(ctx: &egui::Context, ui: &mut Ui, keys: &[egui::Key]) {
        for &key in keys {
            menu_pass(
                ctx,
                ui,
                vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
            );
        }
    }

    fn type_digits(ctx: &egui::Context, ui: &mut Ui, text: &str) {
        for ch in text.chars() {
            menu_pass(ctx, ui, vec![Event::Text(ch.into())]);
        }
    }

    fn pin_in_use(ui: &Ui) -> Option<String> {
        ui.access.active_pin().map(|pin| pin.as_str().to_owned())
    }

    #[test]
    fn receiver_pin_edits_apply_at_six_digits_and_restore_when_left() {
        let (mut ui, saved) = saving_ui();
        let ctx = egui::Context::default();
        theme(&ctx);
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        let names: Vec<_> = texts.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(
            names[..8],
            [
                "Meeting Room",
                "192.0.2.24:8443",
                "Waiting for a sender",
                "Connection PIN",
                "048213",
                "New PIN",
                "Require PIN",
                "Keep This PIN"
            ]
        );
        let field = texts.iter().find(|(text, _)| text == "048213").unwrap().1;

        // Each digit is typed one at a time, as on a touch keyboard, and the
        // PIN applies only once it has six.
        menu_click(&ctx, &mut ui, field.center());
        keys(&ctx, &mut ui, &[egui::Key::End]);
        keys(&ctx, &mut ui, &[egui::Key::Backspace; 6]);
        type_digits(&ctx, &mut ui, "00");
        assert_eq!(ui.pin_error.as_deref(), Some("Enter six digits."));
        // Anything but a digit is dropped.
        type_digits(&ctx, &mut ui, "x");
        assert_eq!(ui.pin_draft, "00");
        assert_eq!(ui.pin_error.as_deref(), Some("Enter six digits."));
        type_digits(&ctx, &mut ui, "7");
        assert_eq!(pin_in_use(&ui).as_deref(), Some("048213"));
        assert!(saved.try_recv().is_err());
        type_digits(&ctx, &mut ui, "3194");
        assert_eq!(pin_in_use(&ui).as_deref(), Some("007319"));
        assert_eq!(ui.pin_error, None);
        assert!(saved.try_recv().is_ok());
        // A seventh digit is refused at either end without saving again.
        type_digits(&ctx, &mut ui, "5");
        assert_eq!(ui.pin_draft, "007319");
        assert!(saved.try_recv().is_err());
        keys(&ctx, &mut ui, &[egui::Key::Home]);
        type_digits(&ctx, &mut ui, "1");
        assert_eq!(ui.pin_draft, "007319");
        assert_eq!(pin_in_use(&ui).as_deref(), Some("007319"));
        assert!(saved.try_recv().is_err());
        keys(&ctx, &mut ui, &[egui::Key::End]);

        // Leaving an incomplete field puts back the PIN in use.
        keys(&ctx, &mut ui, &[egui::Key::Backspace]);
        assert_eq!(ui.pin_error.as_deref(), Some("Enter six digits."));
        menu_click(&ctx, &mut ui, pos2(300.0, 630.0));
        menu_pass(&ctx, &mut ui, vec![]);
        assert_eq!(
            (ui.pin_draft.as_str(), ui.pin_error.as_deref()),
            ("007319", None)
        );
        assert_eq!(pin_in_use(&ui).as_deref(), Some("007319"));

        // A PIN pasted as the receiver shows it applies with its digits.
        menu_click(&ctx, &mut ui, field.center());
        keys(&ctx, &mut ui, &[egui::Key::End]);
        keys(&ctx, &mut ui, &[egui::Key::Backspace; 6]);
        menu_pass(&ctx, &mut ui, vec![Event::Paste("731 905".into())]);
        assert_eq!(ui.pin_draft, "731905");
        assert_eq!(pin_in_use(&ui).as_deref(), Some("731905"));
        assert_eq!(ui.pin_error, None);
        assert!(saved.try_recv().is_ok());

        menu_press(&ctx, &mut ui, "New PIN");
        let fresh = pin_in_use(&ui).unwrap();
        assert_ne!(fresh, "007319");
        assert_eq!(ui.pin_draft, fresh);
        assert!(saved.try_recv().is_ok());
    }

    #[test]
    fn the_receiver_pin_field_describes_its_error_and_a_failed_paste() {
        let (mut ui, _saved) = saving_ui();
        let ctx = egui::Context::default();
        theme(&ctx);
        ctx.enable_accesskit();
        let description = |ctx: &egui::Context, ui: &mut Ui| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(320.0, 640.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |root| ui.receiver(root));
            let tree = output.platform_output.accesskit_update.take().unwrap();
            output.drop_without_applying_deltas();
            let (_, field) = tree
                .nodes
                .iter()
                .find(|(_, node)| node.role() == egui::Role::TextInput)
                .unwrap();
            field.description().map(str::to_owned)
        };
        assert_eq!(description(&ctx, &mut ui), None);
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        let field = texts.iter().find(|(text, _)| text == "048213").unwrap().1;
        menu_click(&ctx, &mut ui, field.center());
        keys(&ctx, &mut ui, &[egui::Key::End, egui::Key::Backspace]);
        assert_eq!(
            description(&ctx, &mut ui).as_deref(),
            Some("Enter six digits.")
        );

        // A paste that fails while the field has focus says why under it.
        ui.paste_failed("No text on the clipboard".into());
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "No text on the clipboard")
        );
        assert_eq!(
            description(&ctx, &mut ui).as_deref(),
            Some("No text on the clipboard")
        );
    }

    #[test]
    fn the_receiver_menu_marks_a_live_session_and_notes_why_one_ended() {
        let mut ui = test_ui();
        let ctx = egui::Context::default();
        theme(&ctx);
        let pass = |ui: &mut Ui| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(320.0, 640.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |root| ui.receiver(root));
            let dots: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Circle(circle) if circle.fill == ACCENT => Some(circle.center),
                    _ => None,
                })
                .collect();
            (texts_of(output), dots)
        };
        ui.set_status(Status {
            session: Session::Active(2),
            ..waiting("https://192.0.2.24:62374")
        });
        let (texts, dots) = pass(&mut ui);
        let status = texts
            .iter()
            .find(|(text, _)| text == "Session active")
            .unwrap()
            .1;
        let [dot] = dots[..] else {
            panic!("{dots:?}");
        };
        assert!(dot.x < status.left() && (dot.y - status.center().y).abs() < 2.0);

        let error = "The sender disconnected.";
        ui.set_status(Status {
            error: Some(error.into()),
            ..waiting("https://192.0.2.24:62374")
        });
        let (texts, dots) = pass(&mut ui);
        assert!(dots.is_empty() && texts.iter().any(|(text, _)| text == error));
        assert!(!texts.iter().any(|(text, _)| text == "Waiting for a sender"));
    }

    #[test]
    fn require_and_keep_pin_toggle_the_live_policy_and_settings() {
        let (mut ui, saved) = saving_ui();
        let ctx = egui::Context::default();
        theme(&ctx);
        menu_press(&ctx, &mut ui, "Keep This PIN");
        assert_eq!(saved.try_recv().unwrap().saved_pin(), Pin::parse("048213"));

        menu_press(&ctx, &mut ui, "Require PIN");
        let settings = saved.try_recv().unwrap();
        assert!(!settings.require_pin());
        assert_eq!(settings.saved_pin(), Pin::parse("048213"));
        assert_eq!(pin_in_use(&ui), None);
        // The open receiver's editor is empty and takes no input.
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        assert!(!texts.iter().any(|(text, _)| text == "048213"));
        let new_pin = texts.iter().find(|(text, _)| text == "New PIN").unwrap().1;
        menu_click(&ctx, &mut ui, new_pin.center());
        assert!(saved.try_recv().is_err());

        menu_press(&ctx, &mut ui, "Require PIN");
        assert!(saved.try_recv().unwrap().require_pin());
        assert_eq!(pin_in_use(&ui).as_deref(), Some("048213"));
        assert_eq!(ui.pin_draft, "048213");
        menu_press(&ctx, &mut ui, "Keep This PIN");
        assert_eq!(saved.try_recv().unwrap().saved_pin(), None);
    }

    #[test]
    fn the_receiver_menu_shows_the_issuer_and_the_browser_link_on_request() {
        let (mut ui, _saved) = saving_ui();
        let url = "https://192.0.2.24:62374";
        ui.set_status(waiting(url));
        let ctx = egui::Context::default();
        theme(&ctx);
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        assert!(texts.iter().any(|(text, _)| text == "192.0.2.24:62374"));
        let fingerprint = "ab".repeat(32);
        for hidden in [url, "Export Issuer", &fingerprint] {
            assert!(!texts.iter().any(|(text, _)| text == hidden), "{hidden}");
        }
        menu_press(&ctx, &mut ui, "Issuer Certificate");
        menu_press(&ctx, &mut ui, "Browser Link");
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        let at = |label: &str| texts.iter().position(|(text, _)| text == label).unwrap();
        assert!(at("Issuer Certificate") < at(&fingerprint));
        assert!(at(&fingerprint) < at("Export Issuer"));
        assert!(at("Export Issuer") < at("Browser Link") && at("Browser Link") < at(url));

        // Without an address there is nothing for a browser to use.
        ui.set_status(Status::default());
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        assert!(!texts.iter().any(|(text, _)| text == "Browser Setup"));
    }

    #[test]
    fn the_pin_shown_over_video_stays_after_the_menu_closes_until_the_session_ends() {
        let url = "https://192.0.2.24:62374";
        let (mut ui, _saved) = saving_ui();
        ui.set_status(waiting(url));
        ui.status.session = Session::Active(5);
        let ctx = egui::Context::default();
        theme(&ctx);
        menu_press(&ctx, &mut ui, "Show PIN on Screen");
        assert!(ui.pin_shown());

        // With the menu closed, the PIN sits in the lower left corner over
        // the video, above the bar.
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, 480.0));
        let bar = Rect::from_min_size(pos2(200.0, 420.0), vec2(240.0, 40.0));
        let mut texts = Vec::new();
        // An area is sized in its first pass and drawn from the second.
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            texts = texts_of(ctx.run_ui(input, |root| ui.pin_overlay(root.ctx(), Some(bar))));
        }
        let names: Vec<_> = texts.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(
            names,
            [
                "Meeting Room",
                "192.0.2.24:62374",
                "Connection PIN",
                "048 213"
            ]
        );
        for (_, rect) in &texts {
            assert!(rect.left() > PANEL_MARGIN && rect.right() < screen.center().x);
            assert!(rect.bottom() < bar.top() - PANEL_MARGIN);
        }

        ui.set_status(waiting(url));
        assert!(!ui.pin_shown());
        // An open receiver offers no PIN to show.
        ui.status.session = Session::Active(6);
        ui.access.set_required(&mut ui.settings, false);
        let texts = menu_pass(&ctx, &mut ui, vec![]);
        assert!(!texts.iter().any(|(text, _)| text == "Show PIN on Screen"));
    }

    #[test]
    fn view_resets_when_the_session_changes() {
        let mut ui = test_ui();
        let active = Status {
            session: Session::Active(1),
            ..Status::default()
        };
        assert!(ui.set_status(active.clone()));
        let geometry = Geometry::new(Scale::Fill, [100; 2], [100; 2]).unwrap();
        geometry.zoom(&mut ui.view, 1.0, geometry.center());
        let view = ui.view;
        assert!(!ui.set_status(active));
        assert_eq!(ui.view, view);
        assert!(ui.set_status(Status::default()));
        assert_eq!(ui.view, View::default());
    }
}
