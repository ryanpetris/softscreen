#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
use android as provider;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as provider;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as provider;
#[cfg(any(target_os = "android", target_os = "linux", target_os = "windows"))]
mod publish;
#[cfg(target_os = "macos")]
use provider::advertise;
#[cfg(any(target_os = "android", target_os = "linux", target_os = "windows"))]
use publish::advertise;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as provider;

mod direct;
pub(crate) use direct::resolve;

use std::io;
use std::net::SocketAddr;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use winit::event_loop::EventLoopProxy;

use crate::capture::{AccessPolicy, Event};
use crate::tv::{Protocol, dlna};

pub(crate) const SERVICE_TYPE: &str = "_softscreen._tcp";
const CAST: &str = "_googlecast._tcp";
const AIRPLAY: &str = "_airplay._tcp";
const SERVICE_TYPES: [&str; 3] = [SERVICE_TYPE, CAST, AIRPLAY];
pub(crate) const PIN_KEY: &str = "pin";
/// The most receivers a provider keeps while browsing. It admits the first
/// ones it finds and makes room only as they leave.
pub(crate) const MAX_PEERS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NearbyReceiver {
    pub protocol: Protocol,
    pub name: String,
    pub address: SocketAddr,
    pub require_pin: bool,
}

struct Service {
    protocol: Protocol,
    name: String,
    require_pin: bool,
}

impl Service {
    fn from_txt(
        kind: &str,
        label: &str,
        property: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut name = label.to_owned();
        let protocol = match kind {
            SERVICE_TYPE => Protocol::Softscreen,
            CAST => {
                // Cast capability bit zero indicates video output.
                if property("ca")?.parse::<u32>().ok()? & 1 == 0 {
                    return None;
                }
                if let Some(friendly) = property("fn").filter(|s| !s.trim().is_empty()) {
                    name = friendly;
                }
                Protocol::GoogleCast
            }
            AIRPLAY => {
                // The first features word carries the screen mirroring flag.
                let features = property("features")?;
                let low = features.split(',').next()?;
                let flags = match low.strip_prefix("0x").or_else(|| low.strip_prefix("0X")) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => low.parse::<u32>().ok()?,
                };
                if flags & (1 << 7) == 0 {
                    return None;
                }
                Protocol::AirPlay
            }
            _ => return None,
        };
        Some(Self {
            protocol,
            name: safe_name(&name),
            require_pin: kind == SERVICE_TYPE && property(PIN_KEY).as_deref() == Some("1"),
        })
    }

    fn at(&self, address: SocketAddr) -> NearbyReceiver {
        NearbyReceiver {
            protocol: self.protocol.clone(),
            name: self.name.clone(),
            address,
            require_pin: self.require_pin,
        }
    }
}

pub(crate) type ListenerAddress = watch::Sender<Option<SocketAddr>>;

struct Browse {
    active: watch::Receiver<bool>,
    updates: watch::Sender<Vec<NearbyReceiver>>,
}

struct Scan {
    active: watch::Sender<bool>,
    updates: watch::Receiver<Vec<NearbyReceiver>>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.active.send_replace(false);
    }
}

pub(crate) struct Discovery {
    requests: Option<mpsc::UnboundedSender<Browse>>,
    scan: Option<Scan>,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Discovery {
    pub fn start(
        proxy: EventLoopProxy<Event>,
        name: String,
        policy: watch::Receiver<AccessPolicy>,
        listening: watch::Receiver<Option<SocketAddr>>,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (requests, scans) = mpsc::unbounded_channel();
        let (shutdown, exiting) = oneshot::channel();
        let name = safe_name(&name);
        let worker = thread::Builder::new()
            .name("discovery".into())
            .spawn(move || {
                runtime.block_on(async {
                    let (desired, advertisement) = watch::channel(None);
                    #[cfg(target_os = "windows")]
                    let mdns = tokio::sync::Mutex::new(());
                    tokio::join!(
                        update_advertisement(name, policy, listening, desired, exiting),
                        advertise(
                            advertisement,
                            #[cfg(target_os = "windows")]
                            &mdns,
                        ),
                        browse(
                            scans,
                            proxy,
                            #[cfg(target_os = "windows")]
                            &mdns,
                        ),
                    );
                });
            })?;
        Ok(Self {
            requests: Some(requests),
            scan: None,
            shutdown: Some(shutdown),
            worker: Some(worker),
        })
    }

    pub fn set_browsing(&mut self, active: bool) -> bool {
        if !active {
            return self.scan.take().is_some();
        }
        if self.scan.is_none()
            && let Some(requests) = &self.requests
        {
            let (enabled, active) = watch::channel(false);
            let (updates, results) = watch::channel(Vec::new());
            enabled.send_replace(true);
            if requests.send(Browse { active, updates }).is_ok() {
                self.scan = Some(Scan {
                    active: enabled,
                    updates: results,
                });
            } else {
                self.requests = None;
            }
        }
        false
    }

    pub fn nearby(&self) -> Vec<NearbyReceiver> {
        self.scan
            .as_ref()
            .map_or_else(Vec::new, |scan| nearby(scan.updates.borrow().clone()))
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.scan.take();
        self.requests.take();
        self.shutdown.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn update_advertisement(
    name: String,
    mut policy: watch::Receiver<AccessPolicy>,
    mut listening: watch::Receiver<Option<SocketAddr>>,
    desired: watch::Sender<Option<NearbyReceiver>>,
    mut exiting: oneshot::Receiver<()>,
) {
    loop {
        let address = *listening.borrow_and_update();
        let require_pin = policy.borrow_and_update().pin().is_some();
        desired.send_if_modified(|current| {
            if current.as_ref().map(|r| (r.address, r.require_pin))
                == address.map(|address| (address, require_pin))
            {
                return false;
            }
            *current = address.map(|address| NearbyReceiver {
                protocol: Protocol::Softscreen,
                name: name.clone(),
                address,
                require_pin,
            });
            true
        });
        let changed = tokio::select! {
            changed = listening.changed() => changed,
            changed = policy.changed() => changed,
            _ = &mut exiting => return,
        };
        if changed.is_err() {
            break;
        }
    }
    desired.send_if_modified(|current| current.take().is_some());
    // Keep the channel open after a listener failure. Its closure signals app exit.
    let _ = exiting.await;
}

async fn browse(
    mut scans: mpsc::UnboundedReceiver<Browse>,
    proxy: EventLoopProxy<Event>,
    #[cfg(target_os = "windows")] mdns: &tokio::sync::Mutex<()>,
) {
    while let Some(Browse { active, updates }) = scans.recv().await {
        if !*active.borrow() {
            continue;
        }
        // Each activation has its own results, so late callbacks cannot
        // repopulate the list after Cast setup closes or reopens.
        let (services, mut receivers) = watch::channel(Vec::new());
        let wake = || {
            let _ = proxy.send_event(Event::Frame);
        };
        let browsing = provider::browse(
            active.clone(),
            services.clone(),
            #[cfg(target_os = "windows")]
            mdns,
        );
        let mut active = active;
        let (ssdp, mut renderers) = watch::channel(Vec::new());
        let refresh = async {
            loop {
                ssdp.send_replace(dlna::discover(None).await);
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        };
        let combine = async {
            loop {
                tokio::select! {
                    _ = receivers.changed() => {}
                    _ = renderers.changed() => {}
                }
                let mut rows = receivers.borrow_and_update().clone();
                rows.extend_from_slice(&renderers.borrow_and_update());
                if updates.send_if_modified(|previous| {
                    if *previous == rows {
                        return false;
                    }
                    *previous = rows;
                    true
                }) {
                    wake();
                }
            }
        };
        tokio::join!(browsing, async {
            tokio::select! {
                _ = active.wait_for(|enabled| !enabled) => {}
                _ = refresh => {}
                _ = combine => {}
            }
        });
        if updates.send_if_modified(|rows| {
            let had_rows = !rows.is_empty();
            rows.clear();
            had_rows
        }) {
            wake();
        }
    }
}

/// Bounds a receiver name for display and for a DNS-SD instance label:
/// without control or bidirectional formatting characters, trimmed, and at
/// most 63 UTF-8 bytes.
pub(crate) fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let name = name.trim_start();
    let name = name[..name.floor_char_boundary(63)].trim_end();
    if name.is_empty() {
        "Softscreen".into()
    } else {
        name.into()
    }
}

fn nearby(mut rows: Vec<NearbyReceiver>) -> Vec<NearbyReceiver> {
    for row in &mut rows {
        row.name = safe_name(&row.name);
    }
    rows.sort_unstable_by(|a, b| {
        a.address
            .cmp(&b.address)
            .then_with(|| a.protocol.cmp(&b.protocol))
            .then_with(|| b.require_pin.cmp(&a.require_pin))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows.dedup_by(|a, b| a.address == b.address && a.protocol == b.protocol);
    rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.address));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, address: &str, require_pin: bool) -> NearbyReceiver {
        NearbyReceiver {
            protocol: Protocol::Softscreen,
            name: name.into(),
            address: address.parse().unwrap(),
            require_pin,
        }
    }

    #[test]
    fn nearby_sorts_and_deduplicates_addresses_while_keeping_namesakes() {
        let studio = peer("Studio", "192.0.2.1:8443", true);
        let other_port = peer("Studio", "192.0.2.1:9443", true);
        let other_host = peer("Studio", "192.0.2.2:8443", false);
        let first = peer("office", "[2001:db8::1]:8443", true);
        let rows = vec![
            other_host.clone(),
            peer("Office", "[2001:db8::1]:8443", false),
            studio.clone(),
            first.clone(),
            other_port.clone(),
            other_port.clone(),
        ];
        assert_eq!(nearby(rows), [first, studio, other_port, other_host]);
    }

    #[test]
    fn nearby_preserves_protocols_and_distinct_renderer_locations() {
        let mut rows = Vec::new();
        for protocol in [
            Protocol::Softscreen,
            Protocol::GoogleCast,
            Protocol::AirPlay,
            Protocol::Dlna {
                location: "http://192.0.2.1:8443/first".into(),
            },
            Protocol::Dlna {
                location: "http://192.0.2.1:8443/second".into(),
            },
        ] {
            let mut row = peer("Display", "192.0.2.1:8443", false);
            row.protocol = protocol;
            rows.extend([row.clone(), row]);
        }
        assert_eq!(nearby(rows).len(), 5);
    }

    #[test]
    fn video_capabilities_exclude_speakers_and_require_screen_mirroring() {
        for (kind, key, value, shown) in [
            (CAST, "ca", "5", true),
            (CAST, "ca", "4", false),
            (CAST, "ca", "36", false),
            (CAST, "ca", "invalid", false),
            (AIRPLAY, "features", "0x5A7FFFF7,0x1E", true),
            (AIRPLAY, "features", "0x200,0x80", false),
            (AIRPLAY, "features", "0x1", false),
            (AIRPLAY, "features", "128", true),
            (AIRPLAY, "features", "", false),
        ] {
            let info = Service::from_txt(kind, "Display", |k| (k == key).then(|| value.into()));
            assert_eq!(info.is_some(), shown, "{kind} {value}");
        }
        assert!(Service::from_txt(CAST, "Speaker", |_| None).is_none());
        assert!(Service::from_txt(AIRPLAY, "Speaker", |_| None).is_none());
    }

    #[test]
    fn duplicate_rows_do_not_hide_a_receiver_or_its_pin_hint() {
        let mut rows = vec![peer("Room", "192.0.2.1:8443", false); MAX_PEERS];
        let hall = peer("Hall", "192.0.2.2:8443", false);
        rows.push(hall.clone());
        rows.push(peer("\u{202e}Lobby\n\u{2066}", "192.0.2.1:8443", true));
        assert_eq!(nearby(rows), [hall, peer("Lobby", "192.0.2.1:8443", true)]);
    }

    #[test]
    fn safe_name_strips_hidden_characters_and_keeps_whole_utf8_within_63_bytes() {
        assert_eq!(safe_name(" Living\u{200f} Room\t "), "Living Room");
        assert_eq!(safe_name("\0\u{061c}\u{2028} "), "Softscreen");
        // 21 three-byte characters fill 63 bytes, and a 22nd does not fit.
        let wide = "\u{6f22}".repeat(22);
        assert_eq!(safe_name(&wide), "\u{6f22}".repeat(21));
        assert_eq!(safe_name(&format!("{} x", "a".repeat(62))), "a".repeat(62));
        assert_eq!(
            safe_name("\u{1f9d1}\u{200d}\u{1f4bb} Desk"),
            "\u{1f9d1}\u{200d}\u{1f4bb} Desk"
        );
    }

    #[test]
    fn reopening_browse_ignores_results_from_the_previous_visit() {
        let (requests, mut scans) = mpsc::unbounded_channel();
        let mut discovery = Discovery {
            requests: Some(requests),
            scan: None,
            shutdown: None,
            worker: None,
        };
        discovery.set_browsing(true);
        let first = scans.try_recv().unwrap();
        assert!(*first.active.borrow());
        let old = peer("Old", "192.0.2.1:8443", true);
        first.updates.send_replace(vec![old.clone()]);
        assert_eq!(discovery.nearby(), std::slice::from_ref(&old));

        assert!(discovery.set_browsing(false));
        assert!(!*first.active.borrow());
        assert!(discovery.nearby().is_empty());
        discovery.set_browsing(true);
        let second = scans.try_recv().unwrap();
        first.updates.send_replace(vec![old]);
        let new = peer("New", "192.0.2.2:8443", false);
        second.updates.send_replace(vec![new.clone()]);
        assert_eq!(discovery.nearby(), [new]);
    }

    #[tokio::test]
    async fn advertisement_follows_address_and_live_pin_requirement() {
        let (access, policy) = watch::channel(AccessPolicy::new(None));
        let (live, listening) = watch::channel(None);
        let (desired, mut advertisement) = watch::channel(None);
        let (shutdown, exiting) = oneshot::channel();
        let updater = tokio::spawn(update_advertisement(
            "Studio".into(),
            policy,
            listening,
            desired,
            exiting,
        ));
        let open = peer("Studio", "192.0.2.1:9443", false);
        let protected = peer("Studio", "192.0.2.1:9443", true);
        let rebound = peer("Studio", "192.0.2.2:8443", true);

        assert!(advertisement.borrow().is_none());
        live.send_replace(Some(open.address));
        advertisement.changed().await.unwrap();
        assert_eq!(*advertisement.borrow(), Some(open));

        access.send_modify(|policy| {
            assert!(policy.set_pin(crate::capture::Pin::parse("012345")));
        });
        advertisement.changed().await.unwrap();
        assert_eq!(*advertisement.borrow(), Some(protected));

        live.send_replace(None);
        advertisement.changed().await.unwrap();
        assert!(advertisement.borrow().is_none());

        live.send_replace(Some(rebound.address));
        advertisement.changed().await.unwrap();
        assert_eq!(*advertisement.borrow(), Some(rebound));

        drop(live);
        advertisement.changed().await.unwrap();
        assert!(advertisement.borrow().is_none());
        assert!(advertisement.has_changed().is_ok());

        drop(shutdown);
        updater.await.unwrap();
        assert!(advertisement.has_changed().is_err());
    }
}
