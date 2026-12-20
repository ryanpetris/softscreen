mod auth;
mod media;
mod roots;
mod rtp;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::{Instant, interval, timeout};
use tokio_rustls::client::TlsStream;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use crate::platform::casting::{Capture, Error};
use crate::sender::Status;

type Result<T> = std::result::Result<T, Error>;

const SENDER: &str = "sender-0";
const RECEIVER: &str = "receiver-0";
const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const CONTROL: &str = "urn:x-cast:com.google.cast.receiver";
const STREAM: &str = "urn:x-cast:com.google.cast.webrtc";
const MIRROR: &str = "0F5096E8";
const INACTIVITY: Duration = Duration::from_secs(15);

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Cast needs secure random bytes.")?;
    Ok(bytes)
}

#[derive(Message)]
struct Envelope {
    #[prost(int32, required, tag = "1")]
    version: i32,
    #[prost(string, required, tag = "2")]
    source: String,
    #[prost(string, required, tag = "3")]
    destination: String,
    #[prost(string, required, tag = "4")]
    namespace: String,
    #[prost(int32, required, tag = "5")]
    payload_type: i32,
    #[prost(string, optional, tag = "6")]
    text: Option<String>,
    #[prost(bytes, optional, tag = "7")]
    binary: Option<Vec<u8>>,
}

struct Channel(Framed<TlsStream<TcpStream>, LengthDelimitedCodec>);

struct App {
    session: String,
    transport: String,
    sender: String,
}

fn application(message: &Value) -> Option<&Value> {
    message["status"]["applications"]
        .as_array()?
        .iter()
        .find(|app| app["appId"] == MIRROR)
}

impl Channel {
    async fn read(&mut self) -> Result<Envelope> {
        let bytes = self
            .0
            .next()
            .await
            .ok_or("The Cast receiver disconnected.")??;
        Ok(Envelope::decode(bytes)?)
    }

    async fn write(&mut self, envelope: Envelope) -> Result<()> {
        self.0.send(envelope.encode_to_vec().as_slice()).await?;
        Ok(())
    }

    async fn send(
        &mut self,
        source: &str,
        destination: &str,
        namespace: &str,
        message: Value,
    ) -> Result<()> {
        self.write(Envelope {
            source: source.into(),
            destination: destination.into(),
            namespace: namespace.into(),
            text: Some(message.to_string()),
            ..Default::default()
        })
        .await
    }

    async fn open(&mut self, source: &str, destination: &str) -> Result<()> {
        self.send(
            source,
            destination,
            CONNECTION,
            json!({
                "type":"CONNECT", "origin":{}, "connType":0, "userAgent":"Softscreen",
                "senderInfo":{"sdkType":2, "connectionType":1, "platform":0}
            }),
        )
        .await
    }

    async fn launch(&mut self) -> Result<App> {
        self.open(SENDER, RECEIVER).await?;
        self.send(
            SENDER,
            RECEIVER,
            CONTROL,
            json!({
                "type":"LAUNCH", "appId":MIRROR, "requestId":1, "supportedAppTypes":["WEB"]
            }),
        )
        .await?;
        loop {
            let envelope = self.read().await?;
            let body = self.process(&envelope, None).await?;
            if envelope.source == RECEIVER
                && envelope.namespace == CONTROL
                && body["type"] == "RECEIVER_STATUS"
                && body["requestId"] == 1
                && let Some(app) = application(&body)
            {
                let field = |key: &str| {
                    app[key]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .ok_or("Missing Cast application identifier.")
                };
                return Ok(App {
                    session: field("sessionId")?,
                    transport: field("transportId")?,
                    sender: format!("sender-{}", u64::from_be_bytes(random()?)),
                });
            }
        }
    }

    async fn process(&mut self, envelope: &Envelope, app: Option<&App>) -> Result<Value> {
        if envelope.payload_type != 0
            || !(envelope.destination == SENDER
                || envelope.destination == "*"
                || app.is_some_and(|a| a.sender == envelope.destination))
        {
            return Ok(Value::Null);
        }
        let body: Value =
            serde_json::from_str(envelope.text.as_deref().ok_or("Missing Cast message.")?)?;
        match (envelope.namespace.as_str(), body["type"].as_str()) {
            (HEARTBEAT, Some("PING")) => {
                self.send(SENDER, RECEIVER, HEARTBEAT, json!({"type":"PONG"}))
                    .await?
            }
            (CONNECTION, Some("CLOSE")) => {
                return Err("The receiver closed the Cast session.".into());
            }
            (CONTROL, Some("LAUNCH_ERROR" | "INVALID_REQUEST")) => {
                return Err("The receiver refused Cast mirroring.".into());
            }
            (CONTROL, Some("RECEIVER_STATUS"))
                if let Some(app) = app
                    && !application(&body).is_some_and(|a| {
                        a["sessionId"] == app.session && a["transportId"] == app.transport
                    }) =>
            {
                return Err("The Cast application stopped.".into());
            }
            _ => {}
        }
        Ok(body)
    }

    async fn negotiate(&mut self, app: &App, offer: Value) -> Result<Value> {
        self.open(&app.sender, &app.transport).await?;
        self.send(&app.sender, &app.transport, STREAM, offer)
            .await?;
        loop {
            let envelope = self.read().await?;
            let mut body = self.process(&envelope, Some(app)).await?;
            if envelope.namespace == STREAM
                && envelope.source == app.transport
                && envelope.destination == app.sender
                && body["type"] == "ANSWER"
                && body["seqNum"] == 1
            {
                if body["result"] != "ok" {
                    return Err("The receiver declined the Cast streams.".into());
                }
                return Ok(body["answer"].take());
            }
        }
    }

    async fn monitor(&mut self, app: &App) -> Result<()> {
        let mut ping = interval(Duration::from_secs(5));
        let mut last = Instant::now();
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if last.elapsed() >= INACTIVITY {
                        return Err("The Cast receiver stopped responding.".into());
                    }
                    self.send(SENDER, RECEIVER, HEARTBEAT, json!({"type":"PING"})).await?;
                }
                incoming = self.read() => {
                    let message = incoming?;
                    self.process(&message, Some(app)).await?;
                    last = Instant::now();
                }
            }
        }
    }

    async fn stop(&mut self, app: &App) -> Result<()> {
        self.send(
            SENDER,
            RECEIVER,
            CONTROL,
            json!({"type":"STOP","sessionId":app.session,"requestId":2}),
        )
        .await?;
        self.send(
            &app.sender,
            &app.transport,
            CONNECTION,
            json!({"type":"CLOSE"}),
        )
        .await?;
        self.send(SENDER, RECEIVER, CONNECTION, json!({"type":"CLOSE"}))
            .await?;
        Ok(())
    }
}

pub(super) async fn cast(
    address: SocketAddr,
    capture: Capture,
    mut stop: oneshot::Receiver<()>,
    status: impl Fn(Status),
) -> Result<()> {
    #[cfg(target_os = "linux")]
    crate::platform::send::sync_cast_capture(&capture)?;
    let Capture {
        video,
        audio,
        mut ended,
        guard,
    } = capture;
    let mut session = None;
    let sharing = async {
        status(Status::Message("Authenticating the Cast receiver.".into()));
        let mut channel = timeout(INACTIVITY, auth::connect(address)).await??;
        status(Status::Message("Starting Cast mirroring.".into()));
        let app = timeout(INACTIVITY, channel.launch()).await??;
        let (channel, app) = session.insert((channel, app));
        let mut tracks = Vec::new();
        if audio.is_some() {
            tracks.push(rtp::Track::audio()?);
        }
        tracks.push(rtp::Track::video()?);
        let streams: Vec<_> = tracks.iter().enumerate().map(|(i, t)| t.offer(i)).collect();
        let offer = json!({"type":"OFFER","seqNum":1,"offer":{"castMode":"mirroring","supportedStreams":streams}});
        let answer = timeout(INACTIVITY, channel.negotiate(app, offer)).await??;
        let profile = media::select(&mut tracks, serde_json::from_value(answer)?)?;
        let local = channel.0.get_ref().get_ref().0.local_addr()?;
        tokio::select! {
            result = channel.monitor(app) => result,
            result = media::stream(local, address, profile, tracks, video, audio, status) => result,
        }
    };
    let result = tokio::select! {
        biased;
        _ = &mut stop => Ok(()),
        reason = &mut ended => Err(match reason {
            Ok(Err(error)) => error,
            _ => "The capture source closed.".into(),
        }),
        result = sharing => result,
    };
    drop(guard);
    if let Some((mut channel, app)) = session {
        let _ = timeout(Duration::from_secs(1), channel.stop(&app)).await;
    }
    result
}
