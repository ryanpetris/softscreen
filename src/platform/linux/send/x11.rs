use std::env;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use tokio::process::Command;
use tokio::sync::oneshot;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo, NotifyMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat,
    ImageOrder, MapState, Visualtype, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::platform::casting::{Cancelled, Capture, Error, SourceKind};

fn is_x11_session() -> bool {
    env::var("XDG_SESSION_TYPE").map_or_else(
        |_| env::var_os("WAYLAND_DISPLAY").is_none(),
        |session| session == "x11",
    ) && env::var_os("DISPLAY").is_some()
}

pub(super) fn source_types() -> u32 {
    if !is_x11_session() {
        return 0;
    }
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return 0;
    };
    let root = conn.setup().roots[screen].root;
    let displays = monitors(&conn, root).is_ok_and(|outputs| !outputs.is_empty());
    let windows = conn
        .composite_query_version(0, 4)
        .ok()
        .and_then(|reply| reply.reply().ok())
        .is_some_and(|version| (version.major_version, version.minor_version) >= (0, 2));
    u32::from(displays) | (u32::from(windows) << 1)
}

#[derive(Clone, Copy)]
enum Target {
    Monitor(Atom),
    Window(Window),
}

fn atom(conn: &RustConnection, name: &[u8]) -> Result<Atom, Error> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}

fn monitors(conn: &RustConnection, root: Window) -> Result<Vec<MonitorInfo>, Error> {
    Ok(conn.randr_get_monitors(root, true)?.reply()?.monitors)
}

fn windows(conn: &RustConnection, root: Window) -> Result<Vec<(Target, String)>, Error> {
    let list = conn
        .get_property(
            false,
            root,
            atom(conn, b"_NET_CLIENT_LIST")?,
            AtomEnum::WINDOW,
            0,
            u32::MAX,
        )?
        .reply()?;
    let ids = match list.value32() {
        Some(windows) => windows.collect(),
        None => conn.query_tree(root)?.reply()?.children,
    };
    let name = atom(conn, b"_NET_WM_NAME")?;
    let mut choices = Vec::new();
    for id in ids {
        let Ok(attrs) = conn.get_window_attributes(id)?.reply() else {
            continue;
        };
        if attrs.override_redirect || attrs.map_state != MapState::VIEWABLE {
            continue;
        }
        for title in [name, AtomEnum::WM_NAME.into()] {
            let Ok(prop) = conn
                .get_property(false, id, title, AtomEnum::ANY, 0, 1024)?
                .reply()
            else {
                break;
            };
            if !prop.value.is_empty() {
                choices.push((
                    Target::Window(id),
                    String::from_utf8_lossy(&prop.value).into_owned(),
                ));
                break;
            }
        }
    }
    Ok(choices)
}

async fn choose(conn: &RustConnection, root: Window, kind: SourceKind) -> Result<Target, Error> {
    let (title, choices) = if kind == SourceKind::Window {
        ("Choose a Window to Share", windows(conn, root)?)
    } else {
        let mut choices = Vec::new();
        for monitor in monitors(conn, root)? {
            let label = conn.get_atom_name(monitor.name)?.reply()?.name;
            choices.push((
                Target::Monitor(monitor.name),
                String::from_utf8_lossy(&label).into_owned(),
            ));
        }
        if let [(target, _)] = choices.as_slice() {
            return Ok(*target);
        }
        ("Choose a Display to Share", choices)
    };
    if choices.is_empty() {
        return Err("No sources are available on this X11 display".into());
    }
    let mut command = Command::new("zenity");
    command.args([
        "--list",
        "--title",
        title,
        "--column",
        "ID",
        "--column",
        "Source",
        "--hide-column=1",
        "--print-column=1",
        "--hide-header",
        "--ok-label=Share",
        "--cancel-label=Cancel",
        "--",
    ]);
    for (index, (_, name)) in choices.iter().enumerate() {
        command.arg(index.to_string()).arg(name);
    }
    let id = super::dialog(&mut command).await?.ok_or(Cancelled)?;
    let index: usize = id.to_str().ok_or("Invalid source selection")?.parse()?;
    Ok(choices.get(index).ok_or("Unknown source selection")?.0)
}

struct Frame {
    drawable: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

struct Desktop {
    conn: RustConnection,
    root: Window,
    target: Target,
    format: &'static str,
}

impl Desktop {
    fn new(conn: RustConnection, screen: usize, target: Target) -> Result<Self, Error> {
        let setup = conn.setup();
        let screen = &setup.roots[screen];
        let root = screen.root;
        let (visual, depth) = match target {
            Target::Monitor(_) => {
                conn.randr_select_input(
                    root,
                    NotifyMask::SCREEN_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::CRTC_CHANGE,
                )?
                .check()?;
                (screen.root_visual, screen.root_depth)
            }
            Target::Window(id) => {
                conn.change_window_attributes(
                    id,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )?
                .check()?;
                let visual = conn.get_window_attributes(id)?.reply()?.visual;
                conn.composite_redirect_window(id, Redirect::AUTOMATIC)?
                    .check()?;
                (visual, conn.get_geometry(id)?.reply()?.depth)
            }
        };
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|v| v.visual_id == visual)
            .ok_or("Unknown X11 window visual")?;
        let pixmap = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or("Unknown X11 pixmap format")?;
        let format = pixel_format(setup.image_byte_order, visual, pixmap.bits_per_pixel)
            .filter(|_| pixmap.scanline_pad == 32)
            .ok_or("Unsupported X11 pixel format")?;
        Ok(Self {
            conn,
            root,
            target,
            format,
        })
    }

    fn frame(&self) -> Result<Frame, Error> {
        match self.target {
            Target::Monitor(name) => {
                let monitor = monitors(&self.conn, self.root)?
                    .into_iter()
                    .find(|m| m.name == name)
                    .ok_or("The selected monitor was disconnected")?;
                Ok(Frame {
                    drawable: self.root,
                    x: monitor.x,
                    y: monitor.y,
                    width: monitor.width,
                    height: monitor.height,
                })
            }
            Target::Window(id) => {
                // A new pixmap follows resizes. Its pixels belong only to this
                // window, even when another window covers it.
                let pixmap = self.conn.generate_id()?;
                self.conn
                    .composite_name_window_pixmap(id, pixmap)?
                    .check()?;
                let size = self.conn.get_geometry(pixmap)?.reply()?;
                Ok(Frame {
                    drawable: pixmap,
                    x: 0,
                    y: 0,
                    width: size.width,
                    height: size.height,
                })
            }
        }
    }

    fn push(&self, source: &AppSrc, last_size: &mut (u16, u16)) -> Result<(), Error> {
        while let Some(event) = self.conn.poll_for_event()? {
            match (self.target, event) {
                (Target::Window(_), Event::DestroyNotify(_) | Event::UnmapNotify(_)) => {
                    return Err("The selected window closed".into());
                }
                (
                    Target::Monitor(name),
                    Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_),
                ) if !monitors(&self.conn, self.root)?
                    .iter()
                    .any(|monitor| monitor.name == name) =>
                {
                    return Err("The selected monitor was disconnected".into());
                }
                _ => {}
            }
        }
        if source.current_state() != gst::State::Playing {
            return Ok(());
        }
        let frame = self.frame()?;
        let image = self.conn.get_image(
            ImageFormat::Z_PIXMAP,
            frame.drawable,
            frame.x,
            frame.y,
            frame.width,
            frame.height,
            u32::MAX,
        )?;
        if matches!(self.target, Target::Window(_)) {
            self.conn.free_pixmap(frame.drawable)?;
        }
        let image = image.reply()?;
        if *last_size != (frame.width, frame.height) {
            let caps = gst::Caps::builder("video/x-raw")
                .field("format", self.format)
                .field("width", i32::from(frame.width))
                .field("height", i32::from(frame.height))
                .field("framerate", gst::Fraction::new(30, 1))
                .build();
            source.set_caps(Some(&caps));
            *last_size = (frame.width, frame.height);
        }
        match source.push_buffer(gst::Buffer::from_mut_slice(image.data)) {
            Ok(_) | Err(gst::FlowError::Flushing) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn pixel_format(order: ImageOrder, visual: &Visualtype, bpp: u8) -> Option<&'static str> {
    match (
        order,
        visual.red_mask,
        visual.green_mask,
        visual.blue_mask,
        bpp,
    ) {
        (ImageOrder::LSB_FIRST, 0xff0000, 0xff00, 0xff, 32) => Some("BGRx"),
        (ImageOrder::MSB_FIRST, 0xff0000, 0xff00, 0xff, 32) => Some("xRGB"),
        (ImageOrder::LSB_FIRST, 0xff, 0xff00, 0xff0000, 32) => Some("RGBx"),
        (ImageOrder::MSB_FIRST, 0xff, 0xff00, 0xff0000, 32) => Some("xBGR"),
        (ImageOrder::LSB_FIRST, 0xff0000, 0xff00, 0xff, 24) => Some("BGR"),
        (ImageOrder::LSB_FIRST, 0xf800, 0x07e0, 0x001f, 16) => Some("RGB16"),
        (ImageOrder::LSB_FIRST, 0x7c00, 0x03e0, 0x001f, 16) => Some("RGB15"),
        _ => None,
    }
}

struct Worker {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) async fn capture(
    kind: SourceKind,
    audio: Option<gst::Element>,
) -> Result<Capture, Error> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let target = choose(&conn, root, kind).await?;
    let desktop = Desktop::new(conn, screen, target)?;
    let video = AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .do_timestamp(true)
        .property("max-buffers", 1u64)
        .property_from_str("leaky-type", "downstream")
        .build();
    let source = video.clone();
    let (end, ended) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("x11-capture".into())
        .spawn(move || {
            let mut last_size = (0, 0);
            loop {
                if let Err(error) = desktop.push(&source, &mut last_size) {
                    eprintln!("X11 capture ended: {error}");
                    let _ = source.end_of_stream();
                    break;
                }
                if stopped.recv_timeout(Duration::from_secs_f64(1.0 / 30.0))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
            let _ = end.send(Ok(()));
        })?;
    Ok(Capture {
        video: video.upcast(),
        audio,
        ended,
        guard: Box::new(Worker {
            stop,
            thread: Some(thread),
        }),
    })
}
