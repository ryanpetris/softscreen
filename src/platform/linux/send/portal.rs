use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, RawFd};

use futures_util::StreamExt;
use gstreamer::{self as gst, prelude::*};
use serde::Serialize;
use tokio::sync::oneshot;
use zbus::{
    Connection, DynamicType, ObjectPath, OwnedFd, OwnedObjectPath, OwnedVariant, Proxy, Variant,
};

use crate::platform::casting::{Cancelled, Capture, Error, SourceKind};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
type Results = HashMap<String, OwnedVariant>;
type Options<'a> = HashMap<&'a str, Variant<'a>>;

// Each picker or cast has its own bus connection. Disconnecting it closes all
// its portal requests and sessions, including a dialog still awaiting consent.
struct Portal(Connection);

impl Drop for Portal {
    fn drop(&mut self) {
        let _ = zbus::block_on(self.0.clone().close());
    }
}

impl Portal {
    async fn connect() -> zbus::Result<Self> {
        Ok(Self(Connection::session().await?))
    }

    async fn proxy<'a>(&self, path: &'a str, interface: &'a str) -> zbus::Result<Proxy<'a>> {
        Proxy::new(&self.0, SERVICE, path, interface).await
    }

    async fn request<B: Serialize + DynamicType>(
        &self,
        proxy: &Proxy<'_>,
        method: &str,
        body: &B,
    ) -> Result<Option<Results>, Error> {
        let name = self
            .0
            .unique_name()
            .ok_or("Missing D-Bus connection name")?;
        let sender = name.trim_start_matches(':').replace('.', "_");
        let path = format!("{DESKTOP}/request/{sender}/{method}");
        let request = self.proxy(&path, "org.freedesktop.portal.Request").await?;
        let mut responses = request.receive_signal("Response").await?;
        let mut owner = proxy.receive_owner_changed().await?;
        let handle: OwnedObjectPath = proxy.call(method, body).await?;
        if handle.as_str() != path {
            return Err("Unexpected portal request handle".into());
        }
        let response = tokio::select! {
            biased;
            response = responses.next() => response,
            _ = async { while let Some(Some(_)) = owner.next().await {} } => None,
        }
        .ok_or_else(|| {
            zbus::Error::FDO(Box::new(zbus::fdo::Error::Disconnected(
                "The desktop portal disconnected".into(),
            )))
        })?;
        let (result, values): (u32, Results) = response.body().deserialize()?;
        match result {
            0 => Ok(Some(values)),
            1 => Ok(None),
            _ => Err(format!("The desktop portal could not complete {method}").into()),
        }
    }
}

fn options(method: &str) -> Options<'_> {
    HashMap::from([("handle_token", method.into())])
}

pub(super) async fn source_types() -> Result<u32, Error> {
    if gst::ElementFactory::find("pipewiresrc").is_none() {
        return Ok(0);
    }
    let result = async {
        let portal = Portal::connect().await?;
        let proxy = portal.proxy(DESKTOP, SCREENCAST).await?;
        Ok::<_, Error>(proxy.get_property("AvailableSourceTypes").await?)
    }
    .await;
    match result {
        Err(error) if unavailable(&error) => Ok(0),
        other => other,
    }
}

pub(super) fn unavailable(error: &Error) -> bool {
    match error.downcast_ref::<zbus::Error>() {
        Some(zbus::Error::FDO(fdo)) => matches!(
            fdo.as_ref(),
            zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::UnknownProperty(_)
                | zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::Disconnected(_)
        ),
        Some(zbus::Error::Connection(io, _) | zbus::Error::InputOutput(io)) => matches!(
            io.kind(),
            ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
        ),
        Some(zbus::Error::MethodError(name, ..)) => matches!(
            name.as_str(),
            "org.freedesktop.portal.Error.NotAvailable"
                | "org.freedesktop.portal.Error.NotSupported"
        ),
        Some(zbus::Error::Address(_) | zbus::Error::InterfaceNotFound) => true,
        _ => false,
    }
}

fn apply_window_crop() -> Result<gst::Element, Error> {
    let crop = gst::ElementFactory::make("videocrop").build()?;
    let sink = crop.static_pad("sink").ok_or("Missing video crop pad")?;
    sink.add_probe(gst::PadProbeType::BUFFER, |pad, probe| {
        let Some(crop) = pad.parent_element() else {
            return gst::PadProbeReturn::Drop;
        };
        let margins = match probe
            .buffer()
            .and_then(|buffer| buffer.meta::<gstreamer_video::VideoCropMeta>())
        {
            None => (0, 0),
            Some(meta) => {
                let Some(caps) = pad.current_caps() else {
                    return gst::PadProbeReturn::Drop;
                };
                let Ok(info) = gstreamer_video::VideoInfo::from_caps(&caps) else {
                    return gst::PadProbeReturn::Drop;
                };
                let (x, y, w, h) = meta.rect();
                if w == 0
                    || h == 0
                    || x.checked_add(w).is_none_or(|end| end > info.width())
                    || y.checked_add(h).is_none_or(|end| end > info.height())
                {
                    return gst::PadProbeReturn::Drop;
                }
                // videocrop reads the crop origin from the buffer metadata.
                // Its margins set the negotiated size of the visible window.
                ((info.width() - w) as i32, (info.height() - h) as i32)
            }
        };
        if margins != (crop.property("right"), crop.property("bottom")) {
            crop.set_properties(&[("right", &margins.0), ("bottom", &margins.1)]);
        }
        gst::PadProbeReturn::Ok
    });
    Ok(crop)
}

struct Session {
    _portal: Portal,
    _remote: OwnedFd,
    closed: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.closed.abort();
    }
}

pub(super) fn video_source(
    fd: RawFd,
    node: u32,
    serial: Option<u64>,
) -> Result<gst::Element, Error> {
    let builder = gst::ElementFactory::make("pipewiresrc").property("fd", fd);
    let builder = match serial {
        Some(serial) => builder.property("target-object", serial.to_string()),
        None => builder.property("path", node.to_string()),
    };
    let source = super::build_pipewire_source(builder)?;
    if source.has_property("keepalive-time") {
        source.set_property("keepalive-time", 500i32);
    }
    Ok(source)
}

pub(super) async fn capture(
    parent: &str,
    kind: SourceKind,
    audio: Option<gst::Element>,
) -> Result<Capture, Error> {
    let portal = Portal::connect().await?;
    let cast = portal.proxy(DESKTOP, SCREENCAST).await?;
    let mut opts = options("CreateSession");
    opts.insert("session_handle_token", "cast".into());
    let mut session = portal
        .request(&cast, "CreateSession", &(opts,))
        .await?
        .ok_or(Cancelled)?;
    let path = String::try_from(
        session
            .remove("session_handle")
            .ok_or("Missing portal session")?,
    )?;
    let handle = ObjectPath::try_from(path.as_str())?;
    let session = portal
        .proxy(&path, "org.freedesktop.portal.Session")
        .await?;
    let mut closed = session.receive_signal("Closed").await?;
    let mut owner = cast.receive_owner_changed().await?;

    let mut opts = options("SelectSources");
    opts.insert("types", super::source_bit(kind).into());
    if cast
        .get_property::<u32>("AvailableCursorModes")
        .await
        .unwrap_or(0)
        & 2
        != 0
    {
        opts.insert("cursor_mode", 2u32.into());
    }
    portal
        .request(&cast, "SelectSources", &(&handle, opts))
        .await?
        .ok_or(Cancelled)?;
    let start = (&handle, parent, options("Start"));
    let mut selection = portal
        .request(&cast, "Start", &start)
        .await?
        .ok_or(Cancelled)?;
    let streams: Vec<(u32, Results)> = selection
        .remove("streams")
        .ok_or("Missing portal streams")?
        .try_into()?;
    let [(node, props)] = streams.as_slice() else {
        return Err("Expected one selected video stream".into());
    };
    if let Some(source) = props.get("source_type")
        && u32::try_from(source)? != super::source_bit(kind)
    {
        return Err("The portal returned a different source type".into());
    }

    let remote: OwnedFd = cast
        .call("OpenPipeWireRemote", &(&handle, Options::new()))
        .await?;
    let serial = props
        .get("pipewire-serial")
        .map(u64::try_from)
        .transpose()?;
    let source = video_source(remote.as_raw_fd(), *node, serial)?;
    let mut caps = gst::Caps::builder("video/x-raw");
    if kind == SourceKind::Extend {
        // Mutter creates the virtual output at the consumer's negotiated size.
        caps = caps.field("width", 1920i32).field("height", 1080i32);
    }
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", caps.build())
        .build()?;
    let video = gst::Bin::new();
    video.add_many([&source, &filter])?;
    source.link(&filter)?;
    let output = if kind == SourceKind::Window {
        let crop = apply_window_crop()?;
        video.add(&crop)?;
        filter.link(&crop)?;
        crop
    } else {
        filter
    };
    video.add_pad(&gst::GhostPad::with_target(
        &output.static_pad("src").ok_or("Missing raw video pad")?,
    )?)?;
    let (end, ended) = oneshot::channel();
    let watch = tokio::spawn(async move {
        tokio::select! {
            _ = closed.next() => {},
            _ = owner.next() => {},
        }
        let _ = end.send(Ok(()));
    });
    drop(session);
    drop(cast);
    Ok(Capture {
        video: video.upcast(),
        audio,
        ended,
        guard: Box::new(Session {
            _portal: portal,
            _remote: remote,
            closed: watch,
        }),
    })
}
