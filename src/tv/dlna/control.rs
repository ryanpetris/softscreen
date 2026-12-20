use std::net::IpAddr;
use std::time::Duration;

use quick_xml::escape::escape;
use reqwest::{Client, RequestBuilder, redirect};
use serde::Deserialize;
use ssdp_client::URN;
use url::Url;

use super::{Error, Format};

const DOMAIN: &str = "schemas-upnp-org";
pub(super) const RENDERER: URN = URN::device(DOMAIN, "MediaRenderer", 1);

pub(super) fn client() -> Result<Client, Error> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?)
}

pub(super) fn check_host(url: &Url, ip: IpAddr) -> Result<(), Error> {
    if url.scheme() != "http"
        || url.host()
            != Some(match ip {
                IpAddr::V4(ip) => url::Host::Ipv4(ip),
                IpAddr::V6(ip) => url::Host::Ipv6(ip),
            })
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
    {
        return Err("The DLNA receiver advertised an invalid or off-host URL.".into());
    }
    Ok(())
}

async fn xml<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T, Error> {
    let response = request.send().await?.error_for_status()?;
    if !response.status().is_success() {
        return Err("The DLNA receiver redirected the request.".into());
    }
    Ok(quick_xml::de::from_reader(
        response.bytes().await?.as_ref(),
    )?)
}

#[derive(Deserialize)]
struct Description {
    #[serde(rename = "URLBase")]
    base: Option<String>,
    device: Device,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    device_type: String,
    friendly_name: String,
    service_list: Option<Services>,
    device_list: Option<Devices>,
}

#[derive(Deserialize)]
struct Devices {
    device: Vec<Device>,
}

impl Device {
    fn renderer(self) -> Option<Self> {
        if let Ok(URN::Device(domain, name, 1..)) = self.device_type.parse()
            && domain == DOMAIN
            && name == RENDERER.typ()
        {
            return Some(self);
        }
        self.device_list?
            .device
            .into_iter()
            .find_map(Self::renderer)
    }
}

#[derive(Deserialize)]
struct Services {
    service: Vec<Service>,
}

#[derive(Deserialize)]
struct Service {
    #[serde(rename = "serviceType")]
    kind: String,
    #[serde(rename = "controlURL")]
    control: String,
}

pub(super) struct Renderer {
    pub name: String,
    connection: Endpoint,
    transport: Endpoint,
}

struct Endpoint {
    kind: URN,
    url: Url,
}

impl Renderer {
    pub async fn load(client: &Client, location: Url, ip: IpAddr) -> Result<Self, Error> {
        check_host(&location, ip)?;
        let description: Description = xml(client.get(location.clone())).await?;
        let device = description
            .device
            .renderer()
            .ok_or("No DLNA MediaRenderer found.")?;
        let services = device.service_list.ok_or("Missing DLNA services.")?;
        let base = match description.base {
            Some(base) if !base.is_empty() => Url::parse(&base)?,
            _ => location,
        };
        check_host(&base, ip)?;
        let endpoint = |name: &str| -> Result<Endpoint, Error> {
            for service in &services.service {
                if let Ok(kind @ URN::Service(..)) = service.kind.parse()
                    && kind.domain_name() == DOMAIN
                    && kind.typ() == name
                    && kind.version() > 0
                {
                    let url = base.join(&service.control)?;
                    check_host(&url, ip)?;
                    return Ok(Endpoint { kind, url });
                }
            }
            Err(format!("The DLNA receiver has no {name} service.").into())
        };
        Ok(Self {
            name: crate::discovery::safe_name(&device.friendly_name),
            connection: endpoint("ConnectionManager")?,
            transport: endpoint("AVTransport")?,
        })
    }

    pub async fn format(&self, client: &Client, audio: bool) -> Result<Format, Error> {
        let Reply::GetProtocolInfoResponse { sink } =
            self.connection.call(client, "GetProtocolInfo", "").await?
        else {
            return Err("No DLNA playback formats received.".into());
        };
        Format::select(&sink, audio)
    }

    pub async fn set_uri(&self, client: &Client, uri: &str, format: Format) -> Result<(), Error> {
        let metadata = format!(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="0" parentID="-1" restricted="1"><dc:title>Softscreen</dc:title><upnp:class>object.item.videoItem</upnp:class><res protocolInfo="http-get:*:{}:{}">{uri}</res></item></DIDL-Lite>"#,
            format.mime,
            super::FEATURES
        );
        let args = format!(
            "<InstanceID>0</InstanceID><CurrentURI>{uri}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
            escape(metadata)
        );
        self.transport
            .call(client, "SetAVTransportURI", &args)
            .await?;
        Ok(())
    }

    pub async fn play(&self, client: &Client) -> Result<(), Error> {
        self.transport
            .call(client, "Play", "<InstanceID>0</InstanceID><Speed>1</Speed>")
            .await?;
        Ok(())
    }

    pub async fn stop(&self, client: &Client) -> Result<(), Error> {
        self.transport
            .call(client, "Stop", "<InstanceID>0</InstanceID>")
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "Body")]
    body: Body,
}

#[derive(Deserialize)]
struct Body {
    #[serde(rename = "$value")]
    reply: Reply,
}

#[derive(Deserialize)]
enum Reply {
    GetProtocolInfoResponse {
        #[serde(rename = "Sink")]
        sink: String,
    },
    SetAVTransportURIResponse,
    PlayResponse,
    StopResponse,
    Fault,
}

#[derive(Debug)]
pub(super) struct Rejected(&'static str);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The DLNA receiver rejected {}.", self.0)
    }
}

impl std::error::Error for Rejected {}

impl Endpoint {
    async fn call(
        &self,
        client: &Client,
        action: &'static str,
        args: &str,
    ) -> Result<Reply, Error> {
        let kind = &self.kind;
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{kind}">{args}</u:{action}></s:Body></s:Envelope>"#
        );
        let response: Envelope = xml(client
            .post(self.url.clone())
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", format!("\"{kind}#{action}\""))
            .body(body))
        .await
        .map_err(|error| -> Error {
            if error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_status)
            {
                return Rejected(action).into();
            }
            format!("DLNA {action} failed. {error}").into()
        })?;
        match (action, &response.body.reply) {
            ("GetProtocolInfo", Reply::GetProtocolInfoResponse { .. })
            | ("SetAVTransportURI", Reply::SetAVTransportURIResponse)
            | ("Play", Reply::PlayResponse)
            | ("Stop", Reply::StopResponse) => Ok(response.body.reply),
            (_, Reply::Fault) => Err(Rejected(action).into()),
            _ => Err(format!("Unexpected reply to DLNA {action}.").into()),
        }
    }
}
