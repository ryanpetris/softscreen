use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use opaque_ke::errors::ProtocolError;
use opaque_ke::generic_array::typenum::Unsigned;
use opaque_ke::rand::{rand_core::UnwrapErr, rngs::SysRng};
use opaque_ke::{
    CipherSuite, ClientLogin, ClientLoginFinishParameters, ClientRegistration,
    ClientRegistrationFinishParameters, CredentialFinalization, CredentialFinalizationLen,
    CredentialRequest, CredentialRequestLen, CredentialResponse, CredentialResponseLen,
    Ristretto255, ServerLogin, ServerLoginParameters, ServerRegistration, ServerSetup, TripleDh,
};
use ring::{digest, hmac, rand};
use serde::{Deserialize, Deserializer, Serialize};
use std::num::NonZeroU32;
use zeroize::{Zeroize, Zeroizing};

pub(crate) type Error = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type Secret = Zeroizing<[u8; 32]>;
pub(crate) const RECOVERY: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) const RECOVERY_TIMEOUT_MESSAGE: &str = "Lost the connection to the sender.";
pub(crate) const ICE_CANDIDATE_LIMIT: usize = 8192;
pub(crate) const EXPORTER_LABEL: &[u8] = b"EXPORTER-Softscreen-Pairing-v1";

pub(crate) const VERSION: u16 = 1;
pub(crate) const MESSAGE_LIMIT: usize = 128 * 1024;
pub(crate) const UPDATE_GUIDANCE: &str =
    "The receiver uses an incompatible version of Softscreen. Update both devices.";
pub(crate) const INVALID_REPLY: &str = "The receiver sent an invalid message. Update both devices.";
const INVALID_ADMISSION_GUIDANCE: &str = "The receiver did not accept this pairing. Pair again.";

// Axum selects the first match in server preference order.
pub(crate) const SIGNALING: &[u16] = &[VERSION];

pub(crate) fn protocol(version: u16) -> String {
    format!("softscreen.v{version}")
}

pub(crate) fn selected(protocol_header: &axum::http::HeaderValue) -> Option<u16> {
    SIGNALING
        .iter()
        .copied()
        .find(|&v| *protocol_header == protocol(v))
}

pub(crate) fn app_version() -> String {
    option_env!("SOFTSCREEN_VERSION")
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .into()
}

#[cfg(test)]
#[allow(clippy::result_large_err)]
pub(crate) fn select_test_protocol(
    request: &tokio_tungstenite::tungstenite::handshake::server::Request,
    mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
) -> Result<
    tokio_tungstenite::tungstenite::handshake::server::Response,
    tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
> {
    use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
    assert_eq!(request.headers()[SEC_WEBSOCKET_PROTOCOL], "softscreen.v1");
    response
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, "softscreen.v1".parse().unwrap());
    Ok(response)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resolution {
    pub width: NonZeroU32,
    pub height: NonZeroU32,
}

impl Resolution {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        Some(Self {
            width: width.try_into().ok()?,
            height: height.try_into().ok()?,
        })
    }

    pub fn fit(display: Option<Self>, limit: Option<Self>) -> Option<Self> {
        match (display, limit) {
            (Some(a), Some(b)) => Some(Self {
                width: a.width.min(b.width),
                height: a.height.min(b.height),
            }),
            _ => display.or(limit),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaCapability {
    pub version: u16,
    #[serde(deserialize_with = "ReceiveCodecs::from_object")]
    pub receive_codecs: ReceiveCodecs,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_resolution: Option<Resolution>,
}

fn valid_media(media: &[MediaCapability]) -> bool {
    let mut seen = std::collections::HashSet::new();
    media
        .iter()
        .all(|m| m.version > 0 && seen.insert(m.version) && m.receive_codecs.valid())
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiveCodecs {
    pub video: Vec<String>,
    pub audio: Vec<String>,
}

impl ReceiveCodecs {
    fn from_object<'de, D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = ReceiveCodecs;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a receive_codecs object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                ReceiveCodecs::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object)
    }

    fn valid(&self) -> bool {
        [&self.video, &self.audio].into_iter().all(|ids| {
            let mut seen = std::collections::HashSet::new();
            ids.iter().all(|id| {
                id.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && id.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'_' | b'-')
                    })
                    && seen.insert(id)
            })
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ClientMessage {
    Hello {
        app_version: String,
    },
    Pair {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        pin: Option<String>,
    },
    Open {},
    PakeStart {
        message: String,
    },
    PakeFinish {
        message: String,
    },
    Begin {
        admission: String,
    },
    Resume {
        proof: String,
    },
    Request {
        media_version: u16,
        sdp: String,
    },
    Offer {
        media_version: u16,
        sdp: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        proof: Option<String>,
    },
    Ice {
        mline: u32,
        candidate: String,
    },
    Stop {},
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Reply {
    Policy {
        version: u16,
        app_version: String,
        media: Vec<MediaCapability>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        display_resolution: Option<Resolution>,
        require_pin: bool,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        challenge: Option<String>,
    },
    Capabilities {
        media: Vec<MediaCapability>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        display_resolution: Option<Resolution>,
    },
    Rejected {},
    PakeResponse {
        message: String,
    },
    Admitted {
        admission: String,
    },
    WrongPin {},
    PinRequired {},
    AccessChanged {},
    Paired {
        require_pin: bool,
    },
    Granted {
        resume_key: String,
    },
    Resumed {
        proof: String,
    },
    Busy {
        reason: String,
    },
    Stopped {},
    Answer {
        media_version: u16,
        sdp: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        proof: Option<String>,
    },
    Ice {
        mline: u32,
        candidate: String,
    },
    Error {
        code: String,
        message: String,
    },
}

fn valid_message(text: &str) -> bool {
    text.len() <= MESSAGE_LIMIT && text.trim_start().starts_with('{')
}

fn valid_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_pake<L: Unsigned>(value: &str) -> Result<Vec<u8>, ProtocolError> {
    if value.len() != BASE64URL_NOPAD.encode_len(L::USIZE) {
        return Err(ProtocolError::SerializationError);
    }
    BASE64URL_NOPAD
        .decode(value.as_bytes())
        .map_err(|_| ProtocolError::SerializationError)
}

impl ClientMessage {
    pub fn parse(text: &str) -> Result<Self, Error> {
        if valid_message(text)
            && let Ok(message) = serde_json::from_str(text)
        {
            let valid = match &message {
                Self::Hello { app_version } => !app_version.trim().is_empty(),
                Self::Pair { pin } => pin.as_deref().is_none_or(valid_pin),
                Self::PakeStart { message } => {
                    decode_pake::<CredentialRequestLen<Suite>>(message).is_ok()
                }
                Self::PakeFinish { message } => {
                    decode_pake::<CredentialFinalizationLen<Suite>>(message).is_ok()
                }
                Self::Begin { admission } => valid_hex(admission),
                Self::Resume { proof } => valid_hex(proof),
                Self::Offer { proof, .. } => proof.as_deref().is_none_or(valid_hex),
                _ => true,
            };
            if valid {
                return Ok(message);
            }
        }
        Err("Invalid signaling message.".into())
    }
}

impl Reply {
    pub fn parse(text: &str) -> Result<Self, Error> {
        if valid_message(text)
            && let Ok(reply) = serde_json::from_str(text)
        {
            let valid = match &reply {
                Self::Policy {
                    media,
                    app_version,
                    challenge,
                    ..
                } => {
                    !app_version.trim().is_empty()
                        && valid_media(media)
                        && challenge.as_deref().is_none_or(valid_hex)
                }
                Self::Capabilities { media, .. } => valid_media(media),
                Self::Admitted { admission } => valid_hex(admission),
                Self::Granted { resume_key } => valid_hex(resume_key),
                Self::Resumed { proof } => valid_hex(proof),
                Self::Answer { proof, .. } => proof.as_deref().is_none_or(valid_hex),
                Self::PakeResponse { message } => {
                    decode_pake::<CredentialResponseLen<Suite>>(message).is_ok()
                }
                Self::Error { message, .. } => !message
                    .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                    .is_empty(),
                _ => true,
            };
            if valid {
                return Ok(reply);
            }
        }
        Err(INVALID_REPLY.into())
    }

    pub fn native_policy(
        text: &str,
        negotiated: u16,
    ) -> Result<(bool, Vec<MediaCapability>, Option<Resolution>), Error> {
        #[derive(Deserialize)]
        struct Header {
            #[serde(rename = "type")]
            kind: String,
            version: Option<u16>,
        }

        if !valid_message(text) {
            return Err(INVALID_REPLY.into());
        }
        let header: Header = serde_json::from_str(text).map_err(|_| INVALID_REPLY)?;
        match header.kind.as_str() {
            "error" => {
                if let Self::Error { code, .. } = Self::parse(text)?
                    && code == "unsupported_version"
                {
                    return Err(UPDATE_GUIDANCE.into());
                }
            }
            "policy" => {
                let selected = header.version.ok_or(INVALID_REPLY)?;
                if selected == 0 {
                    return Err(INVALID_REPLY.into());
                }
                if selected != negotiated {
                    return Err(UPDATE_GUIDANCE.into());
                }
                if let Self::Policy {
                    media,
                    require_pin,
                    challenge: None,
                    display_resolution,
                    ..
                } = Self::parse(text)?
                {
                    return Ok((require_pin, media, display_resolution));
                }
            }
            _ => (),
        }
        Err(INVALID_REPLY.into())
    }

    pub fn busy(reason: &str) -> Self {
        Self::Busy {
            reason: reason.into(),
        }
    }

    pub fn invalid_admission() -> Self {
        Self::Error {
            code: "invalid_admission".into(),
            message: INVALID_ADMISSION_GUIDANCE.into(),
        }
    }

    pub fn failure(code: &str, message: String) -> String {
        match code {
            "generic" => message,
            "unsupported_version" => UPDATE_GUIDANCE.into(),
            "invalid_admission" => INVALID_ADMISSION_GUIDANCE.into(),
            "incompatible_format" => crate::media::INCOMPATIBLE_CAST.into(),
            _ => "The receiver could not complete the cast.".into(),
        }
    }

    pub fn error(message: impl ToString) -> Self {
        Self::Error {
            code: "generic".into(),
            message: message.to_string(),
        }
    }

    pub fn cast_error(error: Error) -> Self {
        if error.is::<crate::media::IncompatibleFormat>() {
            Self::Error {
                code: "incompatible_format".into(),
                message: error.to_string(),
            }
        } else {
            Self::error(error)
        }
    }
}

pub(crate) fn valid_ice(mline: u32, candidate: &str, media_lines: u32) -> bool {
    mline < media_lines && candidate.len() <= ICE_CANDIDATE_LIMIT && !candidate.contains('\0')
}

pub(crate) fn valid_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|digit| digit.is_ascii_digit())
}

pub(crate) fn random() -> Result<Secret, Error> {
    let mut secret = Secret::default();
    rand::SecureRandom::fill(&rand::SystemRandom::new(), secret.as_mut())
        .map_err(|_| "Cannot generate a secure pairing credential.")?;
    Ok(secret)
}

pub(crate) fn parse_secret(value: &str) -> Result<Secret, Error> {
    if value.len() != 64 {
        return Err("Invalid pairing credential.".into());
    }
    let mut secret = Secret::default();
    HEXLOWER
        .decode_mut(value.as_bytes(), secret.as_mut())
        .map_err(|_| "Invalid pairing credential.")?;
    Ok(secret)
}

pub(crate) fn fingerprint(token: &Secret) -> [u8; 32] {
    digest::digest(&digest::SHA256, token.as_ref())
        .as_ref()
        .try_into()
        .unwrap()
}

pub(crate) fn mac(token: &Secret, context: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_ref());
    HEXLOWER.encode(hmac::sign(&key, context).as_ref())
}

pub(crate) fn verify_mac(token: &Secret, context: &[u8], proof: &Secret) -> bool {
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, token.as_ref()),
        context,
        proof.as_ref(),
    )
    .is_ok()
}

pub(crate) fn login_context(version: u16, binding: &Secret) -> [u8; 34] {
    let mut context = [0; 34];
    context[..2].copy_from_slice(&version.to_be_bytes());
    context[2..].copy_from_slice(binding.as_ref());
    context
}

pub(crate) fn proof_context(
    version: u16,
    binding: &Secret,
    direction: u8,
    media: Option<(u16, &str)>,
) -> Vec<u8> {
    let mut context = Vec::with_capacity(35 + media.map_or(0, |(_, sdp)| 2 + sdp.len()));
    context.extend_from_slice(&login_context(version, binding));
    context.push(direction);
    if let Some((media_version, sdp)) = media {
        context.extend_from_slice(&media_version.to_be_bytes());
        context.extend_from_slice(sdp.as_bytes());
    }
    context
}

pub(crate) struct Suite;

impl CipherSuite for Suite {
    type OprfCs = Ristretto255;
    type KeyExchange = TripleDh<Ristretto255, sha2::Sha512>;
    type Ksf = opaque_ke::ksf::Identity;
}

const ROOM: &[u8] = b"Softscreen room PIN v1";

pub(crate) struct PinVerifier {
    setup: ServerSetup<Suite>,
    registration: ServerRegistration<Suite>,
}

impl PinVerifier {
    pub fn new(pin: &str) -> Result<Self, ProtocolError> {
        let mut rng = UnwrapErr(SysRng);
        let setup = ServerSetup::new(&mut rng);
        let start = ClientRegistration::<Suite>::start(&mut rng, pin.as_bytes())?;
        let registered = ServerRegistration::start(&setup, start.message, ROOM)?;
        let mut upload = start.state.finish(
            &mut rng,
            pin.as_bytes(),
            registered.message,
            ClientRegistrationFinishParameters::default(),
        )?;
        upload.export_key.zeroize();
        Ok(Self {
            setup,
            registration: ServerRegistration::finish(upload.message),
        })
    }

    pub fn start(
        &self,
        message: &str,
        context: &[u8; 34],
    ) -> Result<(ServerLogin<Suite>, String), Error> {
        let login = ServerLogin::start(
            &mut UnwrapErr(SysRng),
            &self.setup,
            Some(self.registration.clone()),
            CredentialRequest::deserialize(&decode_pake::<CredentialRequestLen<Suite>>(message)?)?,
            ROOM,
            ServerLoginParameters {
                context: Some(context),
                ..ServerLoginParameters::default()
            },
        )?;
        Ok((
            login.state,
            BASE64URL_NOPAD.encode(&login.message.serialize()),
        ))
    }
}

pub(crate) fn server_finish(
    state: ServerLogin<Suite>,
    message: &str,
    context: &[u8; 34],
) -> Result<(), ProtocolError> {
    let mut login = state.finish(
        CredentialFinalization::deserialize(&decode_pake::<CredentialFinalizationLen<Suite>>(
            message,
        )?)?,
        ServerLoginParameters {
            context: Some(context),
            ..ServerLoginParameters::default()
        },
    )?;
    login.session_key.zeroize();
    Ok(())
}

pub(crate) fn client_start(pin: &str) -> Result<(ClientLogin<Suite>, String), ProtocolError> {
    let login = ClientLogin::<Suite>::start(&mut UnwrapErr(SysRng), pin.as_bytes())?;
    Ok((
        login.state,
        BASE64URL_NOPAD.encode(&login.message.serialize()),
    ))
}

pub(crate) fn client_finish(
    state: ClientLogin<Suite>,
    message: &str,
    pin: &str,
    context: &[u8; 34],
) -> Result<String, ProtocolError> {
    let mut login = state.finish(
        &mut UnwrapErr(SysRng),
        pin.as_bytes(),
        CredentialResponse::deserialize(&decode_pake::<CredentialResponseLen<Suite>>(message)?)?,
        ClientLoginFinishParameters {
            context: Some(context),
            ..ClientLoginFinishParameters::default()
        },
    )?;
    login.export_key.zeroize();
    login.session_key.zeroize();
    Ok(BASE64URL_NOPAD.encode(&login.message.serialize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_accepts_the_end_marker_and_checks_utf8_bytes_and_media_lines() {
        assert!(valid_ice(0, "", 1));
        assert!(!valid_ice(1, "", 1));
        assert!(valid_ice(1, &"\u{e9}".repeat(4096), 2));
        assert!(!valid_ice(0, &format!("{}x", "\u{e9}".repeat(4096)), 1));
        assert!(!valid_ice(0, "a\0b", 1));
    }

    #[test]
    fn pin_verification_requires_the_same_pin_version_and_tls_exporter() {
        let verifier = PinVerifier::new("012345").unwrap();
        let tls = random().unwrap();
        let binding = login_context(VERSION, &tls);
        let other_version = login_context(2, &tls);
        let other_binding = login_context(VERSION, &random().unwrap());
        for (pin, exporter, expected) in [
            ("012345", &binding, true),
            ("012346", &binding, false),
            ("012345", &other_binding, false),
            ("012345", &other_version, false),
        ] {
            let (client, request) = client_start(pin).unwrap();
            let (server, response) = verifier.start(&request, &binding).unwrap();
            match client_finish(client, &response, pin, exporter) {
                Ok(finish) => {
                    assert!(expected);
                    server_finish(server, &finish, &binding).unwrap();
                }
                Err(error) => {
                    assert!(!expected);
                    assert_eq!(error, ProtocolError::InvalidLoginError);
                }
            }
        }
    }

    #[test]
    fn pake_messages_require_exact_serialized_lengths() {
        let pin = "012345";
        let context = login_context(VERSION, &random().unwrap());
        let verifier = PinVerifier::new(pin).unwrap();
        let (client, start) = client_start(pin).unwrap();
        let (_, response) = verifier.start(&start, &context).unwrap();
        let finish = client_finish(client, &response, pin, &context).unwrap();
        for (kind, payload) in [
            ("pake_start", start),
            ("pake_response", response),
            ("pake_finish", finish),
        ] {
            let bytes = BASE64URL_NOPAD.decode(payload.as_bytes()).unwrap();
            for size in [bytes.len() - 1, bytes.len(), bytes.len() + 1] {
                let mut data = bytes.clone();
                data.resize(size, 0);
                let frame =
                    serde_json::json!({"type": kind, "message": BASE64URL_NOPAD.encode(&data)})
                        .to_string();
                let valid = if kind == "pake_response" {
                    Reply::parse(&frame).is_ok()
                } else {
                    ClientMessage::parse(&frame).is_ok()
                };
                assert_eq!(valid, size == bytes.len(), "{kind} ({size} bytes)");
            }
        }
    }

    #[test]
    fn strict_v1_signaling() {
        for frame in [
            r#"{"type":"pair","pin":null}"#,
            r#"{"type":"pair","pin":"\uFF11\uFF12\uFF13\uFF14\uFF15\uFF16"}"#,
            r#"{"type":"begin","admission":"00"}"#,
            r#"{"type":"pake_start","message":"AA=="}"#,
            r#"{"type":"pake_finish","message":"AB"}"#,
            r#"{"type":"offer","media_version":1,"sdp":"v=0","proof":null}"#,
            r#"{"type":"open","extra":0}"#,
            r#"{"type":"stop","t\u0079pe":"open"}"#,
            r#"{"type":0}"#,
        ] {
            assert!(ClientMessage::parse(frame).is_err(), "{frame}");
        }
        for frame in [
            r#"{"type":"stopped","extra":true}"#,
            r#"{"type":"wrong_pin","extra":true}"#,
            r#"{"type":"stopped","t\u0079pe":"stopped"}"#,
            r#"{"type":"answer","media_version":1,"sdp":"","proof":null}"#,
            r#"{"type":"ice","mline":0.0,"candidate":""}"#,
            r#"{"type":"granted","resume_key":"abc"}"#,
            r#"{"type":"busy"}"#,
            r#"{"type":"error","message":"failed"}"#,
            r#"["stopped"]"#,
        ] {
            assert!(Reply::parse(frame).is_err(), "{frame}");
        }
        assert_eq!(
            serde_json::to_string(&ClientMessage::Pair { pin: None }).unwrap(),
            r#"{"type":"pair"}"#
        );
        let browser_policy = r#"{"type":"policy","version":1,"require_pin":false,"app_version":"1","media":[{"version":1,"receive_codecs":{"video":["av1","vp8"],"audio":[]},"max_resolution":{"width":4294967295,"height":2160}}],"challenge":"abababababababababababababababababababababababababababababababab"}"#;
        assert!(matches!(
            Reply::parse(browser_policy),
            Ok(Reply::Policy { .. })
        ));
        let mut frame = String::from(r#"{"type":"offer","media_version":1,"sdp":""#);
        frame.push_str(&"x".repeat(MESSAGE_LIMIT - frame.len() - 2));
        frame.push_str("\"}");
        assert!(ClientMessage::parse(&frame).is_ok());
        frame.push(' ');
        assert!(ClientMessage::parse(&frame).is_err());
        for (message, valid) in [
            (" \n\r\t", false),
            ("\u{00a0}", false),
            ("\u{000b}", false),
            ("\u{0085}", false),
            ("\u{feff}", false),
            (" \u{00a0}Unavailable. ", true),
        ] {
            let frame = serde_json::json!({"type": "error", "code": "generic", "message": message})
                .to_string();
            assert_eq!(Reply::parse(&frame).is_ok(), valid);
        }
    }

    #[test]
    fn native_bootstrap_selects_version_before_checking_the_schema() {
        let policy = r#"{"type":"policy","version":1,"require_pin":false,"app_version":"1","media":[{"version":1,"receive_codecs":{"video":["vp8","x.2"],"audio":[]}}]}"#;
        let (_, media, display) = Reply::native_policy(policy, 1).unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(display, None);
        assert!(Reply::native_policy(policy, 10).is_err());
        let unsupported = r#"{"type":"error","code":"unsupported_version","message":"Use v2."}"#;
        assert_eq!(
            Reply::native_policy(unsupported, 1)
                .unwrap_err()
                .to_string(),
            UPDATE_GUIDANCE
        );
        let duplicate_version = r#"{"type":"policy","version":2,"versio\u006e":2,"require_pin":false,"receive_codecs":{"video":[],"audio":[]},"challenge":"abababababababababababababababababababababababababababababababab"}"#;
        assert_eq!(
            Reply::native_policy(duplicate_version, 1)
                .unwrap_err()
                .to_string(),
            INVALID_REPLY
        );
        for code in [
            "generic",
            "invalid_admission",
            "incompatible_format",
            "unknown",
        ] {
            let frame =
                serde_json::json!({"type": "error", "code": code, "message": "detail"}).to_string();
            assert_eq!(
                Reply::native_policy(&frame, 1).unwrap_err().to_string(),
                INVALID_REPLY
            );
        }
        for frame in [
            policy.replace("\"version\":1", r#""version":2,"versio\u006e":1"#),
            policy.replace("\"type\":", r#""t\u0079pe":"policy","type":"#),
            policy.replace("\"version\":1", r#""version":"1""#),
            policy.replace("\"version\":1", r#""version":1.0"#),
            policy.replace(
                "\"version\":1",
                r#""version":1,"display_resolution":{"width":8192e0,"height":10}"#,
            ),
            policy.replace(
                "\"version\":1",
                r#""version":1,"display_resolution":{"width":0,"height":10}"#,
            ),
            policy.replace("\"version\":1", r#""version":1,"display_resolution":null"#),
            policy.replace("\"version\":1", r#""version":1,"challenge":null"#),
            policy.replace("\"audio\":[]", r#""audio":[],"data":[]"#),
            policy.replace(r#"{"video":["vp8","x.2"],"audio":[]}"#, r#"[["vp8"],[]]"#),
            policy.replace("\"x.2\"", "\"vp8\""),
            policy.replace("\"x.2\"", "\"VP8\""),
        ] {
            assert_eq!(
                Reply::native_policy(&frame, 1).unwrap_err().to_string(),
                INVALID_REPLY,
                "{frame}"
            );
        }
    }

    #[test]
    fn proof_vectors_bind_version_direction_and_sdp_bytes() {
        let key = Secret::new(std::array::from_fn(|i| 32 + i as u8));
        let binding = Secret::new(std::array::from_fn(|i| i as u8));
        for (direction, sdp, expected) in [
            (
                0,
                "",
                "f22f932334792ad478ae5db7ac3f3680d347173507e29c878d61cf9fd47bde69",
            ),
            (
                1,
                "",
                "7d1fac83f4b3bb68968075e699b9fc60b9a62c10ce1ed2769c0c7f1810779753",
            ),
            (
                2,
                "v=0\r\n",
                "22579016dfb9881afcc87d96be87eaa402df3293e3bf54fa4fa21ba6ef6831d0",
            ),
            (
                3,
                "v=0\r\n",
                "fac1bb8070cccf1a248d6ccb9f4c77a0adfb012c4399141d3fd04aacc3f5b608",
            ),
        ] {
            let media = (direction >= 2).then_some((1, sdp));
            assert_eq!(
                mac(&key, &proof_context(1, &binding, direction, media)),
                expected
            );
            let proof = parse_secret(expected).unwrap();
            assert!(!verify_mac(
                &key,
                &proof_context(2, &binding, direction, media),
                &proof
            ));
            if direction >= 2 {
                assert!(!verify_mac(
                    &key,
                    &proof_context(1, &binding, direction, Some((2, sdp))),
                    &proof
                ));
                assert!(!verify_mac(
                    &key,
                    &proof_context(1, &binding, direction, Some((1, "v=0\n"))),
                    &proof
                ));
            }
        }
    }

    #[test]
    fn wire_credentials_require_exactly_32_bytes() {
        let secret = random().unwrap();
        assert_eq!(
            &*parse_secret(&HEXLOWER.encode(secret.as_ref())).unwrap(),
            &*secret
        );
        for wrong in ["", "00", &"00".repeat(33), &"AA".repeat(32)] {
            assert!(parse_secret(wrong).is_err());
        }
    }
}
