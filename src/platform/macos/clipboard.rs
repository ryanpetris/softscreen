use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG};
use objc2_foundation::NSData;
use winit::event_loop::{EventLoopProxy, OwnedDisplayHandle};

use crate::capture::Event;
use crate::render::Snapshot;

pub struct Clipboard {
    jobs: Sender<Snapshot>,
    stopping: Arc<AtomicBool>,
    copied: bool,
}

impl Clipboard {
    /// Starts the worker that encodes snapshots off the event loop.
    pub fn start(
        _: OwnedDisplayHandle,
        proxy: EventLoopProxy<Event>,
    ) -> Result<(Self, JoinHandle<()>), Box<dyn Error>> {
        let (jobs, requests) = mpsc::channel::<Snapshot>();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                for snapshot in requests {
                    let revision = snapshot.revision;
                    match snapshot.encode_png(&stop) {
                        Ok(png) => {
                            let _ = proxy.send_event(Event::Encoded(revision, png));
                        }
                        Err(error) if !stop.load(Ordering::Relaxed) => {
                            eprintln!("Cannot copy the frame: {error}")
                        }
                        Err(_) => {}
                    }
                }
            })?;
        let clipboard = Self {
            jobs,
            stopping,
            copied: false,
        };
        Ok((clipboard, worker))
    }

    pub fn copy(&self, snapshot: Snapshot) {
        if self.jobs.send(snapshot).is_err() {
            eprintln!("Cannot copy the frame: clipboard worker is unavailable");
        }
    }

    pub fn publish(&mut self, png: Vec<u8>) -> Result<(), Box<dyn Error>> {
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        let data = NSData::with_bytes(&png);
        if !pasteboard.setData_forType(Some(&data), unsafe { NSPasteboardTypePNG }) {
            return Err("the pasteboard refused the image".into());
        }
        self.copied = true;
        Ok(())
    }

    /// Whether a frame reached the pasteboard since the last call.
    pub fn dispatch(&mut self) -> bool {
        std::mem::take(&mut self.copied)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // Dropping the sender ends the worker once it finishes or abandons
        // the current snapshot.
        self.stopping.store(true, Ordering::Relaxed);
    }
}
