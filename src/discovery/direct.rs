use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{DNSClass, Name, RData, RecordType, rdata::TXT};
use mdns_sd::{HostnameResolutionEvent, ScopedIp, ServiceDaemon};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout, timeout_at};

use super::{MAX_PEERS, NearbyReceiver, SERVICE_TYPES, Service, nearby};
use crate::platform::casting::Error;
use crate::tv::{Protocol, dlna};
use crate::{DEFAULT_PORT, sender};

const MDNS_ROUND: Duration = Duration::from_secs(2);

pub(crate) async fn resolve(
    input: &str,
    known: &[NearbyReceiver],
    own: Option<SocketAddr>,
) -> Result<Vec<NearbyReceiver>, Error> {
    let addresses = addresses(input).await?;
    let own = own.map(canonical);
    let mut lookups = FuturesUnordered::new();
    let mut seen = HashSet::new();
    for address in addresses {
        let address = canonical(address);
        let ip = address.ip();
        if !ip.is_unspecified()
            && !ip.is_multicast()
            && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
            && seen.insert(address)
        {
            lookups.push(discover(address, known, own));
        }
    }
    let mut rows = Vec::new();
    while let Some(found) = lookups.next().await {
        rows.extend(found);
    }
    if rows.is_empty() {
        if own.is_some_and(|addr| seen.contains(&addr)) {
            return Err("Enter another receiver's address.".into());
        }
        return Err("No compatible receiver found at this address.".into());
    }
    Ok(nearby(rows))
}

fn canonical(mut address: SocketAddr) -> SocketAddr {
    address.set_ip(address.ip().to_canonical());
    address
}

async fn addresses(input: &str) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(address) = sender::address(input) {
        return Ok(vec![address]);
    }
    let result = timeout(
        Duration::from_secs(10),
        sender::resolve_host(input, DEFAULT_PORT),
    )
    .await;
    if let Ok(Ok(addresses)) = result
        && !addresses.is_empty()
    {
        return Ok(addresses);
    }
    let name = input.trim_end_matches('.').to_ascii_lowercase();
    if name.ends_with(".local") {
        return local_addresses(&format!("{name}.")).await;
    }
    Err("The receiver's hostname did not resolve to an address.".into())
}

async fn local_addresses(name: &str) -> Result<Vec<SocketAddr>, Error> {
    // Some system resolvers have no .local support. Stop the daemon on cancellation too.
    struct Resolver(ServiceDaemon);
    impl Drop for Resolver {
        fn drop(&mut self) {
            let _ = self.0.shutdown();
        }
    }
    let daemon = Resolver(ServiceDaemon::new()?);
    let events = daemon
        .0
        .resolve_hostname(name, Some(MDNS_ROUND.as_millis() as u64))?;
    let mut addresses = Vec::new();
    while let Ok(event) = events.recv_async().await {
        match event {
            HostnameResolutionEvent::AddressesFound(_, ips) => {
                for ip in ips {
                    let mut address = SocketAddr::new(ip.to_ip_addr(), DEFAULT_PORT);
                    if let (ScopedIp::V6(ip), SocketAddr::V6(addr)) = (ip, &mut address)
                        && ip.addr().is_unicast_link_local()
                    {
                        addr.set_scope_id(ip.scope_id().index);
                    }
                    addresses.push(address);
                }
            }
            HostnameResolutionEvent::SearchStopped(_)
            | HostnameResolutionEvent::SearchTimeout(_) => break,
            _ => {}
        }
    }
    Ok(addresses)
}

async fn discover(
    address: SocketAddr,
    known: &[NearbyReceiver],
    own: Option<SocketAddr>,
) -> Vec<NearbyReceiver> {
    let mut target = address;
    target.set_port(5353);
    let (mdns, renderers, default) = tokio::join!(
        query(target),
        dlna::discover(Some(address.ip())),
        probe(address, own),
    );
    let mut rows = matching(address, known);
    rows.extend(mdns.unwrap_or_default());
    rows.extend(renderers);
    merge_default(rows, address, own, default)
}

fn matching(address: SocketAddr, known: &[NearbyReceiver]) -> Vec<NearbyReceiver> {
    known
        .iter()
        .filter_map(|row| {
            let mut endpoint = canonical(row.address);
            endpoint.set_port(address.port());
            if endpoint != address {
                return None;
            }
            let mut matched = row.clone();
            matched.address = canonical(row.address);
            Some(matched)
        })
        .collect()
}

fn merge_default(
    mut rows: Vec<NearbyReceiver>,
    address: SocketAddr,
    own: Option<SocketAddr>,
    confirmed: bool,
) -> Vec<NearbyReceiver> {
    rows.retain(|row| {
        row.protocol != Protocol::Softscreen
            || (Some(row.address) != own && (row.address != address || confirmed))
    });
    if confirmed
        && !rows
            .iter()
            .any(|row| row.protocol == Protocol::Softscreen && row.address == address)
    {
        rows.push(NearbyReceiver {
            protocol: Protocol::Softscreen,
            name: "Softscreen".into(),
            address,
            require_pin: false,
        });
    }
    rows
}

async fn probe(address: SocketAddr, own: Option<SocketAddr>) -> bool {
    Some(address) != own && sender::probe(&address.to_string()).await.is_ok()
}

#[derive(Default)]
struct Instance {
    port: Option<u16>,
    txt: Option<TXT>,
    advertised: bool,
    requested: bool,
}

impl Instance {
    fn property(&self, key: &str) -> Option<String> {
        let field = self.txt.as_ref()?.txt_data.iter().find(|field| {
            field
                .split(|b| *b == b'=')
                .next()
                .is_some_and(|k| k.eq_ignore_ascii_case(key.as_bytes()))
        })?;
        std::str::from_utf8(field.get(key.len() + 1..)?)
            .ok()
            .map(str::to_owned)
    }
}

async fn send(socket: &UdpSocket, name: &Name, kind: RecordType) -> Result<(), Error> {
    let mut message = Message::new(0, MessageType::Query, OpCode::Query);
    message.add_query(Query::query(name.clone(), kind));
    socket.send(&message.to_vec()?).await?;
    Ok(())
}

async fn query(target: SocketAddr) -> Result<Vec<NearbyReceiver>, Error> {
    let bind: IpAddr = match target {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((bind, 0)).await?;
    // RFC 6762 section 5.5. A connected socket accepts only the requested peer.
    socket.connect(target).await?;
    let mut kinds = HashMap::new();
    for kind in SERVICE_TYPES {
        let name = Name::from_ascii(format!("{kind}.local."))?;
        send(&socket, &name, RecordType::PTR).await?;
        kinds.insert(name, kind);
    }

    let mut instances = HashMap::<Name, Instance>::new();
    let deadline = Instant::now() + MDNS_ROUND;
    let mut packet = [0; 9000];
    while Instant::now() < deadline
        && let Ok(Ok(size)) = timeout_at(deadline, socket.recv(&mut packet)).await
    {
        let Ok(message) = Message::from_vec(&packet[..size]) else {
            continue;
        };
        if message.metadata.message_type != MessageType::Response
            || message.metadata.response_code != ResponseCode::NoError
        {
            continue;
        }
        for record in message.answers.into_iter().chain(message.additionals) {
            if record.dns_class != DNSClass::IN || record.ttl == 0 {
                continue;
            }
            let name = match &record.data {
                RData::PTR(ptr) if ptr.0.base_name() == record.name => ptr.0.clone(),
                RData::SRV(_) | RData::TXT(_) => record.name,
                _ => continue,
            };
            if !kinds.contains_key(&name.base_name())
                || (instances.len() == MAX_PEERS && !instances.contains_key(&name))
            {
                continue;
            }
            let instance = instances.entry(name).or_default();
            match record.data {
                RData::PTR(_) => instance.advertised = true,
                RData::SRV(srv) if srv.port != 0 && !srv.target.is_root() => {
                    instance.port = Some(srv.port)
                }
                RData::TXT(txt) => instance.txt = Some(txt),
                _ => {}
            }
        }
        // A PTR reply can omit the additional SRV and TXT records.
        for (name, instance) in &mut instances {
            if !instance.advertised || instance.requested {
                continue;
            }
            instance.requested = true;
            if instance.port.is_none() {
                send(&socket, name, RecordType::SRV).await?;
            }
            if instance.txt.is_none() {
                send(&socket, name, RecordType::TXT).await?;
            }
        }
    }
    Ok(instances
        .into_iter()
        .filter(|(_, instance)| instance.advertised)
        .filter_map(|(name, instance)| {
            let kind = kinds.get(&name.base_name())?;
            let label = std::str::from_utf8(name.iter().next()?).ok()?;
            let service = Service::from_txt(kind, label, |key| instance.property(key))?;
            let mut address = target;
            address.set_port(instance.port?);
            Some(service.at(address))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::{
        Record,
        rdata::{PTR, SRV},
    };

    #[tokio::test]
    async fn bare_ipv6_keeps_its_scope_and_skips_our_listener() {
        let scoped = addresses("fe80::1%3").await.unwrap()[0];
        assert_eq!(scoped, "[fe80::1%3]:62374".parse().unwrap());
        assert_eq!(canonical(scoped), scoped);
        assert!(!probe(scoped, Some(scoped)).await);
        assert!(resolve("::", &[], None).await.is_err());
    }

    #[test]
    fn default_probe_keeps_advertised_hints_and_excludes_the_local_fallback_port() {
        let address = "192.0.2.2:62374".parse().unwrap();
        let mut known = NearbyReceiver {
            protocol: Protocol::Softscreen,
            name: "Office".into(),
            address,
            require_pin: true,
        };
        let mut rows = vec![known.clone(), known.clone()];
        known.address.set_port(8443);
        rows.push(known.clone());
        known.address = "192.0.2.3:62374".parse().unwrap();
        known.protocol = Protocol::GoogleCast;
        rows.push(known);
        let rows = nearby(matching(address, &rows));
        assert_eq!(rows.len(), 2);
        let custom = "192.0.2.2:8443".parse().unwrap();
        let advertised = merge_default(rows.clone(), address, None, false);
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].address, custom);
        let found = merge_default(rows, address, Some(custom), true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Office");
        assert!(found[0].require_pin);
        assert_eq!(
            merge_default(Vec::new(), address, None, true)[0].address,
            address
        );
    }

    #[tokio::test]
    async fn unicast_follows_ptr_to_srv_and_txt_at_the_requested_host() {
        let responder = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = responder.local_addr().unwrap();
        let fixture = async {
            let cast = Name::from_ascii("_googlecast._tcp.local.").unwrap();
            let instance = cast.prepend_label("Display").unwrap();
            let mut packet = [0; 1024];
            let mut asked = HashSet::new();
            for _ in 0..5 {
                let (size, from) = responder.recv_from(&mut packet).await.unwrap();
                let request = Message::from_vec(&packet[..size]).unwrap();
                let question = &request.queries[0];
                let data = match question.query_type() {
                    RecordType::PTR => {
                        asked.insert(question.name().clone());
                        if question.name() != &cast {
                            continue;
                        }
                        RData::PTR(PTR(instance.clone()))
                    }
                    RecordType::SRV => {
                        assert_eq!(question.name(), &instance);
                        RData::SRV(SRV::new(
                            0,
                            0,
                            8009,
                            Name::from_ascii("display.local.").unwrap(),
                        ))
                    }
                    RecordType::TXT => {
                        assert_eq!(question.name(), &instance);
                        let fields = ["ca=5", "FN=Studio", "pin=1"];
                        RData::TXT(TXT::try_new(fields.into_iter().map(str::as_bytes)).unwrap())
                    }
                    other => panic!("Unexpected question {other}"),
                };
                let mut reply = Message::response(request.metadata.id, OpCode::Query);
                let mut record = Record::from_rdata(question.name().clone(), 120, data);
                record.mdns_cache_flush = question.query_type() != RecordType::PTR;
                reply.add_answer(record);
                responder
                    .send_to(&reply.to_vec().unwrap(), from)
                    .await
                    .unwrap();
            }
            assert_eq!(asked.len(), SERVICE_TYPES.len());
        };
        let (reply, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(query(target), fixture)
        })
        .await
        .unwrap();
        assert_eq!(
            reply.unwrap(),
            [NearbyReceiver {
                protocol: Protocol::GoogleCast,
                name: "Studio".into(),
                address: SocketAddr::new(target.ip(), 8009),
                require_pin: false,
            }]
        );
    }
}
