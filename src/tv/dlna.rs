mod control;
mod discovery;
mod media;
#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, StatusCode};
use axum::routing::get;
use data_encoding::HEXLOWER;
use futures_util::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;

use crate::platform::casting::{Capture, Error};
use crate::sender::Status;
use control::Renderer;
pub(crate) use discovery::discover;
use media::{Format, Media};

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const FEATURES: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01200000000000000000000000000000";

fn endpoint(
    path: &str,
    ip: IpAddr,
    format: Format,
    requests: mpsc::Sender<mpsc::Sender<Bytes>>,
) -> Router {
    Router::new().route(
        path,
        get(
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>, method: Method| async move {
                if peer.ip() != ip {
                    return Err(StatusCode::FORBIDDEN);
                }
                let body = if method == Method::HEAD {
                    Body::empty()
                } else {
                    let (output, chunks) = mpsc::channel(1);
                    requests.send(output).await.map_err(|_| StatusCode::GONE)?;
                    Body::from_stream(ReceiverStream::new(chunks).map(Ok::<_, Infallible>))
                };
                Ok((
                    [
                        ("content-type", format.mime),
                        ("transfermode.dlna.org", "Streaming"),
                        ("contentfeatures.dlna.org", FEATURES),
                        ("cache-control", "no-store"),
                        ("accept-ranges", "none"),
                    ],
                    body,
                ))
            },
        ),
    )
}

pub(super) async fn cast(
    location: &str,
    address: SocketAddr,
    capture: Capture,
    mut stop: oneshot::Receiver<()>,
    status: impl Fn(Status),
) -> Result<(), Error> {
    let Capture {
        video,
        audio,
        mut ended,
        guard,
    } = capture;
    let client = control::client()?;
    let mut playing = None;
    let session = async {
        status(Status::Message("Contacting the DLNA receiver.".into()));
        let ip = address.ip();
        let renderer = Renderer::load(&client, location.parse()?, ip).await?;
        let has_audio = audio.is_some();
        let format = renderer.format(&client, has_audio).await?;
        let media = Media::new(video, audio, format)?;
        let route = discovery::socket(ip).await?;
        route.connect(address).await?;
        let listener = TcpListener::bind((route.local_addr()?.ip(), 0)).await?;
        drop(route);
        let path = format!(
            "/{}.ts",
            HEXLOWER.encode(crate::pairing::random()?.as_ref())
        );
        let uri = format!("http://{}{path}", listener.local_addr()?);
        let (requests, incoming) = mpsc::channel(1);
        let (started, streaming) = oneshot::channel();
        let app = endpoint(&path, ip, format, requests);
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        );
        // Renderers can fetch the stream before replying to SetAVTransportURI or Play.
        let playback = async {
            let renderer = playing.insert(renderer);
            if let Err(error) = renderer.set_uri(&client, &uri, format).await {
                // A lost reply can follow a successful URI change. Only an explicit
                // refusal tells us Stop could interrupt unrelated playback.
                if error.is::<control::Rejected>() {
                    playing = None;
                }
                return Err(error);
            }
            renderer.play(&client).await?;
            timeout(FETCH_TIMEOUT, streaming)
                .await
                .map_err(|_| "The DLNA receiver did not start the stream.")??;
            status(Status::Message(
                if has_audio {
                    "Sharing."
                } else {
                    "Sharing without audio."
                }
                .into(),
            ));
            Ok(())
        };
        tokio::try_join!(playback, media.run(incoming, started), async {
            server.await.map_err(Error::from)
        })?;
        Ok(())
    };
    let result = tokio::select! {
        biased;
        _ = &mut stop => Ok(()),
        reason = &mut ended => Err(match reason {
            Ok(Err(error)) => error,
            Ok(Ok(())) | Err(_) => "The capture source closed.".into(),
        }),
        result = session => result,
    };
    drop(guard);
    if let Some(renderer) = playing {
        let stopped = renderer.stop(&client).await;
        return result.and(stopped);
    }
    result
}
