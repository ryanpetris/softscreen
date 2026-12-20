use axum::extract::ws::{CloseFrame, Message, WebSocket, close_code};
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};

use super::Error;
use crate::capture::AccessPolicy;
use crate::pairing::Resolution;

pub(super) use crate::pairing::{ClientMessage, Reply};

const PING_INTERVAL: Duration = Duration::from_secs(15);
const PONG_TIMEOUT: Duration = Duration::from_secs(45);

pub(super) struct Socket {
    inner: WebSocket,
    deadline: Instant,
    awaiting_pong: bool,
    resolution: (Option<Resolution>, Option<Resolution>),
}

impl Socket {
    pub fn new(inner: WebSocket) -> Self {
        Self {
            inner,
            deadline: Instant::now() + PING_INTERVAL,
            awaiting_pong: false,
            resolution: (None, None),
        }
    }

    pub fn update_resolution(&mut self, policy: AccessPolicy) -> Option<Reply> {
        let resolution = (policy.display_resolution, policy.max_resolution);
        if self.resolution == resolution {
            return None;
        }
        self.resolution = resolution;
        Some(Reply::Capabilities {
            display_resolution: policy.display_resolution,
            media: crate::media::capabilities(policy.max_resolution),
        })
    }

    async fn write(&mut self, frame: Message) -> Result<(), Error> {
        timeout(Duration::from_secs(2), self.inner.send(frame)).await??;
        Ok(())
    }
}

pub(super) async fn read(socket: &mut Socket) -> Result<Option<ClientMessage>, Error> {
    loop {
        let message = match timeout_at(socket.deadline, socket.inner.recv()).await {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(_) if socket.awaiting_pong => {
                return Ok(None);
            }
            Err(_) => {
                if socket
                    .write(Message::Ping(Default::default()))
                    .await
                    .is_err()
                {
                    return Ok(None);
                }
                socket.awaiting_pong = true;
                socket.deadline = Instant::now() + PONG_TIMEOUT;
                continue;
            }
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                use tokio_tungstenite::tungstenite::Error as WsError;
                if matches!(
                    error.into_inner().downcast_ref::<WsError>(),
                    Some(WsError::Capacity(_) | WsError::Utf8(_))
                ) {
                    return Err("Invalid signaling message.".into());
                }
                return Ok(None);
            }
        };
        match message {
            Message::Text(text) => return ClientMessage::parse(&text).map(Some),
            Message::Binary(_) => return Err("Expected a JSON text message.".into()),
            Message::Close(_) => break,
            Message::Pong(payload) if socket.awaiting_pong && payload.is_empty() => {
                socket.awaiting_pong = false;
                socket.deadline = Instant::now() + PING_INTERVAL;
            }
            Message::Ping(_) | Message::Pong(_) => (),
        }
    }
    Ok(None)
}

pub(super) async fn send(socket: &mut Socket, reply: Reply) -> bool {
    let text = serde_json::to_string(&reply).expect("string and integer signaling fields");
    text.len() <= crate::pairing::MESSAGE_LIMIT
        && socket.write(Message::Text(text.into())).await.is_ok()
}

pub(super) async fn terminal(socket: &mut Socket, reply: Reply) {
    let _ = timeout(Duration::from_secs(2), async {
        if !send(socket, reply).await {
            return;
        }
        let close = CloseFrame {
            code: close_code::NORMAL,
            reason: Default::default(),
        };
        if socket.inner.send(Message::Close(Some(close))).await.is_ok() {
            while let Some(Ok(frame)) = socket.inner.recv().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }
        }
    })
    .await;
}
