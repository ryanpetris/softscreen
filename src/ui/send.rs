use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::JoinHandle;

use egui::{Align, FontFamily, FontId, Key, RichText};

use super::{Emphasis, Mark, action, muted, note};
use tokio::sync::{mpsc, oneshot};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;
use zeroize::Zeroize;

#[cfg(any(test, target_os = "android"))]
use crate::capture::BackgroundCast;
use crate::capture::Event;
use crate::discovery::NearbyReceiver;
use crate::media::stats::CastStats;
use crate::platform::Shell;
use crate::platform::casting::{Cancelled, Capabilities, Error, SourceKind, prepare};
use crate::sender::{Admission, Decision, PairError, PinChallenge, Status};
use crate::settings::Pin;
use crate::tv::{Destination, Protocol, Target as TvTarget};
use crate::{platform, sender};

const WRONG_PIN: &str = "That PIN is not correct. Check the receiver's screen.";
const SHORT_PIN: &str = "Enter the six-digit PIN.";
const CHANGED: &str = "The receiver or its access changed. Connect to pair again.";
const PIN_REQUIRED: &str = "PIN Required";
const CAPTURE_RUNS: &str = "Capture keeps running while you pair again.";
/// Phosphor's Regular lock glyph.
const LOCK: &str = "\u{E2FA}";
/// Phosphor's Regular monitor glyph.
const MONITOR: &str = "\u{E32E}";
/// Phosphor's Regular squares-four glyph.
const EXTEND: &str = "\u{E464}";

enum Request {
    Sources,
    Resolve {
        host: String,
        nearby: Vec<NearbyReceiver>,
        local: Option<SocketAddr>,
    },
    /// Asks the receiver at `endpoint` whether it needs its PIN, and pairs
    /// at once when it does not. `local` is this app's own receiver
    /// address, which the receiver must not resolve to.
    Connect {
        endpoint: String,
        local: Option<SocketAddr>,
    },
    Pair {
        challenge: PinChallenge,
        pin: String,
    },
    Cast {
        target: Target,
        destination: Destination,
        decisions: mpsc::UnboundedReceiver<Decision>,
    },
}

enum Reply {
    Resolved(Vec<NearbyReceiver>),
    Sources(Capabilities),
    /// Admission to the receiver, and whether its PIN was verified for it.
    Paired {
        admission: Admission,
        verified: bool,
    },
    /// The receiver needs its PIN, with why the last one failed.
    Pin {
        challenge: PinChallenge,
        error: Option<&'static str>,
    },
    /// The receiver's identity or access changed since it asked for its
    /// PIN, so pairing starts over.
    Changed,
    Ended,
}

impl Request {
    fn label(&self) -> &'static str {
        match self {
            Self::Resolve { .. } => "Finding casting protocols",
            Self::Sources => "Checking capture sources",
            Self::Connect { .. } => "Contacting the receiver",
            Self::Pair { .. } => "Checking the PIN",
            Self::Cast { .. } => "Preparing capture",
        }
    }

    async fn run(
        self,
        window: Arc<Window>,
        mut stopped: oneshot::Receiver<()>,
        proxy: &EventLoopProxy<Event>,
    ) -> Result<Reply, Error> {
        match self {
            Self::Sources => {
                gstreamer::init()?;
                Ok(Reply::Sources(
                    prepare(&mut stopped, platform::send::capabilities()).await?,
                ))
            }
            Self::Resolve {
                host,
                nearby,
                local,
            } => prepare(
                &mut stopped,
                crate::discovery::resolve(&host, &nearby, local),
            )
            .await
            .map(Reply::Resolved),
            Self::Connect { endpoint, local } => {
                prepare(&mut stopped, async {
                    paired(
                        sender::pair_with_local(&endpoint, local).await.map(
                            |pairing| match pairing {
                                sender::Pairing::Open(admission) => Reply::Paired {
                                    admission,
                                    verified: false,
                                },
                                sender::Pairing::PinRequired(challenge) => Reply::Pin {
                                    challenge,
                                    error: None,
                                },
                            },
                        ),
                    )
                })
                .await
            }
            Self::Pair { challenge, pin } => {
                prepare(&mut stopped, async {
                    match challenge.verify(&pin).await {
                        Ok(admission) => Ok(Reply::Paired {
                            admission,
                            verified: true,
                        }),
                        Err(PairError::WrongPin) => Ok(Reply::Pin {
                            challenge,
                            error: Some(WRONG_PIN),
                        }),
                        Err(error) => paired(Err(error)),
                    }
                })
                .await
            }
            Self::Cast {
                target,
                destination,
                decisions,
            } => {
                let status = |status| {
                    let _ = proxy.send_event(Event::SenderStatus(status));
                };
                platform::cast_to(
                    window,
                    destination,
                    target.kind,
                    target.audio,
                    stopped,
                    decisions,
                    status,
                )
                .await?;
                Ok(Reply::Ended)
            }
        }
    }
}

fn paired(result: Result<Reply, PairError>) -> Result<Reply, Error> {
    match result {
        Ok(reply) => Ok(reply),
        Err(PairError::ReceiverChanged) => Ok(Reply::Changed),
        Err(error) => Err(error.to_string().into()),
    }
}

/// Where a cast goes, what it shares, and where the viewer's answers to its
/// prompts go.
#[derive(Clone)]
struct Target {
    endpoint: String,
    kind: SourceKind,
    audio: bool,
    decide: mpsc::UnboundedSender<Decision>,
}

/// What a running cast waits on the viewer for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prompt {
    /// The cast cannot go on without pairing again, for this reason.
    /// Nothing goes to the receiver until the viewer pairs again or ends
    /// the cast.
    PairAgain(Reason),
    /// Pairing again needs the receiver's PIN, with why the last one failed.
    Pin(Option<&'static str>),
}

/// Why a cast needs pairing again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Reason {
    /// The receiver came back with another identity.
    IdentityChanged,
    /// The receiver no longer knows the cast.
    SessionLost,
    /// The receiver cannot continue the current pairing.
    PairingChanged,
    Retry,
}

impl Reason {
    /// The heading and explanation for `receiver`.
    fn text(self, receiver: &str, status: &str) -> (&'static str, String) {
        match self {
            Self::Retry => ("Could Not Pair", status.to_owned()),
            Self::IdentityChanged => (
                "Receiver Identity Changed",
                format!(
                    "{receiver} is not the receiver this cast paired with. \
                     Nothing was sent to it."
                ),
            ),
            Self::SessionLost => (
                "Connection Lost",
                format!("{receiver} could not resume this cast. Pair again to keep sharing."),
            ),
            Self::PairingChanged => (
                "Pairing Interrupted",
                format!("{receiver} could not continue this pairing."),
            ),
        }
    }
}

/// What a running cast last reported.
#[derive(Default)]
struct Live {
    status: String,
    prompt: Option<Prompt>,
    stats: Option<Box<CastStats>>,
}

impl Live {
    fn new(status: &str) -> Self {
        Self {
            status: status.into(),
            ..Default::default()
        }
    }

    /// Takes a report from the cast, and returns whether it makes the PIN
    /// being entered obsolete. A progress message means the cast moved past
    /// any prompt shown before it.
    fn apply(&mut self, status: Status) -> bool {
        match status {
            Status::Message(message) => {
                self.status = message;
                self.prompt = None;
                false
            }
            Status::IdentityChanged => self.pair_again(Reason::IdentityChanged),
            Status::SessionLost => self.pair_again(Reason::SessionLost),
            Status::PairingChanged => self.pair_again(Reason::PairingChanged),
            Status::PairRetry(message) => {
                self.status = message;
                self.pair_again(Reason::Retry)
            }
            Status::PinRequired => {
                let fresh = !matches!(self.prompt, Some(Prompt::Pin(_)));
                self.prompt = Some(Prompt::Pin(None));
                fresh
            }
            Status::WrongPin => {
                self.prompt = Some(Prompt::Pin(Some(WRONG_PIN)));
                false
            }
            Status::Stats(stats) => {
                self.stats = Some(stats);
                false
            }
        }
    }

    fn pair_again(&mut self, reason: Reason) -> bool {
        // Pairing again starts another cast, with totals of its own.
        self.stats = None;
        self.prompt = Some(Prompt::PairAgain(reason));
        true
    }

    fn new_pin_rejection(&self, status: &Status) -> bool {
        matches!(status, Status::WrongPin)
            && !matches!(self.prompt, Some(Prompt::Pin(Some(WRONG_PIN))))
    }

    /// Takes the viewer's answer to a prompt, until the cast reports again.
    fn answer(&mut self, decision: &Decision) {
        self.prompt = None;
        self.status = match decision {
            Decision::Pin(_) => "Checking the PIN",
            _ => "Contacting the receiver",
        }
        .into();
    }
}

struct Worker {
    stop: Option<oneshot::Sender<()>>,
    thread: JoinHandle<Result<Reply, Error>>,
    target: Option<Target>,
    /// Whether this pairs with the receiver at `SendPanel::receiver`.
    pairing: bool,
    live: Live,
}

impl Worker {
    fn spawn(
        target: Option<Target>,
        status: &str,
        run: impl FnOnce(oneshot::Receiver<()>) -> Result<Reply, Error> + Send + 'static,
        finished: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("sender".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(stopped)));
                finished();
                result.unwrap_or_else(|_| Err("Sender worker stopped unexpectedly".into()))
            })?;
        Ok(Self {
            stop: Some(stop),
            thread,
            target,
            pairing: false,
            live: Live::new(status),
        })
    }
}

/// A cast the platform service owns, which outlived the app that started it.
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
struct Background {
    id: i64,
    live: Live,
    decide: fn(i64, Decision),
}

/// How far pairing with the receiver at `SendPanel::receiver` has come.
/// Pairing lasts until the cast it admits ends.
#[derive(Default)]
enum Pairing {
    #[default]
    None,
    /// The receiver needs its PIN, with why the last one failed. The
    /// challenge holds the receiver to the identity that asked for it.
    Pin {
        challenge: PinChallenge,
        error: Option<&'static str>,
    },
    Choose(Vec<NearbyReceiver>),
    Paired {
        destination: Destination,
        verified: bool,
    },
}

/// What the viewer chose on the card of the cast under way.
enum Action {
    Stop,
    Decide(Decision),
}

#[derive(Default)]
pub(crate) struct SendPanel {
    pub paste: bool,
    endpoint: String,
    /// The receivers discovery last found on the local network.
    nearby: Vec<NearbyReceiver>,
    /// This app's receiver address while the device still holds it, which
    /// no receiver choice can be.
    own: Option<SocketAddr>,
    /// The receiver being paired with, as the viewer entered it.
    receiver: String,
    pairing: Pairing,
    /// The PIN being entered, kept as typed so leading zeros stay.
    pin: String,
    focus_pin: bool,
    sources: Option<Capabilities>,
    selected: Option<SourceKind>,
    audio: bool,
    message: String,
    request: Option<Request>,
    worker: Option<Worker>,
    background: Option<Background>,
    /// The service cast asked to stop, which it cannot take back.
    stopped_background: Option<i64>,
    /// Checks the sources once the sender work under way winds down.
    rediscover: bool,
}

impl SendPanel {
    /// Whether a cast is preparing, waiting for the receiver, or running.
    pub fn casting(&self) -> bool {
        self.background.is_some()
            || self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.target.is_some())
    }

    /// The figures the cast under way last reported.
    pub fn stats(&self) -> Option<&CastStats> {
        let background = self.background.as_ref().map(|background| &background.live);
        let live = background.or(self.worker.as_ref().map(|worker| &worker.live))?;
        live.stats.as_deref()
    }

    /// The receiver of the cast under way, unless the platform service owns
    /// the cast and the app does not know it.
    pub fn cast_receiver(&self) -> Option<String> {
        if self.background.is_some() {
            return None;
        }
        let target = self.worker.as_ref()?.target.as_ref()?;
        Some(super::short_address(&target.endpoint))
    }

    /// Whether any sender work, including pairing or a source check, is
    /// under way.
    pub fn busy(&self) -> bool {
        self.worker.is_some() || self.background.is_some()
    }

    /// Whether the sender work under way was asked to stop and is winding
    /// down.
    pub fn stopping(&self) -> bool {
        match (&self.background, &self.worker) {
            (Some(background), _) => self.stopped_background == Some(background.id),
            (None, Some(worker)) => worker.stop.is_none(),
            (None, None) => false,
        }
    }

    /// Whether the panel shows the nearby receivers to choose from.
    pub fn browsing(&self) -> bool {
        !self.busy() && self.request.is_none() && matches!(self.pairing, Pairing::None)
    }

    pub fn set_nearby(&mut self, nearby: Vec<NearbyReceiver>, own: Option<SocketAddr>) {
        self.nearby = nearby;
        self.own = own;
    }

    /// Checks the capture sources again, once any sender work under way
    /// winds down.
    pub fn discover(&mut self) {
        if self.busy() {
            self.rediscover = true;
        } else if self.request.is_none() {
            self.rediscover = false;
            self.request = Some(Request::Sources);
        }
    }

    /// Stops all sender work, dropping any pairing or pending source check,
    /// and returns whether some of it is still winding down.
    pub fn cancel(&mut self) -> bool {
        self.request = None;
        self.rediscover = false;
        self.unpair();
        self.stop();
        self.busy()
    }

    fn unpair(&mut self) {
        self.pairing = Pairing::None;
        self.pin.clear();
        self.focus_pin = false;
    }

    #[cfg(any(test, target_os = "android"))]
    pub fn set_background(&mut self, cast: BackgroundCast) {
        let message = match cast {
            BackgroundCast::Active { id, status, decide } => {
                if self.stopped_background != Some(id) {
                    let background = match &mut self.background {
                        Some(background) if background.id == id => background,
                        background => {
                            self.message.clear();
                            background.insert(Background {
                                id,
                                live: Live::default(),
                                decide,
                            })
                        }
                    };
                    self.focus_pin |= background.live.new_pin_rejection(&status);
                    if background.live.apply(status) {
                        self.pin.clear();
                    }
                }
                return;
            }
            BackgroundCast::Idle if self.background.is_none() => return,
            BackgroundCast::Idle => "Sharing ended".into(),
            BackgroundCast::Finished { message, .. } if message.is_empty() => {
                "Sharing ended".into()
            }
            BackgroundCast::Finished { message, .. } => message,
        };
        self.background = None;
        self.stopped_background = None;
        self.pin.clear();
        self.focus_pin = false;
        self.message = message;
    }

    /// Shows the cast in progress, or the setup for the next one.
    pub fn controls(&mut self, ui: &mut egui::Ui, shell: Shell) {
        if self.busy() || self.request.is_some() {
            match self.progress_card(ui, shell) {
                Some(Action::Stop) => self.stop(),
                Some(Action::Decide(decision)) => self.decide(decision),
                None => {}
            }
            return;
        }
        match &mut self.pairing {
            Pairing::None => self.address(ui, shell),
            Pairing::Choose(routes) => {
                super::title(
                    ui,
                    if routes.len() == 1 {
                        "Confirm DLNA Streaming"
                    } else {
                        "Choose a Casting Protocol"
                    },
                );
                muted(ui, &self.receiver);
                let mut selected = None;
                super::list(ui, |ui| {
                    for route in routes.iter() {
                        if protocol_row(ui, route, routes) {
                            selected = Some(route.clone());
                        }
                    }
                });
                if let Some(route) = selected {
                    self.select_route(route);
                } else if action(ui, "Back", Emphasis::Secondary).clicked() {
                    self.unpair();
                }
            }
            Pairing::Pin { challenge, error } => {
                super::title(ui, PIN_REQUIRED);
                note(ui, &self.message);
                ui.add_space(8.0);
                let change = target_row(ui, &self.receiver, false, true);
                ui.add_space(8.0);
                if change {
                    self.unpair();
                } else if let Some(pin) =
                    pin_entry(ui, &mut self.pin, *error, &mut self.focus_pin, shell)
                {
                    match pin {
                        Ok(pin) => {
                            self.message.clear();
                            self.request = Some(Request::Pair {
                                challenge: challenge.clone(),
                                pin,
                            });
                        }
                        Err(entered) => {
                            if entered.is_none() {
                                self.message.clear();
                            }
                            *error = entered;
                        }
                    }
                }
            }
            Pairing::Paired { .. } => self.source(ui),
        }
    }

    /// Shows the nearby receivers other than this app's own, then the
    /// address of the receiver to cast to with Connect, and Paste where touch
    /// is the main input. Choosing a nearby receiver connects to it as
    /// Connect does.
    fn address(&mut self, ui: &mut egui::Ui, shell: Shell) {
        let own = self.own;
        super::title(ui, "Choose a Receiver");
        note(ui, &self.message);
        ui.add_space(4.0);
        super::heading(ui, "Nearby Receivers");
        let mut picked = None;
        super::list(ui, |ui| {
            let mut empty = true;
            for receiver in self
                .nearby
                .iter()
                .filter(|nearby| Some(nearby.address) != own)
            {
                empty = false;
                if nearby_row(ui, receiver, &self.nearby) {
                    picked = Some(receiver.clone());
                }
            }
            if empty {
                empty_row(ui, "No receivers found yet");
            }
        });
        if let Some(route) = picked {
            self.select_route(route);
            return;
        }
        let label = super::heading(ui, "Receiver Address");
        let address = self.destination(own);
        let mobile = shell == Shell::Mobile;
        let mut connect = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = super::ACTION_GAP;
            let beside = if mobile { "Paste" } else { "Connect" };
            let width = ui.available_width() - super::action_width(ui, beside) - super::ACTION_GAP;
            let edit =
                egui::TextEdit::singleline(&mut self.endpoint).hint_text("Hostname or IP address");
            let field = super::field(ui, edit, width, false).labelled_by(label.id);
            connect |= field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if mobile {
                self.paste |= action(ui, beside, Emphasis::Secondary).clicked();
            } else {
                connect |= ui
                    .add_enabled_ui(address.is_ok(), |ui| action(ui, beside, Emphasis::Primary))
                    .inner
                    .clicked();
            }
        });
        // The address keeps its width on a narrow screen, so Connect goes
        // below it.
        if mobile {
            ui.add_space(4.0);
            connect |= ui
                .add_enabled_ui(address.is_ok(), |ui| {
                    super::actions(ui, [("Connect", Emphasis::Primary)])
                })
                .inner
                .is_some();
        }
        match address {
            Err(error) if !self.endpoint.trim().is_empty() => {
                muted(ui, &error.to_string());
            }
            Ok(_) if connect => {
                let input = self.endpoint.trim().to_owned();
                if let Some(host) = sender::manual_host(&input) {
                    self.message.clear();
                    self.receiver = input;
                    self.request = Some(Request::Resolve {
                        host,
                        local: own,
                        nearby: self.nearby.clone(),
                    });
                } else {
                    self.connect(input, own);
                }
            }
            _ => {}
        }
    }

    fn resolved(&mut self, mut routes: Vec<NearbyReceiver>) {
        let airplay = routes.iter().any(|r| r.protocol == Protocol::AirPlay);
        routes.retain(|r| r.protocol != Protocol::AirPlay);
        match routes.as_slice() {
            [] => {
                self.message = if airplay {
                    "AirPlay screen mirroring is unavailable."
                } else {
                    "No compatible receiver found."
                }
                .into()
            }
            [route] if !matches!(route.protocol, Protocol::Dlna { .. }) => {
                self.select_route(routes.remove(0));
            }
            _ => self.pairing = Pairing::Choose(routes),
        }
    }

    fn select_route(&mut self, route: NearbyReceiver) {
        self.unpair();
        self.message.clear();
        let address = route.address;
        self.receiver = format!("{} ({address})", route.name);
        let target = match route.protocol {
            Protocol::Softscreen => return self.connect(format!("https://{address}"), self.own),
            Protocol::GoogleCast => TvTarget::GoogleCast(address),
            Protocol::Dlna { location } => TvTarget::Dlna { address, location },
            Protocol::AirPlay => {
                self.message = "AirPlay screen mirroring is unavailable.".into();
                return;
            }
        };
        self.pairing = Pairing::Paired {
            destination: Destination::Tv(target),
            verified: false,
        };
    }

    /// Asks the receiver at `endpoint` how it admits casts, with `own` the
    /// address of this app's receiver.
    fn connect(&mut self, endpoint: String, own: Option<SocketAddr>) {
        self.pin.clear();
        self.message.clear();
        self.request = Some(Request::Connect {
            endpoint: endpoint.clone(),
            local: own,
        });
        self.receiver = endpoint;
    }

    /// Shows the capture sources and Start Sharing for a paired receiver.
    fn source(&mut self, ui: &mut egui::Ui) {
        let verified = matches!(self.pairing, Pairing::Paired { verified: true, .. });
        super::title(ui, "Choose What to Share");
        note(ui, &self.message);
        ui.add_space(8.0);
        if target_row(ui, &self.receiver, verified, true) {
            self.unpair();
            return;
        }
        super::heading(ui, "Source");
        if let Some(sources) = &self.sources {
            if sources.sources.is_empty() {
                super::list(ui, |ui| empty_row(ui, "No capture sources available"));
            } else {
                if let Some(kind) = source_picker(ui, &sources.sources, self.selected) {
                    self.selected = Some(kind);
                }
                if sources.playback_audio {
                    ui.add_space(4.0);
                    super::list(ui, |ui| {
                        self.audio ^= super::switch(ui, self.audio, "Include Playback Audio");
                    });
                }
            }
        } else if action(ui, "Check Capture Sources", Emphasis::Secondary).clicked() {
            self.discover();
        }
        ui.add_space(12.0);
        let start = ui
            .add_enabled_ui(self.can_cast(), |ui| {
                super::actions(ui, [("Start Sharing", Emphasis::Primary)])
            })
            .inner;
        if start.is_some()
            && let Some(kind) = self.selected
            && let Pairing::Paired { destination, .. } = std::mem::take(&mut self.pairing)
        {
            let (decide, decisions) = mpsc::unbounded_channel();
            self.message.clear();
            self.request = Some(Request::Cast {
                target: Target {
                    endpoint: self.receiver.clone(),
                    kind,
                    audio: self.audio,
                    decide,
                },
                destination,
                decisions,
            });
        }
    }

    /// Shows the status of the sender work under way and what a cast
    /// shares, with Stop below them while the work can still be stopped, or
    /// Cancel before anything is shared. A cast that waits on the viewer shows
    /// its prompt instead.
    fn progress_card(&mut self, ui: &mut egui::Ui, shell: Shell) -> Option<Action> {
        let stoppable = self.busy() && !self.stopping();
        let (live, target) = match (&self.background, &self.worker) {
            (Some(background), _) => (Some(&background.live), None),
            (None, Some(worker)) => (Some(&worker.live), worker.target.as_ref()),
            (None, None) => (None, None),
        };
        let status = match live {
            Some(live) => live.status.clone(),
            None => self.request.as_ref().map_or("", Request::label).into(),
        };
        let prompt = live.and_then(|live| live.prompt).filter(|_| stoppable);
        let receiver = target.map(|target| super::short_address(&target.endpoint));
        let rows = target.map(|target| {
            vec![
                ("Receiver", receiver.clone().unwrap_or_default()),
                ("Source", source_name(target.kind).to_owned()),
                (
                    "Playback Audio",
                    if target.audio { "Requested" } else { "Off" }.to_owned(),
                ),
            ]
        });
        match prompt {
            // A prompt's buttons must not inherit the keyboard focus of the
            // card it replaces, so each prompt has its own ids.
            Some(Prompt::PairAgain(reason)) => {
                ui.push_id(reason, |ui| {
                    let (title, text) =
                        reason.text(receiver.as_deref().unwrap_or("The receiver"), &status);
                    super::status_title(ui, Mark::Warning, title);
                    muted(ui, &text);
                    ui.add_space(12.0);
                    let note = RichText::new(CAPTURE_RUNS).small().color(super::MUTED);
                    ui.add(egui::Label::new(note).wrap());
                    ui.add_space(12.0);
                    // The card does not steer toward an unknown receiver.
                    let again = match reason {
                        Reason::IdentityChanged => Emphasis::Secondary,
                        Reason::SessionLost | Reason::PairingChanged | Reason::Retry => {
                            Emphasis::Primary
                        }
                    };
                    match super::actions(
                        ui,
                        [("Stop Cast", Emphasis::Danger), ("Pair Again", again)],
                    ) {
                        Some(0) => Some(Action::Stop),
                        Some(_) => Some(Action::Decide(Decision::PairAgain)),
                        None => None,
                    }
                })
                .inner
            }
            Some(Prompt::Pin(error)) => {
                let (entered, end) = ui
                    .push_id("pin", |ui| {
                        super::title(ui, PIN_REQUIRED);
                        note(ui, &self.message);
                        if let Some(receiver) = &receiver {
                            muted(ui, receiver);
                        }
                        ui.add_space(12.0);
                        let entered =
                            pin_entry(ui, &mut self.pin, error, &mut self.focus_pin, shell);
                        ui.add_space(12.0);
                        (entered, stop_cast_footer(ui))
                    })
                    .inner;
                match entered {
                    _ if end => Some(Action::Stop),
                    Some(Ok(pin)) => {
                        self.message.clear();
                        Some(Action::Decide(Decision::Pin(pin)))
                    }
                    Some(Err(error)) => {
                        if error.is_none() {
                            self.message.clear();
                        }
                        self.set_prompt(Prompt::Pin(error));
                        None
                    }
                    None => None,
                }
            }
            None => {
                let pairing = match &self.worker {
                    Some(worker) => worker.pairing,
                    None => matches!(
                        self.request,
                        Some(
                            Request::Resolve { .. }
                                | Request::Connect { .. }
                                | Request::Pair { .. }
                        )
                    ),
                };
                // The sender ends its one-sentence reports with a period,
                // which a title leaves out.
                let status = match status.strip_suffix('.') {
                    Some(sentence) if !sentence.contains(". ") => sentence,
                    _ => &status,
                };
                let mark = match status {
                    "Sharing" | "Sharing without audio" => Mark::Live,
                    _ => Mark::Busy,
                };
                super::status_title(ui, mark, status);
                if let Some(rows) = rows {
                    ui.add_space(8.0);
                    details(ui, rows);
                } else if pairing && self.background.is_none() {
                    ui.add_space(8.0);
                    target_row(ui, &self.receiver, false, false);
                }
                if !stoppable {
                    return None;
                }
                let casting = self.casting();
                ui.add_space(12.0);
                let stop = if casting {
                    ("Stop", Emphasis::Danger)
                } else {
                    ("Cancel", Emphasis::Secondary)
                };
                super::actions(ui, [stop]).map(|_| Action::Stop)
            }
        }
    }

    fn set_prompt(&mut self, prompt: Prompt) {
        let live = match (&mut self.background, &mut self.worker) {
            (Some(background), _) => &mut background.live,
            (None, Some(worker)) => &mut worker.live,
            (None, None) => return,
        };
        live.prompt = Some(prompt);
    }

    /// Passes the viewer's answer to a prompt to the cast under way.
    fn decide(&mut self, decision: Decision) {
        self.message.clear();
        if matches!(decision, Decision::Pin(_)) {
            self.pin.zeroize();
        }
        if let Some(background) = &mut self.background {
            background.live.answer(&decision);
            (background.decide)(background.id, decision);
        } else if let Some(worker) = &mut self.worker
            && let Some(target) = &worker.target
        {
            worker.live.answer(&decision);
            let _ = target.decide.send(decision);
        }
    }

    /// Checks the entered address, which names the receiver by number or by
    /// a host name looked up on Connect. A number cannot be `own`.
    fn destination(&self, own: Option<SocketAddr>) -> Result<Option<SocketAddr>, Error> {
        let addr = match sender::validate_endpoint(&self.endpoint) {
            Ok(addr) => addr,
            Err(_) if sender::manual_host(&self.endpoint).is_some() => None,
            Err(error) => return Err(error),
        };
        if addr.is_some() && addr == own {
            return Err("Enter another receiver's address.".into());
        }
        Ok(addr)
    }

    fn can_cast(&self) -> bool {
        matches!(self.pairing, Pairing::Paired { .. })
            && self.sources.as_ref().is_some_and(|sources| {
                self.selected
                    .is_some_and(|kind| sources.sources.contains(&kind))
            })
    }

    pub fn pasted(&mut self, text: Result<String, Error>) {
        match text {
            Ok(text) if !text.trim().is_empty() => {
                self.endpoint = text.trim().to_owned();
                self.message.clear();
            }
            Ok(_) => self.message = "No text on the clipboard".into(),
            Err(error) => self.message = error.to_string(),
        }
    }

    pub fn start_requested(&mut self, window: Arc<Window>, proxy: &EventLoopProxy<Event>) {
        let Some(request) = self.request.take() else {
            return;
        };
        window.request_redraw();
        let target = match &request {
            Request::Cast { target, .. } => Some(target.clone()),
            _ => None,
        };
        if matches!(request, Request::Sources) {
            self.sources = None;
        }
        let label = request.label();
        let pairing = matches!(
            request,
            Request::Resolve { .. } | Request::Connect { .. } | Request::Pair { .. }
        );
        let status = proxy.clone();
        let done = proxy.clone();
        match Worker::spawn(
            target,
            label,
            move |stopped| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                tokio::task::LocalSet::new()
                    .block_on(&runtime, request.run(window, stopped, &status))
            },
            move || {
                let _ = done.send_event(Event::SenderFinished);
            },
        ) {
            Ok(worker) => self.worker = Some(Worker { pairing, ..worker }),
            Err(error) => self.message = error.to_string(),
        }
    }

    pub fn progress(&mut self, status: Status) {
        if let Some(worker) = &mut self.worker
            && worker.stop.is_some()
        {
            self.focus_pin |= worker.live.new_pin_rejection(&status);
            if worker.live.apply(status) {
                self.pin.clear();
            }
        }
    }

    fn stop(&mut self) {
        if let Some(background) = &mut self.background {
            (background.decide)(background.id, Decision::EndCast);
            self.stopped_background = Some(background.id);
            background.live = Live::new("Stopping");
            return;
        }
        if let Some(worker) = &mut self.worker
            && let Some(stop) = worker.stop.take()
        {
            let _ = stop.send(());
            worker.live = Live::new("Stopping");
        }
    }

    pub fn finish(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        self.take_result(worker);
        if !self.busy() && std::mem::take(&mut self.rediscover) {
            self.discover();
        }
    }

    fn take_result(&mut self, worker: Worker) {
        let result = worker
            .thread
            .join()
            .unwrap_or_else(|_| Err("Sender worker stopped unexpectedly".into()));
        if worker.target.is_some() {
            self.unpair();
        }
        // Only a cast reports its stop. A stopped check or pairing leaves
        // nothing behind.
        if worker.stop.is_none() {
            self.pin.clear();
            if worker.target.is_some() {
                self.message = "Stopped".into();
            }
            return;
        }
        match result {
            Ok(Reply::Resolved(routes)) => self.resolved(routes),
            Ok(Reply::Sources(sources)) => {
                if self
                    .selected
                    .is_none_or(|source| !sources.sources.contains(&source))
                {
                    self.selected = sources.sources.first().copied();
                }
                self.audio &= sources.playback_audio;
                self.sources = Some(sources);
            }
            Ok(Reply::Paired {
                admission,
                verified,
            }) => {
                self.pin.clear();
                self.pairing = Pairing::Paired {
                    destination: Destination::Softscreen(admission),
                    verified,
                };
            }
            Ok(Reply::Pin { challenge, error }) => {
                self.focus_pin = error == Some(WRONG_PIN);
                if self.focus_pin {
                    self.pin.zeroize();
                }
                self.pairing = Pairing::Pin { challenge, error };
            }
            Ok(Reply::Changed) => {
                self.unpair();
                self.message = CHANGED.into();
            }
            Ok(Reply::Ended) => self.message = worker.live.status,
            Err(error) if error.is::<Cancelled>() => self.message = Cancelled.to_string(),
            Err(error) => self.message = error.to_string(),
        }
    }

    /// Offers every source, as if a check found them.
    #[cfg(test)]
    pub fn offer_sources(&mut self) {
        self.sources = Some(Capabilities {
            sources: vec![SourceKind::Screen, SourceKind::Window],
            playback_audio: true,
        });
    }

    /// Pairs with the receiver at `endpoint`, as if it admitted this app.
    #[cfg(test)]
    pub fn pair(&mut self, endpoint: &str) {
        self.receiver = endpoint.into();
        self.pairing = Pairing::Paired {
            destination: Destination::Softscreen(Admission::for_test(endpoint)),
            verified: false,
        };
    }

    /// Starts a cast of a window with playback audio to `endpoint` that
    /// runs until stopped, as if the receiver admitted it, and returns the
    /// decisions the viewer makes for it.
    #[cfg(test)]
    pub fn share(&mut self, endpoint: &str) -> mpsc::UnboundedReceiver<Decision> {
        let (decide, decisions) = mpsc::unbounded_channel();
        let target = Target {
            endpoint: endpoint.into(),
            kind: SourceKind::Window,
            audio: true,
            decide,
        };
        let worker = Worker::spawn(
            Some(target),
            "Sharing.",
            |stopped| {
                let _ = stopped.blocking_recv();
                Ok(Reply::Ended)
            },
            || {},
        );
        self.worker = Some(worker.unwrap());
        decisions
    }

    pub fn shutdown(&mut self) {
        self.background = None;
        self.stop();
        self.finish();
    }
}

/// A row that stands in for the rows of an empty list.
fn empty_row(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).color(super::WEAK)).wrap());
        });
}

/// Paints `glyph` at the left of `rect`, centered on its height.
fn row_icon(ui: &egui::Ui, rect: egui::Rect, glyph: &str) {
    let font = FontId::new(super::ICON_SIZE, FontFamily::Name(super::ICON_FONT.into()));
    ui.painter().text(
        rect.left_center(),
        egui::Align2::LEFT_CENTER,
        glyph,
        font,
        super::WEAK,
    );
}

/// The space a row's icon takes, with the gap after it.
const ROW_ICON: f32 = super::ICON_SIZE + 12.0;

/// Shows the receiver being paired with, with a note once its PIN is
/// verified. Where the viewer can `change` it, the row ends with Change,
/// which goes back to the address. Returns whether Change was pressed.
fn target_row(ui: &mut egui::Ui, receiver: &str, verified: bool, change: bool) -> bool {
    let margin = egui::Margin {
        left: 13,
        right: 5,
        top: 5,
        bottom: 5,
    };
    let row = super::inset_frame().inner_margin(margin).show(ui, |ui| {
        let end = if change {
            // Change is narrower than a full action by the padding of a row's.
            super::action_width(ui, "Change") + 4.0
        } else {
            8.0
        };
        let width = (ui.available_width() - ROW_ICON - end).max(0.0);
        let layout = |text: &str, style: egui::TextStyle, color| {
            let font = style.resolve(ui.style());
            ui.painter().layout(text.into(), font, color, width)
        };
        let shown = if sender::manual_host(receiver).is_some() {
            receiver.to_owned()
        } else {
            super::short_address(receiver)
        };
        let address = layout(&shown, egui::TextStyle::Body, super::TEXT);
        let check = layout("PIN verified", egui::TextStyle::Small, super::ACCENT);
        let mut height = address.size().y;
        if verified {
            height += 2.0 + check.size().y;
        }
        let size = egui::vec2(ui.available_width(), height.max(36.0));
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        response.widget_info(|| {
            let label = if verified {
                format!("{shown}, PIN verified")
            } else {
                shown.clone()
            };
            egui::WidgetInfo::labeled(egui::Role::Label, true, label)
        });
        row_icon(ui, rect, MONITOR);
        let at = egui::pos2(rect.left() + ROW_ICON, rect.center().y - height / 2.0);
        let below = at.y + address.size().y + 2.0;
        ui.painter().galley(at, address, super::TEXT);
        if verified {
            let font = FontId::new(12.0, FontFamily::Name(super::ICON_FONT.into()));
            let mark = ui.painter().text(
                egui::pos2(at.x, below + check.size().y / 2.0),
                egui::Align2::LEFT_CENTER,
                crate::icon::CHECK,
                font,
                super::ACCENT,
            );
            ui.painter()
                .galley(egui::pos2(mark.right() + 4.0, below), check, super::ACCENT);
        }
        change
            && ui
                .new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::right_to_left(Align::Center)),
                )
                .scope(|ui| super::row_action(ui, "Change", Emphasis::Secondary))
                .inner
                .clicked()
    });
    row.inner
}

fn route_address(receiver: &NearbyReceiver, routes: &[NearbyReceiver]) -> String {
    if let Protocol::Dlna { location } = &receiver.protocol
        && routes.iter().any(|other| {
            other.address == receiver.address
                && other.name == receiver.name
                && matches!(&other.protocol, Protocol::Dlna { location: url } if url != location)
        })
    {
        return location.clone();
    }
    receiver.address.to_string()
}

fn protocol_row(ui: &mut egui::Ui, receiver: &NearbyReceiver, routes: &[NearbyReceiver]) -> bool {
    let detail = format!("{}  {}", receiver.name, route_address(receiver, routes));
    receiver_row(ui, receiver, receiver.protocol.label(), &detail)
}

fn nearby_row(ui: &mut egui::Ui, receiver: &NearbyReceiver, routes: &[NearbyReceiver]) -> bool {
    let detail = format!(
        "{}  {}",
        receiver.protocol.label(),
        route_address(receiver, routes)
    );
    ui.add_enabled_ui(receiver.protocol != Protocol::AirPlay, |ui| {
        receiver_row(ui, receiver, &receiver.name, &detail)
    })
    .inner
}

fn receiver_row(ui: &mut egui::Ui, receiver: &NearbyReceiver, title: &str, address: &str) -> bool {
    let margin = egui::vec2(10.0, 8.0);
    let lock_width = if receiver.require_pin {
        14.0 + 12.0
    } else {
        0.0
    };
    let width = (ui.available_width() - 2.0 * margin.x - ROW_ICON - lock_width).max(0.0);
    let layout = |text: &str, style: egui::TextStyle, color| {
        let font = style.resolve(ui.style());
        ui.painter().layout(text.into(), font, color, width)
    };
    let name = layout(title, egui::TextStyle::Body, super::TEXT);
    let small = layout(address, egui::TextStyle::Small, super::WEAK);
    let height = name.size().y + 1.0 + small.size().y;
    let size = egui::vec2(ui.available_width(), height + 2.0 * margin.y);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let label = if receiver.require_pin {
        format!("{title}, {address}, {PIN_REQUIRED}")
    } else {
        format!("{title}, {address}")
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
    let fill = ui.style().interact(&response).weak_bg_fill;
    ui.painter().rect_filled(rect, 8, fill);
    super::focus_ring(ui, &response, 0.0);
    let inner = rect.shrink2(margin);
    row_icon(ui, inner, MONITOR);
    let at = inner.min + egui::vec2(ROW_ICON, 0.0);
    let below = at + egui::vec2(0.0, name.size().y + 1.0);
    ui.painter().galley(at, name, super::TEXT);
    ui.painter().galley(below, small, super::WEAK);
    if receiver.require_pin {
        let layout = egui::Layout::right_to_left(Align::Center);
        lock(&mut ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(layout)));
    }
    response.clicked()
}

/// Shows the capture sources side by side in one tray, each an equal share
/// of the row. Returns the source pressed.
fn source_picker(
    ui: &mut egui::Ui,
    sources: &[SourceKind],
    selected: Option<SourceKind>,
) -> Option<SourceKind> {
    let mut picked = None;
    super::inset_frame()
        .inner_margin(super::TRAY_MARGIN)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let gaps = 2.0 * sources.len().saturating_sub(1) as f32;
            let width = (ui.available_width() - gaps) / sources.len() as f32;
            ui.horizontal(|ui| {
                for &kind in sources {
                    if source_segment(ui, kind, selected == Some(kind), width) {
                        picked = Some(kind);
                    }
                }
            });
        });
    picked
}

/// Shows a capture source as one radio choice `width` wide: its icon and
/// name, filled and outlined as the selection while selected, ringed while
/// focused. What it shares shows on hover and to assistive technology.
/// Returns whether it was pressed.
fn source_segment(ui: &mut egui::Ui, kind: SourceKind, selected: bool, width: f32) -> bool {
    let (glyph, about) = match kind {
        SourceKind::Screen => (MONITOR, "A whole display"),
        SourceKind::Window => (crate::icon::APP_WINDOW, "One app window"),
        SourceKind::Extend => (EXTEND, "A new virtual display"),
    };
    let name = source_name(kind);
    let height = super::ACTION_HEIGHT - 2.0 * f32::from(super::TRAY_MARGIN);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let selection = ui.visuals().selection;
    let (fill, stroke, icon) = if selected {
        (selection.bg_fill, selection.stroke, super::TEXT)
    } else {
        let fill = ui.style().interact(&response).weak_bg_fill;
        (fill, egui::Stroke::NONE, super::WEAK)
    };
    let painter = ui.painter();
    painter.rect(rect, 8, fill, stroke, egui::StrokeKind::Inside);
    let font = FontId::new(18.0, FontFamily::Name(super::ICON_FONT.into()));
    let glyph = painter.layout_no_wrap(glyph.into(), font, icon);
    let label = egui::TextStyle::Button.resolve(ui.style());
    let label = painter.layout_no_wrap(name.into(), label, super::TEXT);
    let gap = 6.0;
    let left = rect.center().x - (glyph.size().x + gap + label.size().x) / 2.0;
    let top = |size: egui::Vec2| rect.center().y - size.y / 2.0;
    let at = egui::pos2(left, top(glyph.size()));
    let after = egui::pos2(at.x + glyph.size().x + gap, top(label.size()));
    painter.galley(at, glyph, icon);
    painter.galley(after, label, super::TEXT);
    super::focus_ring(ui, &response, 0.0);
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, name));
    if ui.ctx().has_accesskit_node(response.id) {
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_description(about));
    }
    response.on_hover_text(about).clicked()
}

/// Shows a lock named "PIN Required" for assistive technology and on hover.
fn lock(ui: &mut egui::Ui) {
    let font = FontId::new(14.0, FontFamily::Name(super::ICON_FONT.into()));
    let response = ui
        .label(RichText::new(LOCK).font(font).color(super::WEAK))
        .on_hover_text(PIN_REQUIRED);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, PIN_REQUIRED));
}

/// Shows a rule, then a note that capture keeps running beside Stop Cast,
/// which comes after the PIN field and Verify so the keyboard reaches it
/// last. Returns whether Stop Cast was pressed.
fn stop_cast_footer(ui: &mut egui::Ui) -> bool {
    let (rule, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .hline(rule.x_range(), rule.center().y, super::BORDER);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let end = action(ui, "Stop Cast", Emphasis::Danger).clicked();
            ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                let note = RichText::new(CAPTURE_RUNS).small().color(super::MUTED);
                ui.add(egui::Label::new(note).wrap());
            });
            end
        })
        .inner
    })
    .inner
}

/// Shows label and value rows in an inset, the values starting on one edge
/// past the widest label.
fn details(ui: &mut egui::Ui, rows: Vec<(&str, String)>) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let column = rows
        .iter()
        .map(|(label, _)| {
            let painter = ui.painter();
            painter.layout_no_wrap((*label).into(), font.clone(), super::WEAK)
        })
        .map(|galley| galley.size().x)
        .fold(0.0, f32::max)
        + 12.0;
    super::inset_frame()
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            for (label, value) in rows {
                ui.horizontal_top(|ui| {
                    let shown = ui.label(RichText::new(label).color(super::WEAK));
                    ui.add_space(column - shown.rect.width() - ui.spacing().item_spacing.x);
                    ui.add(egui::Label::new(value).wrap());
                });
            }
        });
}

/// Shows the receiver's PIN field, filling the row up to Verify, and why the
/// last PIN failed under them, with the field outlined in the error color.
/// It takes focus when `focus` says so, and where touch is not the main input
/// also when it first shows. Returns the PIN when the viewer submits six
/// digits, or what is wrong with what they submitted.
fn pin_entry(
    ui: &mut egui::Ui,
    pin: &mut String,
    error: Option<&'static str>,
    focus: &mut bool,
    shell: Shell,
) -> Option<Result<String, Option<&'static str>>> {
    let label = super::heading(ui, "Connection PIN");
    let kind = super::PinField::Cast;
    let id = kind.id();
    // Queue desktop focus when the field appears, even while its area sizes
    // itself or a confirmation holds the card.
    let interactive =
        ui.is_enabled() && ui.memory(|memory| memory.allows_interaction(ui.layer_id()));
    let opens = shell != Shell::Mobile && ui.ctx().read_response(id).is_none();
    *focus |= opens;
    let (submitted, changed) = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = super::ACTION_GAP;
            let width =
                ui.available_width() - super::action_width(ui, "Verify") - super::ACTION_GAP;
            let field = super::pin_field(ui, pin, kind, width, error, |edit| {
                edit.hint_text(RichText::new("6 digits").size(16.0))
            })
            .labelled_by(label.id);
            if *focus && ui.is_enabled() {
                if interactive {
                    field.request_focus();
                    *focus = false;
                }
                // The text edit has already drawn, or the modal layer from
                // the last pass still holds it. Update the input next pass.
                ui.ctx().request_repaint();
            }
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let verify = action(ui, "Verify", Emphasis::Primary).clicked();
            (verify || enter, field.changed())
        })
        .inner;
    if let Some(error) = error {
        super::failure(ui, error);
    }
    if submitted {
        let result = Pin::parse(pin).map(|_| pin.clone()).ok_or(Some(SHORT_PIN));
        if result.is_ok()
            && let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id)
        {
            state.clear_undoer();
            state.store(ui.ctx(), id);
        }
        Some(result)
    } else if changed {
        // Editing the PIN clears why the last attempt or paste failed.
        Some(Err(None))
    } else {
        None
    }
}

fn source_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Screen => "Screen",
        SourceKind::Window => "Window",
        SourceKind::Extend => "Extend",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect};

    /// What a pass of the controls drew: each text with its rect and each
    /// filled rect with its fill.
    struct Drawn {
        texts: Vec<(String, Rect)>,
        fills: Vec<(egui::Color32, Rect)>,
    }

    impl Drawn {
        fn at(&self, text: &str) -> Rect {
            self.texts
                .iter()
                .find(|(shown, _)| shown == text)
                .unwrap_or_else(|| panic!("no {text} in {:?}", self.texts))
                .1
        }

        /// The texts other than icons, in the order drawn.
        fn names(&self) -> Vec<&str> {
            let icon = |text: &str| text.starts_with(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
            self.texts
                .iter()
                .map(|(text, _)| text.as_str())
                .filter(|text| !icon(text))
                .collect()
        }

        fn has(&self, text: &str) -> bool {
            self.names().contains(&text)
        }

        /// The fill and rect of the button whose label is `text`.
        fn button(&self, text: &str) -> (egui::Color32, Rect) {
            let label = self.at(text);
            *self
                .fills
                .iter()
                .find(|(_, rect)| rect.contains_rect(label))
                .unwrap_or_else(|| panic!("no button behind {text}"))
        }
    }

    /// The width of the card's content on a 320-point screen.
    const NARROW: f32 = 272.0;

    fn draw_in(
        ctx: &egui::Context,
        panel: &mut SendPanel,
        shell: Shell,
        events: Vec<egui::Event>,
    ) -> Drawn {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
            events,
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| panel.controls(ui, shell));
        let mut drawn = Drawn {
            texts: Vec::new(),
            fills: Vec::new(),
        };
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Text(text) => drawn.texts.push((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
                )),
                egui::Shape::Rect(rect) if rect.fill != egui::Color32::TRANSPARENT => {
                    drawn.fills.push((rect.fill, rect.rect));
                }
                _ => {}
            }
        }
        output.drop_without_applying_deltas();
        drawn
    }

    fn draw(ctx: &egui::Context, panel: &mut SendPanel, events: Vec<egui::Event>) -> Drawn {
        draw_in(ctx, panel, Shell::Native, events)
    }

    fn click(ctx: &egui::Context, panel: &mut SendPanel, pos: Pos2) {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            ctx,
            panel,
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        draw(ctx, panel, vec![button(false)]);
    }

    /// Clicks the button or field whose text is `label`.
    fn press(ctx: &egui::Context, panel: &mut SendPanel, label: &str) {
        let pos = draw(ctx, panel, vec![]).at(label).center();
        click(ctx, panel, pos);
    }

    /// Types `text` into the focused field one character at a time, as a
    /// touch keyboard does.
    fn type_text(ctx: &egui::Context, panel: &mut SendPanel, text: &str) {
        for ch in text.chars() {
            draw(ctx, panel, vec![egui::Event::Text(ch.into())]);
        }
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Finishes the queued request as if its worker returned `reply`.
    fn answer(panel: &mut SendPanel, reply: Reply) {
        let request = panel.request.take().expect("no request");
        let worker = Worker::spawn(None, request.label(), move |_| Ok(reply), || {});
        panel.worker = Some(worker.unwrap());
        panel.finish();
    }

    /// A challenge from a receiver that requires its PIN.
    fn challenge() -> PinChallenge {
        use futures_util::SinkExt;
        use std::net::Ipv4Addr;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        static CHALLENGE: std::sync::OnceLock<PinChallenge> = std::sync::OnceLock::new();
        let make = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let id = crate::identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                let url = format!("https://{}", listener.local_addr().unwrap());
                let receiver = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let tls = tokio_rustls::TlsAcceptor::from(id.config.clone())
                        .accept(stream)
                        .await
                        .unwrap();
                    let mut ws = tokio_tungstenite::accept_hdr_async(tls, crate::pairing::select_test_protocol).await.unwrap();
                    ws.send(Message::text(r#"{"type":"policy","app_version":"0.0.0","version":1,"require_pin":true,"media":[{"version":1,"receive_codecs":{"video":["vp8"],"audio":["opus"]}}]}"#))
                        .await
                        .unwrap();
                    ws
                };
                let (_ws, pairing) = tokio::join!(receiver, sender::pair(&url));
                match pairing {
                    Ok(sender::Pairing::PinRequired(challenge)) => challenge,
                    _ => panic!("expected a PIN challenge"),
                }
            })
        };
        CHALLENGE.get_or_init(make).clone()
    }

    fn pin_reply(error: Option<&'static str>) -> Reply {
        Reply::Pin {
            challenge: challenge(),
            error,
        }
    }

    fn paired_reply(endpoint: &str, verified: bool) -> Reply {
        Reply::Paired {
            admission: Admission::for_test(endpoint),
            verified,
        }
    }

    /// The point inside the PIN field, left of its Verify button.
    fn pin_field(drawn: &Drawn) -> Pos2 {
        let verify = drawn.at("Verify");
        egui::pos2(verify.left() - 40.0, verify.center().y)
    }

    #[test]
    fn pairing_goes_from_address_to_pin_to_one_cast_of_another_receiver() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel {
            endpoint: "https://192.0.2.88:8443/".into(),
            own: Some(own()),
            ..Default::default()
        };
        panel.offer_sources();
        // The sender's own address cannot be the receiver.
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Enter another receiver's address."));
        assert!(!drawn.has("Start Sharing") && !drawn.has("Paste"));
        let pos = drawn.at("Connect").center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let events = [
            vec![egui::Event::PointerMoved(pos), button(true)],
            vec![button(false)],
        ];
        for events in events {
            draw(&ctx, &mut panel, events);
        }
        assert!(panel.request.is_none());

        panel.pasted(Ok(" https://192.0.2.24:8443 ".into()));
        let receiver = "https://192.0.2.24:8443";
        let shown = "192.0.2.24:8443";
        press(&ctx, &mut panel, "Connect");
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, local }) if endpoint == receiver && *local == Some(own())
        ));
        answer(&mut panel, pin_reply(None));

        // A short PIN stays on PIN entry.
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has(shown) && drawn.has("Change") && drawn.has("Connection PIN"));
        click(&ctx, &mut panel, pin_field(&drawn));
        type_text(&ctx, &mut panel, "0048");
        press(&ctx, &mut panel, "Verify");
        assert!(panel.request.is_none());
        assert!(draw(&ctx, &mut panel, vec![]).has(SHORT_PIN));

        // Leading zeros survive, the field takes six digits, and Enter
        // verifies.
        let drawn = draw(&ctx, &mut panel, vec![]);
        click(&ctx, &mut panel, pin_field(&drawn));
        type_text(&ctx, &mut panel, "2");
        assert!(!draw(&ctx, &mut panel, vec![]).has(SHORT_PIN));
        type_text(&ctx, &mut panel, "179");
        assert_eq!(panel.pin, "004821");
        draw(&ctx, &mut panel, vec![key(egui::Key::Enter)]);
        let Some(Request::Pair { pin, .. }) = &panel.request else {
            panic!("missing pairing")
        };
        assert_eq!(pin, "004821");
        assert!(!draw(&ctx, &mut panel, vec![]).has("PIN verified"));

        // A rejected PIN leaves the field ready for a new entry.
        answer(&mut panel, pin_reply(Some(WRONG_PIN)));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has(WRONG_PIN) && panel.pin.is_empty());
        assert!(!drawn.has("PIN verified"));
        draw(&ctx, &mut panel, vec![egui::Event::Paste("012 345".into())]);
        press(&ctx, &mut panel, "Verify");
        assert!(matches!(&panel.request, Some(Request::Pair { pin, .. }) if pin == "012345"));
        answer(&mut panel, paired_reply(receiver, true));
        assert!(panel.pin.is_empty());

        // The paired receiver gets the chosen source once, below a note
        // that its PIN was verified.
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has(shown) && drawn.has("Screen") && drawn.has("Window"));
        assert!(!drawn.has("Connection PIN"));
        let note = drawn.at("PIN verified");
        assert!(note.top() > drawn.at(shown).bottom() && note.bottom() < drawn.at("Window").top());
        press(&ctx, &mut panel, "Window");
        press(&ctx, &mut panel, "Start Sharing");
        let Some(Request::Cast { target, .. }) = &panel.request else {
            panic!("missing cast")
        };
        assert_eq!(target.endpoint, receiver);
        assert_eq!(target.kind, SourceKind::Window);
        assert!(matches!(panel.pairing, Pairing::None));
    }

    #[test]
    fn sources_sit_side_by_side_as_radio_choices_the_keyboard_reaches() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        panel.pair("https://192.0.2.24:8443");
        panel.sources = Some(Capabilities {
            sources: vec![SourceKind::Screen, SourceKind::Window, SourceKind::Extend],
            playback_audio: true,
        });
        panel.selected = Some(SourceKind::Screen);
        let drawn = draw(&ctx, &mut panel, vec![]);
        let [screen, window, extend] = ["Screen", "Window", "Extend"].map(|name| drawn.at(name));
        assert!(
            screen.left() >= 0.0 && extend.right() <= NARROW,
            "{:?}",
            drawn.texts
        );
        assert!(screen.right() < window.left() && window.right() < extend.left());
        assert!((screen.center().y - extend.center().y).abs() < 1.0);
        assert!(drawn.at("Include Playback Audio").top() > window.bottom());
        // The selected source fills as a tray's selected segment does.
        let selection = ctx.global_style().visuals.selection.bg_fill;
        let selected = |source: Rect| {
            drawn
                .fills
                .iter()
                .any(|(fill, rect)| *fill == selection && rect.contains(source.center()))
        };
        assert!(selected(screen) && !selected(window));

        let pass = |panel: &mut SendPanel, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
            let events = std::mem::take(&mut output.platform_output.events);
            output.drop_without_applying_deltas();
            // A switch reports its role after the button it is made of.
            events.into_iter().rev().find_map(|event| match event {
                egui::output::OutputEvent::FocusGained(info) => {
                    Some((info.role, info.label.unwrap_or_default(), info.selected))
                }
                _ => None,
            })
        };
        pass(&mut panel, vec![]);
        let tab = |panel: &mut SendPanel| pass(panel, vec![key(Key::Tab)]).unwrap();
        assert_eq!(tab(&mut panel).1, "Change");
        let radio = |name: &str, on| (egui::Role::RadioButton, name.to_owned(), Some(on));
        assert_eq!(tab(&mut panel), radio("Screen", true));
        assert_eq!(tab(&mut panel), radio("Window", false));
        pass(&mut panel, vec![key(Key::Space)]);
        assert_eq!(panel.selected, Some(SourceKind::Window));
        assert_eq!(tab(&mut panel), radio("Extend", false));
        let audio = tab(&mut panel);
        assert_eq!(audio.0, egui::Role::Switch);
        assert_eq!(
            (audio.1.as_str(), audio.2),
            ("Include Playback Audio", Some(false))
        );
        pass(&mut panel, vec![key(Key::Enter)]);
        assert!(panel.audio);
        assert_eq!(tab(&mut panel).1, "Start Sharing");
        pass(&mut panel, vec![key(Key::Enter)]);
        let Some(Request::Cast { target, .. }) = &panel.request else {
            panic!("missing cast")
        };
        assert_eq!((target.kind, target.audio), (SourceKind::Window, true));
    }

    fn nearby(name: &str, address: &str, require_pin: bool) -> NearbyReceiver {
        NearbyReceiver {
            protocol: Protocol::Softscreen,
            name: name.into(),
            address: address.parse().unwrap(),
            require_pin,
        }
    }

    fn own() -> SocketAddr {
        "192.0.2.88:8443".parse().unwrap()
    }

    #[test]
    fn nearby_receivers_show_name_address_and_a_lock_only_for_a_pin() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let typed = "screen.example:8443";
        let mut panel = SendPanel {
            endpoint: typed.into(),
            ..Default::default()
        };
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Nearby Receivers") && drawn.has("No receivers found yet"));

        panel.set_nearby(
            vec![
                nearby("Living Room", "192.0.2.31:8443", false),
                nearby("Meeting Room Display", "[2001:db8::5]:8443", true),
                nearby("This device", "192.0.2.88:8443", true),
            ],
            Some(own()),
        );
        for shell in [Shell::Mobile, Shell::Native] {
            let drawn = draw_in(&ctx, &mut panel, shell, vec![]);
            assert!(!drawn.has("No receivers found yet"));
            // The app's own receiver is not a choice.
            assert!(!drawn.has("This device") && !drawn.has("192.0.2.88:8443"));
            let (open, open_address) = (
                drawn.at("Living Room"),
                drawn.at("Softscreen  192.0.2.31:8443"),
            );
            let (room, room_address) = (
                drawn.at("Meeting Room Display"),
                drawn.at("Softscreen  [2001:db8::5]:8443"),
            );
            assert!(open.bottom() <= open_address.top() && open_address.left() == open.left());
            assert!(open_address.bottom() < room.top() && room.bottom() <= room_address.top());
            // The protected receiver alone has a lock, on its name's line at
            // the row's far edge. An open one has no badge.
            let locks: Vec<_> = drawn.texts.iter().filter(|(t, _)| t == LOCK).collect();
            let [(_, lock)] = locks[..] else {
                panic!("{locks:?}")
            };
            assert!(lock.left() > room.right() && lock.right() <= NARROW);
            assert!(lock.top() < room.bottom() && lock.bottom() > room.top());
            assert!(!drawn.has("Open") && !drawn.has(PIN_REQUIRED));
            // The manual form follows, keeping what was typed.
            let label = drawn.at("Receiver Address");
            assert!(room_address.bottom() < label.top());
            assert!(drawn.has(typed) && drawn.has("Connect"));
            assert_eq!(drawn.has("Paste"), shell == Shell::Mobile);
        }
    }

    #[test]
    fn choosing_a_nearby_receiver_connects_and_its_live_policy_decides() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let typed = "screen.example:8443";
        let mut panel = SendPanel {
            endpoint: typed.into(),
            ..Default::default()
        };
        panel.set_nearby(
            vec![
                nearby("Living Room", "192.0.2.31:8443", false),
                nearby("Meeting Room Display", "[2001:db8::5]:8443", true),
            ],
            Some(own()),
        );
        assert!(panel.browsing());

        // An open-looking receiver that now asks for its PIN gets PIN entry.
        let pos = draw(&ctx, &mut panel, vec![])
            .at("Softscreen  192.0.2.31:8443")
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &ctx,
            &mut panel,
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        draw(&ctx, &mut panel, vec![button(false)]);
        let open = "https://192.0.2.31:8443";
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, local }) if endpoint == open && *local == Some(own())
        ));
        assert!(!panel.browsing());
        assert_eq!(panel.endpoint, typed);
        answer(&mut panel, pin_reply(None));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("192.0.2.31:8443") && drawn.has("Connection PIN"));
        assert!(!drawn.has("Nearby Receivers") && !panel.browsing());

        // A protected-looking receiver that is now open skips the PIN.
        press(&ctx, &mut panel, "Change");
        assert!(panel.browsing());
        press(&ctx, &mut panel, "Meeting Room Display");
        let room = "https://[2001:db8::5]:8443";
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, .. }) if endpoint == room
        ));
        answer(&mut panel, paired_reply(room, false));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("[2001:db8::5]:8443") && drawn.has("Check Capture Sources"));
        assert!(!drawn.has("Connection PIN") && !drawn.has("PIN verified"));
        assert_eq!(panel.endpoint, typed);
    }

    #[test]
    fn a_former_own_address_shows_again_and_its_live_policy_decides() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let rows = vec![nearby("Living Room", "192.0.2.88:8443", false)];
        panel.set_nearby(rows.clone(), Some(own()));
        assert!(draw(&ctx, &mut panel, vec![]).has("No receivers found yet"));

        // Once this device lets the address go, another receiver can hold it.
        panel.set_nearby(rows, None);
        press(&ctx, &mut panel, "Living Room");
        let former = "https://192.0.2.88:8443";
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, local: None }) if endpoint == former
        ));
        answer(&mut panel, pin_reply(None));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("192.0.2.88:8443") && drawn.has("Connection PIN"));
    }

    #[test]
    fn a_nearby_receiver_takes_the_keyboard_and_names_its_lock() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        panel.set_nearby(
            vec![nearby("Meeting Room Display", "192.0.2.31:62374", true)],
            None,
        );
        let pass = |panel: &mut SendPanel, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
            let events = std::mem::take(&mut output.platform_output.events);
            output.drop_without_applying_deltas();
            events
        };
        pass(&mut panel, vec![]);
        let events = pass(&mut panel, vec![key(Key::Tab)]);
        let focused: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                egui::output::OutputEvent::FocusGained(info) => info.label.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            focused,
            ["Meeting Room Display, Softscreen  192.0.2.31:62374, PIN Required"]
        );
        pass(&mut panel, vec![key(Key::Enter)]);
        // The row and Connect both name the default port.
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, .. }) if endpoint == "https://192.0.2.31:62374"
        ));
    }

    #[test]
    fn every_address_of_a_full_dual_stack_scan_can_be_chosen() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let rows = (1..=65)
            .flat_map(|i| {
                let name = format!("Room {i}");
                [
                    nearby(&name, &format!("192.0.2.{i}:8443"), false),
                    nearby(&name, &format!("[2001:db8::{i:x}]:8443"), false),
                ]
            })
            .collect::<Vec<_>>();
        panel.set_nearby(rows, None);
        let pass = |panel: &mut SendPanel, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
            let events = std::mem::take(&mut output.platform_output.events);
            output.drop_without_applying_deltas();
            events
        };
        pass(&mut panel, vec![]);
        let last = "Room 65, Softscreen  [2001:db8::41]:8443";
        let reached = (0..130).any(|_| {
            pass(&mut panel, vec![key(Key::Tab)]).iter().any(|event| {
                matches!(event, egui::output::OutputEvent::FocusGained(info)
                    if info.label.as_deref() == Some(last))
            })
        });
        assert!(reached, "{last} never took focus");
        pass(&mut panel, vec![key(Key::Enter)]);
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, .. }) if endpoint == "https://[2001:db8::41]:8443"
        ));
    }

    #[test]
    fn nearby_rows_wrap_inside_narrow_and_wide_cards() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let name = "Conference Room Display on the Second Floor";
        let address = "[2001:db8:1234:5678:9abc:def0:1234:5678]:8443";
        let mut panel = SendPanel::default();
        panel.set_nearby(vec![nearby(name, address, true)], None);
        for width in [NARROW, 334.0, 600.0] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 600.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Mobile));
            let texts: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()),
                    )),
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
            let rect = |label: &str| texts.iter().find(|(text, _)| text == label).unwrap().1;
            let (shown, lock, at) = (
                rect(name),
                rect(LOCK),
                rect(&format!("Softscreen  {address}")),
            );
            for drawn in [shown, lock, at, rect("Connect")] {
                assert!(
                    drawn.left() >= 0.0 && drawn.right() <= width,
                    "{width}: {texts:?}"
                );
            }
            assert!(
                shown.right() < lock.left() && shown.bottom() <= at.top(),
                "{width}"
            );
        }
    }

    #[test]
    fn manual_discovery_asks_before_pairing_when_several_protocols_match() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let screen = nearby("Room", "192.0.2.31:62374", true);
        let cast = NearbyReceiver {
            protocol: Protocol::GoogleCast,
            ..nearby("Room", "192.0.2.31:8009", false)
        };
        panel.set_nearby(vec![cast.clone()], Some(own()));
        panel.pasted(Ok("screen.example".into()));
        press(&ctx, &mut panel, "Connect");
        assert!(
            matches!(&panel.request, Some(Request::Resolve { host, nearby, local })
            if host == "screen.example" && nearby == std::slice::from_ref(&cast) && *local == Some(own()))
        );
        answer(&mut panel, Reply::Resolved(vec![screen, cast]));
        assert!(!panel.browsing());
        assert!(panel.request.is_none());
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Google Cast") && drawn.has("Softscreen"));
        press(&ctx, &mut panel, "Google Cast");
        assert!(matches!(panel.pairing, Pairing::Paired {
            destination: Destination::Tv(TvTarget::GoogleCast(address)), ..
        } if address == "192.0.2.31:8009".parse().unwrap()));
        panel.offer_sources();
        panel.selected = Some(SourceKind::Screen);
        press(&ctx, &mut panel, "Start Sharing");
        assert!(matches!(
            panel.request,
            Some(Request::Cast {
                destination: Destination::Tv(TvTarget::GoogleCast(_)),
                ..
            })
        ));
    }

    #[test]
    fn manual_discovery_auto_connects_only_to_a_single_usable_route() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        panel.pasted(Ok("192.0.2.31".into()));
        press(&ctx, &mut panel, "Connect");
        assert!(matches!(panel.request, Some(Request::Resolve { .. })));
        answer(&mut panel, Reply::Resolved(vec![]));
        assert!(panel.browsing());
        assert_eq!(panel.message, "No compatible receiver found.");

        let screen = nearby("Room", "192.0.2.31:62374", false);
        let airplay = NearbyReceiver {
            protocol: Protocol::AirPlay,
            ..screen.clone()
        };
        panel.resolved(vec![airplay, screen]);
        assert!(
            matches!(&panel.request, Some(Request::Connect { endpoint, .. })
            if endpoint == "https://192.0.2.31:62374")
        );
    }

    #[test]
    fn dlna_routes_with_the_same_name_and_port_show_distinct_locations() {
        let routes = ["first", "second"].map(|path| NearbyReceiver {
            protocol: Protocol::Dlna {
                location: format!("http://192.0.2.31/{path}"),
            },
            ..nearby("Room", "192.0.2.31:80", false)
        });
        assert_ne!(
            route_address(&routes[0], &routes),
            route_address(&routes[1], &routes)
        );
    }

    #[test]
    fn a_sole_dlna_match_still_requires_consent() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let route = NearbyReceiver {
            protocol: Protocol::Dlna {
                location: "http://192.0.2.31/description.xml".into(),
            },
            ..nearby("Room", "192.0.2.31:80", false)
        };
        panel.resolved(vec![route.clone()]);
        assert!(!panel.can_cast());
        press(&ctx, &mut panel, "Back");
        assert!(panel.browsing());
        panel.resolved(vec![route.clone()]);
        press(&ctx, &mut panel, route.protocol.label());
        assert!(matches!(
            panel.pairing,
            Pairing::Paired {
                destination: Destination::Tv(TvTarget::Dlna { .. }),
                ..
            }
        ));
    }

    #[test]
    fn a_host_name_connects_with_the_own_address_to_rule_out() {
        let ctx = egui::Context::default();
        let host = "screen.example:8443";
        let mut panel = SendPanel {
            endpoint: format!(" {host} "),
            own: Some(own()),
            ..Default::default()
        };
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(!drawn.has("Enter another receiver's address."));
        let pos = drawn.at("Connect").center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &ctx,
            &mut panel,
            vec![egui::Event::PointerMoved(pos), button(true)],
        );
        draw(&ctx, &mut panel, vec![button(false)]);
        assert!(matches!(
            &panel.request,
            Some(Request::Connect { endpoint, local }) if endpoint == host && *local == Some(own())
        ));
    }

    #[test]
    fn nearby_browsing_lasts_while_cast_shows_the_address() {
        use crate::ui::{Role, tests::role_ui};

        let url = "https://192.0.2.31:8443";
        let (mut ui, _commands) = role_ui();
        ui.set_nearby(vec![nearby("Living Room", "192.0.2.31:8443", false)], None);
        assert!(!ui.browsing_nearby());
        // Not while the receiver is still stopping, nor while the sources
        // are checked.
        ui.select_role(Role::Cast);
        assert!(!ui.browsing_nearby());
        ui.yielded(true);
        assert!(!ui.browsing_nearby());
        assert!(matches!(ui.send.request.take(), Some(Request::Sources)));
        assert!(ui.browsing_nearby());
        // Not once Connect is pressed, nor at the PIN or the sources.
        ui.send.connect(url.into(), None);
        assert!(!ui.browsing_nearby());
        answer(&mut ui.send, pin_reply(None));
        assert!(!ui.browsing_nearby());
        ui.send.pair(url);
        assert!(!ui.browsing_nearby());
        ui.send.unpair();
        assert!(ui.browsing_nearby());
        // Not during a cast, and not in Receive.
        let _decisions = ui.send.share(url);
        assert!(!ui.browsing_nearby());
        ui.stop_and_receive();
        ui.sender_finished();
        assert_eq!(ui.role, Role::Receive);
        assert!(!ui.browsing_nearby());
    }

    #[test]
    fn paste_shows_only_where_touch_is_the_main_input() {
        let ctx = egui::Context::default();
        let mut panel = SendPanel::default();
        for (shell, shown) in [
            (Shell::Mobile, true),
            (Shell::Custom, false),
            (Shell::Native, false),
        ] {
            let drawn = draw_in(&ctx, &mut panel, shell, vec![]);
            assert_eq!(drawn.has("Paste"), shown, "{shell:?}");
            assert!(drawn.has("Receiver Address") && drawn.has("Connect"));
        }
        let paste = draw_in(&ctx, &mut panel, Shell::Mobile, vec![]).at("Paste");
        // Paste sits beside the field, and Connect below it.
        let connect = draw_in(&ctx, &mut panel, Shell::Mobile, vec![]).at("Connect");
        assert!(paste.bottom() < connect.top());
        for events in [
            vec![
                egui::Event::PointerMoved(paste.center()),
                egui::Event::PointerButton {
                    pos: paste.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec![egui::Event::PointerButton {
                pos: paste.center(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ] {
            draw_in(&ctx, &mut panel, Shell::Mobile, events);
        }
        assert!(panel.paste);
    }

    #[test]
    fn change_and_leaving_cast_drop_the_pairing() {
        let ctx = egui::Context::default();
        let receiver = "https://192.0.2.24:8443";
        let mut panel = SendPanel {
            endpoint: receiver.into(),
            ..Default::default()
        };
        panel.pair(receiver);
        press(&ctx, &mut panel, "Change");
        assert!(matches!(panel.pairing, Pairing::None));
        assert!(draw(&ctx, &mut panel, vec![]).has("Connect"));

        panel.pairing = Pairing::Pin {
            challenge: challenge(),
            error: Some(WRONG_PIN),
        };
        panel.pin = "123456".into();
        assert!(!panel.cancel());
        assert!(matches!(panel.pairing, Pairing::None) && panel.pin.is_empty());
    }

    #[test]
    fn every_way_out_of_pin_entry_drops_the_typed_pin() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let receiver = "https://192.0.2.24:8443";
        let entering = |panel: &mut SendPanel| {
            panel.receiver = receiver.into();
            panel.pairing = Pairing::Pin {
                challenge: challenge(),
                error: None,
            };
            panel.pin = "123456".into();
        };

        // Change goes back to the address.
        let mut panel = SendPanel {
            endpoint: receiver.into(),
            ..Default::default()
        };
        entering(&mut panel);
        press(&ctx, &mut panel, "Change");
        assert!(panel.pin.is_empty() && draw(&ctx, &mut panel, vec![]).has("Connect"));

        // Connecting to a receiver starts with an empty PIN.
        panel.pin = "123456".into();
        press(&ctx, &mut panel, "Connect");
        assert!(panel.pin.is_empty());
        answer(&mut panel, pin_reply(None));
        assert!(!draw(&ctx, &mut panel, vec![]).has("123456"));

        // A PIN check stopped on its way drops the PIN it checked.
        entering(&mut panel);
        press(&ctx, &mut panel, "Verify");
        let request = panel.request.take().unwrap();
        let worker = Worker::spawn(
            None,
            request.label(),
            |stopped| {
                let _ = stopped.blocking_recv();
                Err(Cancelled.into())
            },
            || {},
        );
        panel.worker = Some(worker.unwrap());
        // Nothing is shared yet, so the way out does not read as an end.
        let cancel = draw(&ctx, &mut panel, vec![]).button("Cancel").0;
        assert_ne!(cancel, super::super::DANGER);
        press(&ctx, &mut panel, "Cancel");
        panel.finish();
        assert!(panel.pin.is_empty());
        assert!(matches!(panel.pairing, Pairing::Pin { error: None, .. }));

        // A receiver that changed since it asked for its PIN starts pairing
        // over from Connect.
        entering(&mut panel);
        press(&ctx, &mut panel, "Verify");
        answer(&mut panel, Reply::Changed);
        assert!(matches!(panel.pairing, Pairing::None) && panel.pin.is_empty());
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Connect"));
        // The result shows at the top of the card.
        assert!(drawn.at(CHANGED).bottom() < drawn.at("Nearby Receivers").top());
        assert!(!drawn.has("Connection PIN"));

        // A pairing failure keeps the challenge and the PIN to try again.
        entering(&mut panel);
        press(&ctx, &mut panel, "Verify");
        let request = panel.request.take().unwrap();
        let worker = Worker::spawn(
            None,
            request.label(),
            |_| paired(Err(PairError::Failed("No receiver answered.".into()))),
            || {},
        );
        panel.worker = Some(worker.unwrap());
        panel.finish();
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("No receiver answered.") && drawn.has("Connection PIN"));
        assert_eq!(panel.pin, "123456");
    }

    #[test]
    fn a_cast_drops_the_pin_typed_for_it_however_it_ends() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let url = "https://192.0.2.24:8443";

        // A cast stopped from its PIN prompt.
        let mut panel = SendPanel::default();
        let _decisions = panel.share(url);
        panel.progress(Status::PinRequired);
        panel.pin = "012345".into();
        press(&ctx, &mut panel, "Stop Cast");
        panel.finish();
        assert!(panel.pin.is_empty() && !panel.busy());

        // A service cast that finished while its PIN prompt showed.
        let decide = |_, _| {};
        let report = |status| BackgroundCast::Active {
            id: 4,
            status,
            decide,
        };
        panel.set_background(report(Status::PinRequired));
        panel.pin = "012345".into();
        panel.set_background(BackgroundCast::Finished {
            id: 4,
            message: String::new(),
            failed: false,
        });
        assert!(panel.pin.is_empty() && !panel.busy());

        // A service cast that went idle.
        panel.set_background(report(Status::WrongPin));
        panel.pin = "012345".into();
        panel.set_background(BackgroundCast::Idle);
        assert!(panel.pin.is_empty() && !panel.busy());
    }

    #[test]
    fn an_open_receiver_pairs_without_a_pin_and_a_failure_returns_to_the_address() {
        let ctx = egui::Context::default();
        let receiver = "https://192.0.2.31:8443";
        let mut panel = SendPanel {
            endpoint: receiver.into(),
            ..Default::default()
        };
        press(&ctx, &mut panel, "Connect");
        assert_eq!(
            draw(&ctx, &mut panel, vec![]).names(),
            ["Contacting the receiver", "192.0.2.31:8443"]
        );
        answer(&mut panel, paired_reply(receiver, false));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Check Capture Sources") && !drawn.has("Connection PIN"));
        // An open receiver verified no PIN.
        assert!(!drawn.has("PIN verified"));

        panel.unpair();
        press(&ctx, &mut panel, "Connect");
        let request = panel.request.take().unwrap();
        let worker = Worker::spawn(
            None,
            request.label(),
            |_| paired(Err(PairError::Failed("No receiver answered.".into()))),
            || {},
        );
        panel.worker = Some(worker.unwrap());
        panel.finish();
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("No receiver answered.") && drawn.has("Connect"));
    }

    #[tokio::test]
    async fn stop_drops_an_outstanding_picker() {
        let (stop, mut stopped) = oneshot::channel();
        let (opened, opening) = oneshot::channel();
        let (resource, released) = oneshot::channel::<()>();
        let picker = async move {
            let _resource = resource;
            opened.send(()).unwrap();
            std::future::pending::<Result<(), Error>>().await
        };
        let cancel = async {
            opening.await.unwrap();
            stop.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(prepare(&mut stopped, picker), cancel);
        assert!(result.is_err());
        assert!(released.await.is_err());
    }

    #[test]
    fn a_worker_panic_wakes_the_panel_and_allows_another_cast() {
        let (done, wake) = std::sync::mpsc::channel();
        let target = Target {
            endpoint: String::new(),
            kind: SourceKind::Screen,
            audio: false,
            decide: mpsc::unbounded_channel().0,
        };
        let worker = Worker::spawn(
            Some(target),
            "Preparing capture",
            |_| panic!("capture failed"),
            move || {
                done.send(()).unwrap();
            },
        )
        .unwrap();
        let mut panel = SendPanel {
            worker: Some(worker),
            ..Default::default()
        };
        wake.recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        panel.finish();
        assert!(panel.worker.is_none());
        assert_eq!(panel.message, "Sender worker stopped unexpectedly");
    }

    #[test]
    fn the_active_card_shows_a_red_stop_below_the_cast_details() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let url = "https://[2001:db8:1234:5678:9abc:def0:1234:5678]:8443";
        let shown = "[2001:db8:1234:5678:9abc:def0:1234:5678]:8443";
        let mut panel = SendPanel::default();
        let _decisions = panel.share(url);
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(
            drawn.names(),
            [
                "Sharing",
                "Receiver",
                shown,
                "Source",
                "Window",
                "Playback Audio",
                "Requested",
                "Stop"
            ]
        );
        // The labels share one edge, and the values another.
        let edge = drawn.at("Receiver").left();
        let value = drawn.at(shown);
        for (label, value_text) in [
            ("Receiver", shown),
            ("Source", "Window"),
            ("Playback Audio", "Requested"),
        ] {
            let (label, shown) = (drawn.at(label), drawn.at(value_text));
            assert_eq!(label.left(), edge, "{label:?}");
            assert_eq!(shown.left(), value.left(), "{shown:?}");
            assert_eq!(shown.top(), label.top(), "{shown:?}");
            assert!(shown.left() > label.right(), "{shown:?}");
        }
        // A long value wraps inside the card.
        assert!(value.height() > 1.5 * drawn.at("Window").height());
        assert!(value.right() <= NARROW);
        // Stop is a red button at the card's far edge, below the details.
        let (fill, stop) = drawn.button("Stop");
        assert_eq!(fill, super::super::DANGER);
        assert_eq!(stop.right(), NARROW);
        assert!(stop.top() > drawn.at("Requested").bottom());
        assert!(stop.height() >= super::super::ACTION_HEIGHT);

        // Stop works at once and goes away while the cast winds down.
        click(&ctx, &mut panel, stop.center());
        assert!(panel.casting() && panel.stopping());
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[0], "Stopping");
        assert!(!drawn.has("Stop"));
        panel.finish();
        assert!(!panel.busy());
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Stopped"));
        assert!(drawn.has("Connect"));
    }

    #[test]
    fn a_cast_keeps_its_stats_until_it_pairs_again_or_ends() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let _decisions = panel.share("https://192.0.2.7:8443");
        assert!(panel.stats().is_none());
        panel.progress(Status::Stats(Box::new(CastStats {
            bytes: 1500,
            ..CastStats::default()
        })));
        assert_eq!(panel.stats().map(|stats| stats.bytes), Some(1500));
        // The card leaves the figures to the readout.
        assert!(!draw(&ctx, &mut panel, vec![]).has("Media Sent"));
        // Progress within the cast keeps its totals.
        panel.progress(Status::Message("Reconnecting to the receiver.".into()));
        assert_eq!(panel.stats().map(|stats| stats.bytes), Some(1500));
        // Pairing again starts over, and the next cast has its own.
        panel.progress(Status::SessionLost);
        assert!(panel.stats().is_none());
        // Measurements do not answer a prompt.
        panel.progress(Status::Stats(Box::default()));
        assert!(draw(&ctx, &mut panel, vec![]).has("Pair Again"));
        panel.stop();
        panel.finish();
        let _decisions = panel.share("https://192.0.2.7:8443");
        assert!(panel.stats().is_none());
    }

    #[test]
    fn a_changed_receiver_waits_for_pair_again_or_stop_cast_while_capture_runs() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let url = "https://192.0.2.24:8443";
        let shown = "192.0.2.24:8443";
        let mut panel = SendPanel::default();
        let mut decisions = panel.share(url);
        panel.progress(Status::Message("Reconnecting to the receiver.".into()));
        panel.progress(Status::IdentityChanged);
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[0], "Receiver Identity Changed");
        assert!(drawn.names()[1].starts_with(shown));
        assert!(drawn.has("Pair Again") && drawn.has("Stop Cast"));
        assert!(!drawn.has("Stop"));
        // Stop Cast, in red, comes before Pair Again at the card's far edge,
        // which the card does not highlight for an unknown receiver.
        let (pair_fill, pair) = drawn.button("Pair Again");
        let (end_fill, end) = drawn.button("Stop Cast");
        assert_ne!(pair_fill, super::super::ACCENT);
        assert_eq!(end_fill, super::super::DANGER);
        assert!(end.right() < pair.left() && end.top() == pair.top());
        assert_eq!(pair.right(), NARROW);

        press(&ctx, &mut panel, "Pair Again");
        assert!(matches!(decisions.try_recv(), Ok(Decision::PairAgain)));
        assert!(panel.casting() && !panel.stopping());
        assert_eq!(
            draw(&ctx, &mut panel, vec![]).names()[0],
            "Contacting the receiver"
        );
        // The cast's own progress replaces the prompt for good, and Stop
        // still ends the cast holding capture.
        panel.progress(Status::Message("Contacting the receiver.".into()));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[0], "Contacting the receiver");
        assert!(!drawn.has("Pair Again") && drawn.has("Stop"));

        // Pairing again asks for a fresh PIN and keeps leading zeros.
        panel.progress(Status::PinRequired);
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[..2], [PIN_REQUIRED, shown]);
        assert!(drawn.has("Connection PIN") && drawn.has("Stop Cast"));
        assert!(!drawn.has("Change"));
        click(&ctx, &mut panel, pin_field(&drawn));
        type_text(&ctx, &mut panel, "012345");
        press(&ctx, &mut panel, "Verify");
        assert!(matches!(decisions.try_recv(), Ok(Decision::Pin(pin)) if pin == "012345"));
        assert_eq!(
            draw(&ctx, &mut panel, vec![]).names()[0],
            "Checking the PIN"
        );
        panel.progress(Status::Message("Checking the PIN.".into()));
        assert!(!draw(&ctx, &mut panel, vec![]).has("Connection PIN"));

        panel.progress(Status::WrongPin);
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has(WRONG_PIN) && !drawn.has("012345"));
        // A short PIN goes nowhere.
        type_text(&ctx, &mut panel, "01234");
        assert!(!draw(&ctx, &mut panel, vec![]).has(WRONG_PIN));
        press(&ctx, &mut panel, "Verify");
        assert!(draw(&ctx, &mut panel, vec![]).has(SHORT_PIN));
        assert!(decisions.try_recv().is_err());

        // A receiver whose access changed meanwhile drops the challenge and
        // its digits, and asks to pair again.
        panel.progress(Status::PairingChanged);
        assert!(panel.pin.is_empty());
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[0], "Pairing Interrupted");
        assert!(drawn.has("Pair Again") && drawn.has("Stop Cast"));
        assert!(!drawn.has("Connection PIN") && !drawn.has("01234"));

        // Stop Cast releases capture through Stop.
        press(&ctx, &mut panel, "Stop Cast");
        assert!(panel.stopping());
        panel.finish();
        assert!(!panel.busy());
        assert_eq!(panel.message, "Stopped");
    }

    #[test]
    fn each_reason_to_pair_again_says_why_and_offers_both_actions() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let url = "https://192.0.2.24:62374";
        for (status, heading, reason) in [
            (
                Status::IdentityChanged,
                "Receiver Identity Changed",
                "is not the receiver this cast paired with",
            ),
            (
                Status::SessionLost,
                "Connection Lost",
                "could not resume this cast",
            ),
            (
                Status::PairingChanged,
                "Pairing Interrupted",
                "could not continue this pairing",
            ),
        ] {
            let mut panel = SendPanel::default();
            let mut decisions = panel.share(url);
            panel.pin = "012345".into();
            panel.progress(status.clone());
            assert!(panel.pin.is_empty(), "{status:?}");
            let drawn = draw(&ctx, &mut panel, vec![]);
            assert_eq!(drawn.names()[0], heading);
            // The address names its port.
            let text = drawn.names()[1];
            assert!(
                text.starts_with("192.0.2.24:62374 ") && text.contains(reason),
                "{text}"
            );
            assert!(drawn.has(CAPTURE_RUNS) && drawn.has("Stop Cast"));
            assert!(!drawn.has("Stop"));
            let highlighted = drawn.button("Pair Again").0 == super::super::ACCENT;
            assert_eq!(highlighted, heading != "Receiver Identity Changed");
            press(&ctx, &mut panel, "Pair Again");
            assert!(matches!(decisions.try_recv(), Ok(Decision::PairAgain)));
            press(&ctx, &mut panel, "Stop");
            panel.finish();
        }
    }

    #[test]
    fn the_pin_prompt_groups_verify_with_the_field_and_ends_with_a_red_stop_cast() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let mut decisions = panel.share("https://192.0.2.24:8443");
        panel.progress(Status::PinRequired);

        // The field fills the row up to Verify, and Stop Cast sits below
        // them, in red, at the card's far edge.
        let drawn = draw(&ctx, &mut panel, vec![]);
        let (verify_fill, verify) = drawn.button("Verify");
        let (end_fill, end) = drawn.button("Stop Cast");
        let field = drawn
            .fills
            .iter()
            .find(|(_, rect)| rect.contains(pin_field(&drawn)))
            .unwrap()
            .1;
        assert_eq!(verify_fill, super::super::ACCENT);
        assert_eq!(end_fill, super::super::DANGER);
        assert!(field.left() <= 0.5 && field.right() < verify.left());
        assert!(verify.left() - field.right() <= 8.0 && verify.right() == NARROW);
        assert!((field.center().y - verify.center().y).abs() <= 0.5);
        assert!(end.top() > field.bottom() + 16.0 && end.right() == NARROW);
        for (text, rect) in &drawn.texts {
            assert!(rect.left() >= 0.0 && rect.right() <= NARROW, "{text}");
        }

        // A failed paste during the PIN prompt shows its note until submitted.
        panel.pasted(Err("No text on the clipboard".into()));
        assert!(draw(&ctx, &mut panel, vec![]).has("No text on the clipboard"));

        // A wrong PIN shows why between the field and Stop Cast.
        panel.progress(Status::WrongPin);
        let drawn = draw(&ctx, &mut panel, vec![]);
        let error = drawn.at(WRONG_PIN);
        assert!(error.top() > field.bottom() && error.bottom() < drawn.at("Stop Cast").top());
        assert!(error.right() <= NARROW);

        // A rejection refocuses the field. Tab visits Verify, then Stop Cast.
        let mut focused = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
                events: vec![key(Key::Tab)],
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
            for event in &output.platform_output.events {
                if let egui::output::OutputEvent::FocusGained(info) = event {
                    focused.push((info.role, info.label.clone()));
                }
            }
            output.drop_without_applying_deltas();
        }
        assert_eq!(
            focused,
            [
                (egui::Role::Button, Some("Verify".into())),
                (egui::Role::Button, Some("Stop Cast".into())),
            ]
        );

        // Assistive technology names the field by its visible label.
        ctx.enable_accesskit();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(NARROW, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
        let tree = output.platform_output.accesskit_update.take().unwrap();
        output.drop_without_applying_deltas();
        let node = |id| tree.nodes.iter().find(|(node, _)| *node == id).unwrap();
        let (_, field) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::Role::TextInput)
            .unwrap();
        let labels: Vec<_> = field
            .labelled_by()
            .iter()
            .map(|&id| node(id).1.value().unwrap_or_default())
            .collect();
        assert_eq!(labels, ["Connection PIN"]);
        assert_eq!(field.description(), Some(WRONG_PIN));

        // A PIN pasted as the receiver shows it keeps its digits, and Enter
        // submits it rather than ending the cast.
        let drawn = draw(&ctx, &mut panel, vec![]);
        click(&ctx, &mut panel, pin_field(&drawn));
        draw(&ctx, &mut panel, vec![egui::Event::Paste("012 345".into())]);
        assert_eq!(panel.pin, "012345");
        draw(&ctx, &mut panel, vec![key(Key::Enter)]);
        assert!(matches!(decisions.try_recv(), Ok(Decision::Pin(pin)) if pin == "012345"));
        assert!(panel.pin.is_empty() && panel.casting() && !panel.stopping());
    }

    #[test]
    fn a_prompt_opens_without_focus_even_when_stop_had_it() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let mut decisions = panel.share("https://192.0.2.24:8443");
        draw(&ctx, &mut panel, vec![]);
        draw(&ctx, &mut panel, vec![key(Key::Tab)]);
        assert!(ctx.memory(|memory| memory.focused()).is_some());
        for status in [Status::SessionLost, Status::IdentityChanged] {
            panel.progress(status);
            for _ in 0..2 {
                draw(&ctx, &mut panel, vec![]);
            }
            assert_eq!(ctx.memory(|memory| memory.focused()), None);
            draw(&ctx, &mut panel, vec![key(Key::Enter)]);
            assert!(!panel.stopping() && decisions.try_recv().is_err());
            // Stop Cast is the first tab stop.
            draw(&ctx, &mut panel, vec![key(Key::Tab)]);
        }
        draw(&ctx, &mut panel, vec![key(Key::Enter)]);
        assert!(panel.stopping());
    }

    #[test]
    fn the_pin_field_opens_with_focus_only_where_touch_is_not_the_main_input() {
        for (shell, focused) in [
            (Shell::Custom, true),
            (Shell::Native, true),
            (Shell::Mobile, false),
        ] {
            for live in [false, true] {
                let ctx = egui::Context::default();
                super::super::theme(&ctx);
                let mut panel = SendPanel::default();
                if live {
                    let _decisions = panel.share("https://192.0.2.24:8443");
                    panel.progress(Status::PinRequired);
                } else {
                    panel.receiver = "https://192.0.2.24:8443".into();
                    panel.pairing = Pairing::Pin {
                        challenge: challenge(),
                        error: None,
                    };
                }
                for _ in 0..2 {
                    draw_in(&ctx, &mut panel, shell, vec![]);
                }
                draw_in(&ctx, &mut panel, shell, vec![egui::Event::Text("0".into())]);
                assert_eq!(panel.pin == "0", focused, "{shell:?} live {live}");
                // The field takes focus once, not whenever it lacks it.
                ctx.memory_mut(|memory| memory.stop_text_input());
                for _ in 0..2 {
                    draw_in(&ctx, &mut panel, shell, vec![]);
                }
                assert_eq!(ctx.memory(|memory| memory.focused()), None);
                let draw_held = |panel: &mut SendPanel| {
                    ctx.run_ui(egui::RawInput::default(), |ui| {
                        ui.add_enabled_ui(false, |ui| panel.controls(ui, shell));
                    })
                    .drop_without_applying_deltas();
                };
                // Dismissing a confirmation does not reopen the existing field.
                draw_held(&mut panel);
                draw_in(&ctx, &mut panel, shell, vec![]);
                assert_eq!(ctx.memory(|memory| memory.focused()), None);
                // A confirmation holds a rejected PIN's focus until it closes.
                panel.focus_pin = true;
                draw_held(&mut panel);
                assert!(panel.focus_pin);
                assert_eq!(ctx.memory(|memory| memory.focused()), None);
                // Once the card is interactive, a rejected PIN focuses it everywhere.
                draw_in(&ctx, &mut panel, shell, vec![]);
                draw_in(&ctx, &mut panel, shell, vec![]);
                assert!(ctx.memory(|memory| memory.focused()).is_some());
            }
        }
    }

    #[test]
    fn a_desktop_pin_prompt_keeps_autofocus_past_a_modal_layer() {
        let ctx = egui::Context::default();
        let mut pin = String::new();
        let mut focus = false;
        let modal = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("confirmation"));
        let pass = |pin: &mut String, focus: &mut bool, confirming: bool| {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.add_enabled_ui(!confirming, |ui| {
                    pin_entry(ui, pin, None, focus, Shell::Native);
                });
                if confirming {
                    ctx.memory_mut(|memory| memory.set_modal_layer(modal));
                }
            })
        };
        for confirming in [true, false] {
            pass(&mut pin, &mut focus, confirming).drop_without_applying_deltas();
            assert!(focus);
            assert_eq!(ctx.memory(|memory| memory.focused()), None);
        }
        pass(&mut pin, &mut focus, false).drop_without_applying_deltas();
        assert!(!focus);
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(egui::Id::unique("cast_pin"))
        );
    }

    #[test]
    fn the_pair_again_actions_stack_when_they_do_not_fit() {
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let _decisions = panel.share("https://192.0.2.24:8443");
        panel.progress(Status::IdentityChanged);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(120.0, 600.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| panel.controls(ui, Shell::Native));
        let rect = |label: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(Rect::from_min_size(text.pos, text.galley.size()))
                    }
                    _ => None,
                })
                .unwrap()
        };
        // Stacked, they keep the order they read in side by side.
        let (pair, end) = (rect("Pair Again"), rect("Stop Cast"));
        assert!(pair.top() > end.bottom());
        assert!((pair.center().x - end.center().x).abs() <= 0.5);
        output.drop_without_applying_deltas();
    }

    #[test]
    fn a_restored_service_cast_shows_its_status_and_stop() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static STOPPED: AtomicI64 = AtomicI64::new(0);
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        let decide = |id, decision| {
            if matches!(decision, Decision::EndCast) {
                STOPPED.store(id, Ordering::SeqCst);
            }
        };
        panel.set_background(super::super::tests::active(37, "Sharing", decide));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names(), ["Sharing", "Stop"]);
        let (status, (fill, stop)) = (drawn.at("Sharing"), drawn.button("Stop"));
        assert_eq!(fill, super::super::DANGER);
        assert!(status.bottom() < stop.top() && stop.right() == NARROW);
        click(&ctx, &mut panel, stop.center());
        assert_eq!(STOPPED.load(Ordering::SeqCst), 37);
        panel.set_background(super::super::tests::active(37, "Sharing", decide));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names(), ["Stopping"]);
    }

    #[test]
    fn a_restored_service_cast_takes_pair_again_and_its_pin() {
        use std::sync::Mutex;
        static DECIDED: Mutex<Vec<(i64, Decision)>> = Mutex::new(Vec::new());
        let decide = |id, decision| DECIDED.lock().unwrap().push((id, decision));
        let report = |status| BackgroundCast::Active {
            id: 9,
            status,
            decide,
        };
        let ctx = egui::Context::default();
        super::super::theme(&ctx);
        let mut panel = SendPanel::default();
        panel.set_background(report(Status::Message("Sharing".into())));
        assert_eq!(draw(&ctx, &mut panel, vec![]).names(), ["Sharing", "Stop"]);
        panel.set_background(report(Status::IdentityChanged));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Pair Again") && !drawn.has("Stop"));
        press(&ctx, &mut panel, "Pair Again");
        // The service's progress report replaces the answered prompt.
        panel.set_background(report(Status::Message("Contacting the receiver.".into())));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names(), ["Contacting the receiver", "Stop"]);
        panel.set_background(report(Status::PinRequired));
        let drawn = draw(&ctx, &mut panel, vec![]);
        click(&ctx, &mut panel, pin_field(&drawn));
        type_text(&ctx, &mut panel, "000123");
        press(&ctx, &mut panel, "Verify");
        assert!(matches!(
            &DECIDED.lock().unwrap()[..],
            [(9, Decision::PairAgain), (9, Decision::Pin(pin))] if pin == "000123"
        ));
        panel.set_background(report(Status::Message("Checking the PIN.".into())));
        assert!(!draw(&ctx, &mut panel, vec![]).has("Connection PIN"));
        panel.set_background(report(Status::Message("Sharing".into())));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert!(drawn.has("Sharing") && drawn.has("Stop") && !drawn.has("Pair Again"));
        // A session lost afterwards asks again.
        panel.set_background(report(Status::SessionLost));
        let drawn = draw(&ctx, &mut panel, vec![]);
        assert_eq!(drawn.names()[0], "Connection Lost");
        assert!(drawn.has("Pair Again") && drawn.has("Stop Cast"));
    }

    #[test]
    fn a_source_check_stopped_on_the_way_out_of_cast_runs_again_on_return() {
        let check = || {
            Worker::spawn(
                None,
                "Checking capture sources",
                |stopped| {
                    let _ = stopped.blocking_recv();
                    Err(Cancelled.into())
                },
                || {},
            )
            .unwrap()
        };
        let mut panel = SendPanel {
            worker: Some(check()),
            message: "No receiver answered.".into(),
            ..Default::default()
        };
        assert!(panel.cancel());
        assert!(panel.stopping());
        // Cast again while the check winds down.
        panel.discover();
        assert!(panel.request.is_none());
        panel.finish();
        assert!(matches!(panel.request, Some(Request::Sources)));
        assert_eq!(panel.message, "No receiver answered.");

        // A check stopped for good leaves no message and no new check.
        panel.request = None;
        panel.worker = Some(check());
        assert!(panel.cancel());
        panel.finish();
        assert!(panel.request.is_none());
        assert_eq!(panel.message, "No receiver answered.");
        assert!(!panel.stopping());
    }

    #[test]
    fn returning_to_receive_discards_a_source_check_queued_during_stop() {
        use crate::ui::{Role, tests::role_ui};

        let (mut ui, commands) = role_ui();
        ui.role = Role::Cast;
        let _decisions = ui.send.share("https://192.0.2.1:8443");
        ui.stop_and_receive();
        ui.select_role(Role::Cast);
        ui.select_role(Role::Receive);
        ui.sender_finished();

        assert_eq!(ui.role, Role::Receive);
        assert_eq!(commands.try_recv(), Ok(crate::capture::Command::Receive));
        assert!(ui.send.request.is_none());
    }

    #[test]
    fn closing_the_reattached_ui_leaves_the_service_cast_running() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static STOPPED: AtomicI64 = AtomicI64::new(0);
        let decide = |id, decision| {
            if matches!(decision, Decision::EndCast) {
                STOPPED.store(id, Ordering::SeqCst);
            }
        };
        let mut panel = SendPanel::default();
        panel.set_background(super::super::tests::active(37, "Sharing", decide));
        assert!(panel.casting());
        panel.shutdown();
        assert_eq!(STOPPED.load(Ordering::SeqCst), 0);
        panel.set_background(super::super::tests::active(37, "Sharing", decide));
        panel.stop();
        assert_eq!(STOPPED.load(Ordering::SeqCst), 37);
        panel.set_background(BackgroundCast::Idle);
        assert!(!panel.casting());
    }

    #[test]
    fn a_restored_service_error_survives_source_discovery() {
        let mut panel = SendPanel::default();
        panel.set_background(super::super::tests::active(37, "Sharing", |_, _| {}));
        let error = "Connection to the projection service was lost";
        panel.set_background(BackgroundCast::Finished {
            id: 37,
            message: error.into(),
            failed: true,
        });
        panel.set_background(BackgroundCast::Idle);
        assert!(!panel.casting());
        panel.discover();
        assert!(matches!(panel.request.take(), Some(Request::Sources)));

        panel.worker = Some(
            Worker::spawn(
                None,
                "Checking capture sources",
                |_| {
                    Ok(Reply::Sources(Capabilities {
                        sources: vec![SourceKind::Screen],
                        playback_audio: true,
                    }))
                },
                || {},
            )
            .unwrap(),
        );
        panel.finish();
        let ctx = egui::Context::default();
        assert!(draw(&ctx, &mut panel, vec![]).has(error));
    }
}
