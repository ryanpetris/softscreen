use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use tokio::sync::oneshot;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::{Interface, factory};

use crate::platform::casting::{Capture, Error, SourceKind};

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 30);

pub(super) fn has_item_interop() -> bool {
    factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok()
}

pub(super) async fn open(
    kind: SourceKind,
    handle: isize,
    audio: Option<gst::Element>,
) -> Result<Capture, Error> {
    let identity = target_identity(kind, handle).ok_or("The selected source has closed")?;
    let (stop, stopped) = mpsc::channel();
    let closed = stop.clone();
    let (ready, opened) = oneshot::channel();
    let (finished, ended) = oneshot::channel();
    let thread = thread::Builder::new()
        .name("Windows capture".into())
        .spawn(move || {
            if let Err(error) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                let _ = ready.send(Err(error.into()));
                return;
            }
            match CaptureFrames::start(kind, handle, closed) {
                Ok(mut frames) => {
                    if ready.send(Ok(frames.source.clone().upcast())).is_ok() {
                        let _ = finished.send(frames.run(kind, handle, identity, stopped));
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
            unsafe { RoUninitialize() };
        })?;
    let guard = Box::new(Worker {
        stop,
        thread: Some(thread),
    });
    Ok(Capture {
        video: opened.await??,
        audio,
        ended,
        guard,
    })
}

struct CaptureFrames {
    capture: Session,
    graphics: Graphics,
    size: SizeInt32,
    source: AppSrc,
}

impl CaptureFrames {
    fn start(kind: SourceKind, handle: isize, closed: mpsc::Sender<()>) -> Result<Self, Error> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = match kind {
            SourceKind::Screen => unsafe { interop.CreateForMonitor(HMONITOR(handle as _))? },
            SourceKind::Window => unsafe { interop.CreateForWindow(HWND(handle as _))? },
            _ => return Err("Unsupported Windows capture source".into()),
        };
        let size = item.Size()?;
        let graphics = Graphics::new()?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&graphics.winrt, FORMAT, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let token = item.Closed(&TypedEventHandler::new(move |_, _| {
            let _ = closed.send(());
            Ok(())
        }))?;
        let capture = Session {
            item,
            token,
            session,
            pool,
        };
        let caps = raw_video(size)?;
        let source = AppSrc::builder()
            .caps(&caps)
            .is_live(true)
            .do_timestamp(true)
            .format(gst::Format::Time)
            .build();
        source.set_property("max-buffers", 1u64);
        source.set_property_from_str("leaky-type", "downstream");
        capture.session.StartCapture()?;
        Ok(Self {
            capture,
            graphics,
            size,
            source,
        })
    }

    fn run(
        &mut self,
        kind: SourceKind,
        handle: isize,
        identity: u32,
        stopped: mpsc::Receiver<()>,
    ) -> Result<(), Error> {
        let mut last = None;
        let mut next = Instant::now();
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
        {
            // A destroyed HWND need not produce a WGC Closed event.
            if target_identity(kind, handle) != Some(identity) {
                break;
            }
            self.graphics
                .frame(&self.capture.pool, &self.source, &mut self.size, &mut last)?;
            next = (next + PERIOD).max(Instant::now());
        }
        Ok(())
    }
}

fn raw_video(size: SizeInt32) -> Result<gst::Caps, Error> {
    if size.Width <= 0 || size.Height <= 0 {
        return Err("The selected source has no visible area".into());
    }
    Ok(gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", size.Width)
        .field("height", size.Height)
        .field("framerate", gst::Fraction::new(30, 1))
        .build())
}

fn target_identity(kind: SourceKind, handle: isize) -> Option<u32> {
    match kind {
        SourceKind::Screen => {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetMonitorInfoW(HMONITOR(handle as _), &mut info) }
                .as_bool()
                .then_some(0)
        }
        SourceKind::Window => {
            let thread = unsafe { GetWindowThreadProcessId(HWND(handle as _), None) };
            (thread != 0).then_some(thread)
        }
        _ => None,
    }
}

struct Session {
    item: GraphicsCaptureItem,
    token: i64,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Worker {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Graphics {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    staging: Option<ID3D11Texture2D>,
}

impl Graphics {
    fn new() -> Result<Self, Error> {
        let mut device = None;
        let mut context = None;
        let mut create = |driver| unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
        let device = device.ok_or("Missing D3D11 device")?;
        let context = context.ok_or("Missing D3D11 device context")?;
        unsafe {
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
        }
        let winrt =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)? }
                .cast()?;
        Ok(Self {
            device,
            context,
            winrt,
            staging: None,
        })
    }

    fn frame(
        &mut self,
        pool: &Direct3D11CaptureFramePool,
        source: &AppSrc,
        size: &mut SizeInt32,
        last: &mut Option<gst::Buffer>,
    ) -> Result<(), Error> {
        match pool.TryGetNextFrame() {
            Ok(frame) => {
                let content = frame.ContentSize()?;
                if content != *size {
                    frame.Close()?;
                    if content.Width > 0 && content.Height > 0 {
                        pool.Recreate(&self.winrt, FORMAT, 2, content)?;
                        source.set_caps(Some(&raw_video(content)?));
                        *size = content;
                        self.staging = None;
                    }
                    *last = None;
                    return Ok(());
                }
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let texture = unsafe { access.GetInterface::<ID3D11Texture2D>()? };
                *last = Some(self.readback(&texture, content)?);
                frame.Close()?;
            }
            // WinRT returns a null frame when the selected content has not changed.
            Err(error) if error.code() == windows::core::Error::empty().code() => (),
            Err(error) => return Err(error.into()),
        }
        if source.current_state() >= gst::State::Paused
            && let Some(buffer) = last
        {
            match source.push_buffer(buffer.clone()) {
                Ok(_) | Err(gst::FlowError::Flushing) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn readback(
        &mut self,
        texture: &ID3D11Texture2D,
        size: SizeInt32,
    ) -> Result<gst::Buffer, Error> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width < size.Width as u32 || desc.Height < size.Height as u32 {
            return Err("Capture texture is smaller than its frame".into());
        }
        if self.staging.is_none() {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.staging))?
            };
        }
        let staging = self
            .staging
            .as_ref()
            .ok_or("Missing D3D11 readback texture")?;
        let row_bytes = size.Width as usize * 4;
        let mut bytes = Vec::with_capacity(row_bytes * size.Height as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(staging, texture);
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            // D3D11 aligns GPU rows independently of the packed BGRA stride.
            for y in 0..size.Height as usize {
                let row = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                bytes.extend_from_slice(std::slice::from_raw_parts(row, row_bytes));
            }
            self.context.Unmap(staging, 0);
        }
        Ok(gst::Buffer::from_mut_slice(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};
    use windows::core::{PCWSTR, w};

    #[tokio::test]
    async fn cannot_open_a_destroyed_window() {
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let handle = window.0 as isize;
        assert!(target_identity(SourceKind::Window, handle).is_some());
        unsafe { DestroyWindow(window).unwrap() };
        assert!(open(SourceKind::Window, handle, None).await.is_err());
    }

    #[test]
    fn dropping_guard_waits_for_capture_to_finish() {
        let (stop, stopped) = mpsc::channel();
        let (finished, ended) = mpsc::channel();
        let thread = thread::spawn(move || {
            stopped.recv_timeout(Duration::from_secs(2)).unwrap();
            finished.send(()).unwrap();
        });
        drop(Worker {
            stop,
            thread: Some(thread),
        });
        assert_eq!(ended.try_recv(), Ok(()));
    }
}
