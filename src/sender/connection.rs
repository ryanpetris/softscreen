use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use futures_util::{SinkExt, StreamExt};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::tungstenite::{
    Error as WsError, Message, error::ProtocolError, protocol::WebSocketConfig,
};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use crate::DEFAULT_PORT;
use crate::identity::issuer_key;
use crate::pairing::{self, ClientMessage, EXPORTER_LABEL, Reply, Secret};

use super::{Error, Result};

const INVALID_ENDPOINT: &str =
    "Enter the receiver's IP address or a hostname and port. Include the port in an HTTPS URL.";

enum Endpoint<'a> {
    Address(SocketAddr),
    Host { name: &'a str, port: u16 },
}

fn parse_endpoint(input: &str) -> Result<Endpoint<'_>> {
    let input = input.trim();
    let authority = match input.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => {
            rest.strip_suffix('/').unwrap_or(rest)
        }
        Some(_) => return Err(INVALID_ENDPOINT.into()),
        None => {
            let bracketed = input.strip_prefix('[').and_then(|ip| ip.strip_suffix(']'));
            let ip = match bracketed {
                Some(ip) => ip.parse::<Ipv6Addr>().map(IpAddr::V6),
                None => input.parse::<IpAddr>(),
            };
            if let Ok(ip) = ip {
                return Ok(Endpoint::Address(SocketAddr::new(ip, DEFAULT_PORT)));
            }
            if let Some((ip, scope)) = bracketed.unwrap_or(input).split_once('%')
                && let (Ok(ip), Ok(scope)) = (ip.parse::<Ipv6Addr>(), scope.parse::<u32>())
            {
                return Ok(Endpoint::Address(SocketAddr::V6(SocketAddrV6::new(
                    ip,
                    DEFAULT_PORT,
                    0,
                    scope,
                ))));
            }
            input
        }
    };
    if let Ok(addr) = authority.parse::<SocketAddr>() {
        return if addr.port() == 0 {
            Err(INVALID_ENDPOINT.into())
        } else {
            Ok(Endpoint::Address(addr))
        };
    }
    let (name, port) = authority.rsplit_once(':').ok_or(INVALID_ENDPOINT)?;
    let labels = name.strip_suffix('.').unwrap_or(name);
    if labels.len() > 253
        || labels
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !labels.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        || port.len() > 5
        || !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(INVALID_ENDPOINT.into());
    }
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(INVALID_ENDPOINT)?;
    Ok(Endpoint::Host { name, port })
}

pub(crate) fn manual_host(input: &str) -> Option<String> {
    let input = input.trim();
    if input.contains("://") || input.parse::<SocketAddr>().is_ok() {
        return None;
    }
    if input.contains(':') {
        let Endpoint::Address(SocketAddr::V6(_)) = parse_endpoint(input).ok()? else {
            return None;
        };
        return Some(
            input
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
        );
    }
    parse_endpoint(&format!("{input}:{DEFAULT_PORT}")).ok()?;
    Some(input.to_owned())
}

pub(crate) fn validate_endpoint(input: &str) -> Result<Option<SocketAddr>> {
    match parse_endpoint(input)? {
        Endpoint::Address(addr) => Ok(Some(addr)),
        Endpoint::Host { .. } => Ok(None),
    }
}

pub(crate) fn address(endpoint: &str) -> Result<SocketAddr> {
    validate_endpoint(endpoint)?.ok_or_else(|| INVALID_ENDPOINT.into())
}

#[derive(Debug)]
struct PresentedIssuer(Arc<crypto::CryptoProvider>);

impl PresentedIssuer {
    fn algorithms(&self) -> &WebPkiSupportedAlgorithms {
        &self.0.signature_verification_algorithms
    }
}

impl ServerCertVerifier for PresentedIssuer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let [issuer] = intermediates else {
            return Err(CertificateError::UnknownIssuer.into());
        };
        let now_system = SystemTime::UNIX_EPOCH + Duration::from_secs(now.as_secs());
        issuer_key(issuer, now_system).map_err(|_| CertificateError::BadEncoding)?;
        let mut roots = RootCertStore::empty();
        roots.add(issuer.clone())?;
        // The presented issuer anchors this connection only. WebPKI still checks
        // the full leaf chain, validity, server usage, and requested IP.
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.0.clone())
            .build()
            .map_err(|_| CertificateError::BadEncoding)?;
        verifier.verify_server_cert(end_entity, &[], name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(message, cert, signature, self.algorithms())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(message, cert, signature, self.algorithms())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms().supported_schemes()
    }
}

pub(super) struct Connection {
    socket: WebSocketStream<TlsStream<TcpStream>>,
    pub issuer: Vec<u8>,
    pub binding: Secret,
    pub version: u16,
    pub require_pin: bool,
    pub media: Vec<pairing::MediaCapability>,
    pub display_resolution: Option<pairing::Resolution>,
}

#[derive(Debug)]
pub(super) enum ConnectError {
    IdentityChanged,
    Transport(Error),
    Protocol(Error),
    Failed(Error),
}

async fn tls(addr: SocketAddr) -> std::result::Result<TlsStream<TcpStream>, ConnectError> {
    let provider = Arc::new(crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ConnectError::Failed(e.into()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PresentedIssuer(provider)))
        .with_no_client_auth();
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| ConnectError::Transport(e.into()))?;
    TlsConnector::from(Arc::new(config))
        .connect(ServerName::from(addr.ip()), stream)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::InvalidData => ConnectError::Failed(error.into()),
            _ => ConnectError::Transport(error.into()),
        })
}

async fn open(
    addr: SocketAddr,
    tls: TlsStream<TcpStream>,
    expected: Option<(&[u8], u16)>,
) -> std::result::Result<Connection, ConnectError> {
    let session = tls.get_ref().1;
    let certificates = session.peer_certificates().unwrap_or_default();
    let [_, issuer] = certificates else {
        return Err(ConnectError::Failed(
            "The receiver did not present its issuer.".into(),
        ));
    };
    let issuer = issuer_key(issuer, SystemTime::now()).map_err(ConnectError::Failed)?;
    if expected.is_some_and(|(key, _)| key != issuer) {
        return Err(ConnectError::IdentityChanged);
    }
    let binding = session
        .export_keying_material([0; 32], EXPORTER_LABEL, Some(&issuer))
        .map_err(|error| ConnectError::Failed(error.into()))?;
    let config = WebSocketConfig::default()
        .max_frame_size(Some(pairing::MESSAGE_LIMIT))
        .max_message_size(Some(pairing::MESSAGE_LIMIT));
    let offered = pairing::SIGNALING
        .iter()
        .copied()
        .filter(|v| expected.is_none_or(|(_, pinned)| *v == pinned))
        .map(pairing::protocol)
        .collect::<Vec<_>>()
        .join(", ");
    if offered.is_empty() {
        return Err(ConnectError::Protocol(pairing::UPDATE_GUIDANCE.into()));
    }
    let mut request = format!("wss://{addr}/native-session")
        .into_client_request()
        .map_err(WireError::from)?;
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, offered.parse().unwrap());
    let (mut socket, response) = client_async_with_config(request, tls, Some(config))
        .await
        .map_err(|error| match error {
            tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status().as_u16() == 400 =>
            {
                ConnectError::Protocol(pairing::UPDATE_GUIDANCE.into())
            }
            WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(_)) => {
                ConnectError::Protocol(pairing::UPDATE_GUIDANCE.into())
            }
            other => ConnectError::from(WireError::from(other)),
        })?;
    let version = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(pairing::selected)
        .ok_or_else(|| ConnectError::Protocol(pairing::UPDATE_GUIDANCE.into()))?;
    let text = read_text(&mut socket).await?;
    let (require_pin, media, display_resolution) =
        Reply::native_policy(&text, version).map_err(ConnectError::Protocol)?;
    let mut connection = Connection {
        version,
        require_pin,
        media,
        display_resolution,
        socket,
        issuer,
        binding: Secret::new(binding),
    };
    connection
        .send(ClientMessage::Hello {
            app_version: pairing::app_version(),
        })
        .await?;
    Ok(connection)
}

pub(crate) async fn resolve(name: &str, port: u16) -> Result<Vec<SocketAddr>> {
    // A system DNS lookup can outlive a cast. Keep it outside the cast runtime
    // and hold its slot until the system resolver returns.
    static RESOLVERS: Semaphore = Semaphore::const_new(4);
    let permit = RESOLVERS.acquire().await?;
    let name = name.to_owned();
    let (send, receive) = oneshot::channel();
    thread::Builder::new()
        .name("resolve-receiver".into())
        .spawn(move || {
            let addresses = (name.as_str(), port)
                .to_socket_addrs()
                .map(|addresses| addresses.collect());
            let _ = send.send(addresses);
            drop(permit);
        })?;
    Ok(receive.await??)
}

pub(super) async fn connect(
    endpoint: &str,
    expected: Option<(&[u8], u16)>,
    local: Option<SocketAddr>,
) -> std::result::Result<Connection, ConnectError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let addresses = match parse_endpoint(endpoint).map_err(ConnectError::Failed)? {
        Endpoint::Address(addr) => vec![addr],
        Endpoint::Host { name, port } => timeout_at(deadline, resolve(name, port))
            .await
            .map_err(|error| ConnectError::Transport(error.into()))?
            .map_err(ConnectError::Transport)?,
    };
    connect_addresses(addresses, expected, local, deadline).await
}

async fn connect_addresses(
    mut addresses: Vec<SocketAddr>,
    expected: Option<(&[u8], u16)>,
    local: Option<SocketAddr>,
    deadline: Instant,
) -> std::result::Result<Connection, ConnectError> {
    if addresses.is_empty() {
        return Err(ConnectError::Transport(
            "The receiver's hostname did not resolve to an address.".into(),
        ));
    }
    addresses.retain(|addr| Some(*addr) != local);
    let mut last_error = ConnectError::Failed("Enter another receiver's address.".into());
    let mut addresses = addresses.into_iter();
    while let Some(addr) = addresses.next() {
        // Reserve time for the remaining addresses if this one does not reply.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempts = u32::try_from(addresses.len() + 1).unwrap_or(u32::MAX);
        let error = match timeout(remaining / attempts, async {
            let stream = tls(addr).await?;
            open(addr, stream, expected).await
        })
        .await
        {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error @ ConnectError::Protocol(_))) if expected.is_some() => return Err(error),
            Ok(Err(error)) => error,
            Err(error) => ConnectError::Transport(error.into()),
        };
        if matches!(
            last_error,
            ConnectError::Failed(_) | ConnectError::Transport(_)
        ) {
            last_error = error;
        }
    }
    Err(last_error)
}

#[derive(Debug)]
pub(super) enum WireError {
    Transport(Error),
    Protocol(Error),
}

impl From<WireError> for ConnectError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::Transport(e) => Self::Transport(e),
            WireError::Protocol(e) => Self::Protocol(e),
        }
    }
}

impl From<WsError> for WireError {
    fn from(error: WsError) -> Self {
        match error {
            WsError::ConnectionClosed
            | WsError::AlreadyClosed
            | WsError::Io(_)
            | WsError::Protocol(
                ProtocolError::ResetWithoutClosingHandshake | ProtocolError::HandshakeIncomplete,
            ) => Self::Transport(error.into()),
            _ => Self::Protocol(pairing::INVALID_REPLY.into()),
        }
    }
}

impl WireError {
    pub fn into_error(self) -> Error {
        match self {
            Self::Transport(error) | Self::Protocol(error) => error,
        }
    }
}

impl From<Error> for WireError {
    fn from(error: Error) -> Self {
        Self::Protocol(error)
    }
}

type WireResult<T> = std::result::Result<T, WireError>;

impl Connection {
    #[cfg(target_os = "android")]
    pub(super) fn duplicate_socket(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd;
        self.socket
            .get_ref()
            .get_ref()
            .0
            .as_fd()
            .try_clone_to_owned()
    }

    pub async fn send(&mut self, message: ClientMessage) -> WireResult<()> {
        let text =
            serde_json::to_string(&message).expect("only string and integer signaling fields");
        if text.len() > pairing::MESSAGE_LIMIT {
            return Err(WireError::Protocol(
                "Signaling message exceeds 128 KiB.".into(),
            ));
        }
        timeout(
            Duration::from_secs(2),
            self.socket.send(Message::text(text)),
        )
        .await
        .map_err(|error| WireError::Transport(error.into()))?
        .map_err(WireError::from)
    }

    pub async fn reply(&mut self) -> WireResult<Reply> {
        Reply::parse(&read_text(&mut self.socket).await?).map_err(WireError::Protocol)
    }

    pub async fn stop(mut self) {
        if self.send(ClientMessage::Stop {}).await.is_ok() {
            self.close().await;
        }
    }

    pub async fn close(mut self) {
        let _ = timeout(Duration::from_secs(2), self.socket.close(None)).await;
    }
}

async fn read_text(
    socket: &mut WebSocketStream<TlsStream<TcpStream>>,
) -> WireResult<tokio_tungstenite::tungstenite::Utf8Bytes> {
    loop {
        let frame = timeout(Duration::from_secs(65), socket.next())
            .await
            .map_err(|error| WireError::Transport(error.into()))?
            .ok_or_else(|| WireError::Transport("Lost the connection to the receiver.".into()))?
            .map_err(WireError::from)?;
        match frame {
            Message::Text(text) => return Ok(text),
            Message::Ping(_) => timeout(Duration::from_secs(2), socket.flush())
                .await
                .map_err(|error| WireError::Transport(error.into()))?
                .map_err(WireError::from)?,
            Message::Pong(_) => (),
            Message::Close(_) => {
                return Err(WireError::Transport(
                    "The receiver closed the connection.".into(),
                ));
            }
            _ => {
                return Err(WireError::Protocol(pairing::INVALID_REPLY.into()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    #[test]
    fn manual_addresses_exclude_explicit_softscreen_endpoints() {
        for (input, host) in [
            (" desk.local ", "desk.local"),
            ("192.0.2.1", "192.0.2.1"),
            ("[::1]", "::1"),
            ("fe80::1%3", "fe80::1%3"),
        ] {
            assert_eq!(manual_host(input).as_deref(), Some(host));
        }
        for input in [
            "",
            "desk:62374",
            "example.test:8443",
            "https://desk:62374",
            "[::1]:62374",
            "192.0.2.1:1",
            "a b",
            "999.2.3.4",
        ] {
            assert_eq!(manual_host(input), None);
        }
    }

    const POLICY: &str = r#"{"type":"policy","version":1,"require_pin":false,"app_version":"1","media":[{"version":1,"receive_codecs":{"video":["vp8"],"audio":[]}}]}"#;

    async fn announce(listener: &TcpListener, id: &crate::identity::Identity, frame: &'static str) {
        let (stream, _) = listener.accept().await.unwrap();
        let stream = TlsAcceptor::from(id.config.clone())
            .accept(stream)
            .await
            .unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async(stream, pairing::select_test_protocol)
            .await
            .unwrap();
        socket.send(Message::text(frame)).await.unwrap();
        if frame == POLICY {
            assert!(socket.next().await.unwrap().unwrap().is_text());
        }
    }

    #[tokio::test]
    async fn closed_upgrade_is_a_transport_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let id = crate::identity::load(dir.path(), Ipv4Addr::LOCALHOST.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let receiver = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut tls = TlsAcceptor::from(id.config).accept(stream).await.unwrap();
            let mut request = [0; 1024];
            assert!(tls.read(&mut request).await.unwrap() > 0);
            tls.shutdown().await.unwrap();
        };
        let (_, result) = tokio::join!(receiver, connect(&endpoint, None, None));
        assert!(matches!(result, Err(ConnectError::Transport(_))));
    }

    #[tokio::test]
    async fn unpinned_bootstrap_tries_the_next_address_and_preserves_protocol_errors() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let id = crate::identity::load(dir.path(), ip.into()).unwrap();
        let first = TcpListener::bind((ip, 0)).await.unwrap();
        let second = TcpListener::bind((ip, 0)).await.unwrap();
        for available in [true, false] {
            let fallback = async {
                if available {
                    announce(&second, &id, POLICY).await;
                } else {
                    drop(second.accept().await.unwrap());
                }
            };
            let (_, _, result) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    announce(&first, &id, r#"{"type":"policy","version":2}"#),
                    fallback,
                    connect_addresses(
                        vec![first.local_addr().unwrap(), second.local_addr().unwrap()],
                        None,
                        None,
                        Instant::now() + Duration::from_secs(3)
                    ),
                )
            })
            .await
            .unwrap();
            if available {
                assert_eq!(result.unwrap().version, 1);
            } else {
                assert!(
                    matches!(result, Err(ConnectError::Protocol(error)) if error.to_string() == pairing::UPDATE_GUIDANCE)
                );
            }
        }
    }

    #[tokio::test]
    async fn a_valid_presented_issuer_does_not_bypass_the_requested_leaf_address() {
        let dir = tempfile::tempdir().unwrap();
        let issued = crate::identity::load(dir.path(), Ipv4Addr::UNSPECIFIED.into()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            TlsAcceptor::from(issued.config).accept(stream).await
        };
        let (server, client) = tokio::join!(server, connect(&url, None, None));
        assert!(server.is_err());
        assert!(matches!(client, Err(ConnectError::Failed(_))));
    }

    #[tokio::test]
    async fn ordered_addresses_skip_self_and_fall_back_to_the_pinned_receiver() {
        let original = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let original = crate::identity::load(original.path(), ip.into()).unwrap();
        let replacement = crate::identity::load(replacement.path(), ip.into()).unwrap();
        let issuer = issuer_key(&original.issuer_cert, SystemTime::now()).unwrap();
        let local = TcpListener::bind((ip, 0)).await.unwrap();
        let silent = TcpListener::bind((ip, 0)).await.unwrap();
        let wrong = TcpListener::bind((ip, 0)).await.unwrap();
        let right = TcpListener::bind((ip, 0)).await.unwrap();
        let local_addr = local.local_addr().unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let wrong_addr = wrong.local_addr().unwrap();
        let right_addr = right.local_addr().unwrap();

        let Err(ConnectError::Failed(error)) = connect_addresses(
            vec![local_addr],
            None,
            Some(local_addr),
            Instant::now() + Duration::from_secs(1),
        )
        .await
        else {
            panic!("Expected the sender to reject a connection to itself");
        };
        assert_eq!(error.to_string(), "Enter another receiver's address.");

        let wrong_peer = async {
            let (stream, _) = wrong.accept().await.unwrap();
            let stream = TlsAcceptor::from(replacement.config)
                .accept(stream)
                .await
                .unwrap();
            assert!(tokio_tungstenite::accept_async(stream).await.is_err());
        };
        let (_, _, connection) = timeout(Duration::from_secs(5), async {
            let deadline = Instant::now() + Duration::from_secs(2);
            tokio::join!(
                wrong_peer,
                announce(&right, &original, POLICY),
                connect_addresses(
                    vec![local_addr, silent_addr, wrong_addr, right_addr],
                    Some((&issuer, 1)),
                    Some(local_addr),
                    deadline,
                )
            )
        })
        .await
        .unwrap();
        assert_eq!(connection.unwrap().issuer, issuer);
        assert!(
            timeout(Duration::from_millis(30), local.accept())
                .await
                .is_err()
        );
    }
}
