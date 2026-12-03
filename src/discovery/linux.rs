use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, instance_name_unescaped};
use tokio::sync::watch;

use super::publish::{RETRY_DELAY, quit_within_budget, shutdown};
use super::{MAX_PEERS, NearbyReceiver, PIN_KEY, SERVICE_TYPE, safe_name};

const MAX_ADDRESSES: usize = 8;

pub(super) async fn browse(
    mut active: watch::Receiver<bool>,
    updates: watch::Sender<Vec<NearbyReceiver>>,
) {
    while *active.borrow_and_update() {
        match ServiceDaemon::new() {
            Ok(daemon) => {
                tokio::select! {
                    biased;
                    _ = active.changed() => {}
                    _ = scan(&daemon, &updates) => {}
                }
                quit_within_budget(shutdown(&daemon)).await;
            }
            Err(error) => eprintln!("mDNS browse: {error}"),
        }
        updates.send_if_modified(|rows| {
            let changed = !rows.is_empty();
            rows.clear();
            changed
        });
        tokio::select! {
            _ = active.wait_for(|enabled| !*enabled) => return,
            _ = tokio::time::sleep(RETRY_DELAY) => {}
        }
    }
}

async fn scan(daemon: &ServiceDaemon, updates: &watch::Sender<Vec<NearbyReceiver>>) {
    let events = match daemon.browse(&format!("{SERVICE_TYPE}.local.")) {
        Ok(events) => events,
        Err(error) => {
            eprintln!("mDNS browse: {error}");
            return;
        }
    };
    let mut peers = HashMap::<String, Vec<NearbyReceiver>>::new();
    while let Ok(event) = events.recv_async().await {
        match event {
            ServiceEvent::ServiceResolved(service) => {
                if peers.len() == MAX_PEERS && !peers.contains_key(&service.fullname) {
                    continue;
                }
                let rows = receivers(&service);
                if rows.is_empty() {
                    peers.remove(&service.fullname);
                } else {
                    peers.insert(service.fullname, rows);
                }
            }
            ServiceEvent::ServiceRemoved(_, name) => {
                if peers.remove(&name).is_none() {
                    continue;
                }
            }
            _ => continue,
        }
        let mut rows: Vec<_> = peers.values().flatten().cloned().collect();
        rows.sort_unstable_by(|a, b| {
            (&a.name, a.address, a.require_pin).cmp(&(&b.name, b.address, b.require_pin))
        });
        updates.send_if_modified(|previous| {
            if *previous == rows {
                return false;
            }
            *previous = rows;
            true
        });
    }
}

fn receivers(service: &ResolvedService) -> Vec<NearbyReceiver> {
    if service.port == 0 {
        return Vec::new();
    }
    let name = safe_name(&instance_name_unescaped(&service.fullname));
    let require_pin = service.get_property_val_str(PIN_KEY) == Some("1");
    let mut seen = HashSet::new();
    service
        .get_addresses()
        .iter()
        .filter_map(|ip| usable_ip(ip.to_ip_addr()))
        .filter(|ip| seen.insert(*ip))
        .take(MAX_ADDRESSES)
        .map(|ip| NearbyReceiver {
            name: name.clone(),
            address: SocketAddr::new(ip, service.port),
            require_pin,
        })
        .collect()
}

fn usable_ip(ip: IpAddr) -> Option<IpAddr> {
    let ip = ip.to_canonical();
    (!ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
        && !matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local()))
    .then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearby_treats_version_hints_as_advisory() {
        for version in [None, Some("invalid"), Some("2")] {
            let mut properties = vec![(PIN_KEY, "1")];
            properties.extend(version.map(|value| ("v", value)));
            let service = mdns_sd::ServiceInfo::new(
                &format!("{SERVICE_TYPE}.local."),
                "Room",
                "room.local.",
                "192.0.2.10",
                8443,
                properties.as_slice(),
            )
            .unwrap()
            .as_resolved_service();
            assert_eq!(
                receivers(&service),
                [NearbyReceiver {
                    name: "Room".into(),
                    address: "192.0.2.10:8443".parse().unwrap(),
                    require_pin: true,
                }]
            );
        }
    }

    #[test]
    fn nearby_addresses_omit_unusable_endpoints() {
        for address in ["192.0.2.10", "::ffff:192.0.2.10", "2001:db8::1"] {
            assert!(usable_ip(address.parse().unwrap()).is_some(), "{address}");
        }
        for address in [
            "0.0.0.0",
            "127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:255.255.255.255",
        ] {
            assert_eq!(usable_ip(address.parse().unwrap()), None, "{address}");
        }
    }
}
