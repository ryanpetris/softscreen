use std::fmt;
use std::net::SocketAddr;
#[cfg(target_os = "android")]
use std::os::fd::OwnedFd;

#[cfg(any(test, target_os = "android"))]
use data_encoding::HEXLOWER;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

#[cfg(any(test, target_os = "android"))]
use super::Result;
use super::connection::{ConnectError, Connection, WireError, connect};
use crate::pairing::{self, ClientMessage, Reply, Secret};

pub(crate) struct Admission {
    pub endpoint: String,
    pub version: u16,
    pub issuer: Vec<u8>,
    pub token: Secret,
    pub(super) lease: Option<Lease>,
}

#[cfg(not(target_os = "android"))]
pub(super) type Lease = oneshot::Sender<()>;

#[cfg(target_os = "android")]
pub(super) struct Lease {
    socket: Option<OwnedFd>,
    close: Option<oneshot::Sender<()>>,
    submitted: bool,
}

#[cfg(target_os = "android")]
impl Drop for Lease {
    fn drop(&mut self) {
        if self.submitted
            && let Some(close) = self.close.take()
        {
            // The service holds the TCP connection open until it redeems the admission.
            let _ = close.send(());
        }
    }
}

impl fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Admission")
    }
}

impl Admission {
    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn encode_transfer(&self) -> String {
        let token = Zeroizing::new(HEXLOWER.encode(self.token.as_ref()));
        format!(
            "{}:{}:{}:{}",
            self.version,
            token.as_str(),
            HEXLOWER.encode(&self.issuer),
            self.endpoint
        )
    }

    #[cfg(any(test, target_os = "android"))]
    pub(crate) fn from_transfer(transfer: &str) -> Result<Self> {
        let mut fields = transfer.splitn(4, ':');
        let failure = "Invalid screen sharing admission.";
        let version = fields
            .next()
            .and_then(pairing::parse_version)
            .filter(|&v| v == pairing::VERSION)
            .ok_or(failure)?;
        let token = pairing::parse_secret(fields.next().ok_or(failure)?)?;
        let issuer = fields.next().ok_or(failure)?;
        let issuer = HEXLOWER.decode(issuer.as_bytes())?;
        let endpoint = fields.next().ok_or(failure)?.trim();
        if issuer.is_empty() || super::validate_endpoint(endpoint).is_err() {
            return Err(failure.into());
        }
        Ok(Self {
            version,
            token,
            issuer,
            endpoint: endpoint.to_owned(),
            lease: None,
        })
    }

    #[cfg(target_os = "android")]
    pub(crate) fn close_lease(&mut self) {
        if let Some(lease) = self.lease.as_mut() {
            lease.submitted = false;
        }
        drop(self.lease.take());
    }

    #[cfg(target_os = "android")]
    pub(crate) fn duplicate_socket(&self) -> Option<OwnedFd> {
        self.lease.as_ref()?.socket.as_ref()?.try_clone().ok()
    }

    #[cfg(target_os = "android")]
    pub(crate) fn submitted(&mut self) {
        if let Some(lease) = self.lease.as_mut() {
            lease.submitted = true;
            lease.socket.take();
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn from_android_transfer(transfer: &str, socket: OwnedFd) -> Result<Self> {
        let mut admission = Self::from_transfer(transfer)?;
        admission.lease = Some(Lease {
            socket: Some(socket),
            close: None,
            submitted: false,
        });
        Ok(admission)
    }

    #[cfg(test)]
    pub(crate) fn for_test(endpoint: &str) -> Self {
        Self {
            version: pairing::VERSION,
            endpoint: endpoint.to_owned(),
            issuer: Vec::new(),
            token: Secret::default(),
            lease: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PairError {
    WrongPin,
    ReceiverChanged,
    Retry(String),
    Failed(String),
}

impl fmt::Display for PairError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPin => formatter.write_str("Incorrect PIN."),
            Self::ReceiverChanged => {
                formatter.write_str("The receiver or its access policy changed. Pair again.")
            }
            Self::Retry(message) | Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for PairError {}

impl PairError {
    fn failed(error: impl fmt::Display) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<ConnectError> for PairError {
    fn from(error: ConnectError) -> Self {
        match error {
            ConnectError::IdentityChanged => Self::ReceiverChanged,
            ConnectError::Transport(error) => Self::Retry(error.to_string()),
            ConnectError::Failed(error) | ConnectError::Protocol(error) => Self::failed(error),
        }
    }
}

impl From<WireError> for PairError {
    fn from(error: WireError) -> Self {
        ConnectError::from(error).into()
    }
}

pub(crate) enum Pairing {
    Open(Admission),
    PinRequired(PinChallenge),
}

#[derive(Clone)]
pub(crate) struct PinChallenge {
    version: u16,
    endpoint: String,
    issuer: Vec<u8>,
}

impl PinChallenge {
    pub(crate) async fn verify(&self, pin: &str) -> std::result::Result<Admission, PairError> {
        if !pairing::valid_pin(pin) {
            return Err(PairError::WrongPin);
        }
        let challenge = self.clone();
        let pin = Zeroizing::new(pin.to_owned());
        run_pairing(async move { challenge.verify_pin(&pin).await }).await
    }

    async fn verify_pin(&self, pin: &str) -> std::result::Result<Admission, PairError> {
        let mut connection =
            connect(&self.endpoint, Some((&self.issuer, self.version)), None).await?;
        if !connection.require_pin {
            return Err(PairError::ReceiverChanged);
        }
        let (state, message) = pairing::client_start(pin).map_err(PairError::failed)?;
        connection
            .send(ClientMessage::PakeStart { message })
            .await?;
        let message = match connection.reply().await? {
            Reply::PakeResponse { message } => message,
            Reply::Busy { .. } => return Err(PairError::Retry("The receiver is busy.".into())),
            Reply::WrongPin {} => return Err(PairError::WrongPin),
            Reply::PinRequired {} | Reply::AccessChanged {} => {
                return Err(PairError::ReceiverChanged);
            }
            Reply::Error { code, message } => {
                return Err(PairError::Failed(Reply::failure(&code, message)));
            }
            _ => {
                return Err(PairError::Failed(
                    "The receiver did not respond to PIN verification.".into(),
                ));
            }
        };
        let message = pairing::client_finish(
            state,
            &message,
            pin,
            &pairing::login_context(connection.version, &connection.binding),
        )
        .map_err(|error| match error {
            opaque_ke::errors::ProtocolError::InvalidLoginError => PairError::WrongPin,
            _ => PairError::failed(pairing::INVALID_REPLY),
        })?;
        connection
            .send(ClientMessage::PakeFinish { message })
            .await?;
        admitted(&self.endpoint, connection).await
    }
}

pub(crate) async fn pair(endpoint: &str) -> std::result::Result<Pairing, PairError> {
    pair_with_local(endpoint, None).await
}

pub(crate) async fn pair_with_local(
    endpoint: &str,
    local: Option<SocketAddr>,
) -> std::result::Result<Pairing, PairError> {
    let endpoint = endpoint.trim().to_owned();
    run_pairing(async move { pair_receiver(&endpoint, local).await }).await
}

// The request's runtime ends before the user chooses a source.
async fn run_pairing<T: Send + 'static>(
    operation: impl Future<Output = std::result::Result<T, PairError>> + Send + 'static,
) -> std::result::Result<T, PairError> {
    let (mut send, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("sender-pairing".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = send.send(Err(PairError::failed(error)));
                    return;
                }
            };
            let tasks = tokio::task::LocalSet::new();
            tasks.spawn_local(async move {
                let output = tokio::select! {
                    biased;
                    _ = send.closed() => return,
                    output = operation => output,
                };
                let _ = send.send(output);
            });
            runtime.block_on(tasks);
        })
        .map_err(PairError::failed)?;
    result
        .await
        .map_err(|_| PairError::failed("The pairing worker closed."))?
}

async fn pair_receiver(
    endpoint: &str,
    local: Option<SocketAddr>,
) -> std::result::Result<Pairing, PairError> {
    let mut connection = connect(endpoint, None, local).await?;
    if connection.require_pin {
        return Ok(Pairing::PinRequired(PinChallenge {
            version: connection.version,
            endpoint: endpoint.to_owned(),
            issuer: connection.issuer,
        }));
    }
    connection.send(ClientMessage::Open {}).await?;
    admitted(endpoint, connection).await.map(Pairing::Open)
}

async fn admitted(
    endpoint: &str,
    mut connection: Connection,
) -> std::result::Result<Admission, PairError> {
    let token = match connection.reply().await? {
        Reply::Admitted { admission } => {
            pairing::parse_secret(&Zeroizing::new(admission)).map_err(PairError::failed)?
        }
        Reply::WrongPin {} => return Err(PairError::WrongPin),
        Reply::PinRequired {} | Reply::AccessChanged {} => return Err(PairError::ReceiverChanged),
        Reply::Busy { .. } => return Err(PairError::Retry("The receiver is busy.".into())),
        Reply::Error { code, message } => {
            return Err(PairError::Failed(Reply::failure(&code, message)));
        }
        _ => {
            return Err(PairError::Failed(
                "The receiver did not confirm pairing.".into(),
            ));
        }
    };
    let version = connection.version;
    let issuer = connection.issuer.clone();
    let (lease, closed) = oneshot::channel();
    #[cfg(target_os = "android")]
    let lease = Lease {
        socket: Some(connection.duplicate_socket().map_err(PairError::failed)?),
        close: Some(lease),
        submitted: false,
    };
    tokio::task::spawn_local(async move {
        tokio::select! {
            biased;
            released = closed => {
                if released.is_err() {
                    connection.close().await;
                }
            }
            _ = connection.reply() => (),
        }
    });
    Ok(Admission {
        version,
        endpoint: endpoint.to_owned(),
        issuer,
        token,
        lease: Some(lease),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_transfer_pins_version_and_preserves_ipv6_endpoint() {
        let mut admission = Admission::for_test("[2001:db8::1]:8443");
        admission.issuer = [0x12, 0x34].repeat(275);
        let encoded = admission.encode_transfer();
        assert_eq!(
            encoded,
            format!(
                "1:{}:{}:[2001:db8::1]:8443",
                "00".repeat(32),
                "1234".repeat(275)
            )
        );
        let parsed = Admission::from_transfer(&encoded).unwrap();
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.endpoint, admission.endpoint);
        assert_eq!(parsed.issuer, admission.issuer);
        for version in ["0", "01", "2", "65536"] {
            assert!(
                Admission::from_transfer(&encoded.replacen("1:", &format!("{version}:"), 1))
                    .is_err()
            );
        }
    }
}
