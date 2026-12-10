use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};

use arboard::ImageData;
use winit::event_loop::{EventLoopProxy, OwnedDisplayHandle};

use crate::capture::Event;
use crate::render::Snapshot;

enum Copy {
    Frame(Snapshot),
    Text(Arc<str>),
}

impl Copy {
    fn write(
        self,
        system: &mut arboard::Clipboard,
        pending: &AtomicUsize,
        stopping: &AtomicBool,
    ) -> Result<Option<u64>, Box<dyn Error>> {
        match self {
            Self::Text(text) => {
                system.set_text(text.as_ref())?;
                Ok(None)
            }
            Self::Frame(frame) => {
                if stopping.load(Ordering::Relaxed) || pending.load(Ordering::Acquire) > 1 {
                    return Ok(None);
                }
                let bytes = frame.read_rgba(stopping)?;
                if stopping.load(Ordering::Relaxed) || pending.load(Ordering::Acquire) > 1 {
                    return Ok(None);
                }
                system.set_image(ImageData {
                    width: frame.width as usize,
                    height: frame.height as usize,
                    bytes: bytes.into(),
                })?;
                Ok(Some(frame.revision))
            }
        }
    }
}

pub struct Clipboard {
    jobs: Sender<Copy>,
    pending: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
}

impl Clipboard {
    pub fn start(
        _: OwnedDisplayHandle,
        proxy: EventLoopProxy<Event>,
    ) -> Result<(Self, JoinHandle<()>), Box<dyn Error>> {
        let mut system = arboard::Clipboard::new()?;
        let (jobs, requests) = mpsc::channel::<Copy>();
        let pending = Arc::new(AtomicUsize::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let clipboard = Self {
            jobs,
            pending: Arc::clone(&pending),
            stopping: Arc::clone(&stopping),
        };
        let worker = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                for copy in requests {
                    let result = copy.write(&mut system, &pending, &stopping);
                    pending.fetch_sub(1, Ordering::Release);
                    match result {
                        Ok(Some(revision)) => {
                            let _ = proxy.send_event(Event::FrameCopied(revision));
                        }
                        Ok(None) => (),
                        Err(error) => eprintln!("Cannot copy to the clipboard: {error}"),
                    }
                }
            })?;
        Ok((clipboard, worker))
    }

    fn submit(&self, copy: Copy) {
        self.pending.fetch_add(1, Ordering::Release);
        if self.jobs.send(copy).is_err() {
            self.pending.fetch_sub(1, Ordering::Release);
            eprintln!("Cannot copy: clipboard worker is unavailable");
        }
    }

    pub fn copy(&self, frame: Snapshot) {
        self.submit(Copy::Frame(frame));
    }

    /// Lets egui write text immediately when idle. During a copy the same worker
    /// writes the text after any clipboard operation already in progress.
    pub fn queue_text(&self, text: &mut String) -> Option<Weak<str>> {
        if self.pending.load(Ordering::Acquire) == 0 {
            return None;
        }
        let text: Arc<str> = std::mem::take(text).into();
        let pending = Arc::downgrade(&text);
        self.submit(Copy::Text(text));
        Some(pending)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_text_copy_waits_only_for_outstanding_writes() {
        let (jobs, requests) = mpsc::channel();
        let clipboard = Clipboard {
            jobs,
            pending: Default::default(),
            stopping: Default::default(),
        };
        let mut text = String::from("selection");
        assert!(clipboard.queue_text(&mut text).is_none());
        assert_eq!(text, "selection");
        assert!(requests.try_recv().is_err());

        clipboard.submit(Copy::Text("previous".into()));
        let _in_flight = requests.recv().unwrap();
        let pending = clipboard.queue_text(&mut text).unwrap();
        assert_eq!(pending.upgrade().as_deref(), Some("selection"));
        drop(clipboard);
        let copy = requests.recv().unwrap();
        assert!(matches!(&copy, Copy::Text(text) if &**text == "selection"));
        drop(copy);
        assert!(pending.upgrade().is_none());
        assert!(requests.recv().is_err());
    }
}
