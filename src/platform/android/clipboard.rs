use crate::{capture::Event, render::Snapshot};
use std::error::Error;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Sender},
};
use std::thread::{self, JoinHandle};
use winit::event_loop::{EventLoopProxy, OwnedDisplayHandle};

pub struct Clipboard {
    requests: Sender<Snapshot>,
    stopped: Arc<AtomicBool>,
    copied: bool,
}

impl Clipboard {
    pub fn start(
        _: OwnedDisplayHandle,
        proxy: EventLoopProxy<Event>,
    ) -> Result<(Self, JoinHandle<()>), Box<dyn Error>> {
        let (requests, frames) = mpsc::channel::<Snapshot>();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let worker = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                for frame in frames {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let revision = frame.revision;
                    match frame.encode_png(&stop) {
                        Ok(png) => {
                            if proxy.send_event(Event::Encoded(revision, png)).is_err() {
                                break;
                            }
                        }
                        Err(e) => eprintln!("Cannot copy frame: {e}"),
                    }
                }
            })?;
        Ok((
            Self {
                requests,
                stopped,
                copied: false,
            },
            worker,
        ))
    }

    pub fn copy(&self, frame: Snapshot) {
        let _ = self.requests.send(frame);
    }

    pub fn publish(&mut self, png: Vec<u8>) -> Result<(), Box<dyn Error>> {
        super::with_activity(|env, activity| {
            let bytes = env.byte_array_from_slice(&png)?;
            env.call_method(
                activity,
                jni::jni_str!("copyFrame"),
                jni::jni_sig!("([B)V"),
                &[(&bytes).into()],
            )?
            .v()
        })?;
        self.copied = true;
        Ok(())
    }

    pub fn dispatch(&mut self) -> bool {
        std::mem::take(&mut self.copied)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}
