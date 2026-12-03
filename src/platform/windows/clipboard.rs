use std::error::Error;
use std::io::Cursor;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND};
use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BITMAPV5HEADER, LCS_GM_IMAGES};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_DIBV5;
use windows::Win32::UI::ColorSystem::LCS_sRGB;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{PCWSTR, w};
use winit::event_loop::{EventLoopProxy, OwnedDisplayHandle};

use crate::capture::Event;
use crate::render::Snapshot;

pub struct Clipboard {
    owner: HWND,
    jobs: Sender<Snapshot>,
    stopping: Arc<AtomicBool>,
    copied: bool,
}

impl Clipboard {
    pub fn start(
        _: OwnedDisplayHandle,
        proxy: EventLoopProxy<Event>,
    ) -> Result<(Self, JoinHandle<()>), Box<dyn Error>> {
        // The clipboard needs an owner even before winit creates the main window.
        let owner = unsafe {
            let module = GetModuleHandleW(PCWSTR::null())?;
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(HINSTANCE(module.0)),
                None,
            )?
        };
        let (jobs, requests) = mpsc::channel::<Snapshot>();
        let clipboard = Self {
            owner,
            jobs,
            stopping: Arc::new(AtomicBool::new(false)),
            copied: false,
        };
        let stopping = Arc::clone(&clipboard.stopping);
        let worker = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                while let Ok(snapshot) = requests.recv() {
                    if stopping.load(Ordering::Relaxed) {
                        break;
                    }
                    let revision = snapshot.revision;
                    match snapshot.encode_png(&stopping).and_then(dib) {
                        Ok(bytes) => {
                            if proxy.send_event(Event::Encoded(revision, bytes)).is_err() {
                                break;
                            }
                        }
                        Err(error) => eprintln!("Cannot copy the frame: {error}"),
                    }
                }
            })?;
        Ok((clipboard, worker))
    }

    pub fn copy(&self, snapshot: Snapshot) {
        if self.jobs.send(snapshot).is_err() {
            eprintln!("Cannot copy the frame: clipboard worker is unavailable");
        }
    }

    pub fn publish(&mut self, dib: Vec<u8>) -> Result<(), Box<dyn Error>> {
        let memory = ClipboardMemory::new(&dib)?;
        let mut opened = unsafe { OpenClipboard(Some(self.owner)) };
        for _ in 0..4 {
            if opened.is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
            opened = unsafe { OpenClipboard(Some(self.owner)) };
        }
        opened?;
        let result = unsafe {
            EmptyClipboard()
                .and_then(|()| SetClipboardData(u32::from(CF_DIBV5.0), Some(HANDLE(memory.0.0))))
        };
        if result.is_ok() {
            // The system owns the allocation after SetClipboardData succeeds.
            std::mem::forget(memory);
        }
        let closed = unsafe { CloseClipboard() };
        result?;
        closed?;
        self.copied = true;
        Ok(())
    }

    pub fn dispatch(&mut self) -> bool {
        std::mem::take(&mut self.copied)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = unsafe { DestroyWindow(self.owner) };
    }
}

struct ClipboardMemory(HGLOBAL);

impl ClipboardMemory {
    fn new(bytes: &[u8]) -> windows::core::Result<Self> {
        unsafe {
            let memory = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let data = GlobalLock(memory.0).cast::<u8>();
            if data.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            data.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            let _ = GlobalUnlock(memory.0);
            Ok(memory)
        }
    }
}

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(Some(self.0)) };
    }
}

fn dib(png: Vec<u8>) -> Result<Vec<u8>, Box<dyn Error>> {
    const HEADER: usize = size_of::<BITMAPV5HEADER>();
    let mut png = png::Decoder::new(Cursor::new(png)).read_info()?;
    let size = png
        .output_buffer_size()
        .ok_or("Clipboard image is too large")?;
    let mut bytes = vec![0; HEADER + size];
    let pixels = &mut bytes[HEADER..];
    let info = png.next_frame(pixels)?;
    let (top, bottom) = pixels.split_at_mut(info.line_size * (info.height as usize / 2));
    for (first, last) in top
        .chunks_exact_mut(info.line_size)
        .zip(bottom.chunks_exact_mut(info.line_size).rev())
    {
        first.swap_with_slice(last);
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let header = BITMAPV5HEADER {
        bV5Size: HEADER as u32,
        bV5Width: info.width.try_into()?,
        bV5Height: info.height.try_into()?,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5SizeImage: size.try_into()?,
        bV5RedMask: 0x00ff0000,
        bV5GreenMask: 0x0000ff00,
        bV5BlueMask: 0x000000ff,
        bV5AlphaMask: 0xff000000,
        bV5CSType: LCS_sRGB.0 as u32,
        bV5Intent: LCS_GM_IMAGES as u32,
        ..Default::default()
    };
    unsafe {
        bytes
            .as_mut_ptr()
            .cast::<BITMAPV5HEADER>()
            .write_unaligned(header)
    };
    Ok(bytes)
}
