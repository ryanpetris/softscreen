use std::net::SocketAddr;
use std::sync::Arc;

use data_encoding::BASE64;
use prost::Message;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_util::codec::LengthDelimitedCodec;
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};
use x509_parser::prelude::*;

use super::{Channel, Envelope, RECEIVER, Result, SENDER, random, roots};

const AUTH: &str = "urn:x-cast:com.google.cast.tp.deviceauth";
const SHA256: i32 = 1;
const RSA_PKCS1: i32 = 1;

#[derive(Message)]
struct DeviceAuth {
    #[prost(message, optional, tag = "1")]
    challenge: Option<Challenge>,
    #[prost(message, optional, tag = "2")]
    response: Option<Response>,
    #[prost(bytes, optional, tag = "3")]
    error: Option<Vec<u8>>,
}

#[derive(Message)]
struct Challenge {
    #[prost(bytes, tag = "2")]
    nonce: Vec<u8>,
    #[prost(int32, tag = "3")]
    hash: i32,
}

#[derive(Message)]
struct Response {
    #[prost(bytes, tag = "1")]
    signature: Vec<u8>,
    #[prost(bytes, tag = "2")]
    certificate: Vec<u8>,
    #[prost(bytes, repeated, tag = "3")]
    intermediates: Vec<Vec<u8>>,
    #[prost(int32, optional, tag = "4")]
    algorithm: Option<i32>,
    #[prost(bytes, tag = "5")]
    nonce: Vec<u8>,
    #[prost(int32, tag = "6")]
    hash: i32,
    #[prost(bytes, tag = "7")]
    crl: Vec<u8>,
}

// Cast authenticates the short-lived TLS certificate in the device challenge.
// Only the challenge can cross this channel until the signed binding verifies.
#[derive(Debug)]
struct Peer(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for Peer {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let (_, parsed) =
            parse_x509_certificate(cert).map_err(|_| CertificateError::BadEncoding)?;
        let now = now.as_secs() as i64;
        let validity = parsed.validity();
        if validity.not_before.timestamp() > now
            || validity.not_after.timestamp() < now
            || validity.not_after.timestamp() > now + 4 * 86400
        {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        data: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(data, cert, sig, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        data: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(data, cert, sig, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

pub(super) async fn connect(address: SocketAddr) -> Result<Channel> {
    let provider = crypto::ring::default_provider();
    let verifier = Peer(provider.signature_verification_algorithms);
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let tcp = TcpStream::connect(address).await?;
    let tls = TlsConnector::from(Arc::new(config))
        .connect(address.ip().into(), tcp)
        .await?;
    let mut channel = Channel(
        LengthDelimitedCodec::builder()
            .max_frame_length(65536)
            .new_framed(tls),
    );
    let nonce = random::<16>()?;
    let challenge = DeviceAuth {
        challenge: Some(Challenge {
            nonce: nonce.to_vec(),
            hash: SHA256,
        }),
        ..Default::default()
    };
    channel
        .write(Envelope {
            source: SENDER.into(),
            destination: RECEIVER.into(),
            namespace: AUTH.into(),
            payload_type: 1,
            binary: Some(challenge.encode_to_vec()),
            ..Default::default()
        })
        .await?;
    let reply = channel.read().await?;
    if reply.namespace != AUTH
        || reply.source != RECEIVER
        || reply.destination != SENDER
        || reply.payload_type != 1
    {
        return Err("Expected a Cast device authentication response.".into());
    }
    let auth = DeviceAuth::decode(
        reply
            .binary
            .as_deref()
            .ok_or("Missing Cast device proof.")?,
    )?;
    let (Some(response), None, None) = (auth.response, auth.error, auth.challenge) else {
        return Err("The receiver refused Cast device authentication.".into());
    };
    let peer = channel
        .0
        .get_ref()
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or("Missing Cast TLS certificate.")?;
    response.verify(&nonce, peer, &[root(roots::CAST)?, root(roots::EUREKA)?])?;
    Ok(channel)
}

fn root(base64: &str) -> Result<CertificateDer<'static>> {
    Ok(BASE64.decode(base64.as_bytes())?.into())
}

impl Response {
    fn verify(&self, nonce: &[u8; 16], tls: &[u8], roots: &[CertificateDer<'_>]) -> Result<()> {
        if self.hash != SHA256
            || self.algorithm.unwrap_or(RSA_PKCS1) != RSA_PKCS1
            || self.nonce != nonce
        {
            return Err("The Cast receiver did not sign the requested challenge.".into());
        }
        let now = UnixTime::now();
        let leaf = CertificateDer::from(self.certificate.as_slice());
        let intermediates: Vec<_> = self
            .intermediates
            .iter()
            .map(|d| CertificateDer::from(d.as_slice()))
            .collect();
        let anchors = roots
            .iter()
            .map(anchor_from_trusted_cert)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let device = EndEntityCert::try_from(&leaf)?;
        let path = device.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &anchors,
            &intermediates,
            now,
            KeyUsage::client_auth(),
            None,
            None,
        )?;
        device.verify_signature(
            webpki::ring::RSA_PKCS1_2048_8192_SHA256,
            &[nonce, tls].concat(),
            &self.signature,
        )?;
        let mut certs = vec![leaf.clone()];
        certs.extend(path.intermediate_certificates().map(|c| c.der()));
        let index = anchors
            .iter()
            .position(|a| a == path.anchor())
            .ok_or("Unknown Cast root.")?;
        certs.push(roots[index].clone());
        let chain = certs
            .iter()
            .map(|der| {
                parse_x509_certificate(der)
                    .map(|(_, cert)| cert)
                    .map_err(|_| "Invalid Cast certificate.")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (index, cert) in chain.iter().enumerate() {
            let usage = cert.key_usage()?;
            if (index == 0
                && !usage
                    .as_ref()
                    .is_some_and(|ku| ku.value.digital_signature()))
                || (index > 0 && usage.is_some_and(|ku| !ku.value.key_cert_sign()))
            {
                return Err("Invalid Cast certificate key usage.".into());
            }
            for extension in cert.extensions() {
                if let ParsedExtension::CertificatePolicies(policies) = extension.parsed_extension()
                    && policies
                        .iter()
                        .any(|p| p.policy_id.to_id_string() == "1.3.6.1.4.1.11129.2.5.2")
                {
                    return Err("This Cast receiver only accepts audio.".into());
                }
            }
        }
        // Cast makes the revocation bundle optional. Reject any supplied bundle
        // that cannot establish the status of the verified path.
        if !self.crl.is_empty() {
            Bundle::decode(self.crl.as_slice())?.check(&chain, now)?;
        }
        Ok(())
    }
}

#[derive(Message)]
struct Bundle {
    #[prost(message, repeated, tag = "1")]
    lists: Vec<SignedList>,
}

#[derive(Message)]
struct SignedList {
    #[prost(bytes, tag = "1")]
    data: Vec<u8>,
    #[prost(bytes, tag = "2")]
    signer: Vec<u8>,
    #[prost(bytes, tag = "3")]
    signature: Vec<u8>,
}

#[derive(Message)]
struct Revocations {
    #[prost(uint64, tag = "1")]
    version: u64,
    #[prost(uint64, tag = "2")]
    start: u64,
    #[prost(uint64, tag = "3")]
    end: u64,
    #[prost(bytes, repeated, tag = "4")]
    keys: Vec<Vec<u8>>,
    #[prost(message, repeated, tag = "5")]
    ranges: Vec<SerialRange>,
}

#[derive(Message)]
struct SerialRange {
    #[prost(bytes, tag = "1")]
    issuer: Vec<u8>,
    #[prost(uint64, tag = "2")]
    first: u64,
    #[prost(uint64, tag = "3")]
    last: u64,
}

impl Bundle {
    fn check(&self, certs: &[X509Certificate<'_>], now: UnixTime) -> Result<()> {
        let ca = root(roots::CRL)?;
        for list in &self.lists {
            let revoked = Revocations::decode(list.data.as_slice())?;
            if revoked.version != 0 {
                continue;
            }
            let der = CertificateDer::from(list.signer.as_slice());
            let (_, cert) =
                parse_x509_certificate(&der).map_err(|_| "Invalid Cast revocation signer.")?;
            if !cert
                .key_usage()?
                .is_some_and(|ku| ku.value.digital_signature())
            {
                return Err("The Cast revocation signer cannot sign lists.".into());
            }
            let signer = EndEntityCert::try_from(&der)?;
            signer.verify_for_usage(
                webpki::ALL_VERIFICATION_ALGS,
                &[anchor_from_trusted_cert(&ca)?],
                &[],
                now,
                KeyUsage::client_auth(),
                None,
                None,
            )?;
            signer.verify_signature(
                webpki::ring::RSA_PKCS1_2048_8192_SHA256,
                &list.data,
                &list.signature,
            )?;
            if !(revoked.start..=revoked.end).contains(&now.as_secs()) {
                return Err("The Cast revocation list is out of date.".into());
            }
            return revoked.check(certs);
        }
        Err("No supported Cast revocation list.".into())
    }
}

impl Revocations {
    fn check(&self, certs: &[X509Certificate<'_>]) -> Result<()> {
        if self.ranges.iter().any(|r| r.first > r.last) {
            return Err("Invalid Cast revocation range.".into());
        }
        for (index, cert) in certs.iter().enumerate() {
            let hash = Sha256::digest(cert.public_key().raw);
            if self.keys.iter().any(|key| key == hash.as_slice()) {
                return Err("Revoked Cast public key.".into());
            }
            if index > 0 {
                let serial = &certs[index - 1].serial;
                for range in &self.ranges {
                    if range.issuer == hash.as_slice()
                        && serial >= &range.first.into()
                        && serial <= &range.last.into()
                    {
                        return Err("Revoked Cast certificate.".into());
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::time::{Duration, OffsetDateTime};
    use rcgen::{CertificateParams, Issuer, KeyPair, KeyUsagePurpose, SubjectPublicKeyInfo};

    #[test]
    fn device_proof_binds_nonce_channel_and_anchor() -> Result<()> {
        // The fixture signs the 16-byte nonce followed by "peer".
        let public = SubjectPublicKeyInfo::from_der(&BASE64.decode(
            b"\
            MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAyKHAjOlRJHpKY7bgBtqOJ16hnP2MgkKPSzHK\
            cEeNoBGcn6LWb2XRYLvo4958tUoBmXeqo/Wx8Egdx0SGm+CyP9r4v4/oDVkyt5f3AjeUCHqoQn4fFka2\
            pLbcv4ceYmd8P4BaRYtsjq0qCJ4R4uxMmE7TLb+Lz1CExoVWr5k+9Kvfisk6dqSKdeCubbqpgKeUmcWE\
            LIspE9O/PrZgjAYvLu0HFodZBeEdYTrZAlueChAZqRt9angyll8v1xLygy2ItDFq+DlhuGdIxONU3DAu\
            WR93Nsd4/ITtPOe/QAzsOfmWQodWDVtybCUhdY3X2KBLwOmQlygRXbeYpvUjvs06mQIDAQAB",
        )?)?;
        let proof = BASE64.decode(
            b"\
            PC5dIIf0eCBXslGeSvvEf+cWG6RmRkAkWIyDsuktUGe7HcgI+Rlm6IKft3KGJbO8gAbx32Hj3fZqajzg\
            kUtrPKM4wzZtJrHgxkc+gW3oPijZlc3MrOBC/TwONz3d8pACtHCSf1NC9QWvA++DtYmjFNhvGISsXFvc\
            9yvyfiX+hUYdBQfrgMNLyzFxr8/9LOVl23TPuCRvDL2wms/agqluyWafu9OWF18dpRudYMqZaNvtfwtY\
            fAXparFeiBFwNyc67S35g4+4Pd1hxGccqLc+Q5Uz1ZNEMrtnKklKz5G2+3LHkhkinGB5fTb5ffjv2me+\
            DXm1+ocYUqHOYwDdAVZzXQ==",
        )?;
        let key = KeyPair::generate()?;
        let mut ca = CertificateParams::default();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let trusted = [ca.self_signed(&key)?.der().clone()];
        let mut params = CertificateParams::default();
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        let certificate = params.signed_by(&public, &Issuer::new(ca, key))?;
        let nonce = b"0123456789abcdef";
        let mut response = Response {
            nonce: nonce.to_vec(),
            hash: SHA256,
            certificate: certificate.der().to_vec(),
            signature: proof,
            ..Default::default()
        };
        response.verify(nonce, b"peer", &trusted)?;
        assert!(response.verify(&[0; 16], b"peer", &trusted).is_err());
        assert!(response.verify(nonce, b"another peer", &trusted).is_err());
        let cast = [root(roots::CAST)?, root(roots::EUREKA)?];
        assert!(response.verify(nonce, b"peer", &cast).is_err());
        anchor_from_trusted_cert(&root(roots::CRL)?)?;
        response.crl = vec![0xff];
        assert!(response.verify(nonce, b"peer", &trusted).is_err());
        response.crl.clear();
        response.hash = 0;
        assert!(response.verify(nonce, b"peer", &trusted).is_err());
        Ok(())
    }

    #[test]
    fn revocations_match_public_keys_and_issuer_scoped_ranges() -> Result<()> {
        let key = KeyPair::generate()?;
        let ca = CertificateParams::default();
        let issuer = ca.self_signed(&key)?;
        let mut params = CertificateParams::default();
        params.serial_number = Some(17u64.into());
        let leaf = params.signed_by(&KeyPair::generate()?, &Issuer::new(ca, key))?;
        let chain = [
            parse_x509_certificate(leaf.der()).unwrap().1,
            parse_x509_certificate(issuer.der()).unwrap().1,
        ];
        let leaf_hash = Sha256::digest(chain[0].public_key().raw).to_vec();
        let mut list = Revocations::default();
        list.ranges.push(SerialRange {
            issuer: leaf_hash.clone(),
            first: 15,
            last: 17,
        });
        list.check(&chain)?;
        list.ranges[0].issuer = Sha256::digest(chain[1].public_key().raw).to_vec();
        assert!(list.check(&chain).is_err());
        list.ranges.clear();
        list.keys.push(leaf_hash);
        assert!(list.check(&chain).is_err());
        Ok(())
    }

    #[test]
    fn tls_leaf_must_be_current_and_short_lived() -> Result<()> {
        let verifier = Peer(crypto::ring::default_provider().signature_verification_algorithms);
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::default();
        let now = OffsetDateTime::now_utc();
        for (days, valid) in [(-1, false), (2, true), (5, false)] {
            params.not_after = now + Duration::days(days);
            let cert = params.self_signed(&key)?;
            let name = ServerName::from(std::net::Ipv4Addr::LOCALHOST);
            let result = verifier.verify_server_cert(cert.der(), &[], &name, &[], UnixTime::now());
            assert_eq!(result.is_ok(), valid);
        }
        Ok(())
    }
}
