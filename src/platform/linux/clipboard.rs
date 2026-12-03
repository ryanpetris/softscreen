use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, channel, generic::Generic,
};
use smithay_client_toolkit::reexports::client::backend::{Backend, ObjectId};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_callback,
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer,
    wl_data_source::{self, WlDataSource},
    wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_touch,
};
use smithay_client_toolkit::reexports::client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use winit::event::{ElementState, MouseButton, TouchPhase, WindowEvent};
use winit::event_loop::{EventLoopProxy, OwnedDisplayHandle};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

use crate::capture::Event;
use crate::render::Snapshot;
use crate::ui::CopyInput;

const PNG: &str = "image/png";
const BTN_LEFT: u32 = 0x110;
const MAX_PASTES: usize = 32;

pub struct Clipboard {
    state: State,
    frames: mpsc::Sender<(SelectionId, Snapshot)>,
    shortcut: Option<Serial>,
    keyboard: Option<Serial>,
    pointer: Option<Serial>,
    queue: EventQueue<State>,
    conn: Connection,
    _display: OwnedDisplayHandle,
}

struct State {
    manager: Option<WlDataDeviceManager>,
    seats: HashMap<u32, Seat>,
    inputs: VecDeque<(Input, Serial)>,
    waiting: Vec<(ObjectId, PastePipe)>,
    pastes: channel::Sender<(PastePipe, Arc<Vec<u8>>)>,
    open_pastes: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
    copied: Option<u64>,
}

#[derive(PartialEq)]
enum Input {
    Key(PhysicalKey),
    Button,
    Touch(i32),
}

#[derive(Clone, Copy)]
struct Serial {
    seat: u32,
    serial: u32,
}

struct Selection {
    revision: u64,
    source: WlDataSource,
    png: Option<Arc<Vec<u8>>>,
}

impl Drop for Selection {
    fn drop(&mut self) {
        self.source.destroy();
    }
}

#[derive(Clone, Debug)]
struct SelectionId {
    seat: u32,
    source: ObjectId,
}

#[derive(Debug)]
struct PastePipe {
    // Close the descriptor before returning its slot.
    file: File,
    _slot: PasteSlot,
}

impl PastePipe {
    fn new(fd: OwnedFd, open_pastes: &Arc<AtomicUsize>) -> Option<Self> {
        // Only the clipboard thread accepts new pastes. The writer releases slots.
        if open_pastes.load(Ordering::Relaxed) >= MAX_PASTES {
            return None;
        }
        open_pastes.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            file: fd.into(),
            _slot: PasteSlot(Arc::clone(open_pastes)),
        })
    }
}

impl AsFd for PastePipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[derive(Debug)]
struct PasteSlot(Arc<AtomicUsize>);

impl Drop for PasteSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct Encoded {
    selection: SelectionId,
    png: Result<Vec<u8>, String>,
}

struct Seat {
    proxy: wl_seat::WlSeat,
    device: Option<WlDataDevice>,
    selection: Option<Selection>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
}

impl Clipboard {
    pub fn start(
        display: OwnedDisplayHandle,
        proxy: EventLoopProxy<Event>,
    ) -> Result<(Self, JoinHandle<()>), Box<dyn Error>> {
        let RawDisplayHandle::Wayland(handle) = display.display_handle()?.as_raw() else {
            return Err("a Wayland display is required".into());
        };
        // The owned handle keeps the display alive until the guest queue is gone.
        let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let (frames, snapshots) = mpsc::channel::<(SelectionId, Snapshot)>();
        let (pastes, requests) = channel::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                thread::scope(|scope| {
                    scope.spawn(|| {
                        if let Err(error) = work(requests, &stop) {
                            eprintln!("Clipboard writer stopped: {error}");
                        }
                    });
                    for (selection, snapshot) in snapshots {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let png = snapshot.encode_png(&stop).map_err(|e| e.to_string());
                        if proxy
                            .send_event(Event::Encoded(Encoded { selection, png }))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            })?;
        let clipboard = Self {
            state: State::new(pastes, stopping),
            frames,
            shortcut: None,
            keyboard: None,
            pointer: None,
            queue,
            conn,
            _display: display,
        };
        Ok((clipboard, worker))
    }

    pub fn input(&mut self, event: &WindowEvent, modifiers: winit::keyboard::ModifiersState) {
        let input = match event {
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed && !event.repeat => {
                Input::Key(event.physical_key)
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Released,
                ..
            } => Input::Button,
            WindowEvent::Touch(touch) if touch.phase == TouchPhase::Ended => {
                Input::Touch(touch.id as i32)
            }
            _ => return,
        };
        // Winit can deliver several inputs from one read. Match each to the
        // corresponding event on the guest queue before handling the next.
        let _ = self.queue.dispatch_pending(&mut self.state);
        let serial = self.state.take_serial(&input).or_else(|| {
            // The socket read can end between winit's event and ours.
            self.queue.roundtrip(&mut self.state).ok()?;
            self.state.take_serial(&input)
        });
        if let WindowEvent::KeyboardInput { event, .. } = event {
            // Text selection can defer a frame copy until the next draw.
            if modifiers == super::SHORTCUT
                && super::unmodified_key(event).as_ref() == Key::Character("c")
            {
                self.shortcut = serial;
            }
            if matches!(
                event.logical_key,
                Key::Named(NamedKey::Enter | NamedKey::Space)
            ) {
                self.keyboard = serial;
            }
        } else {
            self.pointer = serial;
        }
    }

    pub fn copy(&mut self, snapshot: Snapshot, input: CopyInput) {
        let serial = match input {
            CopyInput::Shortcut => self.shortcut.take(),
            CopyInput::Keyboard => self.keyboard.take(),
            CopyInput::Pointer => self.pointer.take(),
        };
        if let Err(error) = self.claim(snapshot, serial) {
            eprintln!("Cannot copy the frame: {error}");
        }
    }

    fn claim(&mut self, snapshot: Snapshot, serial: Option<Serial>) -> Result<(), Box<dyn Error>> {
        let serial = serial.ok_or("no Wayland input serial is available")?;
        // Accept queued pastes before retiring their source.
        self.queue.dispatch_pending(&mut self.state)?;
        let selection = self
            .state
            .claim(serial, snapshot.revision, &self.queue.handle())?;
        let _ = self.conn.flush();
        if self.frames.send((selection.clone(), snapshot)).is_err() {
            self.state.discard(&selection);
            return Err("clipboard encoder is unavailable".into());
        }
        Ok(())
    }

    pub fn publish(&mut self, encoded: Encoded) -> Result<(), Box<dyn Error>> {
        self.state
            .publish(encoded, &self.conn, &self.queue.handle())
    }

    pub fn dispatch(&mut self, revision: u64) -> bool {
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            eprintln!("Cannot dispatch Wayland clipboard events: {error}");
        }
        self.state.copied.take() == Some(revision)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Relaxed);
        self.state.seats.clear();
        let _ = self.conn.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            if let wl_registry::Event::GlobalRemove { name } = event {
                state.seats.remove(&name);
            }
            return;
        };
        match interface.as_str() {
            "wl_data_device_manager" => {
                let manager: WlDataDeviceManager = registry.bind(name, version.min(3), qh, ());
                for seat in state.seats.values_mut() {
                    seat.device = Some(manager.get_data_device(&seat.proxy, qh, ()));
                }
                state.manager = Some(manager);
            }
            "wl_seat" => {
                let proxy = registry.bind(name, version.min(7), qh, name);
                let device = state
                    .manager
                    .as_ref()
                    .map(|manager| manager.get_data_device(&proxy, qh, ()));
                state.seats.insert(
                    name,
                    Seat {
                        proxy,
                        device,
                        selection: None,
                        keyboard: None,
                        pointer: None,
                        touch: None,
                    },
                );
            }
            _ => {}
        }
    }
}

fn update_input<P: Proxy>(
    device: &mut Option<P>,
    enabled: bool,
    create: impl FnOnce() -> P,
    release: fn(&P),
) {
    if enabled {
        device.get_or_insert_with(create);
    } else {
        release_input(device.take(), release);
    }
}

fn release_input<P: Proxy>(device: Option<P>, release: fn(&P)) {
    if let Some(device) = device
        && device.version() >= 3
    {
        release(&device);
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.selection = None;
        release_input(self.keyboard.take(), wl_keyboard::WlKeyboard::release);
        release_input(self.pointer.take(), wl_pointer::WlPointer::release);
        release_input(self.touch.take(), wl_touch::WlTouch::release);
        if let Some(device) = &self.device
            && device.version() >= 2
        {
            device.release();
        }
        if self.proxy.version() >= 5 {
            self.proxy.release();
        }
    }
}

impl Dispatch<wl_seat::WlSeat, u32> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        &name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wl_seat::Capability;
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && let Some(seat) = state.seats.get_mut(&name)
        {
            update_input(
                &mut seat.keyboard,
                caps.contains(Capability::Keyboard),
                || proxy.get_keyboard(qh, name),
                wl_keyboard::WlKeyboard::release,
            );
            update_input(
                &mut seat.pointer,
                caps.contains(Capability::Pointer),
                || proxy.get_pointer(qh, name),
                wl_pointer::WlPointer::release,
            );
            update_input(
                &mut seat.touch,
                caps.contains(Capability::Touch),
                || proxy.get_touch(qh, name),
                wl_touch::WlTouch::release,
            );
        }
    }
}

impl State {
    fn new(pastes: channel::Sender<(PastePipe, Arc<Vec<u8>>)>, stopping: Arc<AtomicBool>) -> Self {
        Self {
            manager: None,
            seats: HashMap::new(),
            inputs: VecDeque::new(),
            waiting: Vec::new(),
            pastes,
            open_pastes: Arc::default(),
            stopping,
            copied: None,
        }
    }

    fn claim(
        &mut self,
        Serial { seat: name, serial }: Serial,
        revision: u64,
        qh: &QueueHandle<Self>,
    ) -> Result<SelectionId, &'static str> {
        let seat = self.seats.get_mut(&name).ok_or("input seat is gone")?;
        let manager = self
            .manager
            .as_ref()
            .ok_or("no Wayland data device manager")?;
        let device = seat.device.as_ref().ok_or("no Wayland data device")?;
        let source = manager.create_data_source(qh, name);
        source.offer(PNG.into());
        device.set_selection(Some(&source), serial);
        let id = SelectionId {
            seat: name,
            source: source.id(),
        };
        // A compositor can ignore set_selection without cancelling either source.
        seat.selection = Some(Selection {
            source,
            png: None,
            revision,
        });
        Ok(id)
    }

    fn selection<'a>(
        seats: &'a mut HashMap<u32, Seat>,
        id: &SelectionId,
    ) -> Option<&'a mut Selection> {
        seats
            .get_mut(&id.seat)?
            .selection
            .as_mut()
            .filter(|selection| selection.source.id() == id.source)
    }

    fn discard(&mut self, id: &SelectionId) {
        if let Some(seat) = self.seats.get_mut(&id.seat) {
            seat.selection
                .take_if(|selection| selection.source.id() == id.source);
        }
    }

    fn publish(
        &mut self,
        Encoded { selection, png }: Encoded,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) -> Result<(), Box<dyn Error>> {
        let waiting: Vec<_> = self
            .waiting
            .extract_if(.., |(id, _)| *id == selection.source)
            .collect();
        let png = match png {
            Ok(png) => Arc::new(png),
            Err(error) => {
                self.discard(&selection);
                return Err(error.into());
            }
        };
        // A paste pipe opened before a replacement still belongs to its original frame.
        for (_, pipe) in waiting {
            self.pastes
                .send((pipe, Arc::clone(&png)))
                .map_err(|_| "clipboard writer is unavailable")?;
        }
        if let Some(current) = Self::selection(&mut self.seats, &selection) {
            current.png = Some(png);
            conn.display().sync(qh, selection);
        }
        Ok(())
    }

    fn take_serial(&mut self, input: &Input) -> Option<Serial> {
        let index = self.inputs.iter().position(|(queued, _)| queued == input)?;
        self.inputs
            .drain(..=index)
            .next_back()
            .map(|(_, serial)| serial)
    }
}

macro_rules! track_serial {
    ($module:ident::$proxy:ident, $serial:ident in $pattern:pat => $input:expr) => {
        impl Dispatch<$module::$proxy, u32> for State {
            fn event(
                state: &mut Self,
                _: &$module::$proxy,
                event: $module::Event,
                &seat: &u32,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $pattern = event {
                    state.inputs.push_back((
                        $input,
                        Serial {
                            seat,
                            serial: $serial,
                        },
                    ));
                }
            }
        }
    };
}

track_serial!(wl_keyboard::WlKeyboard, serial in wl_keyboard::Event::Key {
    serial,
    state: WEnum::Value(wl_keyboard::KeyState::Pressed),
    key, ..
} => Input::Key(PhysicalKey::from_scancode(key)));
track_serial!(wl_pointer::WlPointer, serial in wl_pointer::Event::Button {
    serial,
    button: BTN_LEFT,
    state: WEnum::Value(wl_pointer::ButtonState::Released),
    ..
} => Input::Button);
track_serial!(wl_touch::WlTouch, serial in wl_touch::Event::Up { serial, id, .. } => Input::Touch(id));

delegate_noop!(State: ignore WlDataDeviceManager);
delegate_noop!(State: ignore wl_data_offer::WlDataOffer);

impl Dispatch<WlDataDevice, ()> for State {
    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
    ]);

    fn event(
        _: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // This device advertises selections. Incoming offers are unused.
        if let wl_data_device::Event::Selection { id: Some(offer) }
        | wl_data_device::Event::Enter {
            id: Some(offer), ..
        } = event
        {
            offer.destroy();
        }
    }
}

impl Dispatch<WlDataSource, u32> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        &seat: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = SelectionId {
            seat,
            source: source.id(),
        };
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == PNG => {
                if let Some(selection) = Self::selection(&mut state.seats, &id)
                    && let Some(pipe) = PastePipe::new(fd, &state.open_pastes)
                {
                    if let Some(png) = &selection.png {
                        let _ = state.pastes.send((pipe, Arc::clone(png)));
                    } else {
                        state.waiting.push((id.source, pipe));
                    }
                }
            }
            wl_data_source::Event::Cancelled => state.discard(&id),
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, SelectionId> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        selection: &SelectionId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(current) = Self::selection(&mut state.seats, selection) {
            state.copied = Some(current.revision);
        }
    }
}

fn work(
    requests: channel::Channel<(PastePipe, Arc<Vec<u8>>)>,
    stop: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let mut event_loop = EventLoop::try_new()?;
    let handle = event_loop.handle();
    let pipes = handle.clone();
    let requests = handle.insert_source(requests, move |event, _, &mut ()| {
        if let channel::Event::Msg((pipe, png)) = event {
            write_pipe(&pipes, pipe, png);
        }
    })?;
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        if let Err(error) = event_loop.dispatch(None, &mut ()) {
            break Err(error.into());
        }
    };
    // The request callback owns a loop handle. Remove it before dropping the loop.
    handle.remove(requests);
    result
}

fn write_pipe(handle: &LoopHandle<'_, ()>, pipe: PastePipe, png: Arc<Vec<u8>>) {
    let fd = pipe.as_fd().as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return;
    }
    let mut written = 0;
    let pipe = Generic::new(pipe, Interest::WRITE, Mode::Level);
    let _ = handle.insert_source(pipe, move |_, pipe, _| {
        Ok(match (&pipe.file).write(&png[written..]) {
            Ok(n) if n > 0 && written + n < png.len() => {
                written += n;
                PostAction::Continue
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                PostAction::Continue
            }
            _ => PostAction::Remove,
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    #[test]
    fn replacement_releases_previous_source_without_cancellation() {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let (pastes, requests) = channel::channel();
        let mut state = State::new(pastes, Arc::default());
        let registry = conn.display().get_registry(&qh, ());
        for (name, interface, version) in [
            (1, "wl_data_device_manager", 3),
            (2, "wl_seat", 7),
            (3, "wl_seat", 7),
        ] {
            State::event(
                &mut state,
                &registry,
                wl_registry::Event::Global {
                    name,
                    interface: interface.into(),
                    version,
                },
                &(),
                &conn,
                &qh,
            );
        }
        let claim = |state: &mut State, seat, serial| {
            let id = state
                .claim(Serial { seat, serial }, u64::from(serial), &qh)
                .unwrap();
            let source = WlDataSource::from_id(&conn, id.source.clone()).unwrap();
            (id, source)
        };
        let (first, first_source) = claim(&mut state, 2, 1);
        let (_, other_seat_source) = claim(&mut state, 3, 2);
        let (_reader, writer) = io::pipe().unwrap();
        State::event(
            &mut state,
            &first_source,
            wl_data_source::Event::Send {
                mime_type: PNG.into(),
                fd: writer.into(),
            },
            &2,
            &conn,
            &qh,
        );

        let (second, second_source) = claim(&mut state, 2, 3);
        assert!(!first_source.is_alive());
        State::event(
            &mut state,
            &first_source,
            wl_data_source::Event::Cancelled,
            &2,
            &conn,
            &qh,
        );
        for (id, png) in [(&first, vec![1]), (&second, vec![2])] {
            state
                .publish(
                    Encoded {
                        selection: id.clone(),
                        png: Ok(png),
                    },
                    &conn,
                    &qh,
                )
                .unwrap();
        }
        assert_eq!(requests.try_recv().unwrap().1.as_slice(), &[1]);
        assert_eq!(
            State::selection(&mut state.seats, &second)
                .and_then(|selection| selection.png.as_deref())
                .map(Vec::as_slice),
            Some(&[2][..])
        );

        for (id, copied) in [(first, None), (second, Some(3))] {
            let callback = conn.display().sync(&qh, id.clone());
            State::event(
                &mut state,
                &callback,
                wl_callback::Event::Done { callback_data: 0 },
                &id,
                &conn,
                &qh,
            );
            assert_eq!(state.copied, copied);
        }
        state.seats.remove(&2);
        assert!(!second_source.is_alive());
        assert!(other_seat_source.is_alive());
    }

    #[test]
    fn waiting_queued_and_active_pastes_share_a_descriptor_limit() {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let sources = [conn.display().id(), ObjectId::null()];

        let open_pastes = Arc::default();
        let open_pipe = || {
            let (_reader, writer) = io::pipe().unwrap();
            PastePipe::new(writer.into(), &open_pastes)
        };
        let event_loop = EventLoop::try_new().unwrap();
        let (_active_reader, active_writer) = io::pipe().unwrap();
        let active = PastePipe::new(active_writer.into(), &open_pastes).unwrap();
        let png = Arc::new(vec![1]);
        write_pipe(&event_loop.handle(), active, Arc::clone(&png));

        let (sender, queued) = channel::channel();
        sender.send((open_pipe().unwrap(), png)).unwrap();

        let mut waiting: Vec<_> = (0..MAX_PASTES - 2)
            .map(|i| (sources[i % 2].clone(), open_pipe().unwrap()))
            .collect();
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        assert!(PastePipe::new(writer.into(), &open_pastes).is_none());
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);

        drop(queued);
        waiting.push((sources[0].clone(), open_pipe().unwrap()));
        assert!(open_pipe().is_none());

        drop(event_loop);
        waiting.push((sources[1].clone(), open_pipe().unwrap()));
        assert!(open_pipe().is_none());
    }
}
