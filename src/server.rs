mod http;
mod pairing;
mod protocol;

use std::error::Error as StdError;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use data_encoding::HEXLOWER;

use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use winit::event_loop::EventLoopProxy;

use crate::DEFAULT_PORT;
use crate::audio::Audio;
use crate::capture::{AccessPolicy, Command, Event, Inbox, Session, Status};
use crate::discovery::ListenerAddress;
use crate::pairing::{
    RECOVERY, RECOVERY_TIMEOUT_MESSAGE, Secret, mac, parse_secret, proof_context, random,
    verify_mac,
};
use crate::{media, platform};
use http::{Listener, lan_address};
use pairing::{Access, CastRequest, Incoming, Peer};
use protocol::{ClientMessage, Reply, Socket, read, send, terminal};

type Error = Box<dyn StdError + Send + Sync>;

pub(crate) struct Service(Option<JoinHandle<()>>);

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn start(
    proxy: EventLoopProxy<Event>,
    inbox: Arc<Mutex<Inbox>>,
    commands: mpsc::UnboundedReceiver<Command>,
    audio: Arc<Audio>,
    access: watch::Receiver<AccessPolicy>,
    listening: ListenerAddress,
) -> Result<Service, Box<dyn StdError>> {
    let dir = platform::identity_dir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let native = Native {
        proxy: proxy.clone(),
        inbox,
        audio,
        media: media::Worker::start(),
    };
    let worker = thread::Builder::new()
        .name("receiver".into())
        .spawn(move || {
            let result = run_worker(runtime, commands, async move |commands| {
                run(dir, native, commands, access, listening).await;
            });
            if result.is_err() {
                let _ = proxy.send_event(Event::Status(Status {
                    error: Some("The receiver stopped unexpectedly.".into()),
                    ..Status::default()
                }));
                let _ = proxy.send_event(Event::Yielded(true));
            }
        })?;
    Ok(Service(Some(worker)))
}

fn run_worker(
    runtime: Runtime,
    mut commands: mpsc::UnboundedReceiver<Command>,
    run: impl AsyncFnOnce(&mut mpsc::UnboundedReceiver<Command>),
) -> thread::Result<()> {
    let result = catch_unwind(AssertUnwindSafe(|| runtime.block_on(run(&mut commands))));
    // A closed command channel lets the UI cast. Keep it open until the
    // runtime drops any listener tasks left behind by a panic.
    drop(runtime);
    drop(commands);
    result
}

struct Native {
    proxy: EventLoopProxy<Event>,
    inbox: Arc<Mutex<Inbox>>,
    audio: Arc<Audio>,
    media: &'static media::Worker,
}

struct Media {
    peer: media::Peer,
    signals: mpsc::UnboundedReceiver<media::Signal>,
}

impl Native {
    fn offer(&self, id: u64, offer: media::Offer) -> Result<Media, Error> {
        let (events, signals) = mpsc::unbounded_channel();
        let peer = self.media.offer(
            id,
            self.proxy.clone(),
            self.inbox.clone(),
            &self.audio,
            events,
            offer,
        )?;
        Ok(Media { peer, signals })
    }
}

struct Client {
    socket: Option<Socket>,
    request: Request,
    media: Option<Media>,
    pending_offer: bool,
    peer: Peer,
    revision: u64,
    established: bool,
    resume: Secret,
    browser_challenge: Option<Arc<Secret>>,
    recovery: Option<Instant>,
}

enum Input {
    Wire(ClientMessage),
    Media(media::Signal),
    Closed,
}

async fn wire_input(socket: &mut Option<Socket>) -> Result<Input, Error> {
    match socket {
        Some(socket) => Ok(read(socket).await?.map_or(Input::Closed, Input::Wire)),
        None => std::future::pending().await,
    }
}

async fn ready_input<T>(input: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        input = input => Some(input),
        _ = std::future::ready(()) => None,
    }
}

impl Client {
    fn new(request: CastRequest, id: u64, resume: Secret) -> Self {
        Self {
            socket: Some(request.socket),
            request: Request::new(id),
            media: None,
            pending_offer: false,
            peer: request.peer,
            revision: request.revision,
            established: false,
            resume,
            browser_challenge: None,
            recovery: None,
        }
    }

    async fn next(&mut self) -> Result<Input, Error> {
        tokio::select! {
            // A ready Stop takes precedence over a media notification.
            biased;
            wire = wire_input(&mut self.socket) => wire,
            signal = async { self.media.as_mut().unwrap().signals.recv().await }, if self.media.is_some() => {
                Ok(Input::Media(signal.unwrap_or(media::Signal::Closed)))
            }
        }
    }

    fn disconnect(&self, id: u64) -> Option<Reply> {
        (self.request.id == id).then_some(Reply::Stopped {})
    }

    fn detach(&mut self) -> Instant {
        self.socket.take();
        self.pause_media()
    }

    fn pause_media(&mut self) -> Instant {
        self.pending_offer = false;
        self.media.take();
        self.browser_challenge.take();
        self.recovery_deadline()
    }

    fn recovery_deadline(&mut self) -> Instant {
        let deadline = Instant::now() + RECOVERY;
        let deadline = self
            .request
            .setup_timeout()
            .map_or(deadline, |(at, _)| at.min(deadline));
        *self.recovery.get_or_insert(deadline)
    }

    fn recover(&mut self) {
        self.request.phase = Phase::Recovering(self.detach());
    }

    async fn stop_or_recover(&mut self) -> Option<Reply> {
        // Stop can reach signaling after the media transport has closed.
        match ready_input(wire_input(&mut self.socket)).await {
            Some(Ok(Input::Wire(ClientMessage::Stop {}))) => Some(Reply::Stopped {}),
            _ => {
                self.recover();
                None
            }
        }
    }

    fn setup_revision(&self) -> Option<u64> {
        (!self.established).then_some(self.revision)
    }

    fn stale(&self, policy: &AccessPolicy) -> bool {
        self.setup_revision()
            .is_some_and(|revision| revision != policy.revision())
    }

    fn setup_timeout(&self) -> Option<(Instant, &'static str)> {
        self.recovery
            .map(|at| (at, RECOVERY_TIMEOUT_MESSAGE))
            .or_else(|| self.request.setup_timeout())
    }

    fn timed_out(&self) -> Option<&'static str> {
        self.setup_timeout()
            .filter(|(at, _)| Instant::now() >= *at)
            .map(|(_, message)| message)
    }

    fn reattach(
        &mut self,
        socket: &mut Option<Socket>,
        peer: &Peer,
        context: Arc<Secret>,
        proof: &Secret,
    ) -> Option<Reply> {
        let resume = &self.resume;
        if &self.peer != peer
            || !verify_mac(
                resume,
                &proof_context(peer.version, &context, 0, None),
                proof,
            )
        {
            return None;
        }
        if self.timed_out().is_some() {
            return None;
        }
        let reply = Reply::Resumed {
            proof: mac(resume, &proof_context(peer.version, &context, 1, None)),
        };
        let deadline = self.detach();
        self.socket = socket.take();
        self.request.phase = Phase::AwaitingOffer(deadline);
        if !peer.native {
            self.browser_challenge = Some(context);
        }
        Some(reply)
    }

    fn verify_offer(
        &self,
        media_version: u16,
        sdp: &str,
        proof: Option<&str>,
    ) -> Result<(), Error> {
        match (&self.browser_challenge, proof) {
            (Some(challenge), Some(proof))
                if verify_mac(
                    &self.resume,
                    &proof_context(self.peer.version, challenge, 2, Some((media_version, sdp))),
                    &parse_secret(proof)?,
                ) =>
            {
                Ok(())
            }
            (None, None) if self.peer.native || matches!(self.request.phase, Phase::Connected) => {
                Ok(())
            }
            _ => Err("The sender's resumed media offer could not be verified.".into()),
        }
    }

    fn media_signal(&mut self, signal: media::Signal) -> Option<Reply> {
        match signal {
            media::Signal::Rejected => {
                self.pending_offer = false;
                Some(Reply::Rejected {})
            }
            media::Signal::Answer(media_version, sdp) => {
                self.pending_offer = false;
                let proof = self.browser_challenge.as_ref().map(|challenge| {
                    mac(
                        &self.resume,
                        &proof_context(
                            self.peer.version,
                            challenge,
                            3,
                            Some((media_version, &sdp)),
                        ),
                    )
                });
                Some(Reply::Answer {
                    media_version,
                    sdp,
                    proof,
                })
            }
            media::Signal::Connected => {
                if self
                    .media
                    .as_ref()
                    .is_some_and(|media| !media.peer.enable_playback())
                {
                    return None;
                }
                self.established = true;
                self.request.phase = Phase::Connected;
                self.recovery = None;
                None
            }
            media::Signal::Disconnected => {
                self.recovery_deadline();
                None
            }
            media::Signal::Ice { mline, candidate } => Some(Reply::Ice { mline, candidate }),
            media::Signal::TransportLost => {
                // Keep receiving Stop on signaling if the media peer closes first.
                self.request.phase = Phase::Recovering(self.pause_media());
                None
            }
            media::Signal::Error(message) => Some(Reply::error(message)),
            media::Signal::Closed => Some(Reply::Stopped {}),
        }
    }

    fn message(
        &mut self,
        input: Input,
        policy: &AccessPolicy,
        offer: impl FnOnce(u64, media::Offer) -> Result<Media, Error>,
    ) -> Result<Option<Reply>, Error> {
        if matches!(input, Input::Wire(ClientMessage::Stop {})) {
            return Ok(Some(Reply::Stopped {}));
        }
        if self.stale(policy) {
            return Ok(Some(Reply::AccessChanged {}));
        }
        if let Some(message) = self.timed_out() {
            return Ok(Some(Reply::error(message)));
        }
        match input {
            Input::Closed => {
                self.recover();
                Ok(None)
            }
            Input::Media(signal) => {
                let connected = matches!(signal, media::Signal::Connected);
                let reply = self.media_signal(signal);
                if connected && let Some(socket) = self.socket.as_mut() {
                    return Ok(socket.update_resolution(*policy));
                }
                Ok(reply)
            }
            Input::Wire(ClientMessage::Offer {
                media_version,
                sdp,
                proof,
            }) => {
                if matches!(self.request.phase, Phase::Connected) {
                    if !self.pending_offer
                        && self
                            .verify_offer(media_version, &sdp, proof.as_deref())
                            .is_ok()
                        && let Ok(next) = media::Offer::for_version(media_version, &sdp)
                        && self
                            .media
                            .as_ref()
                            .is_some_and(|media| media.peer.reoffer(next))
                    {
                        self.pending_offer = true;
                        return Ok(None);
                    }
                    return Ok(Some(Reply::Rejected {}));
                }
                let id = self.request.offer(self.recovery)?;
                self.verify_offer(media_version, &sdp, proof.as_deref())?;
                self.media = Some(offer(id, media::Offer::for_version(media_version, &sdp)?)?);
                Ok(None)
            }
            Input::Wire(ClientMessage::Ice { .. })
                if matches!(self.request.phase, Phase::Recovering(_)) =>
            {
                Ok(None)
            }
            Input::Wire(ClientMessage::Ice { mline, candidate }) => {
                self.media
                    .as_ref()
                    .ok_or("ICE requires an accepted offer.")?
                    .peer
                    .ice(mline, candidate)?;
                Ok(None)
            }
            Input::Wire(_) => Err("Unexpected signaling message during a cast.".into()),
        }
    }
}

const OFFER_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

enum Phase {
    AwaitingOffer(Instant),
    Connecting(Instant),
    Connected,
    Recovering(Instant),
}

struct Request {
    id: u64,
    phase: Phase,
}

impl Request {
    fn new(id: u64) -> Self {
        Self {
            id,
            phase: Phase::AwaitingOffer(Instant::now() + OFFER_TIMEOUT),
        }
    }

    fn session(&self) -> Session {
        Session::Active(self.id)
    }

    fn offer(&mut self, recovery: Option<Instant>) -> Result<u64, Error> {
        match self.phase {
            Phase::AwaitingOffer(_) => {
                self.phase = Phase::Connecting(
                    recovery.unwrap_or_else(|| Instant::now() + CONNECTION_TIMEOUT),
                );
                Ok(self.id)
            }
            _ => Err("This session already has an offer.".into()),
        }
    }

    fn setup_timeout(&self) -> Option<(Instant, &'static str)> {
        match self.phase {
            Phase::AwaitingOffer(at) => Some((at, "Timed out waiting for the sender's offer.")),
            Phase::Connecting(at) => Some((at, "Timed out connecting to the sender.")),
            Phase::Connected => None,
            Phase::Recovering(at) => Some((at, RECOVERY_TIMEOUT_MESSAGE)),
        }
    }
}

/// A different session requires confirmation before switching to Cast.
fn yields_to_cast(current: Session, confirmed: Session) -> bool {
    current == Session::Waiting || current == confirmed
}

async fn expired(timeout: Option<(Instant, &'static str)>) -> &'static str {
    let Some((deadline, message)) = timeout else {
        return std::future::pending().await;
    };
    sleep_until(deadline).await;
    message
}

fn finish(client: &mut Option<Client>, reply: Reply) {
    let socket = client.take().and_then(|mut active| active.socket.take());
    if let Some(mut socket) = socket {
        tokio::spawn(async move { terminal(&mut socket, reply).await });
    }
}

fn retire_stale(client: &mut Option<Client>, policy: &AccessPolicy) {
    if client.as_ref().is_some_and(|client| client.stale(policy)) {
        finish(client, Reply::AccessChanged {});
    }
}

async fn lose_listener(listener: &mut Option<Listener>, client: &mut Option<Client>) {
    if let Some(current) = client.as_mut()
        && let Some(reply) = current.stop_or_recover().await
    {
        finish(client, reply);
    }
    Listener::shutdown(listener).await;
}

async fn refresh_listener(
    listener: &mut Option<Listener>,
    client: &mut Option<Client>,
    preferred_port: &mut u16,
    address: std::io::Result<IpAddr>,
    dir: &Path,
    access: &Access,
) -> Result<bool, Error> {
    match (address, listener.as_mut()) {
        (Ok(ip), Some(bound)) if bound.addr.ip() == ip => match bound.renew(dir) {
            Ok(()) => Ok(false),
            Err(cause) => {
                lose_listener(listener, client).await;
                Err(cause)
            }
        },
        (address, _) => {
            lose_listener(listener, client).await;
            let bound = Listener::bind(address?, *preferred_port, dir, access.clone()).await?;
            *preferred_port = bound.addr.port();
            *listener = Some(bound);
            Ok(true)
        }
    }
}

async fn admit_request(
    client: &mut Option<Client>,
    last_id: &mut u64,
    error: &mut Option<String>,
    policy: AccessPolicy,
    mut request: CastRequest,
) -> Option<media::Offer> {
    retire_stale(client, &policy);
    let admission = async {
        if policy.revision() != request.revision {
            return Err(Reply::AccessChanged {});
        }
        if client.is_some() {
            return Err(Reply::busy("active_session"));
        }
        if let Some(input) = ready_input(read(&mut request.socket)).await {
            match input.map_err(Reply::error)? {
                None => return Ok(None),
                Some(ClientMessage::Stop {}) => return Err(Reply::Stopped {}),
                Some(_) => {
                    return Err(Reply::error(
                        "Unexpected signaling message before the grant.",
                    ));
                }
            }
        }
        if let Some(cause) = &media::Worker::start().init_error {
            return Err(Reply::error(cause));
        }
        let offer = request
            .sdp
            .as_ref()
            .map(|(version, sdp)| media::Offer::for_version(*version, sdp))
            .transpose()
            .map_err(Reply::cast_error)?;
        Ok(Some((random().map_err(Reply::error)?, offer)))
    }
    .await;
    let (resume, offer) = match admission {
        Ok(Some(admission)) => admission,
        Ok(None) => return None,
        Err(reply) => {
            if let Reply::Error { message, .. } = &reply {
                *error = Some(message.clone());
            }
            tokio::spawn(async move { terminal(&mut request.socket, reply).await });
            return None;
        }
    };
    *last_id += 1;
    let grant = Reply::Granted {
        resume_key: HEXLOWER.encode(resume.as_ref()),
    };
    let active = client.insert(Client::new(request, *last_id, resume));
    *error = None;
    if !send(active.socket.as_mut().unwrap(), grant).await {
        client.take();
        return None;
    }
    if offer.is_some() {
        active.request.phase = Phase::Connecting(Instant::now() + CONNECTION_TIMEOUT);
    }
    offer
}

async fn respond(client: &mut Option<Client>, error: &mut Option<String>, reply: Reply) {
    match reply {
        reply @ (Reply::Resumed { .. }
        | Reply::Answer { .. }
        | Reply::Ice { .. }
        | Reply::Rejected {}
        | Reply::Capabilities { .. }) => {
            let current = client.as_mut().unwrap();
            if !send(current.socket.as_mut().unwrap(), reply).await
                && let Some(reply) = current.stop_or_recover().await
            {
                finish(client, reply);
            }
        }
        reply => {
            if let Reply::Error { message, .. } = &reply {
                *error = Some(message.clone());
            }
            finish(client, reply);
        }
    }
}

async fn run(
    dir: PathBuf,
    native: Native,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    mut access: Access,
    listening: ListenerAddress,
) {
    let mut refresh = tokio::time::interval(Duration::from_secs(5));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    #[cfg(target_os = "android")]
    let mut foreground = false;
    #[cfg(not(target_os = "android"))]
    let foreground = true;
    // Android waits for the UI to learn whether its service is casting.
    let mut receiving = cfg!(not(target_os = "android"));
    let mut preferred_port = DEFAULT_PORT;
    let mut listener: Option<Listener> = None;
    let mut client: Option<Client> = None;
    let mut last_id = 0;
    let mut last_status = Status::default();
    let mut error = None;
    loop {
        let timeout = client.as_ref().and_then(Client::setup_timeout);
        let revision = client.as_ref().and_then(Client::setup_revision);
        let live = client
            .as_ref()
            .is_some_and(|c| matches!(c.request.phase, Phase::Connected));
        let mut requested = None;
        let mut yielded = None;
        let reply = tokio::select! {
            message = expired(timeout) => {
                let policy = access.borrow();
                retire_stale(&mut client, &policy);
                client.is_some().then(|| Reply::error(message))
            }
            _ = async {
                if access.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }, if live || revision.is_some() => {
                let policy = *access.borrow_and_update();
                retire_stale(&mut client, &policy);
                if live {
                    client.as_mut().unwrap().socket.as_mut().unwrap().update_resolution(policy)
                } else {
                    None
                }
            }
            command = commands.recv() => match command {
                None => break,
                #[cfg(target_os = "android")]
                Some(Command::Foreground(active)) => {
                    foreground = active;
                    if active {
                        refresh.reset_immediately();
                    } else {
                        finish(&mut client, Reply::Stopped {});
                        Listener::shutdown(&mut listener).await;
                        error = None;
                    }
                    None
                }
                Some(Command::Cast(confirmed)) => {
                    retire_stale(&mut client, &access.borrow());
                    let current = client.as_ref().map_or(Session::Waiting, |c| c.request.session());
                    let yields = yields_to_cast(current, confirmed);
                    if yields {
                        receiving = false;
                        finish(&mut client, Reply::Stopped {});
                        Listener::shutdown(&mut listener).await;
                        error = None;
                    }
                    yielded = Some(yields);
                    None
                }
                Some(Command::Receive) => {
                    if !std::mem::replace(&mut receiving, true) {
                        refresh.reset_immediately();
                    }
                    None
                }
                Some(Command::Disconnect(id)) => {
                    let policy = access.borrow();
                    retire_stale(&mut client, &policy);
                    client.as_ref().and_then(|c| c.disconnect(id))
                }
            },
            _ = refresh.tick(), if foreground && receiving => {
                retire_stale(&mut client, &access.borrow());
                if !platform::casting::released() {
                    finish(&mut client, Reply::Stopped {});
                    Listener::shutdown(&mut listener).await;
                    error = Some("Waiting for screen sharing to stop".into());
                } else {
                    let address = lan_address(listener.as_ref().map(|bound| bound.addr.ip()));
                    match refresh_listener(&mut listener, &mut client, &mut preferred_port, address, &dir, &access).await {
                        Ok(true) => {
                            listener.as_mut().unwrap().publish(&listening);
                            error = None;
                        }
                        Err(cause) => error = Some(cause.to_string()),
                        Ok(false) => (),
                    }
                }
                None
            }
            incoming = async { listener.as_mut().unwrap().next().await }, if listener.is_some() => {
                match incoming {
                    Ok(socket) => {
                        requested = Some(socket);
                        // Check one incumbent frame without letting a quiet socket delay admission.
                        if let Some(current) = client.as_mut()
                            && let Some(input) = ready_input(wire_input(&mut current.socket)).await
                        {
                            input.and_then(|i| current.message(i, &access.borrow(), |id, offer| native.offer(id, offer)))
                                .unwrap_or_else(|cause| Some(Reply::cast_error(cause)))
                        } else {
                            None
                        }
                    }
                    Err(cause) => {
                        retire_stale(&mut client, &access.borrow());
                        lose_listener(&mut listener, &mut client).await;
                        error = Some(cause.to_string());
                        None
                    }
                }
            }
            input = async { client.as_mut().unwrap().next().await }, if client.is_some() => {
                input.and_then(|input| {
                    let current = client.as_mut().unwrap();
                    current.message(input, &access.borrow(), |id, offer| native.offer(id, offer))
                }).unwrap_or_else(|cause| Some(Reply::cast_error(cause)))
            },
        };
        if let Some(reply) = reply {
            respond(&mut client, &mut error, reply).await;
        }
        match requested {
            Some(Incoming::Request(request)) => {
                let policy = *access.borrow();
                if let Some(offer) =
                    admit_request(&mut client, &mut last_id, &mut error, policy, request).await
                {
                    let active = client.as_mut().unwrap();
                    match native.offer(active.request.id, offer) {
                        Ok(media) => active.media = Some(media),
                        Err(cause) => {
                            respond(&mut client, &mut error, Reply::cast_error(cause)).await
                        }
                    }
                }
            }
            Some(Incoming::Resume {
                socket,
                peer,
                context,
                proof,
            }) => {
                let mut socket = Some(socket);
                let reply = {
                    let policy = access.borrow();
                    retire_stale(&mut client, &policy);
                    client
                        .as_mut()
                        .and_then(|c| c.reattach(&mut socket, &peer, context, &proof))
                };
                if let Some(reply) = reply {
                    respond(&mut client, &mut error, reply).await;
                } else {
                    let mut socket = socket.unwrap();
                    tokio::spawn(async move {
                        terminal(
                            &mut socket,
                            Reply::error("The previous cast cannot be resumed."),
                        )
                        .await
                    });
                }
            }
            None => (),
        }
        let status = Status {
            endpoint: listener.as_ref().map(|l| l.endpoint.clone()),
            session: client
                .as_ref()
                .map_or(Session::Waiting, |c| c.request.session()),
            error: error.clone().or_else(|| native.media.init_error.clone()),
        };
        if last_status != status {
            last_status = status.clone();
            if native.proxy.send_event(Event::Status(status)).is_err() {
                break;
            }
        }
        // The answer follows the status that shows the ended session.
        if let Some(yields) = yielded
            && native.proxy.send_event(Event::Yielded(yields)).is_err()
        {
            break;
        }
    }
    Listener::shutdown(&mut listener).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::Ipv4Addr;
    use std::rc::Rc;

    use gstreamer::prelude::*;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use crate::platform::casting::Capture;
    use crate::sender::{self, Decision as CastDecision, Status as CastStatus};
    use crate::settings::Pin;

    async fn status_where(
        statuses: &mut mpsc::UnboundedReceiver<CastStatus>,
        matches: impl Fn(&CastStatus) -> bool,
    ) -> CastStatus {
        loop {
            let status = statuses.recv().await.unwrap();
            if matches(&status) {
                return status;
            }
        }
    }

    #[tokio::test]
    async fn actual_native_tls_resumes_only_the_pinned_issuer_and_reuses_capture() {
        gstreamer::init().unwrap();
        for (changed, require_pin, ice_first) in [
            (false, false, false),
            (false, true, false),
            (false, true, true),
            (true, false, false),
            (true, true, false),
        ] {
            timeout(Duration::from_secs(12), async {
                let first_dir = tempfile::tempdir().unwrap();
                let replacement_dir = tempfile::tempdir().unwrap();
                let pin = require_pin.then(|| Pin::parse("012345").unwrap());
                let policy = AccessPolicy::new(pin);
                let (_policy_tx, access) = watch::channel(policy);
                let ip = Ipv4Addr::LOCALHOST.into();
                let mut first = Listener::bind(ip, 0, first_dir.path(), access.clone())
                    .await
                    .unwrap();
                let port = first.addr.port();
                let endpoint = first.endpoint.url.clone();
                let issued = match sender::pair(&endpoint).await.unwrap() {
                    sender::Pairing::Open(admission) => {
                        assert!(!require_pin);
                        admission
                    }
                    sender::Pairing::PinRequired(challenge) => {
                        if !changed && !ice_first {
                            assert!(matches!(
                                challenge.verify("012346").await,
                                Err(sender::PairError::WrongPin)
                            ));
                            assert!(timeout(Duration::from_millis(40), first.next()).await.is_err());
                        }
                        challenge.verify(pin.unwrap().as_str()).await.unwrap()
                    }
                };
                assert!(timeout(Duration::from_millis(40), first.next()).await.is_err());
                // A viewer-to-service transfer uses the same single-use admission.
                let transfer = zeroize::Zeroizing::new(issued.encode_transfer());
                let admission = sender::Admission::from_transfer(&transfer).unwrap();

                let source = gstreamer::ElementFactory::make("appsrc")
                    .property("is-live", true)
                    .build()
                    .unwrap();
                let (held, ended) = oneshot::channel();
                let owner = Rc::new(held);
                let ownership = Rc::downgrade(&owner);
                let capture = Capture {
                    video: source.clone(),
                    audio: None,
                    ended,
                    guard: Box::new(owner),
                };
                let (decide, decisions) = mpsc::unbounded_channel();
                let (_stop, stopped) = oneshot::channel();
                let (status, mut statuses) = mpsc::unbounded_channel();
                let sender = sender::cast(admission, capture, stopped, decisions, |event| {
                    let _ = status.send(event);
                });

                let receiver = async {
                    let mut first = Some(first);
                    let mut client = None;
                    let mut last_id = 0;
                    let mut status_error = None;
                    let Incoming::Request(request) = first.as_mut().unwrap().next().await.unwrap() else {
                        panic!("expected a native request");
                    };
                    assert!(admit_request(&mut client, &mut last_id, &mut status_error, policy, request).await.is_none());
                    assert_eq!(client.as_ref().unwrap().request.session(), Session::Active(1));
                    assert_eq!(source.current_state(), gstreamer::State::Null);

                    let active = client.as_mut().unwrap();
                    assert!(matches!(
                        read(active.socket.as_mut().unwrap()).await.unwrap(),
                        Some(ClientMessage::Offer { proof: None, .. }),
                    ));

                    assert_ne!(source.current_state(), gstreamer::State::Null);
                    active.request.offer(None).unwrap();
                    let deadline = if ice_first {
                        assert!(active.media_signal(media::Signal::Connected).is_none());
                        assert!(active.media_signal(media::Signal::Disconnected).is_none());
                        assert!(matches!(active.request.phase, Phase::Connected));
                        assert!(active.socket.is_some());
                        assert!(active.recovery.is_some());

                        assert!(active.media_signal(media::Signal::Connected).is_none());
                        assert!(active.recovery.is_none());
                        assert!(active.media_signal(media::Signal::Disconnected).is_none());
                        let deadline = active.recovery;
                        assert!(active.media_signal(media::Signal::TransportLost).is_none());
                        assert!(matches!(active.request.phase, Phase::Recovering(_)));
                        assert!(active.socket.is_some());
                        assert_eq!(active.recovery, deadline);
                        deadline
                    } else {
                        None
                    };
                    let mut preferred_port = port;
                    #[cfg(target_os = "linux")]
                    if ice_first {
                        let ip = Ipv4Addr::new(127, 0, 0, 2).into();
                        assert!(
                            refresh_listener(
                                &mut first,
                                &mut client,
                                &mut preferred_port,
                                Ok(ip),
                                first_dir.path(),
                                &access,
                            )
                            .await
                            .unwrap()
                        );
                        let bound = first.as_ref().unwrap();
                        assert_eq!(bound.addr.ip(), ip);
                        assert!(matches!(
                            sender::pair(&bound.endpoint.url).await.unwrap(),
                            sender::Pairing::PinRequired(_)
                        ));
                    }
                    assert!(
                        refresh_listener(
                            &mut first,
                            &mut client,
                            &mut preferred_port,
                            Err(std::io::ErrorKind::AddrNotAvailable.into()),
                            first_dir.path(),
                            &access,
                        )
                        .await
                        .is_err()
                    );
                    assert!(first.is_none());
                    let active = client.as_ref().unwrap();
                    assert!(active.socket.is_none());
                    assert!(active.media.is_none());
                    assert_eq!(active.request.session(), Session::Active(1));
                    let recovery = active.recovery.unwrap();
                    if let Some(deadline) = deadline {
                        assert_eq!(recovery, deadline);
                    }
                    let dir = if changed {
                        replacement_dir.path()
                    } else {
                        first_dir.path()
                    };
                    assert!(
                        refresh_listener(
                            &mut first,
                            &mut client,
                            &mut preferred_port,
                            Ok(ip),
                            dir,
                            &access,
                        )
                        .await
                        .unwrap()
                    );
                    let replacement = first.as_mut().unwrap();
                    let active = client.as_mut().unwrap();
                    assert_eq!(replacement.addr.port(), port);
                    assert_eq!(active.recovery, Some(recovery));
                    assert_eq!(active.request.setup_timeout(), Some((recovery, RECOVERY_TIMEOUT_MESSAGE)));

                    if changed {
                        assert_eq!(
                            status_where(&mut statuses, |s| matches!(
                                s,
                                CastStatus::IdentityChanged
                            ))
                            .await,
                            CastStatus::IdentityChanged,
                        );
                        assert!(ownership.upgrade().is_some());
                        assert_eq!(source.current_state(), gstreamer::State::Null);
                        assert!(
                            timeout(Duration::from_millis(40), replacement.next())
                                .await
                                .is_err()
                        );
                        decide.send(CastDecision::PairAgain).unwrap();
                        if require_pin {
                            status_where(&mut statuses, |s| matches!(s, CastStatus::PinRequired))
                                .await;
                            decide.send(CastDecision::Pin("012346".into())).unwrap();
                            status_where(&mut statuses, |s| matches!(s, CastStatus::WrongPin))
                                .await;
                            assert!(ownership.upgrade().is_some());
                            decide.send(CastDecision::Pin("012345".into())).unwrap();
                        }
                        // The changed issuer belongs to a different receiver.
                        finish(&mut client, Reply::Stopped {});
                        let Incoming::Request(request) = replacement.next().await.unwrap() else {
                            panic!("expected a fresh native request");
                        };
                        assert!(admit_request(&mut client, &mut last_id, &mut status_error, policy, request).await.is_none());

                        let fresh = client.as_mut().unwrap();
                        assert!(ownership.upgrade().is_some());
                        assert_eq!(fresh.request.session(), Session::Active(2));
                        assert!(matches!(
                            read(fresh.socket.as_mut().unwrap()).await.unwrap(),
                            Some(ClientMessage::Offer { proof: None, .. }),
                        ));
                        finish(&mut client, Reply::Stopped {});
                    } else {
                        let Incoming::Resume {
                            socket,
                            peer,
                            context,
                            proof,
                        } = replacement.next().await.unwrap()
                        else {
                            panic!("expected proof on the fresh signaling connection");
                        };
                        assert_eq!(source.current_state(), gstreamer::State::Null);
                        let reply = active
                            .reattach(&mut Some(socket), &peer, context, &proof)
                            .unwrap();
                        assert!(matches!(reply, Reply::Resumed { .. }));
                        assert!(send(active.socket.as_mut().unwrap(), reply).await);
                        assert!(matches!(
                            read(active.socket.as_mut().unwrap()).await.unwrap(),
                            Some(ClientMessage::Offer { proof: None, .. }),
                        ));
                        assert_eq!(active.request.session(), Session::Active(1));
                        assert!(ownership.upgrade().is_some());
                        assert!(active.disconnect(2).is_none());
                        let stopped = active.disconnect(1).unwrap();
                        assert!(matches!(stopped, Reply::Stopped {}));
                        finish(&mut client, stopped);
                    }
                    Listener::shutdown(&mut first).await;
                };
                let ((), cast) = tokio::join!(receiver, sender);
                drop(issued);
                assert!(ownership.upgrade().is_none());
                cast.unwrap();
            })
            .await
            .unwrap_or_else(|_| {
                panic!("timed out with changed={changed}, require_pin={require_pin}, ice_first={ice_first}")
            });
        }
    }

    #[test]
    fn receiver_panic_closes_commands_only_after_runtime_teardown() {
        struct LateCast(
            mpsc::UnboundedSender<Command>,
            std::sync::mpsc::Sender<bool>,
        );

        impl Drop for LateCast {
            fn drop(&mut self) {
                let sent = self.0.send(Command::Cast(Session::Waiting)).is_ok();
                let _ = self.1.send(sent);
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sent, commands) = mpsc::unbounded_channel();
        let (during_shutdown, accepted) = std::sync::mpsc::channel();
        let dir = tempfile::tempdir().unwrap();
        let mut addr = None;
        let result = run_worker(runtime, commands, async |commands| {
            let listener = Listener::bind(
                std::net::Ipv4Addr::LOCALHOST.into(),
                0,
                dir.path(),
                watch::channel(AccessPolicy::new(None)).1,
            )
            .await
            .unwrap();
            addr = Some(listener.addr);
            let late = LateCast(sent.clone(), during_shutdown);
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(late);
            });
            let cast = Command::Cast(Session::Waiting);
            sent.send(cast).unwrap();
            assert_eq!(commands.recv().await, Some(cast));
            panic!("receiver panics during Cast");
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"receiver panics during Cast")
        );
        assert_eq!(accepted.try_recv(), Ok(true));
        assert!(sent.send(Command::Cast(Session::Waiting)).is_err());
        std::net::TcpListener::bind(addr.unwrap()).unwrap();
    }

    #[tokio::test]
    async fn admission_checks_one_ready_incumbent_frame() {
        let (tx, mut frames) = mpsc::channel(2);
        assert!(ready_input(frames.recv()).await.is_none());
        tx.send(Input::Wire(ClientMessage::Stop {})).await.unwrap();
        tx.send(Input::Closed).await.unwrap();
        assert!(matches!(
            ready_input(frames.recv()).await,
            Some(Some(Input::Wire(ClientMessage::Stop {})))
        ));
        assert!(matches!(
            ready_input(frames.recv()).await,
            Some(Some(Input::Closed))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn setup_expires_at_each_stage_until_the_peer_connects() {
        let start = Instant::now();
        let request = Request::new(1);
        assert!(expired(request.setup_timeout()).await.contains("offer"));
        assert_eq!(Instant::now() - start, OFFER_TIMEOUT);

        let mut request = Request::new(2);
        tokio::time::advance(OFFER_TIMEOUT - Duration::from_secs(1)).await;
        assert_eq!(request.offer(None).unwrap(), 2);
        let offered = Instant::now();
        tokio::time::advance(CONNECTION_TIMEOUT / 2).await;
        assert!(
            expired(request.setup_timeout())
                .await
                .contains("connecting")
        );
        assert_eq!(Instant::now() - offered, CONNECTION_TIMEOUT);

        request.phase = Phase::Connected;
        assert!(request.setup_timeout().is_none());
        assert_eq!(request.session(), Session::Active(2));
    }
}
