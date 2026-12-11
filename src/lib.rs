pub mod audio;
pub mod capture;
pub mod decode;
mod discovery;
mod icon;
mod identity;
mod media;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub use media::check_media;
#[cfg(target_os = "windows")]
pub use media::initialize as initialize_media;
mod orientation;
mod pairing;
mod platform;
mod render;
mod scale;
mod sender;
mod server;
mod settings;
mod ui;
mod web;

use std::error::Error;
use std::net::SocketAddr;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

use capture::{AccessPolicy, Command, Event, Inbox};
use discovery::{Discovery, ListenerAddress};
pub use platform::monotonic_now;
use platform::{clipboard, inhibit};
use render::Renderer;
use scale::View;
use settings::{Access, Settings};
use ui::{CopyInput, Ui};

pub(crate) const DEFAULT_PORT: u16 = 62374;

/// The deadline an otherwise idle loop waits for. Winit runs no callback after
/// a wake that carries only clipboard events unless a deadline is set, and a
/// paste request from another program is such a wake.
#[cfg(not(target_os = "windows"))]
const IDLE: Duration = Duration::from_secs(3600);
const ASSIGNMENT_REFRESH: Duration = Duration::from_secs(1);

#[cfg(any(target_os = "android", test))]
#[derive(Default)]
struct ModifierKeys([ModifiersState; 2]);

#[cfg(any(target_os = "android", test))]
impl ModifierKeys {
    fn update(&mut self, key: PhysicalKey, state: ElementState) -> ModifiersState {
        let held = match key {
            PhysicalKey::Code(KeyCode::ControlLeft) => Some((0, ModifiersState::CONTROL)),
            PhysicalKey::Code(KeyCode::ControlRight) => Some((1, ModifiersState::CONTROL)),
            PhysicalKey::Code(KeyCode::ShiftLeft) => Some((0, ModifiersState::SHIFT)),
            PhysicalKey::Code(KeyCode::ShiftRight) => Some((1, ModifiersState::SHIFT)),
            PhysicalKey::Code(KeyCode::AltLeft) => Some((0, ModifiersState::ALT)),
            PhysicalKey::Code(KeyCode::AltRight) => Some((1, ModifiersState::ALT)),
            PhysicalKey::Code(KeyCode::SuperLeft) => Some((0, ModifiersState::SUPER)),
            PhysicalKey::Code(KeyCode::SuperRight) => Some((1, ModifiersState::SUPER)),
            _ => None,
        };
        if let Some((side, modifier)) = held {
            self.0[side].set(modifier, state.is_pressed());
        }
        self.0[0] | self.0[1]
    }
}

struct LocalReceiver {
    address: SocketAddr,
    assignment: Option<(Instant, bool)>,
}

impl LocalReceiver {
    fn assigned_address(&mut self) -> Option<SocketAddr> {
        // Check again as interfaces change without querying the OS on every redraw.
        let assignment = self
            .assignment
            .filter(|(checked, _)| checked.elapsed() < ASSIGNMENT_REFRESH)
            .unwrap_or_else(|| {
                let assigned = if_addrs::get_if_addrs()
                    .is_ok_and(|interfaces| interfaces.iter().any(|i| i.ip() == self.address.ip()));
                (Instant::now(), assigned)
            });
        self.assignment = Some(assignment);
        assignment.1.then_some(self.address)
    }
}

struct App<T> {
    sender_events: EventLoopProxy<Event>,
    #[cfg(target_os = "android")]
    active: bool,
    #[cfg(target_os = "android")]
    modifier_keys: ModifierKeys,
    audio: Arc<audio::Audio>,
    inbox: Arc<Mutex<Inbox>>,
    ui: Ui,
    /// The window and what draws to it, from `resumed` until `suspended`.
    /// Dropped before `clipboard` so `clipboard`'s display handle stays alive
    /// until `egui` tears down its Wayland clipboard worker.
    renderer: Option<Renderer>,
    clipboard: Option<clipboard::Clipboard>,
    modifiers: ModifiersState,
    occluded: bool,
    discovery: Option<Discovery>,
    /// The receiver's latest address, kept while casting stops the listener
    /// so a cast cannot target this app.
    local_receiver: Option<LocalReceiver>,
    redraw_at: Option<Instant>,
    error: Option<Box<dyn Error>>,
    /// The thread writing settings, until `save_settings` joins it.
    saver: Option<JoinHandle<()>>,
    receiver: Option<T>,
}

#[cfg(target_os = "android")]
impl<T> App<T> {
    fn set_foreground(&mut self, foreground: bool) {
        let active = foreground && self.renderer.is_some();
        if active != self.active {
            self.active = active;
            self.audio.set_suspended(!active);
            self.ui.set_foreground(active);
            if !active {
                self.modifier_keys = Default::default();
                self.modifiers = ModifiersState::empty();
            }
            self.update_browsing();
        }
    }
}

impl<T> ApplicationHandler<Event> for App<T> {
    /// Creates the window and its renderer. Desktop platforms resume once at
    /// startup, while mobile ones resume again each time the app returns to
    /// the foreground.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.renderer.is_some() {
            return;
        }
        let ui = &mut self.ui;
        let result = (|| {
            let mut attributes = Window::default_attributes()
                .with_title("Softscreen")
                // A smaller window leaves the side panel too little room.
                .with_min_inner_size(LogicalSize::new(640, 360));
            if let Some([width, height]) = ui.settings.window_size.filter(|size| !size.contains(&0))
            {
                attributes = attributes.with_inner_size(LogicalSize::new(width, height));
            }
            let attributes = platform::window_attributes(event_loop, attributes);
            let hidden = !attributes.visible;
            let window = Arc::new(event_loop.create_window(attributes)?);
            let renderer = pollster::block_on(Renderer::new(window.clone()))?;
            ui::theme(renderer.egui_ctx());
            ui.resize(&window, window.inner_size());
            ui.activity();
            window.request_redraw();
            Ok((renderer, hidden))
        })();
        match result {
            Ok((mut renderer, hidden)) => {
                // Paint a hidden window before showing it. Video needs the session
                // and orientation from the first regular redraw.
                if hidden {
                    let empty = Mutex::new(Inbox::default());
                    for _ in 0..3 {
                        self.redraw_at = renderer.draw(
                            &empty,
                            &mut self.ui,
                            &self.audio,
                            #[cfg(target_os = "windows")]
                            self.clipboard.as_ref(),
                        );
                        if renderer.presented {
                            break;
                        }
                        renderer.retry_surface_now();
                    }
                    renderer.window.set_visible(true);
                }
                self.ui
                    .access
                    .set_video_limit(std::num::NonZeroU32::new(renderer.max_video_side_px()));
                self.renderer = Some(renderer);
                self.occluded = false;
                #[cfg(target_os = "android")]
                self.set_foreground(platform::foreground());
            }
            Err(error) => {
                self.error = Some(error);
                event_loop.exit();
            }
        }
    }

    /// Drops the window and its renderer when the platform takes the surface
    /// away. The interface state stays for the next `resumed`.
    fn suspended(&mut self, _: &ActiveEventLoop) {
        #[cfg(target_os = "android")]
        self.set_foreground(false);
        self.ui.access.set_video_limit(None);
        self.renderer = None;
        self.redraw_at = None;
        self.ui.forget_input();
        self.update_browsing();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: Event) {
        // A failed startup is on its way out and leaves the settings as they
        // were.
        if self.error.is_some() {
            return;
        }
        let ui = &mut self.ui;
        let redraw = match event {
            #[cfg(target_os = "android")]
            Event::Lifecycle(-1) => {
                _event_loop.exit();
                false
            }
            #[cfg(target_os = "android")]
            Event::Lifecycle(state) => {
                self.set_foreground(state == 1);
                false
            }
            Event::Frame => true,
            Event::SenderStatus(status) => {
                let shown = ui.settings.stats || !matches!(status, sender::Status::Stats(_));
                ui.send.progress(status);
                shown
            }
            Event::SenderFinished => {
                ui.sender_finished();
                true
            }
            #[cfg(target_os = "android")]
            Event::BackgroundCast(cast) => {
                let stats = matches!(
                    cast,
                    capture::BackgroundCast::Active {
                        status: sender::Status::Stats(_),
                        ..
                    }
                );
                let shown = ui.settings.stats || !stats;
                ui.set_background(cast);
                shown
            }
            Event::Yielded(yields) => {
                ui.yielded(yields);
                true
            }
            #[cfg(target_os = "linux")]
            Event::Encoded(encoded) => {
                if let Some(clipboard) = &mut self.clipboard
                    && let Err(error) = clipboard.publish(encoded)
                {
                    eprintln!("Cannot copy the frame: {error}");
                }
                false
            }
            #[cfg(target_os = "windows")]
            Event::FrameCopied(revision) => {
                if revision == ui.clipboard_revision {
                    ui.copied();
                    true
                } else {
                    false
                }
            }
            #[cfg(any(target_os = "macos", target_os = "android"))]
            Event::Encoded(revision, png) => {
                if revision == ui.clipboard_revision
                    && let Some(clipboard) = &mut self.clipboard
                    && let Err(error) = clipboard.publish(png)
                {
                    eprintln!("Cannot copy the frame: {error}");
                }
                false
            }
            Event::Status(status) => {
                if let Some(endpoint) = &status.endpoint {
                    self.local_receiver =
                        sender::address(&endpoint.url)
                            .ok()
                            .map(|address| LocalReceiver {
                                address,
                                assignment: None,
                            });
                }
                self.inbox.lock().unwrap().set_session(status.session);
                let changed_session = ui.set_status(status);
                if changed_session && let Some(renderer) = &mut self.renderer {
                    renderer.clear_video();
                }
                true
            }
        };
        if redraw
            && !self.occluded
            && let Some(renderer) = &self.renderer
        {
            renderer.window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let Some(clipboard) = &mut self.clipboard {
            clipboard.input(&event, self.modifiers);
        }
        let ui = &mut self.ui;
        let window = renderer.window.clone();
        let mut redraw = false;
        let mut unhandled_escape = false;
        let keyboard_input = matches!(event, WindowEvent::KeyboardInput { .. });
        let sender_input = keyboard_input && ui.role() == ui::Role::Cast;
        let text_edit = keyboard_input && renderer.egui_ctx().text_edit_focused();
        let navigation = matches!(
            &event,
            WindowEvent::KeyboardInput { event, .. }
                if navigates(&event.logical_key)
                    || activates_key(&event.logical_key)
                        && !(cfg!(target_os = "linux") && ui.frame_clipboard && event.repeat)
        );
        #[cfg(target_os = "android")]
        match &event {
            WindowEvent::KeyboardInput { event, .. } => {
                self.modifiers = self.modifier_keys.update(event.physical_key, event.state);
                if text_edit
                    && self.modifiers == platform::SHORTCUT
                    && event.physical_key == PhysicalKey::Code(KeyCode::KeyV)
                {
                    if event.state.is_pressed() && !event.repeat {
                        if let Err(error) = renderer.paste_into_text_edit() {
                            ui.paste_failed(error);
                        }
                        window.request_redraw();
                    }
                    return;
                }
            }
            WindowEvent::Focused(false) => {
                self.modifier_keys = Default::default();
                self.modifiers = ModifiersState::empty();
            }
            _ => {}
        }
        if let WindowEvent::KeyboardInput { event, .. } = &event
            && self.modifiers == platform::SHORTCUT
            && platform::unmodified_key(event).as_ref() == Key::Character("c")
        {
            if !event.state.is_pressed() || event.repeat {
                return;
            }
            ui.activity();
            if text_edit
                || renderer
                    .egui_ctx()
                    .plugin::<egui::text_selection::LabelSelectionState>()
                    .lock()
                    .has_selection()
            {
                renderer.copy_text(!text_edit && ui.frame_clipboard);
                #[cfg(target_os = "linux")]
                if ui.frame_clipboard {
                    renderer.handle_input(ui, &self.audio);
                    copy_frame(ui, renderer, self.clipboard.as_mut());
                }
                window.request_redraw();
                return;
            }
            ui.copy = ui.frame_clipboard.then_some(CopyInput::Shortcut);
        }
        match &event {
            WindowEvent::CursorMoved { position, .. } => ui.pointer_moved(&window, *position),
            WindowEvent::CursorLeft { .. } => ui.pointer_left(),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if let Some(edge) = ui.edge
                && window.fullscreen().is_none()
                && !window.is_maximized() =>
            {
                let _ = window.drag_resize_window(edge);
                return;
            }
            // A press on empty header space moves the window or completes a
            // double-click, and egui sees neither it nor its release.
            #[cfg(target_os = "macos")]
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if ui.press_title_bar(&window) => return,
            #[cfg(target_os = "macos")]
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } if ui.release_title_bar(&window) => return,
            WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_) => ui.activity(),
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && !event.repeat =>
            {
                ui.activity();
                match event.physical_key {
                    // Cast on a desktop shows in a window.
                    PhysicalKey::Code(KeyCode::F11)
                        if platform::SHELL != platform::Shell::Mobile
                            && ui.role() == ui::Role::Receive =>
                    {
                        ui::toggle_fullscreen(&window);
                    }
                    #[cfg(target_os = "android")]
                    // Back closes what is open before it leaves the app.
                    _ if event.logical_key == Key::Named(NamedKey::BrowserBack) => {
                        if !ui.escape(renderer.egui_ctx(), &window) && ui.back() {
                            event_loop.exit();
                        }
                    }
                    _ if sender_input && text_edit => {}
                    PhysicalKey::Code(KeyCode::Escape) => {
                        unhandled_escape = !ui.escape(renderer.egui_ctx(), &window)
                            && ui.video_top(&window) == 0.0;
                    }
                    _ if text_edit => {}
                    _ if zoom_modifiers(self.modifiers, platform::SHORTCUT) => {
                        #[cfg(target_os = "android")]
                        let key = platform::unmodified_key(event);
                        #[cfg(not(target_os = "android"))]
                        let key = &event.logical_key;
                        match key.as_ref() {
                            Key::Character("=" | "+") => {
                                renderer.zoom(ui, 1.0);
                            }
                            Key::Character("-") => {
                                renderer.zoom(ui, -1.0);
                            }
                            Key::Character("0") => {
                                ui.view = View::default();
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                redraw = true;
            }
            _ => {}
        }
        if !keyboard_input
            || sender_input
            || text_edit
            || navigation
            || unhandled_escape
            || renderer
                .egui_ctx()
                .memory(|memory| memory.top_modal_layer().is_some())
        {
            redraw |= renderer.window_event(
                &event,
                #[cfg(target_os = "windows")]
                self.modifiers,
                #[cfg(target_os = "windows")]
                |renderer| {
                    renderer.handle_input(ui, &self.audio, self.clipboard.as_ref());
                    copy_frame(ui, renderer, self.clipboard.as_mut());
                },
            );
            #[cfg(target_os = "linux")]
            if ui.frame_clipboard && ui.role() == ui::Role::Receive && activates(&event) {
                renderer.handle_input(ui, &self.audio);
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                renderer.resize(size);
                ui.resize(&window, size);
                if !self.occluded {
                    window.request_redraw();
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                if occluded {
                    self.redraw_at = None;
                } else {
                    renderer.retry_surface_now();
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                renderer.update_window_limit();
                if !self.occluded {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested if !self.occluded => {
                let mut assignment_check = None;
                if ui.browsing_nearby() {
                    let nearby = self
                        .discovery
                        .as_ref()
                        .map_or_else(Vec::new, Discovery::nearby);
                    // Another device may hold the address once this one
                    // lets it go.
                    let own = self
                        .local_receiver
                        .as_mut()
                        .and_then(LocalReceiver::assigned_address);
                    if own.is_some() && nearby.iter().any(|row| Some(row.address) == own) {
                        assignment_check = self
                            .local_receiver
                            .as_ref()
                            .and_then(|local| local.assignment)
                            .map(|(checked, _)| checked + ASSIGNMENT_REFRESH);
                    }
                    ui.set_nearby(nearby, own);
                }
                self.redraw_at = renderer
                    .draw(
                        &self.inbox,
                        ui,
                        &self.audio,
                        #[cfg(target_os = "windows")]
                        self.clipboard.as_ref(),
                    )
                    .into_iter()
                    .chain(assignment_check)
                    .min();
                if std::mem::take(&mut ui.send.paste) {
                    ui.send.pasted(renderer.paste_text());
                    window.request_redraw();
                }
                ui.send.start_requested(window, &self.sender_events);
                if ui.quit {
                    event_loop.exit();
                }
            }
            // While video is live, the next frame picks up the input.
            _ if redraw && !self.occluded && !renderer.live() => window.request_redraw(),
            _ => {}
        }
        copy_frame(ui, renderer, self.clipboard.as_mut());
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.update_browsing();
        if let Some(renderer) = &self.renderer
            && self.redraw_at.is_some_and(|at| at <= Instant::now())
        {
            self.redraw_at = None;
            renderer.window.request_redraw();
        }
        #[cfg(not(target_os = "windows"))]
        if let Some(clipboard) = &mut self.clipboard {
            #[cfg(target_os = "linux")]
            let copied = clipboard.dispatch(self.ui.clipboard_revision);
            #[cfg(not(target_os = "linux"))]
            let copied = clipboard.dispatch();
            if copied {
                self.ui.copied();
                if !self.occluded
                    && let Some(renderer) = &self.renderer
                {
                    renderer.window.request_redraw();
                }
            }
            let wake = self.redraw_at.unwrap_or_else(|| Instant::now() + IDLE);
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
            return;
        }
        event_loop.set_control_flow(
            self.redraw_at
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
        );
    }

    /// Quitting from the macOS app menu, the Dock, or logout ends the
    /// process after this callback without returning from `run_app`.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.ui.send.shutdown();
        self.stop_receiver();
        self.save_settings();
        self.renderer = None;
        self.clipboard = None;
    }
}

impl<T> App<T> {
    fn update_browsing(&mut self) {
        let active = self.ui.browsing_nearby()
            && !self.occluded
            && self
                .renderer
                .as_ref()
                .is_some_and(|r| r.window.is_minimized() != Some(true));
        #[cfg(target_os = "android")]
        let active = active && self.active;
        if let Some(discovery) = &mut self.discovery
            && discovery.set_browsing(active)
        {
            self.ui.set_nearby(Vec::new(), None);
        }
    }

    fn stop_receiver(&mut self) {
        if let Some(discovery) = &mut self.discovery {
            discovery.set_browsing(false);
        }
        self.ui.close_receiver();
        self.receiver.take();
        self.discovery.take();
    }

    /// Saves the window size and waits for the settings to reach the disk.
    /// Calls after the first do nothing.
    fn save_settings(&mut self) {
        self.ui.save_window_size();
        self.ui.close_settings();
        if let Some(saver) = self.saver.take() {
            let _ = saver.join();
        }
    }
}

fn copy_frame(ui: &mut Ui, renderer: &Renderer, clipboard: Option<&mut clipboard::Clipboard>) {
    // Copies the frame on screen after a press of the copy button or the
    // copy shortcut. The next frame's upload queues after the snapshot, so
    // it cannot change the copied image.
    if let Some(input) = ui.copy.take()
        && let Some(clipboard) = clipboard
        && let Some(snapshot) = renderer.snapshot(ui.clipboard_revision.wrapping_add(1))
    {
        ui.clipboard_revision = snapshot.revision;
        #[cfg(target_os = "linux")]
        clipboard.copy(snapshot, input);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = input;
            clipboard.copy(snapshot);
        }
    }
}

#[cfg(target_os = "linux")]
/// Whether `event` can activate a control. Every key press counts, since Tab
/// and the arrows move the focus that a following Enter or Space acts on.
fn activates(event: &WindowEvent) -> bool {
    match event {
        WindowEvent::KeyboardInput { event, .. } => event.state.is_pressed(),
        WindowEvent::MouseInput { state, button, .. } => {
            *button == MouseButton::Left && !state.is_pressed()
        }
        WindowEvent::Touch(touch) => touch.phase == winit::event::TouchPhase::Ended,
        _ => false,
    }
}

/// Whether `key` activates a focused control. Android hardware keyboards can
/// report Space as a character key.
fn activates_key(key: &Key) -> bool {
    matches!(
        key.as_ref(),
        Key::Named(NamedKey::Enter | NamedKey::Space) | Key::Character(" ")
    )
}

/// Whether `key` moves the keyboard focus or scrolls, which Receive passes to
/// egui as Cast does.
fn navigates(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Tab
                | NamedKey::ArrowUp
                | NamedKey::ArrowDown
                | NamedKey::ArrowLeft
                | NamedKey::ArrowRight
                | NamedKey::Home
                | NamedKey::End
                | NamedKey::PageUp
                | NamedKey::PageDown
        )
    )
}

/// Whether `modifiers` select the zoom shortcuts: the platform's `shortcut`
/// modifier, optionally with Shift for keys such as `+`, and no other.
fn zoom_modifiers(modifiers: ModifiersState, shortcut: ModifiersState) -> bool {
    modifiers == shortcut || modifiers == shortcut | ModifiersState::SHIFT
}

/// Runs the app on `event_loop`, which the platform's entry point builds.
pub fn run(event_loop: EventLoop<Event>) -> Result<(), Box<dyn Error>> {
    let (send, commands) = tokio::sync::mpsc::unbounded_channel();
    run_app(
        event_loop,
        move |command| send.send(command).is_ok(),
        move |proxy, inbox, audio, policy, listening| {
            server::start(proxy, inbox, commands, audio, policy, listening)
        },
    )
}

/// Starts the receiver with the native event proxy, frame inbox, session commands, and audio output.
/// Keep the command receiver open until the listener is down and resolve pending
/// cast requests with `Event::Yielded`.
pub fn run_with_receiver<T>(
    event_loop: EventLoop<Event>,
    start: impl FnOnce(
        EventLoopProxy<Event>,
        Arc<Mutex<Inbox>>,
        mpsc::Receiver<Command>,
        Arc<audio::Audio>,
    ) -> Result<T, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let (send, commands) = mpsc::channel();
    run_app(
        event_loop,
        move |command| send.send(command).is_ok(),
        move |proxy, inbox, audio, _, _| start(proxy, inbox, commands, audio),
    )
}

fn run_app<T>(
    event_loop: EventLoop<Event>,
    send_command: impl Fn(Command) -> bool + 'static,
    start: impl FnOnce(
        EventLoopProxy<Event>,
        Arc<Mutex<Inbox>>,
        Arc<audio::Audio>,
        tokio::sync::watch::Receiver<AccessPolicy>,
        ListenerAddress,
    ) -> Result<T, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let path = platform::settings_path();
    let settings = Settings::load(path.as_deref());
    let (access, policy) = Access::new(&settings, platform::device_name())
        .map_err(|_| std::io::Error::other("Cannot generate receiver PIN"))?;
    let redraw = event_loop.create_proxy();
    let audio = Arc::new(audio::Audio::with_redraw(
        settings.volume,
        settings.muted,
        settings.playback,
        move || {
            let _ = redraw.send_event(Event::Frame);
        },
    )?);
    #[cfg(target_os = "android")]
    audio.set_suspended(true);
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let proxy = event_loop.create_proxy();
    let (save, changes) = mpsc::channel();
    let saver = std::thread::Builder::new()
        .name("settings".into())
        .spawn(move || settings::save_changes(path, changes))?;
    let (inhibition, states) = mpsc::channel();
    let inhibitor = std::thread::Builder::new()
        .name("inhibit".into())
        .spawn(move || inhibit::run(states))?;
    let (clipboard, copier) =
        match clipboard::Clipboard::start(event_loop.owned_display_handle(), proxy.clone()) {
            Ok((clipboard, copier)) => (Some(clipboard), Some(copier)),
            Err(error) => {
                eprintln!("Clipboard unavailable: {error}");
                (None, None)
            }
        };
    let (listening, address) = tokio::sync::watch::channel(None);
    let discovery = match Discovery::start(
        proxy.clone(),
        access.device_name().into(),
        policy.clone(),
        address,
    ) {
        Ok(discovery) => Some(discovery),
        Err(error) => {
            eprintln!("Nearby discovery unavailable: {error}");
            None
        }
    };
    let receiver = start(proxy, inbox.clone(), audio.clone(), policy, listening);
    let mut ui = Ui::new(send_command, settings, save, inhibition, access);
    ui.frame_clipboard = clipboard.is_some();
    let receiver = match receiver {
        Ok(service) => Some(service),
        Err(error) => {
            ui.close_receiver();
            ui.set_status(capture::Status {
                error: Some(format!("Cannot start receiver: {error}")),
                ..Default::default()
            });
            None
        }
    };
    let mut app = App {
        sender_events: event_loop.create_proxy(),
        receiver,
        #[cfg(target_os = "android")]
        active: false,
        #[cfg(target_os = "android")]
        modifier_keys: Default::default(),
        audio,
        inbox,
        ui,
        clipboard,
        modifiers: ModifiersState::empty(),
        renderer: None,
        occluded: false,
        discovery,
        local_receiver: None,
        redraw_at: None,
        error: None,
        saver: Some(saver),
    };
    let result = event_loop.run_app(&mut app);
    // An event loop that fails can return without calling `exiting`.
    app.ui.send.shutdown();
    app.stop_receiver();
    app.save_settings();
    let error = app.error.take();
    drop(app);
    let _ = inhibitor.join();
    if let Some(copier) = copier {
        let _ = copier.join();
    }
    result?;
    error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_modifiers_track_both_sides_of_a_hardware_keyboard() {
        let mut keys = ModifierKeys::default();
        let mut key = |code, state| keys.update(PhysicalKey::Code(code), state);
        use ElementState::{Pressed, Released};
        key(KeyCode::ControlLeft, Pressed);
        key(KeyCode::ControlRight, Pressed);
        key(KeyCode::ControlLeft, Released);
        assert_eq!(key(KeyCode::KeyC, Pressed), ModifiersState::CONTROL);
        assert_eq!(
            key(KeyCode::ShiftRight, Pressed),
            ModifiersState::CONTROL | ModifiersState::SHIFT
        );
        assert_eq!(key(KeyCode::ControlRight, Released), ModifiersState::SHIFT);
        assert_eq!(key(KeyCode::ShiftRight, Released), ModifiersState::empty());
    }

    #[test]
    fn navigation_keys_reach_egui_and_other_keys_do_not() {
        for key in [
            NamedKey::Tab,
            NamedKey::ArrowUp,
            NamedKey::ArrowDown,
            NamedKey::ArrowLeft,
            NamedKey::ArrowRight,
            NamedKey::Home,
            NamedKey::End,
            NamedKey::PageUp,
            NamedKey::PageDown,
        ] {
            assert!(navigates(&Key::Named(key)), "{key:?}");
        }
        for key in [
            Key::Named(NamedKey::Escape),
            Key::Named(NamedKey::F11),
            Key::Named(NamedKey::Enter),
            Key::Character("c".into()),
        ] {
            assert!(!navigates(&key), "{key:?}");
        }
        for key in [
            Key::Named(NamedKey::Enter),
            Key::Named(NamedKey::Space),
            Key::Character(" ".into()),
        ] {
            assert!(activates_key(&key), "{key:?}");
        }
        assert!(!activates_key(&Key::Character("a".into())));
    }

    #[test]
    fn zoom_shortcuts_take_the_platform_modifier_and_shift_only() {
        let control = ModifiersState::CONTROL;
        let command = ModifiersState::SUPER;
        let shift = ModifiersState::SHIFT;
        let alt = ModifiersState::ALT;
        for (shortcut, other) in [(control, command), (command, control)] {
            assert!(zoom_modifiers(shortcut, shortcut));
            assert!(zoom_modifiers(shortcut | shift, shortcut));
            assert!(!zoom_modifiers(shortcut | alt, shortcut));
            assert!(!zoom_modifiers(shortcut | other, shortcut));
            assert!(!zoom_modifiers(other, shortcut));
            assert!(!zoom_modifiers(shift, shortcut));
        }
    }
}
