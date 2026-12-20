use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use windows::Win32::Foundation::{DNS_REQUEST_PENDING, ERROR_SUCCESS, FreeLibrary};
use windows::Win32::NetworkManagement::Dns::{
    DNS_PTR_DATAW, DNS_QUERY_REQUEST_VERSION1, DNS_RECORDW, DNS_SERVICE_BROWSE_REQUEST,
    DNS_SERVICE_BROWSE_REQUEST_0, DNS_SERVICE_CANCEL, DNS_SERVICE_INSTANCE,
    DNS_SERVICE_RESOLVE_REQUEST, DNS_TYPE_PTR, DnsFree, DnsFreeRecordList,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCWSTR, PWSTR, s, w};

use super::{MAX_PEERS, NearbyReceiver, SERVICE_TYPES, Service};

type DnsCall<T, S> = unsafe extern "system" fn(*const T, *mut DNS_SERVICE_CANCEL) -> S;
type CancelCall<S> = unsafe extern "system" fn(*const DNS_SERVICE_CANCEL) -> S;
type FreeInstance = unsafe extern "system" fn(*const DNS_SERVICE_INSTANCE);

struct DnsApi {
    browse: DnsCall<DNS_SERVICE_BROWSE_REQUEST, i32>,
    browse_cancel: CancelCall<i32>,
    resolve: DnsCall<DNS_SERVICE_RESOLVE_REQUEST, i32>,
    resolve_cancel: CancelCall<i32>,
    free: FreeInstance,
}

impl DnsApi {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<DnsApi>> = OnceLock::new();
        API.get_or_init(|| {
            // Keep the system DLL loaded for any callbacks still in flight at shutdown.
            let module =
                unsafe { LoadLibraryExW(w!("dnsapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                    .ok()?;
            let api = (|| {
                macro_rules! load {
                    ($name:literal, $ty:ty) => {{
                        // SAFETY: The name and type come from the windns.h export.
                        let proc = unsafe { GetProcAddress(module, s!($name)) }?;
                        unsafe {
                            std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc)
                        }
                    }};
                }
                Some(Self {
                    browse: load!("DnsServiceBrowse", DnsCall<DNS_SERVICE_BROWSE_REQUEST, i32>),
                    browse_cancel: load!("DnsServiceBrowseCancel", CancelCall<i32>),
                    resolve: load!("DnsServiceResolve", DnsCall<DNS_SERVICE_RESOLVE_REQUEST, i32>),
                    resolve_cancel: load!("DnsServiceResolveCancel", CancelCall<i32>),
                    free: load!("DnsServiceFreeInstance", FreeInstance),
                })
            })();
            if api.is_none() {
                let _ = unsafe { FreeLibrary(module) };
            }
            api
        })
        .as_ref()
    }
}

// Windows passes the context back unchanged. A cookie lets a late callback
// free its result without dereferencing memory the application has released.
fn next_cookie() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

// SAFETY: DNSAPI supplies a NUL-terminated UTF-16 string or a null pointer.
unsafe fn read_wide(value: PWSTR, limit: usize) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let pointer = value.as_ptr();
    for len in 0..=limit {
        if unsafe { *pointer.add(len) } == 0 {
            return String::from_utf16(unsafe { std::slice::from_raw_parts(pointer, len) }).ok();
        }
    }
    None
}

fn instance_label<'a>(name: &'a str, service: &str) -> Option<&'a str> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let label_len = name.len().checked_sub(service.len() + 1)?;
    let suffix = name.get(label_len..)?.strip_prefix('.')?;
    let label = name.get(..label_len)?;
    (suffix.eq_ignore_ascii_case(service) && !label.is_empty()).then_some(label)
}

fn interface_indices() -> std::io::Result<HashSet<u32>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|interface| {
            interface.is_oper_up() && !interface.is_loopback() && !interface.is_p2p()
        })
        .filter_map(|interface| interface.index.filter(|index| *index != 0))
        .collect())
}

fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !(ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast())
        }
        IpAddr::V6(ip) => {
            // The listener and sender use IPv6 addresses without a zone ID.
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some())
        }
    }
}

struct Instance(NonNull<DNS_SERVICE_INSTANCE>);

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(api) = DnsApi::get() {
            unsafe { (api.free)(self.0.as_ptr()) };
        }
    }
}

#[derive(Default)]
struct Cancel(DNS_SERVICE_CANCEL);

// SAFETY: Only DNSAPI interprets the opaque handle. The operation owns the
// allocation and calls its cancellation function at most once.
unsafe impl Send for Cancel {}

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const REFRESH: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq, Eq, Hash)]
struct PeerKey {
    kind: &'static str,
    interface: u32,
    name: String,
}

type BrowseKey = (u32, &'static str);

#[derive(Clone)]
enum QueryTarget {
    Browse(BrowseKey),
    Resolve(PeerKey),
}

struct Record {
    query_name: String,
    ttl: u32,
}

enum Event {
    Browse(BrowseKey, usize, Vec<Record>),
    Resolved(PeerKey, usize, Vec<NearbyReceiver>),
}

type QueryCallbacks = HashMap<usize, (QueryTarget, mpsc::Sender<Event>)>;
static QUERIES: LazyLock<Mutex<QueryCallbacks>> = LazyLock::new(Mutex::default);

fn query_target(context: *const c_void) -> Option<(QueryTarget, mpsc::Sender<Event>)> {
    QUERIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&context.addr())
        .cloned()
}

struct Query {
    cookie: usize,
    cancel: Box<Cancel>,
    cancel_fn: Option<CancelCall<i32>>,
    name: Vec<u16>,
}

impl Query {
    fn new(name: &str, target: QueryTarget, events: &mpsc::Sender<Event>) -> Self {
        let cookie = next_cookie();
        QUERIES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(cookie, (target, events.clone()));
        Self {
            cookie,
            cancel: Box::default(),
            cancel_fn: None,
            name: wide(name),
        }
    }

    fn browse(
        api: &DnsApi,
        (interface, kind): BrowseKey,
        events: &mpsc::Sender<Event>,
    ) -> Option<Self> {
        let service = format!("{kind}.local");
        let mut query = Self::new(&service, QueryTarget::Browse((interface, kind)), events);
        let request = DNS_SERVICE_BROWSE_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            InterfaceIndex: interface,
            QueryName: PCWSTR(query.name.as_ptr()),
            Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 {
                pBrowseCallback: Some(browsed),
            },
            pQueryContext: ptr::without_provenance_mut(query.cookie),
        };
        let status = unsafe { (api.browse)(&request, &mut query.cancel.0) };
        query.started(status, api.browse_cancel)
    }

    fn resolve(
        api: &DnsApi,
        key: &PeerKey,
        name: &str,
        events: &mpsc::Sender<Event>,
    ) -> Option<Self> {
        let mut query = Self::new(name, QueryTarget::Resolve(key.clone()), events);
        let request = DNS_SERVICE_RESOLVE_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            InterfaceIndex: key.interface,
            QueryName: PWSTR(query.name.as_mut_ptr()),
            pResolveCompletionCallback: Some(resolved),
            pQueryContext: ptr::without_provenance_mut(query.cookie),
        };
        let status = unsafe { (api.resolve)(&request, &mut query.cancel.0) };
        query.started(status, api.resolve_cancel)
    }

    fn started(mut self, status: i32, cancel: CancelCall<i32>) -> Option<Self> {
        if status == DNS_REQUEST_PENDING {
            self.cancel_fn = Some(cancel);
            Some(self)
        } else {
            None
        }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        QUERIES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.cookie);
        if let Some(cancel) = self.cancel_fn {
            unsafe { cancel(&self.cancel.0) };
        }
    }
}

unsafe extern "system" fn browsed(
    status: u32,
    context: *const c_void,
    records: *const DNS_RECORDW,
) {
    if status == ERROR_SUCCESS.0
        && let Some((QueryTarget::Browse(key), events)) = query_target(context)
    {
        let results = unsafe { browse_records(records, key.1) };
        if !results.is_empty() {
            let _ = events.try_send(Event::Browse(key, context.addr(), results));
        }
    }
    if !records.is_null() {
        unsafe { DnsFree(Some(records.cast()), DnsFreeRecordList) };
    }
}

// SAFETY: DNSAPI owns the linked list and the strings in its records.
unsafe fn browse_records(mut record: *const DNS_RECORDW, kind: &str) -> Vec<Record> {
    let service = format!("{kind}.local");
    let mut results = Vec::new();
    // Each node is allocated for its payload. Read the fields without
    // taking a reference to the full union.
    while !record.is_null() && results.len() < MAX_PEERS {
        unsafe {
            if (&raw const (*record).wType).read() == DNS_TYPE_PTR.0
                && usize::from((&raw const (*record).wDataLength).read())
                    >= std::mem::size_of::<DNS_PTR_DATAW>()
                && let Some(owner) = read_wide((&raw const (*record).pName).read(), 255)
                && owner.trim_end_matches('.').eq_ignore_ascii_case(&service)
                && let Some(query_name) =
                    read_wide((&raw const (*record).Data.PTR.pNameHost).read(), 255)
                && instance_label(&query_name, &service).is_some()
            {
                results.push(Record {
                    query_name,
                    ttl: (&raw const (*record).dwTtl).read(),
                });
            }
            record = (&raw const (*record).pNext).read();
        }
    }
    results
}

// SAFETY: The DNSAPI instance owns the property arrays and NUL-terminated strings.
unsafe fn property(instance: &DNS_SERVICE_INSTANCE, name: &str) -> Option<String> {
    if instance.keys.is_null() || instance.values.is_null() || instance.dwPropertyCount > 256 {
        return None;
    }
    // DNS-SD keys compare case-insensitively and the first occurrence wins.
    for index in 0..instance.dwPropertyCount as usize {
        let key = unsafe { read_wide(*instance.keys.add(index), 255) };
        if key.is_some_and(|key| key.eq_ignore_ascii_case(name)) {
            return unsafe { read_wide(*instance.values.add(index), 255) };
        }
    }
    None
}

// SAFETY: The DNSAPI instance owns any non-null address pointers.
unsafe fn endpoints(instance: &DNS_SERVICE_INSTANCE) -> Vec<SocketAddr> {
    if instance.wPort == 0 {
        return Vec::new();
    }
    let ipv4 = unsafe { instance.ip4Address.as_ref() }
        .map(|ip| IpAddr::V4(Ipv4Addr::from(ip.to_ne_bytes())));
    let ipv6 = unsafe { instance.ip6Address.as_ref() }
        .map(|ip| IpAddr::V6(Ipv6Addr::from(unsafe { ip.IP6Byte })));
    ipv4.into_iter()
        .chain(ipv6)
        .filter(|ip| usable(*ip))
        .map(|ip| SocketAddr::new(ip, instance.wPort))
        .collect()
}

unsafe extern "system" fn resolved(
    status: u32,
    context: *const c_void,
    result: *const DNS_SERVICE_INSTANCE,
) {
    let _result = NonNull::new(result.cast_mut()).map(Instance);
    let Some((QueryTarget::Resolve(key), events)) = query_target(context) else {
        return;
    };
    let service = format!("{}.local", key.kind);
    let mut receivers = Vec::new();
    if status == ERROR_SUCCESS.0
        && let Some(instance) = unsafe { result.as_ref() }
        && (instance.dwInterfaceIndex == 0 || instance.dwInterfaceIndex == key.interface)
        && let Some(query_name) = unsafe { read_wide(instance.pszInstanceName, 255) }
        && query_name
            .trim_end_matches('.')
            .eq_ignore_ascii_case(&key.name)
        && let Some(label) = instance_label(&query_name, &service)
        && let Some(info) =
            Service::from_txt(key.kind, label, |name| unsafe { property(instance, name) })
    {
        receivers.extend(
            unsafe { endpoints(instance) }
                .into_iter()
                .map(|address| info.at(address)),
        );
    }
    let _ = events.try_send(Event::Resolved(key, context.addr(), receivers));
}

struct Peer {
    query_name: String,
    expires: Instant,
    refresh: Instant,
    pending: Option<(Query, Instant)>,
    receivers: Vec<NearbyReceiver>,
}

async fn browse_link(api: &'static DnsApi, updates: &watch::Sender<Vec<NearbyReceiver>>) {
    let (send, mut events) = mpsc::channel(256);
    let mut queries = HashMap::<BrowseKey, Query>::new();
    let mut peers = HashMap::<PeerKey, Peer>::new();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some(event) = events.recv() => match event {
                Event::Browse(source @ (interface, kind), cookie, records) => {
                    if !queries.get(&source).is_some_and(|query| query.cookie == cookie) {
                        continue;
                    }
                    for record in records {
                        let key = PeerKey {
                            kind,
                            interface,
                            name: record.query_name.trim_end_matches('.').to_ascii_lowercase(),
                        };
                        if record.ttl == 0 {
                            peers.remove(&key);
                            continue;
                        }
                        let now = Instant::now();
                        let expires = now + Duration::from_secs(u64::from(record.ttl));
                        let has_room = peers.len() < MAX_PEERS;
                        if let Some(peer) = peers.get_mut(&key) {
                            peer.expires = expires;
                        } else if has_room {
                            peers.insert(key, Peer {
                                query_name: record.query_name,
                                expires,
                                refresh: now,
                                pending: None,
                                receivers: Vec::new(),
                            });
                        }
                    }
                }
                Event::Resolved(key, cookie, receivers) => {
                    if let Some(peer) = peers.get_mut(&key)
                        && let Some((query, _)) = &mut peer.pending
                        && query.cookie == cookie
                    {
                        query.cancel_fn = None;
                        peer.pending = None;
                        peer.receivers = receivers;
                    }
                }
            },
            _ = timer.tick() => {
                if let Ok(indices) = interface_indices() {
                    queries.retain(|(index, _), _| indices.contains(index));
                    peers.retain(|key, _| indices.contains(&key.interface));
                    for key in indices.into_iter().flat_map(|index| SERVICE_TYPES.map(|kind| (index, kind))) {
                        if let std::collections::hash_map::Entry::Vacant(entry) = queries.entry(key)
                            && let Some(query) = Query::browse(api, key, &send)
                        {
                            entry.insert(query);
                        }
                    }
                }
            },
        }
        let now = Instant::now();
        peers.retain(|_, peer| peer.expires > now);
        for (key, peer) in &mut peers {
            if peer
                .pending
                .as_ref()
                .is_some_and(|(_, deadline)| *deadline <= now)
            {
                peer.pending = None;
                peer.receivers.clear();
            }
            if peer.pending.is_none() && peer.refresh <= now {
                peer.refresh = now + REFRESH;
                peer.pending = Query::resolve(api, key, &peer.query_name, &send)
                    .map(|query| (query, now + RESOLVE_TIMEOUT));
                if peer.pending.is_none() {
                    peer.receivers.clear();
                }
            }
        }
        let mut snapshot: Vec<_> = peers
            .values()
            .flat_map(|peer| peer.receivers.iter().cloned())
            .collect();
        snapshot.sort_unstable_by(|left, right| {
            (&left.name, left.address, left.require_pin).cmp(&(
                &right.name,
                right.address,
                right.require_pin,
            ))
        });
        updates.send_if_modified(|receivers| {
            if *receivers == snapshot {
                return false;
            }
            *receivers = snapshot;
            true
        });
    }
}

pub(crate) async fn browse(
    mut active: watch::Receiver<bool>,
    updates: watch::Sender<Vec<NearbyReceiver>>,
    mdns: &tokio::sync::Mutex<()>,
) {
    let Some(api) = DnsApi::get() else {
        return;
    };
    while active.wait_for(|enabled| *enabled).await.is_ok() {
        let closed = tokio::select! {
            biased;
            stopped = async { active.wait_for(|enabled| !enabled).await.map(drop) } => stopped.is_err(),
            () = updates.closed() => true,
            () = async {
                let _guard = mdns.lock().await;
                browse_link(api, &updates).await;
            } => true,
        };
        updates.send_if_modified(|receivers| {
            let changed = !receivers.is_empty();
            receivers.clear();
            changed
        });
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{PIN_KEY, SERVICE_TYPE};
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::NetworkManagement::Dns::{DNS_RECORDW_1, IP6_ADDRESS};

    #[test]
    fn browse_reads_goodbye_and_skips_short_ptr_payload() {
        let mut owner = wide("_softscreen._tcp.local.");
        let mut target = wide("Room._SOFTSCREEN._tcp.local.");
        let mut record = DNS_RECORDW {
            pName: PWSTR(owner.as_mut_ptr()),
            wType: DNS_TYPE_PTR.0,
            wDataLength: std::mem::size_of::<DNS_PTR_DATAW>() as u16,
            Data: DNS_RECORDW_1 {
                PTR: DNS_PTR_DATAW {
                    pNameHost: PWSTR(target.as_mut_ptr()),
                },
            },
            ..Default::default()
        };
        let records = unsafe { browse_records(&record, SERVICE_TYPE) };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].query_name, "Room._SOFTSCREEN._tcp.local.");
        assert_eq!(records[0].ttl, 0);

        record.wDataLength = 0;
        assert!(unsafe { browse_records(&record, SERVICE_TYPE) }.is_empty());
    }

    #[test]
    fn resolve_reads_network_order_address_and_exact_pin_hint() {
        let mut key = wide("PIN");
        let mut value = wide("1");
        let mut version_key = wide("v");
        let mut version_value = wide("future");
        let mut keys = [PWSTR(key.as_mut_ptr()), PWSTR(version_key.as_mut_ptr())];
        let mut values = [PWSTR(value.as_mut_ptr()), PWSTR(version_value.as_mut_ptr())];
        let mut ipv4 = u32::from_ne_bytes([192, 0, 2, 5]);
        let mut ipv6 = IP6_ADDRESS {
            IP6Byte: "fe80::5".parse::<Ipv6Addr>().unwrap().octets(),
        };
        let instance = DNS_SERVICE_INSTANCE {
            keys: keys.as_mut_ptr(),
            values: values.as_mut_ptr(),
            dwPropertyCount: keys.len() as u32,
            ip4Address: &mut ipv4,
            ip6Address: &mut ipv6,
            wPort: 8443,
            ..Default::default()
        };
        assert_eq!(
            unsafe { property(&instance, PIN_KEY) }.as_deref(),
            Some("1")
        );
        assert_eq!(
            unsafe { endpoints(&instance) },
            ["192.0.2.5:8443".parse::<SocketAddr>().unwrap()]
        );
        let mut invalid = [PWSTR::null(), values[1]];
        let mut instance = DNS_SERVICE_INSTANCE {
            values: invalid.as_mut_ptr(),
            ..instance
        };
        assert_eq!(unsafe { property(&instance, PIN_KEY) }, None);
        ipv6 = IP6_ADDRESS {
            IP6Byte: "2001:db8::5".parse::<Ipv6Addr>().unwrap().octets(),
        };
        instance.ip6Address = &mut ipv6;
        assert_eq!(
            unsafe { endpoints(&instance) }[1],
            "[2001:db8::5]:8443".parse::<SocketAddr>().unwrap()
        );
    }

    #[test]
    fn resolve_drops_callback_route_before_cancel() {
        unsafe extern "system" fn cancel(handle: *const DNS_SERVICE_CANCEL) -> i32 {
            let context = unsafe { (*handle).reserved };
            assert!(query_target(context).is_none());
            unsafe { resolved(ERROR_CANCELLED.0, context, ptr::null()) };
            ERROR_SUCCESS.0 as i32
        }

        let (send, mut receive) = mpsc::channel(1);
        let key = PeerKey {
            kind: SERVICE_TYPE,
            name: "room._softscreen._tcp.local".into(),
            interface: 1,
        };
        let mut query = Query::new(&key.name, QueryTarget::Resolve(key.clone()), &send);
        query.cancel.0.reserved = ptr::without_provenance_mut(query.cookie);
        drop(query.started(DNS_REQUEST_PENDING, cancel));
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
