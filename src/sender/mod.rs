mod admission;
mod connection;
mod media;

use std::cell::Cell;
use std::time::Duration;

use data_encoding::HEXLOWER;
use gstreamer as gst;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use zeroize::Zeroizing;

pub(crate) use admission::{Admission, PairError, Pairing, PinChallenge, pair, pair_with_local};
pub(crate) use connection::{address, manual_host, resolve as resolve_host, validate_endpoint};

use crate::media::stats::{CastStats, Meter};
use crate::pairing::{self, ClientMessage, RECOVERY, Reply, Secret};
use crate::platform::casting::{Capture, Error};
use connection::{ConnectError, Connection, WireError, connect};
use media::{Media, Signal};

type Result<T> = std::result::Result<T, Error>;

pub(crate) async fn probe(endpoint: &str) -> Result<()> {
    let socket = connect(endpoint, None, None)
        .await
        .map_err(PairError::from)?;
    socket.close().await;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Message(String),
    IdentityChanged,
    SessionLost,
    PairingChanged,
    PairRetry(String),
    PinRequired,
    WrongPin,
    Stats(Box<CastStats>),
}

#[derive(PartialEq, Eq)]
pub enum Decision {
    PairAgain,
    Pin(String),
    EndCast,
}

impl std::fmt::Debug for Decision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PairAgain => "PairAgain",
            Self::Pin(_) => "Pin",
            Self::EndCast => "EndCast",
        })
    }
}

fn message(status: &impl Fn(Status), text: &str) {
    status(Status::Message(text.into()));
}

#[derive(Default)]
struct Signaling {
    current: Option<Connection>,
    resuming: Option<Connection>,
}

pub(crate) async fn cast(
    admission: Admission,
    capture: Capture,
    mut stop: oneshot::Receiver<()>,
    mut decisions: mpsc::UnboundedReceiver<Decision>,
    status: impl Fn(Status),
) -> Result<()> {
    let Capture {
        video,
        audio,
        mut ended,
        guard,
    } = capture;
    let mut signaling = Signaling::default();
    let result = tokio::select! {
        biased;
        _ = &mut stop => Ok(()),
        reason = &mut ended => Err(match reason {
            Ok(Err(error)) => error,
            Ok(Ok(())) | Err(_) => "The capture source closed.".into(),
        }),
        result = sharing(admission, &mut signaling, &video, audio.as_ref(), &mut decisions, &status) => result,
    };
    drop(guard);
    let stop_socket = async |connection: Option<Connection>| {
        if let Some(connection) = connection {
            connection.stop().await;
        }
    };
    // Either socket can own the cast while the Resume reply is pending.
    tokio::join!(
        stop_socket(signaling.resuming),
        stop_socket(signaling.current),
    );
    result
}

async fn sharing(
    mut admission: Admission,
    signaling: &mut Signaling,
    video: &gst::Element,
    audio: Option<&gst::Element>,
    decisions: &mut mpsc::UnboundedReceiver<Decision>,
    status: &impl Fn(Status),
) -> Result<()> {
    let mut pairing_again = false;
    loop {
        let Admission {
            version,
            endpoint,
            issuer,
            token,
            lease,
        } = admission;
        message(status, "Contacting the receiver.");
        let reason = 'attempt: {
            signaling.current = match connect(&endpoint, Some((&issuer, version)), None).await {
                Ok(connected) => Some(connected),
                Err(ConnectError::IdentityChanged) => {
                    drop(lease);
                    break 'attempt Status::IdentityChanged;
                }
                Err(ConnectError::Transport(error)) if pairing_again => {
                    drop(lease);
                    break 'attempt Status::PairRetry(error.to_string());
                }
                Err(
                    ConnectError::Failed(error)
                    | ConnectError::Protocol(error)
                    | ConnectError::Transport(error),
                ) => {
                    return Err(error);
                }
            };
            let socket = signaling.current.as_mut().unwrap();
            let begin = async {
                socket
                    .send(ClientMessage::Begin {
                        admission: HEXLOWER.encode(token.as_ref()),
                    })
                    .await?;
                drop(token);
                socket.reply().await
            }
            .await;
            drop(lease);
            let reply = match begin {
                Ok(reply) => reply,
                Err(WireError::Transport(error)) if pairing_again => {
                    signaling.current.take();
                    break 'attempt Status::PairRetry(error.to_string());
                }
                Err(error) => return Err(error.into_error()),
            };
            let resume = match reply {
                Reply::Granted { resume_key: resume } => {
                    pairing::parse_secret(&Zeroizing::new(resume))?
                }
                Reply::Error { code, .. } if code == "invalid_admission" => {
                    signaling.current.take();
                    break 'attempt Status::PairingChanged;
                }
                Reply::AccessChanged {} => {
                    signaling.current.take();
                    break 'attempt Status::PairingChanged;
                }
                Reply::Busy { .. } if pairing_again => {
                    signaling.current.take();
                    break 'attempt Status::PairRetry("The receiver is busy.".into());
                }
                Reply::Busy { .. } => return Err("The receiver is busy.".into()),
                other => return finish(other, status),
            };
            let deadline = Cell::new(None);
            // The receiver counts each grant as a cast of its own.
            let mut meter = Meter::default();
            loop {
                message(status, "Connecting to the receiver.");
                let current = signaling.current.as_mut().unwrap();
                match session(current, video, audio, &deadline, &mut meter, status).await? {
                    SessionEnd::Stopped => return Ok(()),
                    SessionEnd::AccessChanged => {
                        signaling.current.take();
                        break Status::PairingChanged;
                    }
                    SessionEnd::SignalingLost => {
                        signaling.current.take();
                    }
                    SessionEnd::MediaLost => (),
                }
                message(status, "Reconnecting to the receiver.");
                let at = deadline.get().unwrap_or_else(|| Instant::now() + RECOVERY);
                deadline.set(Some(at));
                let connected = tokio::select! {
                    biased;
                    reply = recovery_reply(&mut signaling.current) => match reply? {
                        Reply::AccessChanged {} => {
                            signaling.current.take();
                            signaling.resuming.take();
                            break Status::PairingChanged;
                        }
                        reply => return finish(reply, status),
                    },
                    result = redial(&mut signaling.resuming, &endpoint, &issuer, version, &resume, at) => result,
                };
                match connected {
                    Ok(candidate) => signaling.current = Some(candidate),
                    Err(ReconnectError::PairAgain(reason)) => break reason,
                    Err(ReconnectError::Failed(error)) => return Err(error),
                }
            }
        };
        let Some(next) =
            pair_again(&endpoint, reason, &mut signaling.current, decisions, status).await?
        else {
            return Ok(());
        };
        pairing_again = true;
        admission = next;
    }
}

#[derive(Debug)]
enum ReconnectError {
    PairAgain(Status),
    Failed(Error),
}

async fn redial(
    resuming: &mut Option<Connection>,
    endpoint: &str,
    issuer: &[u8],
    version: u16,
    resume: &Secret,
    deadline: Instant,
) -> std::result::Result<Connection, ReconnectError> {
    timeout_at(deadline, async {
        loop {
            let connection = match connect(endpoint, Some((issuer, version)), None).await {
                Ok(connection) => connection,
                Err(ConnectError::IdentityChanged) => {
                    return Err(ReconnectError::PairAgain(Status::IdentityChanged));
                }
                Err(ConnectError::Protocol(_)) => {
                    return Err(ReconnectError::PairAgain(Status::SessionLost));
                }
                Err(ConnectError::Failed(_) | ConnectError::Transport(_)) => {
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let result = resume_connection(resuming, connection, resume).await;
            let candidate = resuming.take();
            match result {
                Ok(Resume::Resumed) => return Ok(candidate.unwrap()),
                Ok(Resume::Rejected) | Err(WireError::Protocol(_)) => {
                    return Err(ReconnectError::PairAgain(Status::SessionLost));
                }
                Ok(Resume::Busy) | Err(WireError::Transport(_)) => (),
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(ReconnectError::Failed(
            "Lost the connection to the receiver.".into(),
        ))
    })
}

enum Resume {
    Resumed,
    Busy,
    Rejected,
}

async fn resume_connection(
    resuming: &mut Option<Connection>,
    candidate: Connection,
    resume: &Secret,
) -> std::result::Result<Resume, WireError> {
    // Keep the socket reachable for Stop while the Resume write or reply is pending.
    let connection = resuming.insert(candidate);
    connection
        .send(ClientMessage::Resume {
            proof: pairing::mac(
                resume,
                &pairing::proof_context(connection.version, &connection.binding, 0, None),
            ),
        })
        .await?;
    match connection.reply().await? {
        Reply::Resumed { proof }
            if pairing::verify_mac(
                resume,
                &pairing::proof_context(connection.version, &connection.binding, 1, None),
                &pairing::parse_secret(&proof)?,
            ) =>
        {
            Ok(Resume::Resumed)
        }
        Reply::Busy { .. } => Ok(Resume::Busy),
        _ => Ok(Resume::Rejected),
    }
}

async fn recovery_reply(original: &mut Option<Connection>) -> Result<Reply> {
    while let Some(connection) = original.as_mut() {
        match connection.reply().await {
            Ok(
                Reply::Answer { .. }
                | Reply::Ice { .. }
                | Reply::Capabilities { .. }
                | Reply::Rejected {},
            ) => (),
            Err(WireError::Transport(_)) => {
                // The receiver can close its old socket before sending Resumed.
                original.take();
            }
            result => return result.map_err(WireError::into_error),
        }
    }
    std::future::pending().await
}

async fn pair_again(
    endpoint: &str,
    reason: Status,
    original: &mut Option<Connection>,
    decisions: &mut mpsc::UnboundedReceiver<Decision>,
    status: &impl Fn(Status),
) -> Result<Option<Admission>> {
    status(reason);
    let mut challenge = None::<PinChallenge>;
    loop {
        let decision = tokio::select! {
            biased;
            reply = recovery_reply(original) => match reply? {
                Reply::AccessChanged {} => {
                    original.take();
                    status(Status::PairingChanged);
                    continue;
                }
                Reply::Error { code, message }
                    if code == "generic" && message == pairing::RECOVERY_TIMEOUT_MESSAGE => {
                    original.take();
                    continue;
                }
                reply => return finish(reply, status).map(|()| None),
            },
            decision = decisions.recv() => decision,
        };
        let Some(decision) = decision else {
            break;
        };
        match decision {
            Decision::EndCast => break,
            Decision::PairAgain if challenge.is_none() => {
                if let Some(connection) = original.as_mut() {
                    let _ = connection.send(ClientMessage::Stop {}).await;
                    original.take();
                }
                message(status, "Contacting the receiver.");
                match pair(endpoint).await {
                    Ok(Pairing::Open(admission)) => return Ok(Some(admission)),
                    Ok(Pairing::PinRequired(pin)) => {
                        challenge = Some(pin);
                        status(Status::PinRequired);
                    }
                    Err(PairError::Retry(message)) => status(Status::PairRetry(message)),
                    Err(PairError::ReceiverChanged) => status(Status::PairingChanged),
                    Err(error) => return Err(error.into()),
                }
            }
            Decision::Pin(pin) => {
                let pin = Zeroizing::new(pin);
                let Some(current) = &challenge else {
                    continue;
                };
                message(status, "Checking the PIN.");
                match current.verify(&pin).await {
                    Ok(admission) => return Ok(Some(admission)),
                    Err(PairError::WrongPin) => status(Status::WrongPin),
                    Err(PairError::Retry(message)) => {
                        challenge = None;
                        status(Status::PairRetry(message));
                    }
                    Err(PairError::ReceiverChanged) => {
                        challenge = None;
                        status(Status::PairingChanged);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Decision::PairAgain => (),
        }
    }
    Ok(None)
}

#[derive(Debug)]
enum SessionEnd {
    Stopped,
    AccessChanged,
    SignalingLost,
    MediaLost,
}

async fn session(
    socket: &mut Connection,
    video: &gst::Element,
    audio: Option<&gst::Element>,
    deadline: &Cell<Option<Instant>>,
    meter: &mut Meter,
    status: &impl Fn(Status),
) -> Result<SessionEnd> {
    let (signals, incoming) = mpsc::unbounded_channel();
    let (ice, candidates) = mpsc::unbounded_channel();
    let has_audio = audio.is_some();
    let capability = crate::media::select(&socket.media, has_audio)?;
    let version = capability.version;
    let media = Media::new(
        video.clone(),
        audio.cloned(),
        pairing::Resolution::fit(socket.display_resolution, capability.max_resolution),
        signals,
        ice,
        meter.payload(),
    )?;
    let measured = media.measure(|reading| {
        // Nothing is measured until the first connection.
        if reading.is_some() || meter.stats() != &CastStats::default() {
            meter.update(reading);
            status(Status::Stats(Box::new(meter.stats().clone())));
        }
    });
    let end = tokio::select! {
        biased;
        result = negotiate(socket, &media, version, candidates, status) => match result {
            Ok(end) => Ok(end),
            Err(WireError::Transport(_)) => Ok(SessionEnd::SignalingLost),
            Err(WireError::Protocol(error)) => Err(error),
        },
        result = monitor(incoming, has_audio, deadline, status) => result,
        never = measured => match never {},
    };
    // Stopping the pipeline completes the payload total.
    drop(media);
    meter.end();
    if meter.stats() != &CastStats::default() {
        status(Status::Stats(Box::new(meter.stats().clone())));
    }
    end
}

async fn monitor(
    mut events: mpsc::UnboundedReceiver<Signal>,
    has_audio: bool,
    deadline: &Cell<Option<Instant>>,
    status: &impl Fn(Status),
) -> Result<SessionEnd> {
    use gstreamer_webrtc::WebRTCPeerConnectionState as State;
    loop {
        let expires = deadline.get();
        tokio::select! {
            event = events.recv() => match event.ok_or("The sender media pipeline closed.")? {
                Signal::Error(error) => return Err(error.into()),
                Signal::TransportLost => return Ok(SessionEnd::MediaLost),
                Signal::State(state) => {
                    match state {
                        State::Connected => {
                            deadline.set(None);
                            message(status, if has_audio { "Sharing." } else { "Sharing without audio." });
                        }
                        State::Disconnected if deadline.get().is_none() => {
                            message(status, "Reconnecting to the receiver.");
                            deadline.set(Some(Instant::now() + RECOVERY));
                        }
                        State::Failed => return Ok(SessionEnd::MediaLost),
                        State::Closed => return Err("Lost the media connection.".into()),
                        _ => (),
                    }
                }
            },
            _ = async { sleep_until(expires.unwrap()).await }, if expires.is_some() => {
                return Err("Lost the media connection.".into());
            }
        }
    }
}

async fn negotiate(
    socket: &mut Connection,
    media: &Media,
    version: u16,
    mut candidates: mpsc::UnboundedReceiver<(u32, String)>,
    status: &impl Fn(Status),
) -> std::result::Result<SessionEnd, WireError> {
    let offer = media.offer();
    tokio::pin!(offer);
    let mut media_lines = 0;
    let mut answer = None;
    let mut answered = false;
    let mut update: Option<(Vec<pairing::MediaCapability>, Option<pairing::Resolution>)> = None;
    let mut proposal = None;
    let mut resize = None;
    let mut early_ice = Vec::<(u32, String)>::new();
    let mut ice_complete = false;
    loop {
        if answered
            && proposal.is_none()
            && answer.is_none()
            && let Some((capabilities, display)) = update.take()
            && let Ok(next) = crate::media::select(&capabilities, media_lines == 2)
            && let Ok(offer) = media.create_offer().await
        {
            let sdp = offer
                .sdp()
                .as_text()
                .map_err(|error| WireError::Protocol(error.into()))?;
            socket
                .send(ClientMessage::Offer {
                    media_version: next.version,
                    sdp,
                    proof: None,
                })
                .await?;
            proposal = Some((
                next.version,
                offer,
                pairing::Resolution::fit(display, next.max_resolution),
            ));
        }
        tokio::select! {
            result = &mut offer, if media_lines == 0 => {
                let (sdp, count) = result?;
                socket.send(ClientMessage::Offer { media_version: version, sdp, proof: None }).await?;
                media_lines = count;
            }
            result = async { answer.as_mut().unwrap().await }, if answer.is_some() => {
                result?;
                answer = None;
                if let Some(resolution) = resize.take() {
                    media.resize(resolution);
                }
                answered = true;
                for (mline, candidate) in early_ice.drain(..) {
                    media.ice(mline, &candidate);
                }
            }
            result = socket.reply() => match result? {
                Reply::Answer { media_version, sdp, proof: None } if media_version == version && media_lines > 0 && answer.is_none() && !answered => {
                    answer = Some(Box::pin(media.answer(sdp, media_lines, None)));
                }
                Reply::Capabilities { media, display_resolution } => {
                    update = Some((media, display_resolution));
                }
                Reply::Rejected {} if proposal.is_some() => {
                    proposal = None;
                }
                Reply::Answer { media_version, sdp, proof: None } if proposal.as_ref().is_some_and(|(v, _, _)| *v == media_version) => {
                    let (_, offer, resolution) = proposal.take().unwrap();
                    resize = Some(resolution);
                    answer = Some(Box::pin(media.answer(sdp, media_lines, Some(offer))));
                }
                Reply::Ice { mline, candidate } => {
                    if !pairing::valid_ice(mline, &candidate, media_lines) {
                        return Err(WireError::Protocol("The receiver sent an invalid ICE candidate.".into()));
                    }
                    if answered {
                        media.ice(mline, &candidate);
                    } else if early_ice.len() < 256 {
                        early_ice.push((mline, candidate));
                    } else {
                        return Err(WireError::Protocol("Too many ICE candidates before the receiver's answer.".into()));
                    }
                }
                Reply::AccessChanged {} => return Ok(SessionEnd::AccessChanged),
                other => return finish(other, status).map(|()| SessionEnd::Stopped).map_err(WireError::Protocol),
            },
            local = candidates.recv(), if media_lines > 0 && !ice_complete => {
                let (mline, candidate) = local.ok_or_else(|| WireError::Protocol("The sender media pipeline closed.".into()))?;
                ice_complete = candidate.is_empty();
                socket.send(ClientMessage::Ice { mline, candidate }).await?;
            }
        }
    }
}

fn finish(reply: Reply, status: &impl Fn(Status)) -> Result<()> {
    match reply {
        Reply::Error { code, message } => Err(Reply::failure(&code, message).into()),
        Reply::Stopped {} => {
            message(status, "The receiver stopped sharing.");
            Ok(())
        }
        _ => Err("Unexpected signaling message from the receiver.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::net::Ipv4Addr;
    use std::time::SystemTime;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;

    type NativeSocket =
        tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<tokio::net::TcpStream>>;

    fn test_admission(endpoint: &str, id: &identity::Identity) -> Admission {
        let mut admission = Admission::for_test(endpoint);
        admission.issuer = identity::issuer_key(&id.issuer_cert, SystemTime::now()).unwrap();
        admission
    }

    async fn accept_tls(
        listener: &TcpListener,
        id: &identity::Identity,
    ) -> tokio_rustls::server::TlsStream<tokio::net::TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        TlsAcceptor::from(id.config.clone())
            .accept(stream)
            .await
            .unwrap()
    }

    async fn accept_native(listener: &TcpListener, id: &identity::Identity) -> NativeSocket {
        tokio_tungstenite::accept_hdr_async(
            accept_tls(listener, id).await,
            pairing::select_test_protocol,
        )
        .await
        .unwrap()
    }

    async fn reply(ws: &mut NativeSocket, reply: Reply) {
        ws.send(Message::text(serde_json::to_string(&reply).unwrap()))
            .await
            .unwrap();
    }

    async fn announce_policy(ws: &mut NativeSocket, require_pin: bool) {
        announce_video_policy(ws, require_pin, None).await;
    }

    async fn announce_video_policy(
        ws: &mut NativeSocket,
        require_pin: bool,
        side: Option<std::num::NonZeroU32>,
    ) {
        reply(
            ws,
            Reply::Policy {
                version: 1,
                app_version: pairing::app_version(),
                display_resolution: None,
                media: crate::media::capabilities(side.map(|n| pairing::Resolution {
                    width: n,
                    height: n,
                })),
                require_pin,
                challenge: None,
            },
        )
        .await;
        assert!(
            matches!(request(ws).await, ClientMessage::Hello { app_version } if app_version == pairing::app_version())
        );
    }

    async fn request(ws: &mut NativeSocket) -> ClientMessage {
        let frame = ws.next().await.unwrap().unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn expect_closed_without_request(ws: &mut NativeSocket) {
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    }

    async fn expect_native_request(ws: &mut NativeSocket) {
        announce_policy(ws, true).await;
        assert!(matches!(request(ws).await, ClientMessage::Begin { .. }));
    }

    fn fail_transport(video: &gst::Element, factory: &str) {
        use gst::prelude::*;

        let pipeline = video.parent().unwrap().downcast::<gst::Bin>().unwrap();
        let transport = pipeline
            .iterate_recurse()
            .into_iter()
            .map(|element| element.unwrap())
            .find(|element| element.factory().is_some_and(|f| f.name() == factory))
            .unwrap();
        gst::element_error!(transport, gst::ResourceError::Read, ("Transport failed"));
    }

    fn native_binding(ws: &NativeSocket, id: &identity::Identity) -> [u8; 32] {
        let issuer = identity::issuer_key(&id.issuer_cert, SystemTime::now()).unwrap();
        ws.get_ref()
            .get_ref()
            .1
            .export_keying_material([0; 32], pairing::EXPORTER_LABEL, Some(&issuer))
            .unwrap()
    }

    #[tokio::test]
    async fn issuing_socket_answers_heartbeats_until_the_admission_owner_drops() {
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("https://localhost:{}/", addr.port());
        let (heartbeat, alive) = oneshot::channel();
        let (close, closed) = oneshot::channel();
        let receiver = async {
            use tokio_tungstenite::tungstenite::handshake::server::Request;

            #[allow(clippy::result_large_err)]
            let check_request = |request: &Request, response| {
                assert_eq!(
                    request.uri().path_and_query().unwrap().as_str(),
                    "/native-session"
                );
                assert_eq!(request.headers()["host"], addr.to_string());
                assert!(!request.headers().contains_key("origin"));
                pairing::select_test_protocol(request, response)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(
                accept_tls(&listener, &id).await,
                check_request,
            )
            .await
            .unwrap();
            announce_policy(&mut ws, false).await;
            assert!(matches!(request(&mut ws).await, ClientMessage::Open {}));
            reply(
                &mut ws,
                Reply::Admitted {
                    admission: "00".repeat(32),
                },
            )
            .await;
            ws.send(Message::Ping(b"admission".as_slice().into()))
                .await
                .unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                Message::Pong(b"admission".as_slice().into())
            );
            heartbeat.send(()).unwrap();
            assert!(matches!(
                ws.next().await.unwrap().unwrap(),
                Message::Close(_)
            ));
            close.send(()).unwrap();
        };
        let sender = async {
            let Pairing::Open(issuing) = pair(&url).await.unwrap() else {
                panic!("Expected an open admission");
            };
            let transfer = Zeroizing::new(issuing.encode_transfer());
            let handoff = Admission::from_transfer(&transfer).unwrap();
            alive.await.unwrap();
            drop(issuing);
            closed.await.unwrap();
            assert_eq!(handoff.endpoint, url);
            assert_eq!(handoff.version, 1);
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(receiver, sender);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn probe_checks_the_policy_and_closes_without_authentication() {
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        for pin in [true, false] {
            let receiver = async {
                let mut ws = accept_native(&listener, &id).await;
                announce_policy(&mut ws, pin).await;
                expect_closed_without_request(&mut ws).await;
            };
            let (_, result) = tokio::join!(receiver, probe(&endpoint));
            result.unwrap();
        }
        let incompatible = async {
            let tls = accept_tls(&listener, &id).await;
            let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
            expect_closed_without_request(&mut ws).await;
        };
        let (_, result) = tokio::join!(incompatible, pair(&endpoint));
        assert!(
            matches!(result,Err(PairError::Failed(reason)) if reason == pairing::UPDATE_GUIDANCE)
        );
    }

    #[tokio::test]
    async fn bootstrap_errors_close_native_pairing_before_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        for frame in [
            r#"{"type":"policy","version":2,"future":true}"#,
            r#"{"type":"error","code":"unsupported_version","message":"Use v2."}"#,
        ] {
            let receiver = async {
                let mut ws = accept_native(&listener, &id).await;
                ws.send(Message::text(frame)).await.unwrap();
                expect_closed_without_request(&mut ws).await;
            };
            let (_, result) = tokio::join!(receiver, pair(&url));
            assert!(
                matches!(result, Err(PairError::Failed(message)) if message == pairing::UPDATE_GUIDANCE)
            );
        }
    }

    #[tokio::test]
    async fn native_signaling_enforces_the_utf8_message_limit_and_text_framing() {
        use tokio_tungstenite::tungstenite::protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        };

        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let limit = 128 * 1024;
        let padding = limit - serde_json::to_string(&Reply::error("")).unwrap().len();
        let message = "\u{e9}".repeat(padding / 2) + &"x".repeat(padding % 2);
        let terminal = serde_json::to_string(&Reply::error(&message)).unwrap();
        assert_eq!(terminal.len(), limit);

        for (frame, expected) in [
            (Message::text(terminal.clone()), message.as_str()),
            (
                Message::text(format!("{terminal} ")),
                pairing::INVALID_REPLY,
            ),
            (
                Message::Frame(Frame::message(vec![0xff], OpCode::Data(Data::Text), true)),
                pairing::INVALID_REPLY,
            ),
            (
                Message::Binary(b"{}".to_vec().into()),
                pairing::INVALID_REPLY,
            ),
        ] {
            let receiver = async {
                let mut ws = accept_native(&listener, &id).await;
                announce_policy(&mut ws, false).await;
                assert!(matches!(request(&mut ws).await, ClientMessage::Open {}));
                let oversized = matches!(&frame, Message::Text(text) if text.len() > limit);
                let sent = ws.send(frame).await;
                // The sender can reject the oversized frame from its header alone.
                if !oversized {
                    sent.unwrap();
                }
                expect_closed_without_request(&mut ws).await;
            };
            let (_, result) = timeout(Duration::from_secs(5), async {
                tokio::join!(receiver, pair(&url))
            })
            .await
            .unwrap();
            assert!(matches!(result, Err(PairError::Failed(message)) if message == expected));
        }
    }

    #[tokio::test]
    async fn verify_rejects_a_changed_issuer_or_open_policy() {
        let original = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST.into();
        let original = identity::load(original.path(), ip).unwrap();
        let replacement = identity::load(replacement.path(), ip).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("localhost:{}", listener.local_addr().unwrap().port());

        for (replace_issuer, require_pin_at_verify) in [(false, false), (false, true), (true, true)]
        {
            let receiver = async {
                let mut ws = accept_native(&listener, &original).await;
                announce_policy(&mut ws, true).await;
                drop(ws);
                if replace_issuer {
                    let tls = accept_tls(&listener, &replacement).await;
                    assert!(tokio_tungstenite::accept_async(tls).await.is_err());
                } else {
                    let mut ws = accept_native(&listener, &original).await;
                    announce_policy(&mut ws, require_pin_at_verify).await;
                    if require_pin_at_verify {
                        assert!(matches!(
                            request(&mut ws).await,
                            ClientMessage::PakeStart { .. }
                        ));
                        reply(&mut ws, Reply::AccessChanged {}).await;
                    } else {
                        assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))));
                    }
                }
            };
            let sender = async {
                let Pairing::PinRequired(challenge) = pair(&url).await.unwrap() else {
                    panic!("Expected a PIN challenge");
                };
                assert_eq!(
                    challenge.verify("012345").await.unwrap_err(),
                    PairError::ReceiverChanged
                );
            };
            timeout(Duration::from_secs(5), async {
                tokio::join!(receiver, sender);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn malformed_pake_response_reports_an_invalid_reply() {
        use opaque_ke::generic_array::typenum::Unsigned;

        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let receiver = async {
            let mut ws = accept_native(&listener, &id).await;
            announce_policy(&mut ws, true).await;
            drop(ws);
            let mut ws = accept_native(&listener, &id).await;
            announce_policy(&mut ws, true).await;
            assert!(matches!(
                request(&mut ws).await,
                ClientMessage::PakeStart { .. }
            ));
            let bytes = [0xff; opaque_ke::CredentialResponseLen::<pairing::Suite>::USIZE];
            reply(
                &mut ws,
                Reply::PakeResponse {
                    message: data_encoding::BASE64URL_NOPAD.encode(&bytes),
                },
            )
            .await;
            expect_closed_without_request(&mut ws).await;
        };
        let sender = async {
            let Pairing::PinRequired(challenge) = pair(&url).await.unwrap() else {
                panic!("Expected a PIN challenge");
            };
            assert_eq!(
                challenge.verify("012345").await.unwrap_err(),
                PairError::Failed(pairing::INVALID_REPLY.into())
            );
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(receiver, sender)
        })
        .await
        .unwrap();
    }

    #[test]
    fn validates_ip_addresses_and_https_root_urls() {
        for (input, ip) in [
            (" 127.0.0.1 ", "127.0.0.1"),
            ("::1", "::1"),
            ("[::1]", "::1"),
            ("::1:8443", "::1:8443"),
        ] {
            let expected = std::net::SocketAddr::new(ip.parse().unwrap(), crate::DEFAULT_PORT);
            assert_eq!(address(input).unwrap(), expected);
        }
        for (input, numeric) in [
            ("[::1]:8443", "[::1]:8443"),
            ("[::ffff:127.0.0.1]:8443", "[::ffff:127.0.0.1]:8443"),
            ("https://[::1]:8443/", "[::1]:8443"),
            ("127.0.0.1:8443", "127.0.0.1:8443"),
            ("fe80::1%3", "[fe80::1%3]:62374"),
            ("[fe80::1%3]", "[fe80::1%3]:62374"),
            (" [fe80::1%3]:8443 ", "[fe80::1%3]:8443"),
            ("https://[fe80::1%3]:8443/", "[fe80::1%3]:8443"),
        ] {
            assert_eq!(
                validate_endpoint(input).unwrap(),
                Some(numeric.parse().unwrap())
            );
        }
        for input in [
            "localhost:8443",
            "3-living-room.local:8443",
            "HTTPS://3-Living-Room.local.:443/",
        ] {
            assert_eq!(validate_endpoint(input).unwrap(), None);
            assert!(address(input).is_err());
        }
        for invalid in [
            "http://127.0.0.1:8443",
            "localhost",
            "https://localhost",
            "https://127.0.0.1:8443/session",
            "https://127.0.0.1:8443?q=1",
            "https://::1:8443",
            "https://localhost:8443/#room",
            "https://user:pass@localhost:8443",
            "https://localhost:8443//",
            "https://local%68ost:8443",
            "https://local\nhost:8443",
            "localhost:8443/",
            "localhost:+443",
            "localhost:65536",
            "localhost:0",
            "127.0.0.1:0",
            "127.1:8443",
            "::ffff:127.0.0.1:8443",
            "[::1]:",
            ":8443",
            "one..local:8443",
            "-one.local:8443",
            "one-.local:8443",
            "one_local:8443",
        ] {
            assert!(validate_endpoint(invalid).is_err(), "{invalid:?}");
        }
        assert!(validate_endpoint(&format!("{}.local:8443", "a".repeat(64))).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_peer_can_recover_before_its_deadline() {
        use gstreamer_webrtc::WebRTCPeerConnectionState as State;
        use std::cell::RefCell;
        let (tx, rx) = mpsc::unbounded_channel();
        let messages = RefCell::new(Vec::new());
        let status = |event| {
            if let Status::Message(text) = event {
                messages.borrow_mut().push(text)
            }
        };
        let deadline = Cell::new(None);
        let monitor = monitor(rx, false, &deadline, &status);
        tokio::pin!(monitor);
        tx.send(Signal::State(State::Disconnected)).unwrap();
        assert!(futures_util::poll!(&mut monitor).is_pending());
        tokio::time::advance(Duration::from_secs(29)).await;
        tx.send(Signal::State(State::Connected)).unwrap();
        assert!(futures_util::poll!(&mut monitor).is_pending());
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(futures_util::poll!(&mut monitor).is_pending());
        assert_eq!(
            *messages.borrow(),
            ["Reconnecting to the receiver.", "Sharing without audio."]
        );
        tx.send(Signal::State(State::Disconnected)).unwrap();
        let start = Instant::now();
        assert!(futures_util::poll!(&mut monitor).is_pending());
        tokio::time::advance(Duration::from_secs(20)).await;
        tx.send(Signal::State(State::Connecting)).unwrap();
        tx.send(Signal::State(State::Disconnected)).unwrap();
        assert!(futures_util::poll!(&mut monitor).is_pending());
        assert_eq!(
            monitor.await.unwrap_err().to_string(),
            "Lost the media connection."
        );
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn ice_failure_can_reconnect_but_a_capture_error_ends_the_cast() {
        use gstreamer_webrtc::WebRTCPeerConnectionState as State;

        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Signal::State(State::Failed)).unwrap();
        drop(tx);
        assert!(matches!(
            monitor(rx, false, &Cell::new(None), &|_| {}).await,
            Ok(SessionEnd::MediaLost)
        ));

        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Signal::Error("Capture failed".into())).unwrap();
        drop(tx);
        assert!(matches!(
            monitor(rx, false, &Cell::new(None), &|_| {}).await,
            Err(error) if error.to_string() == "Capture failed"
        ));
    }

    #[tokio::test]
    async fn stop_uses_available_sockets_during_recovery() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());

        for (factory, resume_sent) in [
            (Some("nicesrc"), false),
            (Some("dtlsdec"), true),
            (None, false),
        ] {
            let video = gst::ElementFactory::make("appsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            let (cancel, stop) = oneshot::channel();
            let (end, ended) = oneshot::channel();
            let guard = std::rc::Rc::new(end);
            let owner = std::rc::Rc::downgrade(&guard);
            let capture = Capture {
                video: video.clone(),
                audio: None,
                ended,
                guard: Box::new(guard),
            };
            let receiver = async {
                let mut original = accept_native(&listener, &id).await;
                expect_native_request(&mut original).await;
                let resume = Secret::default();
                reply(
                    &mut original,
                    Reply::Granted {
                        resume_key: HEXLOWER.encode(resume.as_ref()),
                    },
                )
                .await;
                assert!(matches!(
                    request(&mut original).await,
                    ClientMessage::Offer { .. }
                ));
                let original = if let Some(factory) = factory {
                    fail_transport(&video, factory);
                    Some(original)
                } else {
                    drop(original);
                    None
                };

                let mut replacement = accept_native(&listener, &id).await;
                if resume_sent {
                    announce_policy(&mut replacement, true).await;
                    let ClientMessage::Resume { proof } = request(&mut replacement).await else {
                        panic!("expected a Resume request");
                    };
                    assert!(pairing::verify_mac(
                        &resume,
                        &pairing::proof_context(
                            1,
                            &Secret::new(native_binding(&replacement, &id)),
                            0,
                            None
                        ),
                        &pairing::parse_secret(&proof).unwrap(),
                    ));
                }
                cancel.send(()).unwrap();
                if resume_sent {
                    assert!(matches!(
                        request(&mut replacement).await,
                        ClientMessage::Stop {}
                    ));
                }
                if let Some(mut original) = original {
                    loop {
                        match request(&mut original).await {
                            ClientMessage::Stop {} => break,
                            ClientMessage::Ice { .. } => (),
                            _ => panic!("unexpected signaling during recovery"),
                        }
                    }
                    assert!(owner.upgrade().is_none());
                }
            };
            let (_, result) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    receiver,
                    cast(
                        test_admission(&url, &id),
                        capture,
                        stop,
                        mpsc::unbounded_channel().1,
                        |_| {}
                    )
                )
            })
            .await
            .unwrap();
            result.unwrap();
            assert!(owner.upgrade().is_none());
        }
    }

    async fn encoded_test_frame(video: &gst::Element) -> (i32, i32) {
        use gst::prelude::*;
        let pipeline = video.parent().unwrap().downcast::<gst::Bin>().unwrap();
        let encoder = pipeline
            .children()
            .into_iter()
            .find(|e| e.factory().is_some_and(|f| f.name() == "vp8enc"))
            .unwrap();
        let pad = encoder.static_pad("src").unwrap();
        let (sent, mut received) = mpsc::unbounded_channel();
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
            let caps = pad.current_caps().unwrap();
            let frame = caps.structure(0).unwrap();
            sent.send((frame.get("width").unwrap(), frame.get("height").unwrap()))
                .unwrap();
            gst::PadProbeReturn::Remove
        });
        let src = video.downcast_ref::<gstreamer_app::AppSrc>().unwrap();
        src.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .field("width", 640)
                .field("height", 360)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        ));
        let mut buffer = gst::Buffer::from_mut_slice(vec![0u8; 640 * 360 * 4]);
        buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        src.push_buffer(buffer).unwrap();
        received.recv().await.unwrap()
    }

    enum ReceiverRecovery {
        Pending,
        Rejected,
        ReceiverError,
        AccessChanged,
        InvalidBootstrap(&'static str),
        Expired,
        Resumed(Option<std::num::NonZeroU32>),
    }

    async fn receiver_ends_during_recovery(recovery: ReceiverRecovery) {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let video = gst::ElementFactory::make("appsrc")
            .property("format", gst::Format::Time)
            .property("is-live", true)
            .build()
            .unwrap();
        let (_stop, stopped) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        let guard = std::rc::Rc::new(end);
        let owner = std::rc::Rc::downgrade(&guard);
        let capture = Capture {
            video: video.clone(),
            audio: None,
            ended,
            guard: Box::new(guard),
        };
        let (decide, decisions) = mpsc::unbounded_channel();
        let (update, mut updates) = mpsc::unbounded_channel();
        let receiver = async {
            let mut original = accept_native(&listener, &id).await;
            announce_video_policy(&mut original, true, std::num::NonZeroU32::new(160)).await;
            assert!(matches!(
                request(&mut original).await,
                ClientMessage::Begin { .. }
            ));
            let resume = Secret::default();
            reply(
                &mut original,
                Reply::Granted {
                    resume_key: HEXLOWER.encode(resume.as_ref()),
                },
            )
            .await;
            assert!(matches!(
                request(&mut original).await,
                ClientMessage::Offer { .. }
            ));
            if let ReceiverRecovery::Resumed(_) = recovery {
                assert_eq!(encoded_test_frame(&video).await, (160, 90));
            }
            fail_transport(&video, "nicesrc");

            let mut candidate = accept_native(&listener, &id).await;
            if let ReceiverRecovery::InvalidBootstrap(frame) = recovery {
                candidate.send(Message::text(frame)).await.unwrap();
                expect_closed_without_request(&mut candidate).await;
            } else {
                let limit = if let ReceiverRecovery::Resumed(limit) = recovery {
                    limit
                } else {
                    None
                };
                announce_video_policy(&mut candidate, false, limit).await;
                assert!(matches!(
                    request(&mut candidate).await,
                    ClientMessage::Resume { .. }
                ));
                if matches!(
                    recovery,
                    ReceiverRecovery::Rejected
                        | ReceiverRecovery::Expired
                        | ReceiverRecovery::ReceiverError
                        | ReceiverRecovery::AccessChanged
                ) {
                    reply(&mut candidate, Reply::Stopped {}).await;
                }
            }
            let active = match recovery {
                ReceiverRecovery::Pending => &mut original,
                ReceiverRecovery::Rejected
                | ReceiverRecovery::ReceiverError
                | ReceiverRecovery::AccessChanged
                | ReceiverRecovery::Expired
                | ReceiverRecovery::InvalidBootstrap(_) => {
                    loop {
                        match updates.recv().await.unwrap() {
                            Status::SessionLost => break,
                            Status::Message(text) if text == "The receiver stopped sharing." => {
                                panic!("The candidate has not proved it owns the cast");
                            }
                            _ => (),
                        }
                    }
                    assert!(owner.upgrade().is_some());
                    if matches!(recovery, ReceiverRecovery::InvalidBootstrap(_)) {
                        original
                            .send(Message::Ping(Default::default()))
                            .await
                            .unwrap();
                        loop {
                            match original.next().await.unwrap().unwrap() {
                                Message::Pong(_) => break,
                                Message::Text(text) => assert!(matches!(
                                    ClientMessage::parse(&text),
                                    Ok(ClientMessage::Ice { .. })
                                )),
                                _ => panic!("Unexpected frame from the original sender"),
                            }
                        }
                    }
                    &mut original
                }
                ReceiverRecovery::Resumed(limit) => {
                    drop(original);
                    let binding = Secret::new(native_binding(&candidate, &id));
                    reply(
                        &mut candidate,
                        Reply::Resumed {
                            proof: pairing::mac(
                                &resume,
                                &pairing::proof_context(1, &binding, 1, None),
                            ),
                        },
                    )
                    .await;
                    assert!(matches!(
                        request(&mut candidate).await,
                        ClientMessage::Offer { .. }
                    ));
                    let width = limit.map_or(640, |side| side.get() as i32);
                    assert_eq!(encoded_test_frame(&video).await, (width, width * 9 / 16));
                    &mut candidate
                }
            };
            if matches!(
                recovery,
                ReceiverRecovery::ReceiverError | ReceiverRecovery::AccessChanged
            ) {
                let terminal = if matches!(recovery, ReceiverRecovery::AccessChanged) {
                    Reply::AccessChanged {}
                } else {
                    Reply::error("The receiver could not start playback.")
                };
                reply(active, terminal).await;
                active.send(Message::Close(None)).await.unwrap();
                if matches!(recovery, ReceiverRecovery::AccessChanged) {
                    while updates.recv().await.unwrap() != Status::PairingChanged {}
                    assert!(owner.upgrade().is_some());
                    decide.send(Decision::EndCast).unwrap();
                }
                return;
            }
            if matches!(recovery, ReceiverRecovery::Expired) {
                active
                    .send(Message::text(
                        r#"{"message":"Lost the connection to the \u0073ender.","code":"generic","type":"error"}"#,
                    ))
                    .await
                    .unwrap();
                active.send(Message::Close(None)).await.unwrap();
                while let Some(Ok(message)) = active.next().await {
                    if message.is_close() {
                        break;
                    }
                }
                assert!(owner.upgrade().is_some());
                decide.send(Decision::EndCast).unwrap();
                return;
            }
            reply(active, Reply::Stopped {}).await;
            loop {
                match request(active).await {
                    ClientMessage::Stop {} => break,
                    ClientMessage::Ice { .. } => (),
                    _ => panic!("Unexpected signaling after the receiver stopped sharing"),
                }
            }
            if matches!(recovery, ReceiverRecovery::Pending) {
                assert!(matches!(
                    request(&mut candidate).await,
                    ClientMessage::Stop {}
                ));
            }
            assert!(owner.upgrade().is_none());
            while updates.recv().await.unwrap()
                != Status::Message("The receiver stopped sharing.".into())
            {}
        };
        let (_, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                receiver,
                cast(
                    test_admission(&url, &id),
                    capture,
                    stopped,
                    decisions,
                    |status| {
                        let _ = update.send(status);
                    }
                )
            )
        })
        .await
        .unwrap();
        if matches!(recovery, ReceiverRecovery::ReceiverError) {
            assert_eq!(
                result.unwrap_err().to_string(),
                "The receiver could not start playback."
            );
        } else {
            result.unwrap();
        }
        assert!(owner.upgrade().is_none());
    }

    #[tokio::test]
    async fn original_receiver_can_stop_while_resume_is_pending() {
        receiver_ends_during_recovery(ReceiverRecovery::Pending).await;
    }

    #[tokio::test]
    async fn original_receiver_can_stop_after_resume_is_rejected() {
        receiver_ends_during_recovery(ReceiverRecovery::Rejected).await;
    }

    #[tokio::test]
    async fn original_terminal_reply_precedes_close_after_resume_is_rejected() {
        receiver_ends_during_recovery(ReceiverRecovery::ReceiverError).await;
        receiver_ends_during_recovery(ReceiverRecovery::AccessChanged).await;
    }

    #[tokio::test]
    async fn original_receiver_can_stop_after_invalid_resume_bootstrap() {
        for frame in [
            r#"{"type":"policy","version":1}"#,
            r#"{"type":"policy","version":2}"#,
        ] {
            receiver_ends_during_recovery(ReceiverRecovery::InvalidBootstrap(frame)).await;
        }
    }

    #[tokio::test]
    async fn original_socket_closure_allows_verified_resume() {
        for limit in [std::num::NonZeroU32::new(320), None] {
            receiver_ends_during_recovery(ReceiverRecovery::Resumed(limit)).await;
        }
    }

    #[tokio::test]
    async fn original_receiver_timeout_preserves_capture_after_resume_is_rejected() {
        receiver_ends_during_recovery(ReceiverRecovery::Expired).await;
    }

    #[tokio::test]
    async fn access_changes_before_media_keep_the_selected_capture() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());

        for (phase, response, failure) in [
            (
                "bootstrap",
                Reply::Policy {
                    version: 2,
                    app_version: pairing::app_version(),
                    display_resolution: None,
                    require_pin: true,
                    media: crate::media::capabilities(None),
                    challenge: None,
                },
                Some(pairing::UPDATE_GUIDANCE),
            ),
            ("begin", Reply::AccessChanged {}, None),
            ("granted", Reply::AccessChanged {}, None),
            ("begin", Reply::invalid_admission(), None),
            (
                "begin",
                Reply::busy("active_session"),
                Some("The receiver is busy."),
            ),
        ] {
            let (_stop, stopped) = oneshot::channel();
            let (end, ended) = oneshot::channel();
            let guard = std::rc::Rc::new(end);
            let owner = std::rc::Rc::downgrade(&guard);
            let capture = Capture {
                video: gst::ElementFactory::make("appsrc")
                    .property("is-live", true)
                    .build()
                    .unwrap(),
                audio: None,
                ended,
                guard: Box::new(guard),
            };
            let (decide, decisions) = mpsc::unbounded_channel();
            let (update, mut updates) = mpsc::unbounded_channel();
            let receiver = async {
                let mut ws = accept_native(&listener, &id).await;
                if phase == "bootstrap" {
                    reply(&mut ws, response).await;
                    expect_closed_without_request(&mut ws).await;
                    return;
                }
                expect_native_request(&mut ws).await;
                if phase == "granted" {
                    reply(
                        &mut ws,
                        Reply::Granted {
                            resume_key: "00".repeat(32),
                        },
                    )
                    .await;
                    assert!(matches!(
                        request(&mut ws).await,
                        ClientMessage::Offer { .. }
                    ));
                }
                reply(&mut ws, response).await;
                if failure.is_some() {
                    return;
                }
                while updates.recv().await.unwrap() != Status::PairingChanged {}
                assert!(owner.upgrade().is_some());
                assert!(
                    timeout(Duration::from_millis(30), listener.accept())
                        .await
                        .is_err()
                );
                decide.send(Decision::EndCast).unwrap();
            };
            let (_, result) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    receiver,
                    cast(
                        test_admission(&url, &id),
                        capture,
                        stopped,
                        decisions,
                        |status| {
                            let _ = update.send(status);
                        }
                    )
                )
            })
            .await
            .unwrap();
            if let Some(failure) = failure {
                assert_eq!(result.unwrap_err().to_string(), failure);
            } else {
                result.unwrap();
            }
            assert!(owner.upgrade().is_none());
        }
    }

    #[tokio::test]
    async fn resume_retries_busy_and_keeps_capture_for_fresh_pairing_after_session_loss() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let (_stop, stopped) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        let guard = std::rc::Rc::new(end);
        let owner = std::rc::Rc::downgrade(&guard);
        let capture = Capture {
            video: gst::ElementFactory::make("appsrc")
                .property("is-live", true)
                .build()
                .unwrap(),
            audio: None,
            ended,
            guard: Box::new(guard),
        };
        let (decide, decisions) = mpsc::unbounded_channel();
        let (update, mut updates) = mpsc::unbounded_channel();
        let receiver = async {
            let mut ws = accept_native(&listener, &id).await;
            expect_native_request(&mut ws).await;
            reply(
                &mut ws,
                Reply::Granted {
                    resume_key: "00".repeat(32),
                },
            )
            .await;
            drop(ws);

            for result in [
                Reply::busy("request_queue_full"),
                Reply::error("The previous cast cannot be resumed."),
            ] {
                let mut ws = accept_native(&listener, &id).await;
                announce_policy(&mut ws, false).await;
                assert!(matches!(
                    request(&mut ws).await,
                    ClientMessage::Resume { .. }
                ));
                reply(&mut ws, result).await;
            }
            loop {
                match updates.recv().await.unwrap() {
                    Status::SessionLost => break,
                    Status::IdentityChanged => panic!("The issuer stayed the same"),
                    _ => (),
                }
            }
            assert!(owner.upgrade().is_some());

            // Losing the pairing socket or finding the receiver busy returns to the prompt
            // while the system picker and its capture stay alive.
            for busy in [false, true] {
                decide.send(Decision::PairAgain).unwrap();
                assert!(matches!(updates.recv().await, Some(Status::Message(_))));
                let mut ws = accept_native(&listener, &id).await;
                announce_policy(&mut ws, false).await;
                assert!(matches!(request(&mut ws).await, ClientMessage::Open {}));
                if busy {
                    reply(&mut ws, Reply::busy("admission_table_full")).await;
                }
                drop(ws);
                assert!(matches!(updates.recv().await, Some(Status::PairRetry(_))));
                assert!(owner.upgrade().is_some());
            }

            decide.send(Decision::PairAgain).unwrap();
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("Contacting the receiver.".into()))
            );
            let mut ws = accept_native(&listener, &id).await;
            announce_policy(&mut ws, true).await;
            assert_eq!(updates.recv().await, Some(Status::PinRequired));

            decide.send(Decision::Pin("012345".into())).unwrap();
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("Checking the PIN.".into()))
            );
            let mut ws = accept_native(&listener, &id).await;
            announce_policy(&mut ws, false).await;
            assert_eq!(updates.recv().await, Some(Status::PairingChanged));
            assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))));
            assert!(owner.upgrade().is_some());

            decide.send(Decision::PairAgain).unwrap();
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("Contacting the receiver.".into()))
            );
            let mut issuing = accept_native(&listener, &id).await;
            announce_policy(&mut issuing, false).await;
            assert!(matches!(
                request(&mut issuing).await,
                ClientMessage::Open {}
            ));
            reply(
                &mut issuing,
                Reply::Admitted {
                    admission: "00".repeat(32),
                },
            )
            .await;
            let mut ws = accept_native(&listener, &id).await;
            announce_policy(&mut ws, false).await;
            assert!(matches!(
                request(&mut ws).await,
                ClientMessage::Begin { .. }
            ));
            drop(issuing);
            reply(
                &mut ws,
                Reply::Granted {
                    resume_key: "01".repeat(32),
                },
            )
            .await;
            assert!(matches!(
                request(&mut ws).await,
                ClientMessage::Offer { .. }
            ));
            reply(&mut ws, Reply::Stopped {}).await;
            loop {
                match request(&mut ws).await {
                    ClientMessage::Stop {} => break,
                    ClientMessage::Ice { .. } => (),
                    _ => panic!("Unexpected signaling message after an open cast started"),
                }
            }
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("Contacting the receiver.".into()))
            );
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("Connecting to the receiver.".into()))
            );
            assert_eq!(
                updates.recv().await,
                Some(Status::Message("The receiver stopped sharing.".into()))
            );
        };
        let (_, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                receiver,
                cast(
                    test_admission(&url, &id),
                    capture,
                    stopped,
                    decisions,
                    |status| {
                        let _ = update.send(status);
                    }
                )
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(owner.upgrade().is_none());
    }

    #[tokio::test]
    async fn handles_ping_stop_and_capture_failures_during_sdp_operations() {
        use gstreamer::{self as gst, prelude::*};

        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());

        for operation in ["create-offer", "set-remote-description"] {
            for cause in [
                "remote", "local", "capture", "device", "pipeline", "encoder",
            ] {
                let video = gst::ElementFactory::make("appsrc")
                    .property("is-live", true)
                    .build()
                    .unwrap();
                let (held, mut promises) = mpsc::unbounded_channel();
                video
                    .static_pad("src")
                    .unwrap()
                    .connect_linked(move |pad, _| {
                        let pipeline = pad
                            .parent_element()
                            .unwrap()
                            .parent()
                            .unwrap()
                            .downcast::<gst::Pipeline>()
                            .unwrap();
                        let peer = pipeline
                            .children()
                            .into_iter()
                            .find(|e| e.factory().is_some_and(|f| f.name() == "webrtcbin"))
                            .unwrap();
                        let held = held.clone();
                        peer.connect(operation, false, move |args| {
                            let peer = args[0].get::<gst::Element>().unwrap();
                            peer.stop_signal_emission_by_name(operation);
                            held.send(args[2].get::<gst::Promise>().unwrap()).unwrap();
                            None
                        });
                    });
                let (cancel, stop) = oneshot::channel();
                let (end, ended) = oneshot::channel();
                let guard = std::rc::Rc::new(());
                let owner = std::rc::Rc::downgrade(&guard);
                let capture = Capture {
                    video: video.clone(),
                    audio: None,
                    ended,
                    guard: Box::new(guard),
                };

                let receiver = async {
                    let mut ws = accept_native(&listener, &id).await;
                    expect_native_request(&mut ws).await;
                    ws.send(Message::text(
                        json!({"type":"granted","resume_key":"00".repeat(32)}).to_string(),
                    ))
                    .await
                    .unwrap();
                    if operation == "set-remote-description" {
                        let offer = ws.next().await.unwrap().unwrap();
                        let offer: Value = serde_json::from_str(offer.to_text().unwrap()).unwrap();
                        assert_eq!(offer["type"], "offer");
                        ws.send(Message::text(
                            json!({"type":"answer", "media_version":1, "sdp":offer["sdp"].as_str().unwrap().replace("a=sendonly", "a=recvonly")}).to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                    let promise = promises.recv().await.unwrap();
                    ws.send(Message::Ping(b"sdp".as_slice().into()))
                        .await
                        .unwrap();
                    loop {
                        match ws.next().await.unwrap().unwrap() {
                            Message::Pong(data) => {
                                assert_eq!(&data[..], b"sdp");
                                break;
                            }
                            Message::Text(_) => (),
                            other => panic!("unexpected frame {other:?}"),
                        }
                    }
                    match cause {
                        "remote" => ws
                            .send(Message::text(r#"{"type":"stopped"}"#))
                            .await
                            .unwrap(),
                        "local" => cancel.send(()).unwrap(),
                        "capture" => end.send(Ok(())).unwrap(),
                        "device" => end.send(Err("Capture device failed".into())).unwrap(),
                        "encoder" => {
                            let pipeline = video.parent().unwrap().downcast::<gst::Bin>().unwrap();
                            let encoder = pipeline
                                .children()
                                .into_iter()
                                .find(|element| {
                                    element.factory().is_some_and(|f| f.name() == "vp8enc")
                                })
                                .unwrap();
                            gst::element_error!(
                                encoder,
                                gst::StreamError::Encode,
                                ("Encoder failed")
                            );
                        }
                        _ => {
                            gst::element_error!(video, gst::ResourceError::Read, ("Capture failed"))
                        }
                    }
                    loop {
                        match ws.next().await.unwrap().unwrap() {
                            Message::Text(text) if text == r#"{"type":"stop"}"# => break,
                            Message::Text(_) => (),
                            other => panic!("unexpected frame {other:?}"),
                        }
                    }
                    assert!(owner.upgrade().is_none());
                    assert!(matches!(
                        ws.next().await.unwrap().unwrap(),
                        Message::Close(_)
                    ));
                    promise.interrupt();
                };
                let (_, result) = timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        receiver,
                        cast(
                            test_admission(&url, &id),
                            capture,
                            stop,
                            mpsc::unbounded_channel().1,
                            |_| {}
                        )
                    )
                })
                .await
                .unwrap();
                match cause {
                    "capture" => assert_eq!(
                        result.unwrap_err().to_string(),
                        "The capture source closed."
                    ),
                    "device" => {
                        assert_eq!(result.unwrap_err().to_string(), "Capture device failed")
                    }
                    "pipeline" => assert_eq!(result.unwrap_err().to_string(), "Capture failed"),
                    "encoder" => assert_eq!(result.unwrap_err().to_string(), "Encoder failed"),
                    _ => result.unwrap(),
                }
            }
        }
    }

    #[tokio::test]
    async fn answers_ping_and_sends_stop_before_the_grant() {
        gstreamer::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let (cancel, stop) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        let guard = std::rc::Rc::new(end);
        let capture_owner = std::rc::Rc::downgrade(&guard);
        let capture = Capture {
            video: gstreamer::Bin::new().into(),
            audio: None,
            ended,
            guard: Box::new(guard),
        };
        let receiver = async {
            let mut ws = accept_native(&listener, &id).await;
            expect_native_request(&mut ws).await;
            ws.send(Message::Ping(b"cast".as_slice().into()))
                .await
                .unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                Message::Pong(b"cast".as_slice().into())
            );
            cancel.send(()).unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap().to_text().unwrap(),
                r#"{"type":"stop"}"#
            );
        };
        let (_, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                receiver,
                cast(
                    test_admission(&url, &id),
                    capture,
                    stop,
                    mpsc::unbounded_channel().1,
                    |_| {}
                )
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(capture_owner.upgrade().is_none());
    }
}
