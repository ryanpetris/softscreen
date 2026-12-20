use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::State;
use axum::extract::ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use axum_server::Handle;
use axum_server::accept::Accept;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tower_layer::Layer;

use super::Error;
use super::pairing::{Access, Incoming, Pairing, Transport};
use super::protocol::Socket;
use crate::capture::Endpoint;
use crate::discovery::ListenerAddress;
use crate::{identity, pairing, web};

pub(super) fn lan_address(current: Option<IpAddr>) -> io::Result<IpAddr> {
    // UDP connect asks the routing table for a source address without sending a packet.
    let routed = || -> io::Result<IpAddr> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.connect((Ipv4Addr::new(224, 0, 0, 1), 9))?;
        Ok(socket.local_addr()?.ip())
    };
    let routed = routed()
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
    let interfaces = match if_addrs::get_if_addrs() {
        Ok(interfaces) => interfaces,
        Err(error) => return routed.ok_or(error),
    };
    select_address(current, routed, interfaces).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "Connect to Wi-Fi or Ethernet to receive a screen.",
        )
    })
}

fn select_address(
    current: Option<IpAddr>,
    routed: Option<IpAddr>,
    interfaces: Vec<if_addrs::Interface>,
) -> Option<IpAddr> {
    interfaces
        .into_iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback() && !i.is_p2p())
        .filter(|i| !i.ip().is_unspecified() && !(i.ip().is_ipv6() && i.is_link_local()))
        .min_by_key(|i| {
            let name = i.name.to_ascii_lowercase();
            let lan = ["en", "eth", "wl", "wi-fi"]
                .iter()
                .any(|p| name.starts_with(p));
            (
                Some(i.ip()) != current,
                !lan,
                Some(i.ip()) != routed,
                i.ip().is_ipv6(),
                i.is_link_local(),
                i.index,
                i.ip(),
            )
        })
        .map(|i| i.ip())
        .or(routed)
}

#[derive(Clone)]
struct Page {
    authority: String,
    origin: String,
    requests: mpsc::Sender<Incoming>,
    pairing: Arc<Pairing>,
}

fn single_header(headers: &HeaderMap, name: axum::http::HeaderName, value: &str) -> bool {
    let mut values = headers.get_all(name).iter();
    values
        .next()
        .is_some_and(|v| v.as_bytes() == value.as_bytes())
        && values.next().is_none()
}

fn same_origin(headers: &HeaderMap, page: &Page) -> bool {
    single_header(headers, header::HOST, &page.authority)
        && single_header(headers, header::ORIGIN, &page.origin)
}

async fn browser_upgrade(
    State(page): State<Page>,
    Extension(transport): Extension<Transport>,
    headers: HeaderMap,
    uri: Uri,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if !same_origin(&headers, &page) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade(page, transport, uri, ws, false)
}

async fn native_upgrade(
    State(page): State<Page>,
    Extension(transport): Extension<Transport>,
    headers: HeaderMap,
    uri: Uri,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if headers.contains_key(header::ORIGIN)
        || !single_header(&headers, header::HOST, &page.authority)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade(page, transport, uri, ws, true)
}

fn upgrade(
    page: Page,
    transport: Transport,
    uri: Uri,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    native: bool,
) -> Response {
    if uri.query().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    let ws = ws.protocols(pairing::SIGNALING.iter().copied().map(pairing::protocol));
    let Some(version) = ws.selected_protocol().and_then(pairing::selected) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    ws.max_frame_size(pairing::MESSAGE_LIMIT)
        .max_message_size(pairing::MESSAGE_LIMIT)
        .on_upgrade(move |socket| async move {
            page.pairing
                .admit(
                    Socket::new(socket),
                    transport,
                    native,
                    version,
                    page.requests,
                )
                .await;
        })
}

struct Certificate {
    config: Arc<rustls::ServerConfig>,
    issuer: Arc<[u8]>,
}

impl Certificate {
    fn new(identity: &identity::Identity) -> Result<Self, Error> {
        Ok(Self {
            config: identity.config.clone(),
            issuer: identity::issuer_key(&identity.issuer_cert, SystemTime::now())?.into(),
        })
    }
}

#[derive(Clone)]
struct ConnectionAcceptor {
    certificate: Arc<Mutex<Arc<Certificate>>>,
    redirect: Router,
}

impl<S: Send + 'static> Accept<TcpStream, S> for ConnectionAcceptor {
    type Stream = TlsStream<TcpStream>;
    type Service = <Extension<Transport> as Layer<S>>::Service;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let certificate = self.certificate.lock().unwrap().clone();
        let redirect = self.redirect.clone();
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut first = [0];
            tokio::time::timeout_at(deadline, stream.peek(&mut first)).await??;
            // TLS starts with a handshake record. Peek leaves it for rustls.
            if first[0] != 0x16 {
                let mut http = auto::Builder::new(TokioExecutor::new());
                http.http1().keep_alive(false).header_read_timeout(None);
                let connection =
                    http.serve_connection(TokioIo::new(stream), TowerToHyperService::new(redirect));
                tokio::time::timeout_at(deadline, connection)
                    .await?
                    .map_err(io::Error::other)?;
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let ip = stream.peer_addr()?.ip().to_canonical();
            let stream = tokio::time::timeout_at(
                deadline,
                TlsAcceptor::from(certificate.config.clone()).accept(stream),
            )
            .await??;
            let binding = stream
                .get_ref()
                .1
                .export_keying_material([0; 32], pairing::EXPORTER_LABEL, Some(&certificate.issuer))
                .map_err(io::Error::other)?;
            let layer = Extension(Transport {
                ip,
                issuer: certificate.issuer.clone(),
                binding: Arc::new(pairing::Secret::new(binding)),
            });
            Ok((stream, layer.layer(service)))
        })
    }
}

async fn asset(uri: Uri) -> Response {
    match web::asset(uri.path()) {
        Some((mime, bytes)) => {
            let cache = if uri.path() == "/" {
                "no-cache"
            } else {
                "public, max-age=31536000, immutable"
            };
            (
                [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)],
                bytes,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(super) struct Listener {
    pub addr: SocketAddr,
    tls: ConnectionAcceptor,
    refresh_at: SystemTime,
    pub endpoint: Endpoint,
    requests: mpsc::Receiver<Incoming>,
    handle: Handle<SocketAddr>,
    task: JoinHandle<io::Result<()>>,
    listening: Option<ListenerAddress>,
}

impl Listener {
    pub async fn bind(
        ip: IpAddr,
        preferred_port: u16,
        dir: &Path,
        access: Access,
    ) -> Result<Self, Error> {
        // An exclusive Winsock bind can report access denied for an occupied port.
        const WSAEACCES: i32 = 10013;
        let listener = match TcpListener::bind((ip, preferred_port)).await {
            Err(error)
                if error.kind() == io::ErrorKind::AddrInUse
                    || (cfg!(windows)
                        && preferred_port != 0
                        && error.raw_os_error() == Some(WSAEACCES)) =>
            {
                TcpListener::bind((ip, 0)).await
            }
            result => result,
        }
        .map_err(|error| format!("Cannot listen on the LAN interface: {error}"))?;
        let addr = listener.local_addr()?;
        let identity = identity::load(dir, ip)
            .map_err(|error| format!("Cannot load the receiver certificate: {error}"))?;
        let certificate = Certificate::new(&identity)?;
        let endpoint = Endpoint {
            url: format!("https://{addr}"),
            issuer_fingerprint: identity.fingerprint,
            issuer_cert: identity.issuer_cert,
        };
        let location = HeaderValue::from_str(&format!("{}/", endpoint.url))?;
        let redirect = Router::new().fallback(move || {
            let location = location.clone();
            async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, location)],
                )
            }
        });
        let tls = ConnectionAcceptor {
            certificate: Arc::new(Mutex::new(Arc::new(certificate))),
            redirect,
        };
        let (tx, requests) = mpsc::channel(8);
        let router = Router::new()
            .route("/session", get(browser_upgrade))
            .route("/native-session", get(native_upgrade))
            .fallback(get(asset))
            .with_state(Page {
                authority: addr.to_string(),
                origin: endpoint.url.clone(),
                requests: tx,
                pairing: Arc::new(Pairing::new(access)),
            });
        let handle = Handle::new();
        let server = axum_server::from_tcp(listener.into_std()?)?
            .acceptor(tls.clone())
            .handle(handle.clone());
        let task = tokio::spawn(server.serve(router.into_make_service()));
        let mut bound = Self {
            addr,
            tls,
            refresh_at: identity.refresh_at,
            endpoint,
            requests,
            handle,
            task,
            listening: None,
        };
        tokio::select! {
            result = &mut bound.task => {
                result??;
                Err("HTTPS listener stopped.".into())
            }
            address = bound.handle.listening() => {
                if address == Some(addr) {
                    Ok(bound)
                } else {
                    Err("Cannot start the HTTPS listener.".into())
                }
            }
        }
    }

    pub fn publish(&mut self, listening: &ListenerAddress) {
        self.listening = Some(listening.clone());
        listening.send_replace(Some(self.addr));
    }

    fn withdraw(&mut self) {
        if let Some(listening) = self.listening.take() {
            listening.send_replace(None);
        }
    }

    pub async fn shutdown(listener: &mut Option<Self>) {
        if let Some(mut bound) = listener.take() {
            bound.withdraw();
            bound.handle.shutdown();
            // next() may have already consumed the completed task's result.
            if !bound.task.is_finished() {
                let _ = (&mut bound.task).await;
            }
        }
    }

    pub fn renew(&mut self, dir: &Path) -> Result<(), Error> {
        if SystemTime::now() >= self.refresh_at {
            let identity = identity::load(dir, self.addr.ip())
                .map_err(|error| format!("Cannot renew the receiver certificate: {error}"))?;
            *self.tls.certificate.lock().unwrap() = Arc::new(Certificate::new(&identity)?);
            self.refresh_at = identity.refresh_at;
            self.endpoint.issuer_fingerprint = identity.fingerprint;
            self.endpoint.issuer_cert = identity.issuer_cert;
        }
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Incoming, Error> {
        tokio::select! {
            result = &mut self.task => {
                result??;
                Err("HTTPS listener stopped.".into())
            }
            socket = self.requests.recv() => socket.ok_or_else(|| "HTTPS listener closed.".into()),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.withdraw();
        self.handle.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Input, admit_request, respond, retire_stale};
    use super::*;
    use crate::capture::{AccessPolicy, Session};
    use crate::server::pairing::CastRequest;

    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpSocket;
    #[cfg(target_os = "linux")]
    use tokio::time::Instant;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame, FrameHeader,
        coding::{Data, OpCode},
    };
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    use crate::pairing::{ClientMessage, Reply};
    use crate::settings::Pin;

    type Browser = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

    async fn browser(
        listener: &Listener,
        route: &str,
        origin: &str,
        source: Ipv4Addr,
    ) -> Result<Browser, Error> {
        signaling(listener, route, Some(origin), source).await
    }

    async fn signaling(
        listener: &Listener,
        route: &str,
        origin: Option<&str>,
        source: Ipv4Addr,
    ) -> Result<Browser, Error> {
        signaling_with(
            listener,
            route,
            origin,
            source,
            Some("softscreen.v2, softscreen.v1"),
        )
        .await
    }

    async fn signaling_with(
        listener: &Listener,
        route: &str,
        origin: Option<&str>,
        source: Ipv4Addr,
        protocols: Option<&str>,
    ) -> Result<Browser, Error> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(listener.endpoint.issuer_cert.clone())?;
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let tcp = TcpSocket::new_v4()?;
        tcp.bind((source, 0).into())?;
        let stream = tcp.connect(listener.addr).await?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(
                rustls::pki_types::ServerName::from(listener.addr.ip()),
                stream,
            )
            .await?;
        let mut request = format!("wss://{}{route}", listener.addr).into_client_request()?;
        let headers = request.headers_mut();
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse()?);
        }
        headers.insert("X-Forwarded-For", "192.0.2.10".parse()?);
        if let Some(protocols) = protocols {
            headers.insert(header::SEC_WEBSOCKET_PROTOCOL, protocols.parse()?);
        }
        let (mut socket, response) = tokio_tungstenite::client_async(request, tls).await?;
        assert_eq!(
            response.headers()[header::SEC_WEBSOCKET_PROTOCOL],
            "softscreen.v1"
        );
        browser_send(
            &mut socket,
            ClientMessage::Hello {
                app_version: pairing::app_version(),
            },
        )
        .await;
        Ok(socket)
    }

    async fn browser_send(browser: &mut Browser, message: ClientMessage) {
        browser
            .send(Message::text(serde_json::to_string(&message).unwrap()))
            .await
            .unwrap();
    }

    async fn browser_reply(browser: &mut Browser) -> Reply {
        let frame = browser.next().await.unwrap().unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    fn browser_offer() -> String {
        let fingerprint = ["AB"; 32].join(":");
        format!(
            "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
            a=ice-ufrag:test\r\na=ice-pwd:exampleOnlyPassword01234\r\n\
            a=fingerprint:sha-256 {fingerprint}\r\na=setup:actpass\r\n\
            m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n\
            a=mid:screen\r\na=sendonly\r\na=rtcp-mux\r\na=rtpmap:96 VP8/90000\r\n"
        )
    }

    async fn browser_request(
        browser: &mut Browser,
        listener: &mut Listener,
        sdp: String,
    ) -> CastRequest {
        browser_send(
            browser,
            ClientMessage::Request {
                media_version: 1,
                sdp,
            },
        )
        .await;
        let Incoming::Request(request) = listener.next().await.unwrap() else {
            panic!("expected a browser request");
        };
        request
    }

    async fn browser_policy(browser: &mut Browser, expected_pin: bool) -> pairing::Secret {
        let Reply::Policy {
            require_pin,
            challenge: Some(challenge),
            version: 1,
            ..
        } = browser_reply(browser).await
        else {
            panic!("expected browser policy and challenge");
        };
        assert_eq!(require_pin, expected_pin);
        pairing::parse_secret(&challenge).unwrap()
    }

    async fn paired_browser(listener: &Listener) -> Browser {
        let mut sender = browser(
            listener,
            "/session",
            &listener.endpoint.url,
            Ipv4Addr::LOCALHOST,
        )
        .await
        .unwrap();
        browser_policy(&mut sender, false).await;
        browser_send(&mut sender, ClientMessage::Pair { pin: None }).await;
        assert!(matches!(
            browser_reply(&mut sender).await,
            Reply::Paired { require_pin: false }
        ));
        sender
    }

    async fn advance_browser_idle(browser: &mut Browser) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(360)).await;
        tokio::time::resume();
        assert!(matches!(
            timeout(Duration::from_secs(2), browser.next()).await,
            Ok(Some(Ok(Message::Ping(_))))
        ));
        browser.flush().await.unwrap();
    }

    async fn native_socket(listener: &Listener, require_pin: bool) -> Browser {
        let mut socket = signaling(listener, "/native-session", None, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert!(matches!(
            browser_reply(&mut socket).await,
            Reply::Policy { require_pin: actual, challenge: None, version: 1, .. } if actual == require_pin
        ));
        socket
    }

    async fn native_admission(listener: &Listener) -> (Browser, String) {
        let mut socket = native_socket(listener, false).await;
        browser_send(&mut socket, ClientMessage::Open {}).await;
        let Reply::Admitted { admission } = browser_reply(&mut socket).await else {
            panic!("expected a native admission");
        };
        (socket, admission)
    }

    async fn signaling_closed(socket: &mut Browser) {
        let frame = timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap();
        assert!(matches!(frame, None | Some(Err(_) | Ok(Message::Close(_)))));
    }

    async fn normal_close(socket: &mut Browser) {
        let frame = timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap();
        assert!(matches!(
            frame,
            Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1000 && frame.reason.is_empty()
        ));
    }

    #[tokio::test]
    async fn browser_signaling_enforces_the_utf8_message_limit_and_text_framing() {
        timeout(Duration::from_secs(5), async {
            let dir = tempfile::tempdir().unwrap();
            let ip = Ipv4Addr::LOCALHOST;
            let mut listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
                .await
                .unwrap();
            let limit = 128 * 1024;
            let empty_request = ClientMessage::Request {
                media_version: 1,
                sdp: String::new(),
            };
            let padding = limit - serde_json::to_string(&empty_request).unwrap().len();
            let sdp = "\u{e9}".repeat(padding / 2) + &"x".repeat(padding % 2);
            let request = serde_json::to_string(&ClientMessage::Request {
                media_version: 1,
                sdp: sdp.clone(),
            })
            .unwrap();
            assert_eq!(request.len(), limit);

            for (frames, rejection) in [
                (vec![Message::text(request.clone())], None),
                (
                    vec![
                        Message::Frame(Frame::message(
                            request.into_bytes(),
                            OpCode::Data(Data::Text),
                            false,
                        )),
                        Message::Frame(Frame::message(
                            vec![b' '],
                            OpCode::Data(Data::Continue),
                            true,
                        )),
                    ],
                    Some("Invalid signaling message."),
                ),
                (
                    vec![Message::Frame(Frame::message(
                        vec![0xff],
                        OpCode::Data(Data::Text),
                        true,
                    ))],
                    Some("Invalid signaling message."),
                ),
                (
                    vec![Message::Binary(b"{}".to_vec().into())],
                    Some("Expected a JSON text message."),
                ),
                (
                    vec![Message::text(r#"{"type":"request"}"#)],
                    Some("Invalid signaling message."),
                ),
                (
                    vec![Message::text(
                        r#"{"type":"offer","media_version":1,"sdp":"v=0"}"#,
                    )],
                    Some("Expected a cast request."),
                ),
            ] {
                let mut sender = paired_browser(&listener).await;
                for frame in frames {
                    sender.feed(frame).await.unwrap();
                }
                sender.flush().await.unwrap();
                if let Some(expected) = rejection {
                    assert!(matches!(
                        browser_reply(&mut sender).await,
                        Reply::Error { code, message } if code == "generic" && message == expected
                    ));
                    normal_close(&mut sender).await;
                    assert!(matches!(
                        listener.requests.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                } else {
                    let Incoming::Request(request) = listener.next().await.unwrap() else {
                        panic!("expected a browser request");
                    };
                    assert_eq!(
                        request.sdp.as_ref().map(|(_, s)| s.as_str()),
                        Some(sdp.as_str())
                    );
                }
            }

            // The receiver checks the frame size before reading its payload.
            let mut sender = paired_browser(&listener).await;
            let mut header = Vec::new();
            FrameHeader {
                opcode: OpCode::Data(Data::Text),
                mask: Some([0; 4]),
                ..Default::default()
            }
            .format((limit + 1) as u64, &mut header)
            .unwrap();
            sender.get_mut().write_all(&header).await.unwrap();
            sender.get_mut().flush().await.unwrap();
            assert!(matches!(
                browser_reply(&mut sender).await,
                Reply::Error { code, message }
                    if code == "generic" && message == "Invalid signaling message."
            ));
            normal_close(&mut sender).await;
            assert!(matches!(
                listener.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            Listener::shutdown(&mut Some(listener)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn terminal_close_waits_two_seconds_for_a_browser_or_native_client() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let mut listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
            .await
            .unwrap();

        for native in [false, true] {
            let (mut sender, mut request) = timeout(Duration::from_secs(5), async {
                if native {
                    let (_owner, admission) = native_admission(&listener).await;
                    let mut sender = native_socket(&listener, false).await;
                    browser_send(&mut sender, ClientMessage::Begin { admission }).await;
                    let Incoming::Request(request) = listener.next().await.unwrap() else {
                        panic!("expected a native request");
                    };
                    (sender, request)
                } else {
                    let mut sender = paired_browser(&listener).await;
                    let request =
                        browser_request(&mut sender, &mut listener, browser_offer()).await;
                    (sender, request)
                }
            })
            .await
            .unwrap();
            assert_eq!(request.peer.native, native);

            tokio::time::pause();
            {
                let closing = super::super::terminal(&mut request.socket, Reply::Stopped {});
                tokio::pin!(closing);
                assert!(futures_util::poll!(&mut closing).is_pending());
                tokio::time::advance(Duration::from_millis(1999)).await;
                assert!(futures_util::poll!(&mut closing).is_pending());
                // Tokio rounds timer deadlines up to the next millisecond.
                tokio::time::advance(Duration::from_millis(2)).await;
                assert!(futures_util::poll!(&mut closing).is_ready());
            }
            tokio::time::resume();
            drop(request);

            timeout(Duration::from_secs(2), async {
                assert!(matches!(
                    browser_reply(&mut sender).await,
                    Reply::Stopped {}
                ));
                normal_close(&mut sender).await;
                // Reading through the WebSocket again would flush the queued Close echo.
                let end = sender.get_mut().read(&mut [0]).await;
                assert!(
                    matches!(end, Ok(0))
                        || end.is_err_and(|e| e.kind() == io::ErrorKind::UnexpectedEof)
                );
            })
            .await
            .unwrap();
        }
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    async fn browser_html_revalidates_and_linked_assets_are_immutable() {
        let html = asset("/".parse().unwrap()).await;
        assert_eq!(html.headers()[header::CACHE_CONTROL], "no-cache");
        let (_, index) = web::asset("/").unwrap();
        for path in str::from_utf8(index)
            .unwrap()
            .split('"')
            .filter(|s| s.starts_with("/assets/"))
        {
            let response = asset(path.parse().unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "public, max-age=31536000, immutable"
            );
        }
    }

    #[tokio::test]
    async fn upgrade_checks_origin_before_version_and_snapshots_device_limits() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let (policy, access) = tokio::sync::watch::channel(AccessPolicy::new(None));
        let mut listener = Listener::bind(ip.into(), 0, dir.path(), access)
            .await
            .unwrap();
        let origin = listener.endpoint.url.as_str();
        for (route, origin, protocols, status) in [
            ("/native-session", Some(origin), None, 403),
            ("/session", None, None, 403),
            ("/native-session", None, None, 400),
            ("/session", Some(origin), None, 400),
            (
                "/session",
                Some(origin),
                Some("softscreen.v2, softscreen.v01"),
                400,
            ),
            ("/session?v=1", Some(origin), Some("softscreen.v1"), 400),
        ] {
            let error = signaling_with(&listener, route, origin, ip, protocols)
                .await
                .unwrap_err();
            assert!(
                matches!(error.downcast_ref::<tokio_tungstenite::tungstenite::Error>(), Some(tokio_tungstenite::tungstenite::Error::Http(reply)) if reply.status().as_u16() == status),
                "{route}: {error}"
            );
        }
        let media_error = &crate::media::Worker::start().init_error;
        for (limit, route, origin) in [
            (None, "/session", Some(origin)),
            (
                pairing::Resolution::new(2048, 1024),
                "/native-session",
                None,
            ),
        ] {
            policy.send_modify(|p| p.max_resolution = limit);
            let mut socket = signaling(&listener, route, origin, ip).await.unwrap();
            let Reply::Policy {
                version,
                challenge,
                media,
                app_version,
                ..
            } = browser_reply(&mut socket).await
            else {
                panic!("expected a policy")
            };
            assert_eq!(version, 1);
            assert_eq!(app_version, pairing::app_version());
            assert_eq!(challenge.is_some(), origin.is_some());
            if media_error.is_some() {
                assert!(media.is_empty());
            } else {
                assert_eq!(media[0].max_resolution, limit);
                let receive_codecs = &media[0].receive_codecs;
                assert_eq!(receive_codecs.video, ["vp8"]);
                assert_eq!(receive_codecs.audio, ["opus"]);
            }
        }
        if let Some(error) = media_error {
            let mut sender = browser(&listener, "/session", &listener.endpoint.url, ip)
                .await
                .unwrap();
            browser_policy(&mut sender, false).await;
            browser_send(&mut sender, ClientMessage::Pair { pin: None }).await;
            assert!(matches!(
                browser_reply(&mut sender).await,
                Reply::Paired { .. }
            ));
            let request = browser_request(&mut sender, &mut listener, browser_offer()).await;
            let mut client = None;
            let snapshot = *policy.borrow();
            assert!(
                admit_request(&mut client, &mut 0, &mut None, snapshot, request)
                    .await
                    .is_none()
            );
            assert!(client.is_none());
            assert!(
                matches!(browser_reply(&mut sender).await, Reply::Error { code, message } if code == "generic" && &message == error)
            );
            let (_lease, admission) = native_admission(&listener).await;
            let mut sender = native_socket(&listener, false).await;
            browser_send(&mut sender, ClientMessage::Begin { admission }).await;
            let Incoming::Request(request) = listener.next().await.unwrap() else {
                panic!("expected begin");
            };
            let mut client = None;
            let snapshot = *policy.borrow();
            let outcome = admit_request(&mut client, &mut 0, &mut None, snapshot, request).await;
            assert!(outcome.is_none() && client.is_none());
            assert!(
                matches!(browser_reply(&mut sender).await, Reply::Error { code, message } if code == "generic" && &message == error)
            );
        }
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    async fn a_full_queue_consumes_begin_admissions_and_refuses_resume() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
            .await
            .unwrap();
        for _ in 0..listener.requests.max_capacity() {
            let (mut lease, admission) = native_admission(&listener).await;
            let mut sender = native_socket(&listener, false).await;
            browser_send(&mut sender, ClientMessage::Begin { admission }).await;
            signaling_closed(&mut lease).await;
        }
        let (mut lease, admission) = native_admission(&listener).await;
        let mut sender = native_socket(&listener, false).await;
        browser_send(
            &mut sender,
            ClientMessage::Begin {
                admission: admission.clone(),
            },
        )
        .await;
        assert!(
            matches!(browser_reply(&mut sender).await, Reply::Busy { reason } if reason == "request_queue_full")
        );
        signaling_closed(&mut lease).await;

        let mut replay = native_socket(&listener, false).await;
        browser_send(&mut replay, ClientMessage::Begin { admission }).await;
        assert!(
            matches!(browser_reply(&mut replay).await, Reply::Error { code, .. } if code == "invalid_admission")
        );

        let mut paired = browser(&listener, "/session", &listener.endpoint.url, ip)
            .await
            .unwrap();
        browser_policy(&mut paired, false).await;
        browser_send(&mut paired, ClientMessage::Pair { pin: None }).await;
        assert!(matches!(
            browser_reply(&mut paired).await,
            Reply::Paired { .. }
        ));
        browser_send(
            &mut paired,
            ClientMessage::Request {
                media_version: 1,
                sdp: "malformed".into(),
            },
        )
        .await;
        assert!(
            matches!(browser_reply(&mut paired).await, Reply::Busy { reason } if reason == "request_queue_full")
        );

        let mut candidate = native_socket(&listener, false).await;
        browser_send(
            &mut candidate,
            ClientMessage::Resume {
                proof: "00".repeat(32),
            },
        )
        .await;
        assert!(
            matches!(browser_reply(&mut candidate).await, Reply::Busy { reason } if reason == "request_queue_full")
        );
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    async fn native_admission_stays_open_across_source_selection_and_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let (policy, access) = tokio::sync::watch::channel(AccessPolicy::new(None));
        let mut listener = Listener::bind(Ipv4Addr::LOCALHOST.into(), 0, dir.path(), access)
            .await
            .unwrap();
        let (mut issued, admission) = native_admission(&listener).await;
        advance_browser_idle(&mut issued).await;
        let mut sender = native_socket(&listener, false).await;
        browser_send(
            &mut sender,
            ClientMessage::Begin {
                admission: admission.clone(),
            },
        )
        .await;
        let request = timeout(Duration::from_secs(2), listener.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(request, Incoming::Request(_)));
        signaling_closed(&mut issued).await;

        let mut replay = native_socket(&listener, false).await;
        browser_send(&mut replay, ClientMessage::Begin { admission }).await;
        assert!(matches!(
            browser_reply(&mut replay).await,
            Reply::Error { code, .. } if code == "invalid_admission"
        ));
        normal_close(&mut replay).await;

        for close in [
            Message::Close(None),
            Message::text(serde_json::to_string(&ClientMessage::Stop {}).unwrap()),
        ] {
            let (mut issued, admission) = native_admission(&listener).await;
            let sent_stop = close.is_text();
            issued.send(close).await.unwrap();
            if sent_stop {
                assert!(
                    matches!(browser_reply(&mut issued).await, Reply::Error { code, .. } if code == "generic")
                );
            }
            signaling_closed(&mut issued).await;
            let mut abandoned = native_socket(&listener, false).await;
            browser_send(&mut abandoned, ClientMessage::Begin { admission }).await;
            assert!(matches!(
                browser_reply(&mut abandoned).await,
                Reply::Error { code, .. } if code == "invalid_admission"
            ));
        }

        let (mut issued, admission) = native_admission(&listener).await;
        policy.send_modify(|policy| assert!(policy.set_pin(Pin::parse("012345"))));
        signaling_closed(&mut issued).await;
        let mut stale = native_socket(&listener, true).await;
        browser_send(&mut stale, ClientMessage::Begin { admission }).await;
        assert!(matches!(
            browser_reply(&mut stale).await,
            Reply::Error { code, .. } if code == "invalid_admission"
        ));
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    async fn queued_input_leaves_the_receiver_free_before_a_grant() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let mut listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
            .await
            .unwrap();
        let origin = listener.endpoint.url.clone();
        let mut client = None;
        let policy = AccessPolicy::new(None);
        let mut last_id = 0;
        for queued in [
            None,
            Some(ClientMessage::Stop {}),
            Some(ClientMessage::Ice {
                mline: 0,
                candidate: String::new(),
            }),
        ] {
            let mut sender = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut sender, false).await;
            browser_send(&mut sender, ClientMessage::Pair { pin: None }).await;
            assert!(matches!(
                browser_reply(&mut sender).await,
                Reply::Paired { require_pin: false }
            ));
            let request = ClientMessage::Request {
                media_version: 1,
                sdp: browser_offer(),
            };
            sender
                .feed(Message::text(serde_json::to_string(&request).unwrap()))
                .await
                .unwrap();
            let frame = match &queued {
                Some(message) => Message::text(serde_json::to_string(message).unwrap()),
                None => Message::Close(None),
            };
            sender.send(frame).await.unwrap();
            let Incoming::Request(request) = listener.next().await.unwrap() else {
                panic!("expected a browser request");
            };
            assert!(
                admit_request(&mut client, &mut last_id, &mut None, policy, request)
                    .await
                    .is_none()
            );
            assert!(client.is_none());
            assert_eq!(last_id, 0);
            match queued {
                Some(ClientMessage::Stop {}) => {
                    assert!(matches!(
                        browser_reply(&mut sender).await,
                        Reply::Stopped {}
                    ));
                }
                Some(_) => {
                    assert!(
                        matches!(browser_reply(&mut sender).await, Reply::Error { code, .. } if code == "generic")
                    );
                }
                None => (),
            }
        }

        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_failed_grant_write_leaves_no_offer_or_occupied_slot() {
        use std::net::Shutdown;
        use std::os::fd::AsFd;

        use axum::serve::ListenerExt;
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (transport, mut accepted) = mpsc::unbounded_channel();
            let listener = listener.tap_io(move |stream| {
                let socket = std::net::TcpStream::from(stream.as_fd().try_clone_to_owned().unwrap());
                transport.send(socket).unwrap();
            });
            let (upgrades, mut sockets) = mpsc::channel(1);
            let router = Router::new()
                .route(
                    "/session",
                    get(|State(upgrades): State<mpsc::Sender<Socket>>, ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |socket| async move {
                            let _ = upgrades.send(Socket::new(socket)).await;
                        })
                    }),
                )
                .with_state(upgrades);
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let stream = TcpStream::connect(addr).await.unwrap();
            let (_sender, _) = tokio_tungstenite::client_async(format!("ws://{addr}/session"), stream)
                .await
                .unwrap();
            let request = CastRequest {
                socket: sockets.recv().await.unwrap(),
                peer: super::super::Peer { issuer: Arc::from([]), native: false, version: 1 },
                revision: 0,
                sdp: Some((1,browser_offer())),
            };
            // The server can still read, so its peek finds no input before the grant write fails.
            accepted.recv().await.unwrap().shutdown(Shutdown::Write).unwrap();
            let mut client = None;
            let mut last_id = 0;
            let policy = AccessPolicy::new(None);
            let offer = admit_request(&mut client, &mut last_id, &mut None, policy, request).await;
            assert_eq!(last_id, 1);
            assert!(offer.is_none());
            assert!(client.is_none());
            server.abort();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn browser_open_room_grants_after_the_request_and_reports_busy_until_stop() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let mut listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
            .await
            .unwrap();
        let origin = listener.endpoint.url.clone();
        let mut sender = browser(&listener, "/session", &origin, ip).await.unwrap();
        browser_policy(&mut sender, false).await;
        advance_browser_idle(&mut sender).await;
        browser_send(&mut sender, ClientMessage::Pair { pin: None }).await;
        assert!(matches!(
            browser_reply(&mut sender).await,
            Reply::Paired { require_pin: false }
        ));
        advance_browser_idle(&mut sender).await;

        let mut idle = browser(&listener, "/session", &origin, ip).await.unwrap();
        browser_policy(&mut idle, false).await;
        let request = {
            let next = listener.next();
            tokio::pin!(next);
            assert!(futures_util::poll!(&mut next).is_pending());
            browser_send(
                &mut sender,
                ClientMessage::Request {
                    media_version: 1,
                    sdp: browser_offer(),
                },
            )
            .await;
            let Incoming::Request(request) = timeout(Duration::from_secs(2), next)
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("expected browser request");
            };
            request
        };
        let mut client = None;
        let mut last_id = 0;
        let policy = AccessPolicy::new(None);
        assert!(
            admit_request(&mut client, &mut last_id, &mut None, policy, request)
                .await
                .is_some()
        );
        assert!(matches!(
            browser_reply(&mut sender).await,
            Reply::Granted { .. }
        ));
        assert_eq!(
            client.as_ref().unwrap().request.session(),
            Session::Active(1)
        );

        let active = client.as_mut().unwrap();
        assert!(matches!(
            active.request.phase,
            super::super::Phase::Connecting(_)
        ));
        for unexpected in [
            ClientMessage::Offer {
                media_version: 1,
                sdp: browser_offer(),
                proof: None,
            },
            ClientMessage::Request {
                media_version: 1,
                sdp: browser_offer(),
            },
        ] {
            assert!(
                active
                    .message(Input::Wire(unexpected), &policy, |_, _| unreachable!())
                    .is_err()
            );
        }
        for signal in [
            crate::media::Signal::Answer(1, "answer".into()),
            crate::media::Signal::Ice {
                mline: 0,
                candidate: String::new(),
            },
        ] {
            let reply = client.as_mut().unwrap().media_signal(signal).unwrap();
            respond(&mut client, &mut None, reply).await;
        }
        assert!(matches!(
            browser_reply(&mut sender).await,
            Reply::Answer { proof: None, .. }
        ));
        assert!(
            matches!(browser_reply(&mut sender).await, Reply::Ice {mline: 0, candidate} if candidate.is_empty())
        );

        client
            .as_mut()
            .unwrap()
            .media_signal(crate::media::Signal::Connected);
        for (media_version, sdp) in [
            (2, browser_offer()),
            (1, browser_offer().replace("VP8", "VP9")),
        ] {
            browser_send(
                &mut sender,
                ClientMessage::Offer {
                    media_version,
                    sdp,
                    proof: None,
                },
            )
            .await;
            let active = client.as_mut().unwrap();
            let input = timeout(Duration::from_secs(2), active.next())
                .await
                .unwrap()
                .unwrap();
            let reply = active
                .message(input, &policy, |_, _| unreachable!())
                .unwrap()
                .unwrap();
            respond(&mut client, &mut None, reply).await;
            assert!(matches!(
                browser_reply(&mut sender).await,
                Reply::Rejected {}
            ));
            assert_eq!(
                client.as_ref().unwrap().request.session(),
                Session::Active(1)
            );
        }

        for sdp in ["malformed".into(), browser_offer().replace("VP8", "VP9")] {
            let mut challenger = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut challenger, false).await;
            browser_send(&mut challenger, ClientMessage::Pair { pin: None }).await;
            assert!(matches!(
                browser_reply(&mut challenger).await,
                Reply::Paired { require_pin: false }
            ));
            let request = browser_request(&mut challenger, &mut listener, sdp).await;
            let mut display = Some("Incumbent".to_owned());
            assert!(
                admit_request(&mut client, &mut last_id, &mut display, policy, request)
                    .await
                    .is_none()
            );
            assert_eq!(display.as_deref(), Some("Incumbent"));
            assert!(
                matches!(browser_reply(&mut challenger).await, Reply::Busy { reason } if reason == "active_session")
            );
        }
        let active = client.as_mut().unwrap();
        assert_eq!(active.request.session(), Session::Active(1));
        assert!(
            active
                .media_signal(crate::media::Signal::TransportLost)
                .is_none()
        );
        browser_send(&mut sender, ClientMessage::Stop {}).await;
        let input = timeout(Duration::from_secs(2), active.next())
            .await
            .unwrap()
            .unwrap();
        let stopped = active
            .message(input, &policy, |_, _| unreachable!())
            .unwrap()
            .unwrap();
        assert!(matches!(stopped, Reply::Stopped {}));
        respond(&mut client, &mut None, stopped).await;
        assert!(matches!(
            browser_reply(&mut sender).await,
            Reply::Stopped {}
        ));
        assert!(client.is_none());

        Listener::shutdown(&mut Some(listener)).await;
        let frame = timeout(Duration::from_secs(2), idle.next()).await.unwrap();
        assert!(matches!(frame, None | Some(Err(_) | Ok(Message::Close(_)))));
    }

    #[tokio::test]
    async fn an_incompatible_offer_releases_the_receiver_before_the_error_is_read() {
        use crate::media::INCOMPATIBLE_CAST;

        timeout(Duration::from_secs(5), async {
            let dir = tempfile::tempdir().unwrap();
            let ip = Ipv4Addr::LOCALHOST;
            let mut listener = Listener::bind(ip.into(), 0, dir.path(), open_room())
                .await
                .unwrap();
            let mut client = None;
            let mut last_id = 0;
            let mut error = None;
            let policy = AccessPolicy::new(None);
            let mut malformed = paired_browser(&listener).await;
            let mut first = paired_browser(&listener).await;
            let mut next = paired_browser(&listener).await;
            let sdp = browser_offer().replace("a=setup:actpass\r\n", "");
            let request = browser_request(&mut malformed, &mut listener, sdp).await;
            let offer = admit_request(&mut client, &mut last_id, &mut error, policy, request).await;
            assert!(offer.is_none());
            assert!(matches!(
                browser_reply(&mut malformed).await,
                Reply::Error { code, .. } if code == "generic"
            ));
            assert!(client.is_none());
            let incompatible = browser_offer().replace("VP8", "VP9");
            let request = browser_request(&mut first, &mut listener, incompatible).await;
            let offer = admit_request(&mut client, &mut last_id, &mut error, policy, request).await;
            browser_send(&mut first, ClientMessage::Ice { mline: 0, candidate: String::new() }).await;
            assert!(offer.is_none());
            assert!(client.is_none());
            assert_eq!(error.as_deref(), Some(INCOMPATIBLE_CAST));

            let request = browser_request(&mut next, &mut listener, browser_offer()).await;
            let offer = admit_request(&mut client, &mut last_id, &mut error, policy, request).await;
            assert!(offer.is_some());
            assert!(matches!(browser_reply(&mut next).await, Reply::Granted { .. }));
            assert_eq!(client.as_ref().unwrap().request.session(), Session::Active(1));
            assert!(matches!(
                browser_reply(&mut first).await,
                Reply::Error { code, message } if code == "incompatible_format" && message == INCOMPATIBLE_CAST
            ));
            normal_close(&mut first).await;
            Listener::shutdown(&mut Some(listener)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn browser_access_changes_revoke_admission_and_initial_grants() {
        timeout(Duration::from_secs(8), async {
            let dir = tempfile::tempdir().unwrap();
            let (policy, mut access) = tokio::sync::watch::channel(AccessPolicy::new(None));
            let ip = Ipv4Addr::LOCALHOST;
            let mut listener = Listener::bind(ip.into(), 0, dir.path(), access.clone())
                .await
                .unwrap();
            let origin = listener.endpoint.url.clone();
            let mut paired = browser(&listener, "/session", &origin, ip).await.unwrap();
            let mut requesting = browser(&listener, "/session", &origin, ip).await.unwrap();
            for browser in [&mut paired, &mut requesting] {
                browser_policy(browser, false).await;
                browser_send(browser, ClientMessage::Pair { pin: None }).await;
                assert!(matches!(browser_reply(browser).await, Reply::Paired { .. }));
            }
            let request = browser_request(&mut requesting, &mut listener, browser_offer()).await;
            policy.send_modify(|policy| assert!(policy.set_pin(Pin::parse("012345"))));
            let mut client = None;
            let mut last_id = 0;
            let snapshot = *access.borrow();
            assert!(
                admit_request(&mut client, &mut last_id, &mut None, snapshot, request)
                    .await
                    .is_none()
            );
            assert!(client.is_none());
            for browser in [&mut paired, &mut requesting] {
                assert!(matches!(
                    browser_reply(browser).await,
                    Reply::AccessChanged {}
                ));
                assert!(matches!(
                    browser.next().await,
                    None | Some(Err(_) | Ok(Message::Close(_)))
                ));
            }

            let mut fresh = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut fresh, true).await;
            browser_send(&mut fresh, ClientMessage::Pair { pin: None }).await;
            assert!(matches!(
                browser_reply(&mut fresh).await,
                Reply::PinRequired {}
            ));
            browser_send(
                &mut fresh,
                ClientMessage::Pair {
                    pin: Some("012345".into()),
                },
            )
            .await;
            assert!(matches!(
                browser_reply(&mut fresh).await,
                Reply::Paired {
                    require_pin: true,
                    ..
                }
            ));
            let request = browser_request(&mut fresh, &mut listener, browser_offer()).await;
            let revision = request.revision;
            assert_eq!(revision, access.borrow().revision());
            let snapshot = *access.borrow();
            assert!(
                admit_request(&mut client, &mut last_id, &mut None, snapshot, request)
                    .await
                    .is_some()
            );
            assert!(matches!(
                browser_reply(&mut fresh).await,
                Reply::Granted { .. }
            ));
            assert_eq!(
                client.as_ref().unwrap().request.session(),
                Session::Active(1)
            );
            policy.send_modify(|policy| assert!(policy.set_pin(None)));
            super::super::pairing::access_changed(&mut access, revision).await;
            let initial = client.as_mut().unwrap();
            assert!(matches!(
                initial
                    .message(
                        Input::Media(crate::media::Signal::Connected),
                        &access.borrow(),
                        |_, _| unreachable!()
                    )
                    .unwrap(),
                Some(Reply::AccessChanged {})
            ));
            assert!(!initial.established);
            retire_stale(&mut client, &access.borrow());
            assert!(client.is_none());
            assert!(matches!(
                browser_reply(&mut fresh).await,
                Reply::AccessChanged {}
            ));
            signaling_closed(&mut fresh).await;
            Listener::shutdown(&mut Some(listener)).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn browser_pairs_on_its_https_origin_and_authenticates_the_resumed_offer() {
        let mut active = timeout(Duration::from_secs(8), async {
            let dir = tempfile::tempdir().unwrap();
            let policy = AccessPolicy::new(Pin::parse("012345"));
            let (live_policy, access) = tokio::sync::watch::channel(policy);
            let ip = Ipv4Addr::LOCALHOST;
            let mut listener = Listener::bind(ip.into(), 0, dir.path(), access.clone())
                .await
                .unwrap();
            let origin = listener.endpoint.url.clone();
            assert!(
                browser(&listener, "/session", "https://example.test", ip)
                    .await
                    .is_err()
            );
            assert!(
                browser(&listener, "/native-session", &origin, ip)
                    .await
                    .is_err()
            );

            let mut early = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut early, true).await;
            browser_send(
                &mut early,
                ClientMessage::Request {
                    media_version: 1,
                    sdp: browser_offer(),
                },
            )
            .await;
            assert!(matches!(
                browser_reply(&mut early).await,
                Reply::Error { .. }
            ));
            assert!(
                timeout(Duration::from_millis(30), listener.next())
                    .await
                    .is_err()
            );

            let mut first = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut first, true).await;
            browser_send(&mut first, ClientMessage::Pair { pin: None }).await;
            assert!(matches!(
                browser_reply(&mut first).await,
                Reply::PinRequired {}
            ));
            browser_send(
                &mut first,
                ClientMessage::Pair {
                    pin: Some("999999".into()),
                },
            )
            .await;
            assert!(matches!(
                browser_reply(&mut first).await,
                Reply::WrongPin {}
            ));
            assert!(
                timeout(Duration::from_millis(30), listener.next())
                    .await
                    .is_err()
            );
            browser_send(
                &mut first,
                ClientMessage::Pair {
                    pin: Some("012345".into()),
                },
            )
            .await;
            let Reply::Paired { require_pin: true } = browser_reply(&mut first).await else {
                panic!("expected successful browser pairing");
            };
            assert!(
                timeout(Duration::from_millis(30), listener.next())
                    .await
                    .is_err()
            );
            let request = browser_request(&mut first, &mut listener, browser_offer()).await;
            let mut client = None;
            let mut last_id = 0;
            assert!(
                admit_request(&mut client, &mut last_id, &mut None, policy, request)
                    .await
                    .is_some()
            );
            let mut active = client.unwrap();
            assert_eq!(active.request.session(), Session::Active(1));
            let Reply::Granted { resume_key: resume } = browser_reply(&mut first).await else {
                panic!("expected browser grant with resume key");
            };
            let resume = pairing::parse_secret(&resume).unwrap();
            assert!(matches!(
                active.request.phase,
                super::super::Phase::Connecting(_)
            ));
            assert!(
                active
                    .media_signal(crate::media::Signal::Connected)
                    .is_none()
            );
            live_policy.send_modify(|policy| assert!(policy.set_pin(Pin::parse("012346"))));
            assert_eq!(active.setup_revision(), None);
            let mut client = Some(active);
            retire_stale(&mut client, &access.borrow());
            let mut active = client.unwrap();
            active.recover();

            let mut fresh = browser(&listener, "/session", &origin, ip).await.unwrap();
            let challenge = browser_policy(&mut fresh, true).await;
            browser_send(
                &mut fresh,
                ClientMessage::Resume {
                    proof: pairing::mac(&resume, &pairing::proof_context(1, &challenge, 0, None)),
                },
            )
            .await;
            let Incoming::Resume {
                socket,
                peer,
                context,
                proof,
            } = listener.next().await.unwrap()
            else {
                panic!("expected resumed browser request");
            };
            let mut socket = Some(socket);
            let other_challenge = pairing::random().unwrap();
            let unrelated = pairing::parse_secret(&pairing::mac(
                &resume,
                &pairing::proof_context(1, &other_challenge, 0, None),
            ))
            .unwrap();
            assert!(
                active
                    .reattach(&mut socket, &peer, context.clone(), &unrelated)
                    .is_none()
            );
            let different_issuer = super::super::Peer {
                issuer: Arc::from([0]),
                native: false,
                version: 1,
            };
            assert!(
                active
                    .reattach(&mut socket, &different_issuer, context.clone(), &proof)
                    .is_none()
            );
            let resumed = active
                .reattach(&mut socket, &peer, context, &proof)
                .unwrap();
            assert!(super::super::send(active.socket.as_mut().unwrap(), resumed).await);
            let Reply::Resumed { proof } = browser_reply(&mut fresh).await else {
                panic!("expected browser receiver proof");
            };
            assert!(pairing::verify_mac(
                &resume,
                &pairing::proof_context(1, &challenge, 1, None),
                &pairing::parse_secret(&proof).unwrap()
            ));

            let offer = "v=0
a=fingerprint:sha-256 00:01
";
            let proof = pairing::mac(
                &resume,
                &pairing::proof_context(1, &challenge, 2, Some((1, offer))),
            );
            assert!(active.verify_offer(1, offer, Some(&proof)).is_ok());
            assert!(active.verify_offer(1, offer, None).is_err());
            assert!(active.verify_offer(2, offer, Some(&proof)).is_err());
            assert!(
                active
                    .verify_offer(1, &offer.replace("00:01", "00:02"), Some(&proof))
                    .is_err()
            );
            assert!(matches!(
                active.media_signal(crate::media::Signal::Error("Decoder failed".into())),
                Some(Reply::Error { .. })
            ));
            assert!(matches!(
                active.media_signal(crate::media::Signal::Closed),
                Some(Reply::Stopped {})
            ));
            assert!(active.socket.is_some());

            Listener::shutdown(&mut Some(listener)).await;
            active
        })
        .await
        .unwrap();
        tokio::time::pause();
        let deadline = active.recovery.unwrap();
        tokio::time::advance(pairing::RECOVERY / 2).await;
        active.recover();
        assert_eq!(active.recovery, Some(deadline));
        tokio::time::advance(pairing::RECOVERY / 2).await;
        assert!(matches!(
            active
                .message(
                    Input::Media(crate::media::Signal::Connected),
                    &AccessPolicy::new(None),
                    |_, _| unreachable!()
                )
                .unwrap(),
            Some(Reply::Error { .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pin_checks_pace_the_actual_tcp_source_without_blocking_another_ip() {
        timeout(Duration::from_secs(8), async {
            let dir = tempfile::tempdir().unwrap();
            let policy = AccessPolicy::new(Pin::parse("012345"));
            let access = tokio::sync::watch::channel(policy).1;
            let ip = Ipv4Addr::LOCALHOST;
            let listener = Listener::bind(ip.into(), 0, dir.path(), access)
                .await
                .unwrap();
            let origin = listener.endpoint.url.clone();

            let crate::sender::Pairing::PinRequired(challenge) =
                crate::sender::pair(&origin).await.unwrap()
            else {
                panic!("expected a PIN challenge");
            };
            assert!(matches!(
                challenge.verify("999999").await,
                Err(crate::sender::PairError::WrongPin),
            ));
            let start = Instant::now();
            let mut first = browser(&listener, "/session", &origin, ip).await.unwrap();
            browser_policy(&mut first, true).await;
            browser_send(
                &mut first,
                ClientMessage::Pair {
                    pin: Some("012345".into()),
                },
            )
            .await;
            assert!(
                timeout(Duration::from_millis(50), browser_reply(&mut first))
                    .await
                    .is_err()
            );

            let mut second = browser(&listener, "/session", &origin, Ipv4Addr::new(127, 0, 0, 2))
                .await
                .unwrap();
            browser_policy(&mut second, true).await;
            browser_send(
                &mut second,
                ClientMessage::Pair {
                    pin: Some("012345".into()),
                },
            )
            .await;
            assert!(matches!(
                timeout(Duration::from_secs(1), browser_reply(&mut second))
                    .await
                    .unwrap(),
                Reply::Paired {
                    require_pin: true,
                    ..
                },
            ));
            assert!(matches!(
                browser_reply(&mut first).await,
                Reply::Paired {
                    require_pin: true,
                    ..
                }
            ));
            assert!(start.elapsed() >= Duration::from_millis(1700));
            Listener::shutdown(&mut Some(listener)).await;
        })
        .await
        .unwrap();
    }

    fn open_room() -> Access {
        tokio::sync::watch::channel(AccessPolicy::new(None)).1
    }

    #[tokio::test]
    async fn plain_http_redirects_to_the_bound_https_page() {
        let dir = tempfile::tempdir().unwrap();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let occupied = TcpListener::bind((ip, 0)).await.unwrap();
        let listener = Listener::bind(
            ip,
            occupied.local_addr().unwrap().port(),
            dir.path(),
            open_room(),
        )
        .await
        .unwrap();
        assert_ne!(listener.addr.port(), occupied.local_addr().unwrap().port());

        for request in [
            "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET http://other.test/session?v=1 HTTP/1.1\r\nHost: other.test\r\nOrigin: http://other.test\r\n\r\n",
        ] {
            let mut stream = TcpStream::connect(listener.addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();
            let response = String::from_utf8(response).unwrap();
            assert!(response.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"));
            assert!(response.contains(&format!("\r\nlocation: {}/\r\n", listener.endpoint.url)));
            assert!(!response.contains("<title>Softscreen</title>"));
        }

        let mut roots = rustls::RootCertStore::empty();
        roots.add(listener.endpoint.issuer_cert.clone()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let tcp = TcpStream::connect(listener.addr).await.unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(rustls::pki_types::ServerName::from(ip), tcp)
            .await
            .unwrap();
        tls.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        timeout(Duration::from_secs(2), tls.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("<title>Softscreen</title>"));
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_plain_http_request_does_not_hold_a_connection() {
        let dir = tempfile::tempdir().unwrap();
        let listener = Listener::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), 0, dir.path(), open_room())
            .await
            .unwrap();
        let mut stream = TcpStream::connect(listener.addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(15), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        Listener::shutdown(&mut Some(listener)).await;
    }

    #[tokio::test]
    async fn shutdown_releases_the_selected_port_before_rebinding() {
        let dir = tempfile::tempdir().unwrap();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let occupied = TcpListener::bind((ip, 0)).await.unwrap();
        let busy_port = occupied.local_addr().unwrap().port();
        let mut first = Listener::bind(ip, busy_port, dir.path(), open_room())
            .await
            .unwrap();
        assert_eq!(first.handle.listening().await, Some(first.addr));
        let port = first.addr.port();
        assert_ne!(port, busy_port);
        assert_eq!(first.endpoint.url, format!("https://{}", first.addr));
        let (live, advertised) = tokio::sync::watch::channel(None);
        first.publish(&live);
        assert_eq!(*advertised.borrow(), Some(first.addr));
        Listener::shutdown(&mut Some(first)).await;
        assert!(advertised.borrow().is_none());

        let resumed = Listener::bind(ip, port, dir.path(), open_room())
            .await
            .unwrap();
        assert_eq!(resumed.addr.port(), port);
        Listener::shutdown(&mut Some(resumed)).await;
    }

    #[test]
    fn refresh_keeps_an_eligible_address_until_its_interface_disappears() {
        let interface = |name: &str, ip| if_addrs::Interface {
            name: name.to_owned(),
            addr: if_addrs::IfAddr::V4(if_addrs::Ifv4Addr {
                ip,
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                prefixlen: 24,
                broadcast: None,
            }),
            index: None,
            oper_status: if_addrs::IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: name.to_owned(),
        };
        let wifi = interface("wlan0", Ipv4Addr::new(192, 0, 2, 1));
        let ethernet = interface("eth0", Ipv4Addr::new(192, 0, 2, 2));
        let current = Some(wifi.ip());
        let routed = Some(ethernet.ip());
        let mut both = vec![ethernet.clone(), wifi];
        assert_eq!(select_address(None, routed, both.clone()), routed);
        assert_eq!(select_address(current, routed, both.clone()), current);
        both[1].oper_status = if_addrs::IfOperStatus::Down;
        assert_eq!(select_address(current, routed, both), routed);
        assert_eq!(select_address(current, routed, vec![ethernet]), routed);
        assert_eq!(select_address(current, None, vec![]), None);
    }

    #[test]
    fn upgrade_requires_the_single_served_host_and_https_origin() {
        let page = Page {
            authority: "receiver.test:8443".into(),
            origin: "https://receiver.test:8443".into(),
            requests: mpsc::channel(1).0,
            pairing: Arc::new(Pairing::new(open_room())),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, page.authority.parse().unwrap());
        assert!(!same_origin(&headers, &page));
        for wrong in [
            "null",
            "http://receiver.test:8443",
            "https://receiver.test",
            "https://sender.test:8443",
        ] {
            headers.insert(header::ORIGIN, wrong.parse().unwrap());
            assert!(!same_origin(&headers, &page));
        }
        headers.insert(header::ORIGIN, page.origin.parse().unwrap());
        assert!(same_origin(&headers, &page));
        headers.append(header::ORIGIN, page.origin.parse().unwrap());
        assert!(!same_origin(&headers, &page));
        headers.insert(header::ORIGIN, page.origin.parse().unwrap());
        headers.insert(header::HOST, "sender.test:8443".parse().unwrap());
        assert!(!same_origin(&headers, &page));
    }
}
