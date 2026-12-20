use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use data_encoding::HEXLOWER;
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};
use zeroize::Zeroizing;

use super::protocol::{Socket, read, send, terminal};
use crate::capture::AccessPolicy;
use crate::pairing::{self, ClientMessage, Error, PinVerifier, Reply, Secret};

const PIN_INTERVAL: Duration = Duration::from_secs(2);
const ADMISSION_CAPACITY: usize = 256;

pub(super) type Access = watch::Receiver<AccessPolicy>;

pub(super) async fn access_changed(access: &mut Access, revision: u64) {
    if access
        .wait_for(|policy| policy.revision() != revision)
        .await
        .is_err()
    {
        std::future::pending().await
    }
}

#[derive(Clone)]
pub(super) struct Transport {
    pub ip: IpAddr,
    pub issuer: Arc<[u8]>,
    pub binding: Arc<Secret>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Peer {
    pub issuer: Arc<[u8]>,
    pub native: bool,
    pub version: u16,
}

pub(super) struct CastRequest {
    pub socket: Socket,
    pub peer: Peer,
    pub revision: u64,
    pub sdp: Option<(u16, String)>,
}

pub(super) enum Incoming {
    Request(CastRequest),
    Resume {
        socket: Socket,
        peer: Peer,
        context: Arc<Secret>,
        proof: Secret,
    },
}

type Schedule = Arc<AsyncMutex<Instant>>;

#[derive(Default)]
struct Pacing(Mutex<HashMap<IpAddr, Schedule>>);

impl Pacing {
    async fn wait(&self, ip: IpAddr) {
        let schedule = {
            let mut sources = self.0.lock().unwrap();
            let now = Instant::now();
            sources.retain(|_, schedule| {
                Arc::strong_count(schedule) > 1 || schedule.try_lock().is_ok_and(|next| *next > now)
            });
            sources
                .entry(ip)
                .or_insert_with(|| Arc::new(AsyncMutex::new(now)))
                .clone()
        };
        let mut next = schedule.lock().await;
        sleep_until(*next).await;
        *next = Instant::now() + PIN_INTERVAL;
    }
}

struct Admission {
    peer: Peer,
    revision: u64,
    released: oneshot::Sender<()>,
}

type Admissions = Mutex<HashMap<[u8; 32], Admission>>;

struct Lease<'a> {
    admissions: &'a Admissions,
    fingerprint: [u8; 32],
    released: oneshot::Receiver<()>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.admissions.lock().unwrap().remove(&self.fingerprint);
    }
}

pub(super) struct Pairing {
    access: Access,
    verifier: Mutex<Option<(u64, PinVerifier)>>,
    pacing: Pacing,
    admissions: Admissions,
}

impl Pairing {
    pub fn new(access: Access) -> Self {
        Self {
            access,
            verifier: Mutex::new(None),
            pacing: Pacing::default(),
            admissions: Mutex::default(),
        }
    }

    fn issue(&self, peer: Peer, revision: u64) -> Result<(Secret, Lease<'_>), Reply> {
        let access = self.access.borrow();
        if access.revision() != revision {
            return Err(Reply::AccessChanged {});
        }
        let mut admissions = self.admissions.lock().unwrap();
        admissions.retain(|_, admission| admission.revision == revision);
        if admissions.len() == ADMISSION_CAPACITY {
            return Err(Reply::busy("admission_table_full"));
        }
        let token = pairing::random().map_err(Reply::error)?;
        let fingerprint = pairing::fingerprint(&token);
        let (released, done) = oneshot::channel();
        admissions.insert(
            fingerprint,
            Admission {
                peer,
                revision,
                released,
            },
        );
        Ok((
            token,
            Lease {
                admissions: &self.admissions,
                fingerprint,
                released: done,
            },
        ))
    }

    fn redeem(&self, value: &str, peer: &Peer) -> Result<u64, Reply> {
        let current = self.access.borrow();
        let key = pairing::fingerprint(&pairing::parse_secret(value).map_err(Reply::error)?);
        let mut admissions = self.admissions.lock().unwrap();
        let admission = admissions.get(&key).ok_or_else(Reply::invalid_admission)?;
        if &admission.peer != peer {
            return Err(Reply::invalid_admission());
        }
        if admission.revision != current.revision() {
            return Err(Reply::AccessChanged {});
        }
        let admission = admissions.remove(&key).unwrap();
        let _ = admission.released.send(());
        Ok(admission.revision)
    }

    async fn hold_admission(
        &self,
        socket: &mut Socket,
        peer: &Peer,
        revision: u64,
    ) -> Result<(), Error> {
        let (token, mut lease) = match self.issue(peer.clone(), revision) {
            Ok(ticket) => ticket,
            Err(reply) => {
                terminal(socket, reply).await;
                return Ok(());
            }
        };
        let admission = HEXLOWER.encode(token.as_ref());
        drop(token);
        if !send(socket, Reply::Admitted { admission }).await {
            return Ok(());
        }
        let mut access = self.access.clone();
        tokio::select! {
            _ = &mut lease.released => Ok(()),
            _ = access_changed(&mut access, revision) => Ok(()),
            message = read(socket) => match message? {
                None => Ok(()),
                _ => Err("Begin the cast on a fresh signaling connection.".into()),
            },
        }
    }

    async fn pace(&self, socket: &mut Socket, ip: IpAddr) -> Result<(), Error> {
        tokio::select! {
            biased;
            _ = self.pacing.wait(ip) => Ok(()),
            _ = read(socket) => Err("PIN verification was interrupted.".into()),
        }
    }

    async fn verify_native(
        &self,
        socket: &mut Socket,
        transport: &Transport,
        message: &str,
        version: u16,
    ) -> Result<Option<u64>, Error> {
        self.pace(socket, transport.ip).await?;
        let mut access = self.access.clone();
        let policy = *access.borrow_and_update();
        let Some(pin) = policy.pin() else {
            terminal(socket, Reply::AccessChanged {}).await;
            return Ok(None);
        };
        let revision = policy.revision();
        let context = pairing::login_context(version, &transport.binding);
        let (state, message) = {
            let mut verifier = self.verifier.lock().unwrap();
            if verifier
                .as_ref()
                .is_none_or(|(cached, _)| *cached != revision)
            {
                *verifier = Some((revision, PinVerifier::new(pin.as_str())?));
            }
            verifier
                .as_ref()
                .unwrap()
                .1
                .start(message, &context)
                .map_err(|_| "Invalid PIN verification message.")?
        };
        if !send(socket, Reply::PakeResponse { message }).await {
            return Ok(None);
        }
        let finish = tokio::select! {
            biased;
            _ = access_changed(&mut access, revision) => {
                terminal(socket, Reply::AccessChanged {}).await;
                return Ok(None);
            }
            finish = timeout(pairing::RECOVERY, read(socket)) => finish.map_err(|_| "PIN verification timed out.")??,
        };
        let message = match finish {
            Some(ClientMessage::PakeFinish { message }) => message,
            None => return Ok(None),
            _ => return Err("Expected PIN verification.".into()),
        };
        let verified = match pairing::server_finish(state, &message, &context) {
            Ok(()) => true,
            Err(opaque_ke::errors::ProtocolError::InvalidLoginError) => false,
            Err(_) => return Err("Invalid PIN verification message.".into()),
        };
        let rejection = if self.access.borrow().revision() != revision {
            Some(Reply::AccessChanged {})
        } else if !verified {
            Some(Reply::WrongPin {})
        } else {
            None
        };
        if let Some(reply) = rejection {
            terminal(socket, reply).await;
            return Ok(None);
        }
        Ok(Some(revision))
    }

    pub async fn admit(
        &self,
        mut socket: Socket,
        transport: Transport,
        native: bool,
        version: u16,
        incoming: mpsc::Sender<Incoming>,
    ) {
        let peer = Peer {
            issuer: transport.issuer.clone(),
            native,
            version,
        };
        let context = if native {
            Arc::clone(&transport.binding)
        } else {
            let Ok(challenge) = pairing::random() else {
                return;
            };
            Arc::new(challenge)
        };
        let result = tokio::select! {
            _ = incoming.closed() => return,
            result = self.first_message(&mut socket, &transport, &peer, &context) => result,
        };
        match result {
            Ok(Some(Ready::Request { revision, sdp })) => {
                let reply = {
                    let policy = self.access.borrow();
                    if policy.revision() != revision {
                        Reply::AccessChanged {}
                    } else {
                        match incoming.try_send(Incoming::Request(CastRequest {
                            socket,
                            peer,
                            revision,
                            sdp,
                        })) {
                            Ok(()) => return,
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                            Err(mpsc::error::TrySendError::Full(incoming)) => {
                                let Incoming::Request(request) = incoming else {
                                    unreachable!();
                                };
                                socket = request.socket;
                                Reply::busy("request_queue_full")
                            }
                        }
                    }
                };
                terminal(&mut socket, reply).await;
            }
            Ok(Some(Ready::Resume(proof))) => {
                if let Err(mpsc::error::TrySendError::Full(Incoming::Resume {
                    mut socket, ..
                })) = incoming.try_send(Incoming::Resume {
                    socket,
                    peer,
                    context,
                    proof,
                }) {
                    terminal(&mut socket, Reply::busy("request_queue_full")).await;
                }
            }
            Ok(None) => (),
            Err(error) => {
                terminal(&mut socket, Reply::error(error)).await;
            }
        }
    }

    async fn first_message(
        &self,
        socket: &mut Socket,
        transport: &Transport,
        peer: &Peer,
        context: &Secret,
    ) -> Result<Option<Ready>, Error> {
        let policy = *self.access.borrow();
        socket.update_resolution(policy);
        let announced = send(
            socket,
            Reply::Policy {
                require_pin: policy.pin().is_some(),
                version: peer.version,
                app_version: pairing::app_version(),
                display_resolution: policy.display_resolution,
                media: if crate::media::Worker::start().init_error.is_none() {
                    crate::media::capabilities(policy.max_resolution)
                } else {
                    Vec::new()
                },
                challenge: (!peer.native).then(|| HEXLOWER.encode(context.as_ref())),
            },
        )
        .await;
        if announced {
            match read(socket).await? {
                Some(ClientMessage::Hello { .. }) => {
                    self.authenticate(socket, transport, peer).await
                }
                None => Ok(None),
                _ => Err("Expected the sender application version.".into()),
            }
        } else {
            Ok(None)
        }
    }

    async fn authenticate(
        &self,
        socket: &mut Socket,
        transport: &Transport,
        peer: &Peer,
    ) -> Result<Option<Ready>, Error> {
        let mut fresh = true;
        while let Some(message) = read(socket).await? {
            match message {
                ClientMessage::Resume { proof } if fresh => {
                    let proof = Zeroizing::new(proof);
                    return pairing::parse_secret(&proof).map(Ready::Resume).map(Some);
                }
                ClientMessage::Begin { admission } if peer.native => {
                    let revision = match self.redeem(&Zeroizing::new(admission), peer) {
                        Ok(revision) => revision,
                        Err(reply) => {
                            terminal(socket, reply).await;
                            return Ok(None);
                        }
                    };
                    return Ok(Some(Ready::Request {
                        revision,
                        sdp: None,
                    }));
                }
                ClientMessage::Open {} if peer.native => {
                    let (require_pin, revision) = {
                        let access = self.access.borrow();
                        (access.pin().is_some(), access.revision())
                    };
                    if require_pin {
                        terminal(socket, Reply::PinRequired {}).await;
                    } else {
                        self.hold_admission(socket, peer, revision).await?;
                    }
                    return Ok(None);
                }
                ClientMessage::PakeStart { message } if peer.native => {
                    if let Some(revision) = self
                        .verify_native(socket, transport, &message, peer.version)
                        .await?
                    {
                        self.hold_admission(socket, peer, revision).await?;
                    }
                    return Ok(None);
                }
                ClientMessage::Pair { pin } if !peer.native => {
                    fresh = false;
                    if let Some(revision) = self.verify_browser(socket, transport, pin).await? {
                        return self.browser_request(socket, revision).await;
                    }
                }
                _ => return Err("Pair with the receiver before requesting a cast.".into()),
            }
        }
        Ok(None)
    }

    async fn verify_browser(
        &self,
        socket: &mut Socket,
        transport: &Transport,
        pin: Option<String>,
    ) -> Result<Option<u64>, Error> {
        let pin = pin.map(Zeroizing::new);
        let mut policy = *self.access.borrow();
        if pin.is_some() && policy.pin().is_some() {
            self.pace(socket, transport.ip).await?;
            policy = *self.access.borrow();
        }
        let (expected, revision) = (policy.pin(), policy.revision());
        let Some(expected) = expected else {
            return Ok(Some(revision));
        };
        let reply = match pin {
            None => Reply::PinRequired {},
            Some(pin)
                if pairing::valid_pin(&pin)
                    && bool::from(pin.as_bytes().ct_eq(expected.as_str().as_bytes())) =>
            {
                return Ok(Some(revision));
            }
            Some(_) => Reply::WrongPin {},
        };
        send(socket, reply).await;
        Ok(None)
    }

    async fn browser_request(
        &self,
        socket: &mut Socket,
        revision: u64,
    ) -> Result<Option<Ready>, Error> {
        let mut access = self.access.clone();
        let policy = *access.borrow_and_update();
        if policy.revision() != revision {
            terminal(socket, Reply::AccessChanged {}).await;
            return Ok(None);
        }
        let require_pin = policy.pin().is_some();
        if !send(socket, Reply::Paired { require_pin }).await {
            return Ok(None);
        }
        let message = tokio::select! {
            biased;
            message = read(socket) => message?,
            _ = access_changed(&mut access, revision) => {
                terminal(socket, Reply::AccessChanged {}).await;
                return Ok(None);
            }
        };
        match message {
            Some(ClientMessage::Request { media_version, sdp }) => Ok(Some(Ready::Request {
                revision,
                sdp: Some((media_version, sdp)),
            })),
            None => Ok(None),
            _ => Err("Expected a cast request.".into()),
        }
    }
}

enum Ready {
    Request {
        revision: u64,
        sdp: Option<(u16, String)>,
    },
    Resume(Secret),
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn admission_survives_idle_time_and_is_single_use_for_the_same_peer_and_revision() {
        let (access, live) = watch::channel(AccessPolicy::new(None));
        let pairing = Pairing::new(live);
        let peer = Peer {
            issuer: Arc::from([1, 2]),
            native: true,
            version: pairing::VERSION,
        };
        let issue = || {
            let (token, lease) = pairing
                .issue(peer.clone(), access.borrow().revision())
                .ok()
                .unwrap();
            (Zeroizing::new(HEXLOWER.encode(token.as_ref())), lease)
        };
        let (delayed, mut lease) = issue();
        tokio::time::advance(Duration::from_secs(360)).await;
        assert_eq!(pairing.redeem(&delayed, &peer).ok(), Some(0));
        assert_eq!(lease.released.try_recv(), Ok(()));
        assert!(pairing.redeem(&delayed, &peer).is_err());
        let (original, _lease) = issue();
        let changed = Peer {
            issuer: Arc::from([1, 3]),
            native: true,
            version: pairing::VERSION,
        };
        for wrong in [
            changed,
            Peer {
                version: 2,
                ..peer.clone()
            },
            Peer {
                native: false,
                ..peer.clone()
            },
        ] {
            assert!(
                matches!(pairing.redeem(&original, &wrong), Err(Reply::Error { code, .. }) if code == "invalid_admission")
            );
        }
        assert_eq!(pairing.redeem(&original, &peer).ok(), Some(0));

        let (original, _lease) = issue();
        access.send_modify(|policy| {
            assert!(policy.set_pin(crate::settings::Pin::parse("012345")));
        });
        assert!(matches!(
            pairing.redeem(&original, &peer),
            Err(Reply::AccessChanged {})
        ));
    }

    #[test]
    fn admission_capacity_preserves_issued_tokens_and_reclaims_released_slots() {
        let (_, access) = watch::channel(AccessPolicy::new(None));
        let pairing = Pairing::new(access);
        let peer = Peer {
            issuer: Arc::from([1, 2]),
            native: true,
            version: pairing::VERSION,
        };
        let mut admissions: Vec<_> = (0..ADMISSION_CAPACITY)
            .map(|_| pairing.issue(peer.clone(), 0).ok().unwrap())
            .collect();

        assert!(
            matches!(pairing.issue(peer.clone(), 0), Err(Reply::Busy { reason }) if reason == "admission_table_full")
        );
        let original = Zeroizing::new(HEXLOWER.encode(admissions[0].0.as_ref()));
        assert_eq!(pairing.redeem(&original, &peer).ok(), Some(0));
        assert!(pairing.issue(peer.clone(), 0).is_ok());
        let (abandoned, lease) = admissions.pop().unwrap();
        drop(lease);
        assert_eq!(
            pairing.admissions.lock().unwrap().len(),
            ADMISSION_CAPACITY - 2
        );
        let abandoned = Zeroizing::new(HEXLOWER.encode(abandoned.as_ref()));
        assert!(pairing.redeem(&abandoned, &peer).is_err());
        assert!(pairing.issue(peer, 0).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_same_source_ip_waits_for_its_next_pin_check() {
        let pacing = Pacing::default();
        let first = Ipv4Addr::new(192, 0, 2, 1).into();
        let second = Ipv4Addr::new(192, 0, 2, 2).into();
        pacing.wait(first).await;
        let waiting = pacing.wait(first);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let start = Instant::now();
        pacing.wait(second).await;
        assert_eq!(Instant::now(), start);
        waiting.await;
        assert_eq!(start.elapsed(), PIN_INTERVAL);
    }
}
