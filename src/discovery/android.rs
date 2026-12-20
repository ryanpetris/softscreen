use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use jni::EnvUnowned;
use jni::errors::LogErrorAndDefault;
use jni::objects::{JClass, JObjectArray, JString};
use tokio::sync::watch;

use super::{MAX_PEERS, NearbyReceiver, PIN_KEY, SERVICE_TYPES, Service};
use crate::platform::with_activity;

const MAX_ADDRESSES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PublishTransport {
    Wifi,
    Ethernet,
}

impl PublishTransport {
    pub(super) fn for_listener(interface: &str, ip: IpAddr) -> Option<Self> {
        let transport = with_activity(|env, activity| {
            let interface = env.new_string(interface)?;
            let address = match ip {
                IpAddr::V4(ip) => env.byte_array_from_slice(&ip.octets())?,
                IpAddr::V6(ip) => env.byte_array_from_slice(&ip.octets())?,
            };
            env.call_method(
                activity,
                jni::jni_str!("nearbyPublisherTransport"),
                jni::jni_sig!("(Ljava/lang/String;[B)I"),
                &[(&interface).into(), (&address).into()],
            )?
            .i()
        });
        match transport {
            Ok(1) => Some(Self::Wifi),
            Ok(2) => Some(Self::Ethernet),
            Ok(_) => None,
            Err(error) => {
                eprintln!("Android mDNS link: {error}");
                None
            }
        }
    }
}

pub(super) struct PublishMulticast;

impl PublishMulticast {
    pub(super) fn acquire() -> std::io::Result<Self> {
        acquire_wifi_multicast()?;
        Ok(Self)
    }

    pub(super) fn refresh(&self) -> std::io::Result<()> {
        acquire_wifi_multicast()
    }
}

fn acquire_wifi_multicast() -> std::io::Result<()> {
    if set_wifi_multicast(true)? {
        Ok(())
    } else {
        Err(std::io::Error::other(
            "Android Wi-Fi multicast lock unavailable",
        ))
    }
}

impl Drop for PublishMulticast {
    fn drop(&mut self) {
        if let Err(error) = set_wifi_multicast(false) {
            eprintln!("Android mDNS publisher: {error}");
        }
    }
}

fn set_wifi_multicast(active: bool) -> std::io::Result<bool> {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni::jni_str!("setNearbyPublisherWifiMulticast"),
            jni::jni_sig!("(Z)Z"),
            &[active.into()],
        )?
        .z()
    })
}

pub(crate) async fn browse(
    mut active: watch::Receiver<bool>,
    updates: watch::Sender<Vec<NearbyReceiver>>,
) {
    loop {
        let session = (*active.borrow_and_update()).then(|| Browser::start(updates.clone()));
        let changed = active.changed().await.is_ok();
        drop(session);
        if !changed {
            break;
        }
    }
}

fn set_browse(id: i64) -> std::io::Result<()> {
    with_activity(|env, activity| {
        let service_type = env.new_string(SERVICE_TYPES.join(","))?;
        let pin_key = env.new_string(PIN_KEY)?;
        env.call_method(
            activity,
            jni::jni_str!("browseNearby"),
            jni::jni_sig!("(JLjava/lang/String;Ljava/lang/String;II)V"),
            &[
                id.into(),
                (&service_type).into(),
                (&pin_key).into(),
                (MAX_PEERS as i32).into(),
                (MAX_ADDRESSES as i32).into(),
            ],
        )?
        .v()
    })
}

struct Browser(i64);

struct Results {
    id: i64,
    updates: watch::Sender<Vec<NearbyReceiver>>,
    services: BTreeMap<i64, Vec<NearbyReceiver>>,
}

impl Results {
    fn publish(&self) {
        self.updates.send_if_modified(|current| {
            let rows = self.services.values().flatten().cloned().collect();
            if *current == rows {
                return false;
            }
            *current = rows;
            true
        });
    }
}

static BROWSER: Mutex<Option<Results>> = Mutex::new(None);
static NEXT_BROWSER: AtomicI64 = AtomicI64::new(1);

impl Browser {
    fn start(updates: watch::Sender<Vec<NearbyReceiver>>) -> Self {
        let id = NEXT_BROWSER.fetch_add(1, Ordering::Relaxed);
        updates.send_replace(Vec::new());
        *BROWSER.lock().unwrap() = Some(Results {
            id,
            updates,
            services: BTreeMap::new(),
        });
        if let Err(error) = set_browse(id) {
            eprintln!("Android NSD browse: {error}");
        }
        Self(id)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let mut browser = BROWSER.lock().unwrap();
        if browser.as_ref().is_some_and(|results| results.id == self.0) {
            let results = browser.take().unwrap();
            results.updates.send_if_modified(|rows| {
                let had_rows = !rows.is_empty();
                rows.clear();
                had_rows
            });
            drop(browser);
            let _ = set_browse(0);
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_NearbyDiscovery_resolved<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    id: i64,
    service: i64,
    kind: JString<'local>,
    name: JString<'local>,
    addresses: JObjectArray<'local, JString<'local>>,
    port: i32,
    pin: JString<'local>,
    capabilities: JString<'local>,
    friendly: JString<'local>,
    features: JString<'local>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let mut rows = Vec::new();
        let kind = kind.try_to_string(env)?;
        let name = name.try_to_string(env)?;
        let pin = pin.try_to_string(env)?;
        let capabilities = capabilities.try_to_string(env)?;
        let friendly = friendly.try_to_string(env)?;
        let features = features.try_to_string(env)?;
        let info = Service::from_txt(&kind, &name, |key| match key {
            PIN_KEY => Some(pin.clone()),
            "ca" => Some(capabilities.clone()),
            "fn" => Some(friendly.clone()),
            "features" => Some(features.clone()),
            _ => None,
        });
        if let Some(info) = info
            && let Ok(port) = u16::try_from(port)
            && port != 0
        {
            for index in 0..addresses.len(env)?.min(MAX_ADDRESSES) {
                let host = addresses.get_element(env, index)?;
                if let Ok(ip) = host.try_to_string(env)?.parse::<IpAddr>() {
                    rows.push(info.at(SocketAddr::new(ip, port)));
                }
            }
        }
        if let Some(results) = BROWSER
            .lock()
            .unwrap()
            .as_mut()
            .filter(|results| results.id == id)
        {
            if rows.is_empty() {
                results.services.remove(&service);
            } else if results.services.len() < MAX_PEERS || results.services.contains_key(&service)
            {
                results.services.insert(service, rows);
            }
            results.publish();
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_petris_softscreen_NearbyDiscovery_lost(
    _: EnvUnowned<'_>,
    _: JClass<'_>,
    id: i64,
    service: i64,
) {
    if let Some(results) = BROWSER
        .lock()
        .unwrap()
        .as_mut()
        .filter(|results| results.id == id)
    {
        results.services.remove(&service);
        results.publish();
    }
}
