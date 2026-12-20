use std::net::Ipv4Addr;

use axum::http::HeaderMap;
use axum::routing::post;
use gst::prelude::*;
use gstreamer as gst;
use tokio::net::UdpSocket;

use super::*;
use crate::tv::Protocol;

const DESCRIPTION: &str = r#"<root xmlns="urn:schemas-upnp-org:device-1-0">
    <device>
        <deviceType>urn:schemas-upnp-org:device:MediaRenderer:2</deviceType>
        <friendlyName> TV &amp; speakers </friendlyName>
        <serviceList>
            <service>
                <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
                <controlURL>/connection</controlURL>
            </service>
            <service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:2</serviceType>
                <controlURL>transport</controlURL>
            </service>
        </serviceList>
    </device>
</root>"#;

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

#[tokio::test]
async fn directed_search_checks_location_and_deduplicates_replies() {
    let address = serve(Router::new().route("/description", get(|| async { DESCRIPTION }))).await;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = socket.local_addr().unwrap();
    let reply = async {
        let mut packet = [0; 1024];
        // Drop the first datagram.
        socket.recv_from(&mut packet).await.unwrap();
        let (size, source) = timeout(Duration::from_secs(2), socket.recv_from(&mut packet))
            .await
            .unwrap()
            .unwrap();
        let request = std::str::from_utf8(&packet[..size]).unwrap();
        assert!(request.starts_with("M-SEARCH * HTTP/1.1\r\n"));
        assert!(request.contains(&format!("HOST: {target}\r\n")));
        assert!(request.contains(&format!("ST: {}\r\n", control::RENDERER)));
        for host in [
            address.to_string(),
            address.to_string(),
            format!("localhost:{}", address.port()),
        ] {
            let response = format!(
                "HTTP/1.1 200 OK\r\nSt: {}\r\nLocation: http://{host}/description\r\n\r\n",
                control::RENDERER
            );
            socket.send_to(response.as_bytes(), source).await.unwrap();
        }
    };
    let (rows, ()) = tokio::join!(discovery::search(target), reply);
    let rows = rows.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].address, address);
    assert_eq!(rows[0].name, "TV & speakers");
    assert!(!rows[0].require_pin);
    assert!(
        matches!(&rows[0].protocol, Protocol::Dlna { location } if location == &format!("http://{address}/description"))
    );
}

#[tokio::test]
async fn description_cannot_redirect_controls_to_another_host() {
    let address = serve(
        Router::new()
            .route(
                "/bad",
                get(|| async { DESCRIPTION.replace(">transport<", ">http://[::1]/control<") }),
            )
            .route(
                "/redirect",
                get(|| async { axum::response::Redirect::temporary("/good") }),
            )
            .route("/good", get(|| async { DESCRIPTION })),
    )
    .await;
    let client = control::client().unwrap();
    for path in ["bad", "redirect"] {
        let url = format!("http://{address}/{path}").parse().unwrap();
        assert!(Renderer::load(&client, url, address.ip()).await.is_err());
    }
}

#[test]
fn negotiation_honors_container_and_audio_restrictions() {
    let ac3 = "http-get:*:video/mpeg:DLNA.ORG_PN=AVC_TS_HD_50_AC3_ISO";
    let aac = "http-get:*:video/vnd.dlna.mpeg-tts:DLNA.ORG_PN=AVC_TS_MP_HD_AAC_MULT5_T";
    assert!(Format::select(ac3, true).is_err());
    assert!(Format::select("http-get:*:video/mp4:*,rtsp-rtp-udp:*:video/mpeg:*", false).is_err());
    assert!(Format::select("http-get:*:video/mpeg:DLNA.ORG_PN=MPEG_PS_PAL", false).is_err());
    assert!(Format::select(&format!("{ac3},{aac}"), true).unwrap().m2ts);
    assert!(
        !Format::select("http-get:*:video/mp2t:*", false)
            .unwrap()
            .m2ts
    );
}

#[tokio::test]
async fn only_the_selected_receiver_can_fetch_media() {
    let (requests, mut incoming) = mpsc::channel(1);
    let format = Format::select("http-get:*:video/mpeg:*", false).unwrap();
    let address = serve(endpoint(
        "/stream",
        std::net::Ipv6Addr::LOCALHOST.into(),
        format,
        requests,
    ))
    .await;
    let response = control::client()
        .unwrap()
        .get(format!("http://{address}/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(incoming.try_recv().is_err());
}

fn soap(action: &str, values: &str) -> String {
    format!(
        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action}Response xmlns:u="urn:schemas-upnp-org:service:AVTransport:2">{values}</u:{action}Response></s:Body></s:Envelope>"#
    )
}

async fn fixture(
    stall: Option<&'static str>,
) -> (SocketAddr, mpsc::UnboundedReceiver<(String, String)>) {
    gst::init().unwrap();
    let (events, received) = mpsc::unbounded_channel();
    let app = Router::new()
        .route("/device/description", get(|| async { DESCRIPTION }))
        .route(
            "/connection",
            post(|headers: HeaderMap| async move {
                assert_eq!(
                    headers["soapaction"],
                    "\"urn:schemas-upnp-org:service:ConnectionManager:1#GetProtocolInfo\""
                );
                soap(
                    "GetProtocolInfo",
                    "<Source/><Sink>http-get:*:video/mpeg:*</Sink>",
                )
            }),
        )
        .route(
            "/device/transport",
            post(move |headers: HeaderMap, xml: String| async move {
                let action = headers["soapaction"]
                    .to_str()
                    .unwrap()
                    .strip_prefix("\"urn:schemas-upnp-org:service:AVTransport:2#")
                    .unwrap()
                    .strip_suffix('"')
                    .unwrap();
                events.send((action.to_owned(), xml)).unwrap();
                if action == "SetAVTransportURI" && stall == Some("Fault") {
                    return soap("Fault", "").replace("FaultResponse", "Fault");
                }
                if stall == Some(action) {
                    std::future::pending::<()>().await;
                }
                soap(action, "")
            }),
        );
    (serve(app).await, received)
}

fn source(name: &str) -> gst::Element {
    gst::ElementFactory::make(name)
        .property("is-live", true)
        .build()
        .unwrap()
}

#[tokio::test]
async fn cancelling_setup_stops_the_renderer() {
    for pending in ["SetAVTransportURI", "Play"] {
        let (address, mut events) = fixture(Some(pending)).await;
        let location = format!("http://{address}/device/description");
        let (stop, cancelled) = oneshot::channel();
        let (_source, ended) = oneshot::channel();
        let capture = Capture {
            video: source("videotestsrc"),
            audio: None,
            ended,
            guard: Box::new(()),
        };
        let cancel = async {
            assert_eq!(events.recv().await.unwrap().0, "SetAVTransportURI");
            if pending == "Play" {
                assert_eq!(events.recv().await.unwrap().0, "Play");
            }
            stop.send(()).unwrap();
            assert_eq!(events.recv().await.unwrap().0, "Stop");
        };
        timeout(Duration::from_secs(3), async {
            let (result, ()) =
                tokio::join!(cast(&location, address, capture, cancelled, |_| {}), cancel);
            result.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn uri_timeout_triggers_stop_but_an_explicit_refusal_does_not() {
    for reply in ["Fault", "SetAVTransportURI"] {
        let (address, mut events) = fixture(Some(reply)).await;
        let location = format!("http://{address}/device/description");
        let (_stop, cancelled) = oneshot::channel();
        let (_source, ended) = oneshot::channel();
        let capture = Capture {
            video: source("videotestsrc"),
            audio: None,
            ended,
            guard: Box::new(()),
        };
        let error = cast(&location, address, capture, cancelled, |_| {})
            .await
            .unwrap_err();
        assert_eq!(events.try_recv().unwrap().0, "SetAVTransportURI");
        if reply == "Fault" {
            assert!(error.is::<control::Rejected>());
            assert!(events.try_recv().is_err());
        } else {
            assert_eq!(events.try_recv().unwrap().0, "Stop");
        }
    }
}

#[tokio::test]
async fn live_cast_serves_mpeg_ts_and_releases_the_listener_on_stop() {
    let (address, mut received) = fixture(None).await;
    let location = format!("http://{address}/device/description");
    let (stop, cancelled) = oneshot::channel();
    let (_source, ended) = oneshot::channel();
    let video = source("videotestsrc");
    let capture = Capture {
        video: video.clone(),
        audio: Some(source("audiotestsrc")),
        ended,
        guard: Box::new(()),
    };
    let (status, mut updates) = mpsc::unbounded_channel();
    let session = cast(&location, address, capture, cancelled, |event| {
        status.send(event).unwrap()
    });
    let receiver = async {
        let (action, xml) = received.recv().await.unwrap();
        assert_eq!(action, "SetAVTransportURI");
        assert!(xml.contains("&lt;DIDL-Lite"));
        assert!(xml.contains("http-get:*:video/mpeg:"));
        let uri = xml
            .split_once("<CurrentURI>")
            .unwrap()
            .1
            .split_once("</CurrentURI>")
            .unwrap()
            .0;
        assert_eq!(received.recv().await.unwrap().0, "Play");
        let client = control::client().unwrap();
        let head = client.head(uri).send().await.unwrap();
        assert_eq!(head.headers()["content-type"], "video/mpeg");
        let mut wrong = url::Url::parse(uri).unwrap();
        wrong.set_path("/stream.ts");
        assert_eq!(
            client.get(wrong).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let mut probe = client.get(uri).send().await.unwrap();
        assert!(probe.chunk().await.unwrap().is_some());
        drop(probe);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut stream = client.get(uri).send().await.unwrap();
        let mut bytes = Vec::new();
        while bytes.len() < 188 * 100 {
            bytes.extend_from_slice(&stream.chunk().await.unwrap().unwrap());
        }
        assert!(bytes.chunks(188).all(|packet| packet[0] == 0x47));
        assert_eq!(
            updates.recv().await.unwrap(),
            Status::Message("Contacting the DLNA receiver.".into())
        );
        assert_eq!(
            updates.recv().await.unwrap(),
            Status::Message("Sharing.".into())
        );
        stop.send(()).unwrap();
        assert_eq!(received.recv().await.unwrap().0, "Stop");
        assert_eq!(video.current_state(), gst::State::Null);
        assert!(client.get(uri).send().await.is_err());
        while stream.chunk().await.unwrap().is_some() {}
    };
    timeout(Duration::from_secs(15), async {
        tokio::join!(async { session.await.unwrap() }, receiver);
    })
    .await
    .unwrap();
}
