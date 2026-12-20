use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use if_addrs::Interface;
use mdns_sd::{
    DaemonEvent, DaemonStatus, Error, IfKind, IfPredicate, Receiver, ServiceDaemon, ServiceInfo,
};
use rand::TryRng;
use tokio::sync::watch;
use tokio::time::{self, Instant, MissedTickBehavior};

#[cfg(target_os = "android")]
use super::android::{PublishMulticast, PublishTransport};
use super::{NearbyReceiver, PIN_KEY, SERVICE_TYPE, safe_name};

pub(super) const RETRY_DELAY: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);
const COMMAND_RETRY: Duration = Duration::from_millis(10);

#[derive(Clone, PartialEq, Eq)]
struct Link {
    name: String,
    index: Option<u32>,
    #[cfg(target_os = "windows")]
    adapter_name: String,
    #[cfg(target_os = "android")]
    transport: PublishTransport,
}

impl Link {
    fn includes(&self, candidate: &Interface) -> bool {
        // Windows can assign different indices to IPv4 and IPv6 on one adapter.
        #[cfg(target_os = "windows")]
        let same_adapter = self.adapter_name == candidate.adapter_name;
        #[cfg(not(target_os = "windows"))]
        let same_adapter = self.index == candidate.index;
        same_adapter && self.name == candidate.name
    }
}

fn listener_interface(address: SocketAddr) -> Option<Link> {
    let ip = address.ip();
    if address.port() == 0
        || ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
        || matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local() || ip.to_ipv4_mapped().is_some())
    {
        return None;
    }
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|interface| {
            if interface.ip() != ip || !interface.is_oper_up() || interface.is_p2p() {
                return None;
            }
            Some(Link {
                #[cfg(target_os = "android")]
                transport: PublishTransport::for_listener(&interface.name, ip)?,
                name: interface.name,
                index: interface.index,
                #[cfg(target_os = "windows")]
                adapter_name: interface.adapter_name,
            })
        })
}

fn service(receiver: &NearbyReceiver, hostname: &str) -> mdns_sd::Result<ServiceInfo> {
    let ip = receiver.address.ip();
    let pin = if receiver.require_pin { "1" } else { "0" };
    ServiceInfo::new(
        &format!("{SERVICE_TYPE}.local."),
        &safe_name(&receiver.name),
        hostname,
        ip,
        receiver.address.port(),
        &[(PIN_KEY, pin), ("v", &crate::pairing::VERSION.to_string())][..],
    )
}

pub(super) async fn shutdown(daemon: &ServiceDaemon) {
    loop {
        match daemon.shutdown() {
            Ok(done) => {
                let _ = done.recv_async().await;
                return;
            }
            Err(Error::Again) => time::sleep(COMMAND_RETRY).await,
            Err(Error::DaemonShutdown) => return,
            Err(error) => {
                // A wake error can leave the command queued.
                eprintln!("mDNS shutdown: {error}");
                return;
            }
        }
    }
}

pub(super) async fn quit_within_budget(stop: impl Future<Output = ()>) {
    if time::timeout(SHUTDOWN_TIMEOUT, stop).await.is_err() {
        eprintln!("mDNS shutdown timed out");
    }
}

async fn wait_for_exit(mut desired: watch::Receiver<Option<NearbyReceiver>>) {
    let _ = desired.wait_for(|_| false).await;
}

async fn monitor(daemon: &ServiceDaemon) -> mdns_sd::Result<Receiver<DaemonEvent>> {
    loop {
        match daemon.monitor() {
            Ok(events) => return Ok(events),
            Err(Error::DaemonShutdown) => return Err(Error::DaemonShutdown),
            Err(_) => time::sleep(COMMAND_RETRY).await,
        }
    }
}

async fn link_ready(daemon: &ServiceDaemon, link: &Link, ip: IpAddr) -> mdns_sd::Result<()> {
    let status = daemon.status()?;
    let status = time::timeout(RETRY_DELAY, status.recv_async())
        .await
        .map_err(|_| Error::Msg("mDNS readiness check timed out".into()))?
        .map_err(|_| Error::DaemonShutdown)?;
    let DaemonStatus::Running(state) = status else {
        return Err(Error::DaemonShutdown);
    };
    let socket = if ip.is_ipv4() {
        state.ipv4_socket()
    } else {
        state.ipv6_socket()
    };
    if !socket.is_bound() {
        return Err(Error::Msg(format!("mDNS socket unavailable for {ip}")));
    }
    let joined = state
        .enabled_intfs()
        .iter()
        .find(|candidate| {
            candidate.name() == link.name && candidate.index() == link.index.unwrap_or(0)
        })
        .and_then(|candidate| {
            if ip.is_ipv4() {
                candidate.ipv4()
            } else {
                candidate.ipv6()
            }
        })
        .is_some_and(|membership| membership.is_joined() && membership.addrs().contains(&ip));
    if !joined {
        return Err(Error::Msg(format!("mDNS multicast unavailable for {ip}")));
    }
    Ok(())
}

async fn publish(
    link: Link,
    mut current: NearbyReceiver,
    hostname: &str,
    desired: &mut watch::Receiver<Option<NearbyReceiver>>,
) -> mdns_sd::Result<()> {
    #[cfg(target_os = "android")]
    let wifi_lock = (link.transport == PublishTransport::Wifi)
        .then(PublishMulticast::acquire)
        .transpose()
        .map_err(|error| Error::Msg(error.to_string()))?;
    let daemon = ServiceDaemon::new()?;
    let exit = wait_for_exit(desired.clone());
    tokio::pin!(exit);
    let events = tokio::select! {
        biased;
        events = monitor(&daemon) => events?,
        () = &mut exit => {
            quit_within_budget(shutdown(&daemon)).await;
            return Ok(());
        }
    };
    let result = async {
        // Keep both IP families available on the listener's link.
        let allowed = link.clone();
        daemon.disable_interface(IfKind::Predicate(IfPredicate::new(move |candidate| {
            !allowed.includes(candidate)
        })))?;
        tokio::select! {
            biased;
            _ = desired.changed() => return Ok(()),
            ready = link_ready(&daemon, &link, current.address.ip()) => ready?,
        }
        daemon.register(service(&current, hostname)?)?;
        let mut reconcile = time::interval_at(Instant::now() + RETRY_DELAY, RETRY_DELAY);
        reconcile.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                change = desired.changed() => {
                    if change.is_err() {
                        return Ok(());
                    }
                    let next = desired.borrow_and_update().clone();
                    let Some(next) = next.filter(|next| next.address == current.address) else {
                        return Ok(());
                    };
                    if next != current {
                        daemon.register(service(&next, hostname)?)?;
                        current = next;
                    }
                }
                _ = reconcile.tick() => {
                    if listener_interface(current.address).as_ref() != Some(&link) {
                        return Ok(());
                    }
                    #[cfg(target_os = "android")]
                    if let Some(lock) = &wifi_lock {
                        lock.refresh().map_err(|error| Error::Msg(error.to_string()))?;
                    }
                }
                event = events.recv_async() => match event {
                    Ok(DaemonEvent::Error(error)) => return Err(error),
                    Ok(DaemonEvent::IpDel(ip)) if ip == current.address.ip() => {
                        return Err(Error::Msg(format!("mDNS lost its address {ip}")));
                    }
                    Ok(_) => {}
                    Err(_) => return Err(Error::DaemonShutdown),
                }
            }
        }
    }
    .await;

    let stop = async {
        shutdown(&daemon).await;
        // mdns-sd drops the monitor senders after both multicast sockets.
        while events.recv_async().await.is_ok() {}
    };
    tokio::pin!(stop);
    tokio::select! {
        biased;
        () = &mut stop => {}
        () = &mut exit => quit_within_budget(stop).await,
    }
    result
}

pub(super) async fn advertise(
    mut desired: watch::Receiver<Option<NearbyReceiver>>,
    #[cfg(target_os = "windows")] mdns: &tokio::sync::Mutex<()>,
) {
    let Ok(tag) = rand::rngs::SysRng.try_next_u64() else {
        return;
    };
    let hostname = format!("softscreen-{tag:016x}.local.");
    while desired.has_changed().is_ok() {
        let receiver = match desired.wait_for(Option::is_some).await {
            Ok(receiver) => receiver.as_ref().unwrap().clone(),
            Err(_) => break,
        };
        if let Some(link) = listener_interface(receiver.address) {
            // Windows DNS-SD needs exclusive use of local mDNS during Cast setup.
            #[cfg(target_os = "windows")]
            let _guard = tokio::select! {
                biased;
                _ = desired.changed() => continue,
                guard = mdns.lock() => guard,
            };
            match publish(link, receiver, &hostname, &mut desired).await {
                Ok(()) => continue,
                Err(error) => eprintln!("mDNS advertisement: {error}"),
            }
        }
        tokio::select! {
            _ = desired.changed() => {}
            _ = time::sleep(RETRY_DELAY) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_advertises_version_with_either_pin_setting() {
        let mut receiver = NearbyReceiver {
            protocol: crate::tv::Protocol::Softscreen,
            name: "Studio".into(),
            address: "192.0.2.1:8443".parse().unwrap(),
            require_pin: false,
        };
        for (require_pin, pin) in [(false, "0"), (true, "1")] {
            receiver.require_pin = require_pin;
            let info = service(&receiver, "softscreen.local.").unwrap();
            assert_eq!(info.get_property_val_str(PIN_KEY), Some(pin));
            assert_eq!(info.get_property_val_str("v"), Some("1"));
        }
    }
}
