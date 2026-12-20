use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout_at};
use url::Url;

use super::Error;
use super::control::{self, RENDERER, Renderer};
use crate::discovery::{MAX_PEERS, NearbyReceiver};
use crate::tv::Protocol;

pub(crate) async fn discover(host: Option<IpAddr>) -> Vec<NearbyReceiver> {
    let destination = host.unwrap_or(Ipv4Addr::new(239, 255, 255, 250).into());
    if host.is_some()
        && (destination.is_multicast()
            || destination.is_unspecified()
            || matches!(destination, IpAddr::V4(ip) if ip.is_broadcast()))
    {
        return Vec::new();
    }
    search(SocketAddr::new(destination, 1900))
        .await
        .unwrap_or_default()
}

pub(super) async fn socket(ip: IpAddr) -> std::io::Result<UdpSocket> {
    match ip {
        IpAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await,
        IpAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await,
    }
}

pub(super) async fn search(target: SocketAddr) -> Result<Vec<NearbyReceiver>, Error> {
    let socket = socket(target.ip()).await?;
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {target}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {RENDERER}\r\n\r\n"
    );
    // UPnP recommends repeating the UDP search in case a datagram is lost.
    for _ in 0..2 {
        socket.send_to(request.as_bytes(), target).await?;
    }
    let client = control::client()?;
    let mut seen = HashSet::new();
    let mut devices = FuturesUnordered::new();
    let mut rows = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut packet = vec![0; u16::MAX as usize];
    while seen.len() < MAX_PEERS && Instant::now() < deadline {
        tokio::select! {
            response = timeout_at(deadline, socket.recv_from(&mut packet)) => {
                let Ok(Ok((size, from))) = response else { break };
                if !target.ip().is_multicast() && from.ip() != target.ip() {
                    continue;
                }
                if let Some(url) = location(&packet[..size], from.ip())
                    && seen.insert(url.clone())
                {
                    devices.push(receiver(&client, url, from.ip()));
                }
            }
            Some(row) = devices.next(), if !devices.is_empty() => rows.extend(row),
        }
    }
    while let Some(row) = devices.next().await {
        rows.extend(row);
    }
    Ok(rows)
}

async fn receiver(client: &reqwest::Client, url: Url, ip: IpAddr) -> Option<NearbyReceiver> {
    let address = SocketAddr::new(ip, url.port_or_known_default()?);
    let location = url.to_string();
    let renderer = Renderer::load(client, url, ip).await.ok()?;
    Some(NearbyReceiver {
        name: renderer.name,
        address,
        require_pin: false,
        protocol: Protocol::Dlna { location },
    })
}

fn location(packet: &[u8], ip: IpAddr) -> Option<Url> {
    // Keep the UDP peer address. ssdp-client's search stream omits it.
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut response = httparse::Response::new(&mut headers);
    if !response.parse(packet).ok()?.is_complete() || response.code != Some(200) {
        return None;
    }
    let header = |name| {
        let field = response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))?;
        std::str::from_utf8(field.value).ok()
    };
    if !header("ST")?.eq_ignore_ascii_case(&RENDERER.to_string()) {
        return None;
    }
    let location = Url::parse(header("LOCATION")?).ok()?;
    control::check_host(&location, ip).ok()?;
    Some(location)
}
