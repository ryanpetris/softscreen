use std::net::Ipv4Addr;
use std::sync::Arc;

use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ClientConfig, RootCertStore, ServerConfig, crypto};
use tokio::net::TcpListener;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::*;

struct Receiver(Framed<tokio_rustls::server::TlsStream<TcpStream>, LengthDelimitedCodec>);

impl Receiver {
    async fn read(&mut self, namespace: &str, kind: &str) -> Result<(Envelope, Value)> {
        let envelope = Envelope::decode(self.0.next().await.unwrap()?)?;
        assert_eq!(envelope.namespace, namespace);
        let body: Value = serde_json::from_str(envelope.text.as_deref().unwrap())?;
        assert_eq!(body["type"], kind);
        Ok((envelope, body))
    }

    async fn reply(&mut self, request: &Envelope, namespace: &str, body: Value) -> Result<()> {
        let response = Envelope {
            namespace: namespace.into(),
            source: request.destination.clone(),
            destination: request.source.clone(),
            text: Some(body.to_string()),
            ..Default::default()
        };
        self.0.send(response.encode_to_vec().as_slice()).await?;
        Ok(())
    }
}

#[tokio::test]
async fn authentication_precedes_launch_and_stop_targets_only_the_launched_session() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new(vec![address.ip().to_string()])?;
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(1);
    let cert = params.self_signed(&key)?.der().clone();
    let provider = Arc::new(crypto::ring::default_provider());
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
    let accept = TlsAcceptor::from(Arc::new(server));
    let receiver = async {
        let open = async || -> Result<Receiver> {
            let tls = accept.accept(listener.accept().await?.0).await?;
            Ok(Receiver(Framed::new(tls, LengthDelimitedCodec::new())))
        };
        let mut denied = open().await?;
        let challenge = Envelope::decode(denied.0.next().await.unwrap()?)?;
        assert_eq!(
            challenge.namespace,
            "urn:x-cast:com.google.cast.tp.deviceauth"
        );
        assert_eq!(challenge.payload_type, 1);
        denied
            .reply(&challenge, CONTROL, json!({"type":"RECEIVER_STATUS"}))
            .await?;
        assert!(!matches!(denied.0.next().await, Some(Ok(_))));

        let mut receiver = open().await?;
        receiver.read(CONNECTION, "CONNECT").await?;
        let (launch, request) = receiver.read(CONTROL, "LAUNCH").await?;
        assert_eq!(request["appId"], MIRROR);
        receiver
            .reply(&launch, HEARTBEAT, json!({"type":"PING"}))
            .await?;
        receiver.read(HEARTBEAT, "PONG").await?;
        receiver.reply(&launch,CONTROL,json!({"type":"RECEIVER_STATUS","requestId":1,
            "status":{"applications":[{"appId":MIRROR,"sessionId":"mirror","transportId":"media"}]}})).await?;
        let (open, _) = receiver.read(CONNECTION, "CONNECT").await?;
        assert_eq!(open.destination, "media");
        let (offer, _) = receiver.read(STREAM, "OFFER").await?;
        assert_eq!(offer.source, open.source);
        receiver
            .reply(
                &offer,
                STREAM,
                json!({"type":"ANSWER","seqNum":1,"result":"ok",
            "answer":{"udpPort":2344,"sendIndexes":[0],"ssrcs":[123]}}),
            )
            .await?;
        let (_, stop) = receiver.read(CONTROL, "STOP").await?;
        assert_eq!(stop["sessionId"], "mirror");
        for dest in ["media", RECEIVER] {
            let (close, _) = receiver.read(CONNECTION, "CLOSE").await?;
            assert_eq!(close.destination, dest);
        }
        Ok::<_, Error>(())
    };
    let client = async {
        assert!(auth::connect(address).await.is_err());
        // The control fixture uses an ordinary TLS connection pinned to its own CA.
        let mut roots = RootCertStore::empty();
        roots.add(cert)?;
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tls = TlsConnector::from(Arc::new(config))
            .connect(address.ip().into(), TcpStream::connect(address).await?)
            .await?;
        let mut channel = Channel(Framed::new(tls, LengthDelimitedCodec::new()));
        let app = channel.launch().await?;
        let answer = channel
            .negotiate(&app, json!({"type":"OFFER","seqNum":1}))
            .await?;
        assert_eq!(answer["udpPort"], 2344);
        channel.stop(&app).await
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(receiver, client)
    })
    .await??;
    Ok(())
}
