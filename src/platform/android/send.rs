mod rgba;
mod service;

use super::{ACTIVITY, with_activity};
use crate::capture::{BackgroundCast, Event};
use crate::platform::casting::{Cancelled, Capabilities, Error, SourceKind};
use crate::sender::{Admission, Decision, Status};
use jni::{
    EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    objects::{JClass, JString},
};
use ring::rand::{SecureRandom, SystemRandom};
use std::future::Future;
use std::os::fd::IntoRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use tokio::sync::{mpsc, oneshot};
use winit::window::Window;

enum Reply {
    Status(Status),
    Finished(String),
    Cancelled,
    Error(String),
}

fn status_parts(status: Status) -> (i32, String) {
    match status {
        Status::Message(text) => (0, text),
        Status::IdentityChanged => (2, String::new()),
        Status::PinRequired => (3, String::new()),
        Status::WrongPin => (4, String::new()),
        Status::PairRetry(text) => (8, text),
        Status::SessionLost => (5, String::new()),
        Status::PairingChanged => (6, String::new()),
        Status::Stats(stats) => (
            7,
            serde_json::to_string(&stats).expect("only string and integer fields"),
        ),
    }
}

fn status_from_parts(kind: i32, text: String) -> Status {
    match kind {
        2 => Status::IdentityChanged,
        3 => Status::PinRequired,
        4 => Status::WrongPin,
        8 => Status::PairRetry(text),
        5 => Status::SessionLost,
        6 => Status::PairingChanged,
        7 => Status::Stats(serde_json::from_str(&text).unwrap_or_default()),
        _ => Status::Message(text),
    }
}

struct Request {
    id: i64,
    reply: mpsc::UnboundedSender<Reply>,
    admission: Admission,
    /// A cast's Stop signal. It stays here, so closing the request at
    /// Activity destruction finds a Stop the cast has not acted on yet.
    stopped: oneshot::Receiver<()>,
    /// Whether the cast took its Stop signal.
    stopping: bool,
}

static REQUEST: Mutex<Option<Request>> = Mutex::new(None);
/// Set under the `REQUEST` lock once the Activity is destroyed.
static CLOSED: AtomicBool = AtomicBool::new(false);
struct Guard(i64);

impl Guard {
    fn start(
        stopped: oneshot::Receiver<()>,
        admission: Admission,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Reply>), Error> {
        let mut active = REQUEST.lock().unwrap();
        if CLOSED.load(Ordering::Relaxed) {
            return Err("Activity closed".into());
        }
        if active.is_some() {
            return Err("A sender request is already open".into());
        }
        // The service may outlive several viewer processes and their request counters.
        let mut bytes = [0; 8];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| "Cannot allocate a cast ID")?;
        let id = (i64::from_ne_bytes(bytes) & i64::MAX).max(1);
        let (reply, results) = mpsc::unbounded_channel();
        *active = Some(Request {
            id,
            reply,
            admission,
            stopped,
            stopping: false,
        });
        Ok((Self(id), results))
    }
}

fn close_request(id: i64, stop: bool) {
    let _ = with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("closeSender"),
            jni::jni_sig!("(JZ)V"),
            &[id.into(), stop.into()],
        )?
        .v()
    });
}

/// Stops a cast at the user's request.
fn stop_cast(id: i64) {
    close_request(id, true);
}

fn decide_cast(id: i64, decision: Decision) {
    let (kind, text) = match decision {
        Decision::PairAgain => (1, String::new()),
        Decision::Pin(pin) => (2, pin),
        Decision::EndCast => {
            stop_cast(id);
            return;
        }
    };
    let _ = with_activity(|env, activity| {
        let text = env.new_string(text)?;
        env.call_method(
            activity,
            jni::jni_str!("decideCast"),
            jni::jni_sig!("(JILjava/lang/String;)V"),
            &[id.into(), kind.into(), (&text).into()],
        )?
        .v()
    });
}

impl Drop for Guard {
    fn drop(&mut self) {
        REQUEST.lock().unwrap().take();
        close_request(self.0, false);
    }
}

/// Resolves once the user presses Stop for the open request `id`, and marks
/// the request as stopping under the same lock that `closeRequest` takes.
fn stop_pressed(id: i64) -> impl Future<Output = ()> {
    std::future::poll_fn(move |cx| {
        let mut active = REQUEST.lock().unwrap();
        let Some(request) = active.as_mut().filter(|r| r.id == id && !r.stopping) else {
            return Poll::Pending;
        };
        match Pin::new(&mut request.stopped).poll(cx) {
            Poll::Ready(_) => {
                request.stopping = true;
                request.admission.close_lease();
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    })
}

pub(crate) fn observe_cast() {
    let _ = with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("observeCast"),
            jni::jni_sig!("()V"),
            &[],
        )?
        .v()
    });
}

pub(crate) async fn capabilities() -> Result<Capabilities, Error> {
    Ok(Capabilities {
        sources: vec![SourceKind::Screen],
        playback_audio: true,
    })
}

pub(crate) async fn cast_to(
    _: Arc<Window>,
    admission: Admission,
    kind: SourceKind,
    audio: bool,
    stopped: oneshot::Receiver<()>,
    mut decisions: mpsc::UnboundedReceiver<Decision>,
    status: impl Fn(Status),
) -> Result<(), Error> {
    if kind != SourceKind::Screen {
        return Err("Screen source unavailable".into());
    }
    let (guard, mut results) = {
        let encoded = zeroize::Zeroizing::new(admission.encode_transfer());
        let (guard, results) = Guard::start(stopped, admission)?;
        with_activity(|env, activity| {
            let admission = env.new_string(encoded.as_str())?;
            env.call_method(
                activity,
                jni::jni_str!("requestProjection"),
                jni::jni_sig!("(JLjava/lang/String;Z)V"),
                &[guard.0.into(), (&admission).into(), audio.into()],
            )?
            .v()
        })?;
        (guard, results)
    };
    // A stop resolves only when the Activity confirms nothing runs under this
    // ID, so the viewer cannot receive while the service still casts.
    let mut stopped = std::pin::pin!(stop_pressed(guard.0));
    let mut stopping = false;
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped, if !stopping => {
                stopping = true;
                stop_cast(guard.0);
            }
            Some(decision) = decisions.recv(), if !stopping => {
                if matches!(decision, Decision::EndCast) {
                    stopping = true;
                    if let Some(request) = &mut *REQUEST.lock().unwrap() {
                        request.stopping = true;
                        request.admission.close_lease();
                    }
                }
                decide_cast(guard.0, decision);
            }
            result = results.recv() => match result {
                Some(Reply::Status(update)) => status(update),
                Some(Reply::Finished(message)) => {
                    if !message.is_empty() {
                        status(Status::Message(message));
                    }
                    return Ok(());
                }
                Some(Reply::Error(message)) => return Err(message.into()),
                Some(Reply::Cancelled) => return Err(Cancelled.into()),
                _ => return Err("Screen sharing service closed".into()),
            },
        }
    }
}

fn reply(id: i64, value: Reply) -> bool {
    REQUEST
        .lock()
        .unwrap()
        .as_ref()
        .filter(|r| r.id == id)
        .is_some_and(|r| r.reply.send(value).is_ok())
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_requestActive(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
) -> bool {
    REQUEST.lock().unwrap().as_ref().is_some_and(|r| r.id == id)
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_duplicateAdmissionSocket(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
) -> i32 {
    REQUEST
        .lock()
        .unwrap()
        .as_ref()
        .filter(|request| request.id == id && !request.stopping)
        .and_then(|request| request.admission.duplicate_socket())
        .map_or(-1, IntoRawFd::into_raw_fd)
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_admissionSubmitted(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
) {
    if let Some(request) = REQUEST.lock().unwrap().as_mut().filter(|r| r.id == id) {
        request.admission.submitted();
    }
}

/// Ends the open request and refuses new ones when the Activity is destroyed.
/// Their results can no longer arrive, and the native thread joins the waiting
/// sender work. Returns the request's ID if the user pressed Stop for its
/// cast, which the cast may not have passed on to the Activity yet, or 0.
#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_closeRequest(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
) -> i64 {
    let mut active = REQUEST.lock().unwrap();
    CLOSED.store(true, Ordering::Relaxed);
    let Some(mut request) = active.take() else {
        return 0;
    };
    let pressed = request.stopping || request.stopped.try_recv().is_ok();
    if pressed {
        request.admission.close_lease();
    }
    if pressed { request.id } else { 0 }
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_projectionCancelled(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
) {
    reply(id, Reply::Cancelled);
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_SoftscreenActivity_castUpdate(
    mut env: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
    message: JString<'_>,
    finished: bool,
    failed: bool,
    kind: i32,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let message = message.try_to_string(env)?;
        let value = if failed {
            Reply::Error(message.clone())
        } else if finished {
            Reply::Finished(message.clone())
        } else {
            Reply::Status(status_from_parts(kind, message.clone()))
        };
        if !reply(id, value)
            && let Some((_, proxy)) = &*ACTIVITY.lock().unwrap()
        {
            let state = if id == 0 {
                BackgroundCast::Idle
            } else if finished {
                BackgroundCast::Finished {
                    id,
                    message,
                    failed,
                }
            } else {
                BackgroundCast::Active {
                    id,
                    status: status_from_parts(kind, message),
                    decide: decide_cast,
                }
            };
            let _ = proxy.send_event(Event::BackgroundCast(state));
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}
