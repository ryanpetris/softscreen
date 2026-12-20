use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use tokio::sync::{mpsc, oneshot, watch};
use winit::event_loop::EventLoopProxy;

use super::playback::Playback;
use super::{Offer, Pipeline, Result, Signal, initialize};
use crate::audio::Audio;
use crate::capture::{Event, Inbox};

pub struct Worker {
    pending: watch::Sender<Mutex<Option<Job>>>,
    pub init_error: Option<String>,
}

pub(super) enum Update {
    Ice(u32, String),
    Offer(Offer),
}

struct Job {
    playback: Arc<Playback>,
    offer: Offer,
    updates: mpsc::Receiver<Update>,
    stopped: oneshot::Receiver<()>,
}

pub struct Peer {
    playback: Arc<Playback>,
    updates: mpsc::Sender<Update>,
    _stop: oneshot::Sender<()>,
}

impl Worker {
    pub fn start() -> &'static Self {
        // Android can recreate the receiver while a previous pipeline is still stopping.
        static WORKER: OnceLock<Worker> = OnceLock::new();
        WORKER.get_or_init(|| {
            let (pending, mut jobs) = watch::channel(Mutex::new(None::<Job>));
            let ready = initialize().and_then(|()| {
                thread::Builder::new().name("media".into()).spawn(move || {
                    pollster::block_on(async move {
                        while jobs.changed().await.is_ok() {
                            // Only the latest offer can still belong to an active client.
                            let job = jobs.borrow_and_update().lock().unwrap().take();
                            if let Some(job) = job {
                                job.run().await;
                            }
                        }
                    });
                })?;
                Ok(())
            });
            Self {
                pending,
                init_error: ready.err().map(|error| error.to_string()),
            }
        })
    }

    pub fn offer(
        &self,
        session: u64,
        proxy: EventLoopProxy<Event>,
        inbox: Arc<Mutex<Inbox>>,
        audio: &Audio,
        events: mpsc::UnboundedSender<Signal>,
        offer: Offer,
    ) -> Result<Peer> {
        let playback = Arc::new(Playback::new(session, proxy, inbox, audio.start(), events));
        let (updates, incoming) = mpsc::channel(256);
        let (stop, stopped) = oneshot::channel();
        self.pending
            .send(Mutex::new(Some(Job {
                playback: playback.clone(),
                updates: incoming,
                offer,
                stopped,
            })))
            .map_err(|_| "Media worker stopped")?;
        Ok(Peer {
            playback,
            updates,
            _stop: stop,
        })
    }
}

impl Job {
    async fn run(mut self) {
        if self.stopped.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
            return;
        }
        let pipeline = match Pipeline::new(&self.playback) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                self.playback.fail(error.to_string());
                return;
            }
        };
        if let Err(error) = pipeline
            .receive(self.offer, &mut self.updates, &mut self.stopped)
            .await
        {
            self.playback.fail(error.to_string());
        }
    }
}

impl Peer {
    pub fn enable_playback(&self) -> bool {
        self.playback.enable()
    }

    pub fn reoffer(&self, offer: Offer) -> bool {
        self.updates.try_send(Update::Offer(offer)).is_ok()
    }

    pub fn ice(&self, mline: u32, candidate: String) -> Result<()> {
        match self.updates.try_send(Update::Ice(mline, candidate)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                Err("Too many pending ICE candidates".into())
            }
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.playback.retire();
    }
}
