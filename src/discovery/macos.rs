use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString, c_char, c_int, c_short, c_void};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::sync::watch;

use super::{MAX_PEERS, NearbyReceiver, SERVICE_TYPE, SERVICE_TYPES, Service, safe_name};

const LOCAL: &CStr = c"local.";
const RETRY_DELAY: Duration = Duration::from_secs(3);

const ADD: u32 = 0x02;
const UNIQUE: u32 = 0x20;
const FORCE_MULTICAST: u32 = 0x400;
const SHARE_CONNECTION: u32 = 0x4000;
const DNS_CLASS_IN: u16 = 1;
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_SRV: u16 = 33;
const NO_SUCH_RECORD: i32 = -65554;
const MAX_DNS_NAME: usize = 1009;
const MAX_ADDRESS_RECORDS: usize = 8;
const MAX_SERVICE_RECORDS: usize = 2;
const MAX_TXT_LEN: u16 = 9000; // Maximum size of an mDNS packet.

type DnsRef = *mut c_void;
type BrowseReply =
    extern "C" fn(DnsRef, u32, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type QueryReply = extern "C" fn(
    DnsRef,
    u32,
    u32,
    i32,
    *const c_char,
    u16,
    u16,
    u16,
    *const c_void,
    u32,
    *mut c_void,
);
type RegisterReply =
    extern "C" fn(DnsRef, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type RecordReply = extern "C" fn(DnsRef, *mut c_void, u32, i32, *mut c_void);

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[link(name = "System")]
unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: u32, timeout: c_int) -> c_int;
    fn DNSServiceCreateConnection(reference: *mut DnsRef) -> i32;
    fn DNSServiceRefDeallocate(reference: DnsRef);
    fn DNSServiceRefSockFD(reference: DnsRef) -> RawFd;
    fn DNSServiceProcessResult(reference: DnsRef) -> i32;
    fn DNSServiceConstructFullName(
        full: *mut c_char,
        name: *const c_char,
        service_type: *const c_char,
        domain: *const c_char,
    ) -> i32;
    fn DNSServiceRegister(
        reference: *mut DnsRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        service_type: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt: *const c_void,
        reply: RegisterReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRegisterRecord(
        reference: DnsRef,
        record: *mut *mut c_void,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: u16,
        class: u16,
        len: u16,
        data: *const c_void,
        ttl: u32,
        reply: RecordReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceUpdateRecord(
        reference: DnsRef,
        record: *mut c_void,
        flags: u32,
        len: u16,
        data: *const c_void,
        ttl: u32,
    ) -> i32;
    fn DNSServiceBrowse(
        reference: *mut DnsRef,
        flags: u32,
        interface: u32,
        service_type: *const c_char,
        domain: *const c_char,
        reply: BrowseReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceQueryRecord(
        reference: *mut DnsRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: u16,
        class: u16,
        reply: QueryReply,
        context: *mut c_void,
    ) -> i32;
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("Bonjour error {status}")))
    }
}

struct ServiceRef(DnsRef);

// SAFETY: Each connection and its operations stay in one task. The task polls,
// uses, and deallocates them serially, even if it moves between threads.
unsafe impl Send for ServiceRef {}

impl Drop for ServiceRef {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

impl AsRawFd for ServiceRef {
    fn as_raw_fd(&self) -> RawFd {
        unsafe { DNSServiceRefSockFD(self.0) }
    }
}

struct Connection(AsyncFd<ServiceRef>);

impl Connection {
    fn new() -> io::Result<Self> {
        let mut raw = ptr::null_mut();
        check(unsafe { DNSServiceCreateConnection(&mut raw) })?;
        let reference = ServiceRef(raw);
        // SAFETY: The primary reference owns the same open socket until drop.
        let socket = unsafe { AsyncFd::register_with_interest(reference, Interest::READABLE) }?;
        Ok(Self(socket))
    }

    fn raw(&self) -> DnsRef {
        self.0.get_ref().0
    }

    async fn process(&mut self) -> io::Result<()> {
        self.0
            .async_io_mut(Interest::READABLE, |reference| {
                // Bonjour expects a blocking socket. Recheck readiness before
                // processing so cached or spurious Tokio readiness cannot block.
                let mut descriptor = PollFd {
                    fd: reference.as_raw_fd(),
                    events: 1, // POLLIN
                    revents: 0,
                };
                match unsafe { poll(&mut descriptor, 1, 0) } {
                    -1 => Err(io::Error::last_os_error()),
                    0 => Err(io::ErrorKind::WouldBlock.into()),
                    _ => check(unsafe { DNSServiceProcessResult(reference.0) }),
                }
            })
            .await
    }
}

// The shared connection outlives its operations. Deallocation stops callbacks
// before the state handed to Bonjour is freed.
struct Operation<T> {
    reference: ServiceRef,
    state: Arc<Mutex<T>>,
}

impl<T> Operation<T> {
    fn start(
        connection: &Connection,
        state: T,
        start: impl FnOnce(*mut DnsRef, *mut c_void) -> i32,
    ) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(state));
        let mut raw = connection.raw();
        check(start(&mut raw, Arc::as_ptr(&state).cast_mut().cast()))?;
        Ok(Self {
            reference: ServiceRef(raw),
            state,
        })
    }
}

fn service_type() -> CString {
    CString::new(SERVICE_TYPE).expect("Bonjour service type")
}

fn usable_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_broadcast(),
            // The native listener and signaling URLs do not support IPv6 zone IDs.
            IpAddr::V6(ip) => !ip.is_unicast_link_local() && ip.to_ipv4_mapped().is_none(),
        }
}

fn txt_data(require_pin: bool) -> Vec<u8> {
    let version = format!("v={}", crate::pairing::VERSION);
    let mut txt = b"\x05pin=0".to_vec();
    txt[5] = if require_pin { b'1' } else { b'0' };
    txt.push(version.len() as u8);
    txt.extend_from_slice(version.as_bytes());
    txt
}

fn property(mut data: &[u8], key: &str) -> Option<String> {
    while let Some((&len, remaining)) = data.split_first() {
        let Some((entry, rest)) = remaining.split_at_checked(usize::from(len)) else {
            break;
        };
        let split = entry
            .iter()
            .position(|&byte| byte == b'=')
            .unwrap_or(entry.len());
        if entry[..split].eq_ignore_ascii_case(key.as_bytes()) {
            return std::str::from_utf8(entry.get(split + 1..)?)
                .ok()
                .map(str::to_owned);
        }
        data = rest;
    }
    None
}

type RegistrationStatus = Mutex<Option<i32>>;

extern "C" fn registration_reply(
    _: DnsRef,
    _: u32,
    status: i32,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    context: *mut c_void,
) {
    set_registration_status(context, status);
}

extern "C" fn address_registration_reply(
    _: DnsRef,
    _: *mut c_void,
    _: u32,
    status: i32,
    context: *mut c_void,
) {
    set_registration_status(context, status);
}

fn set_registration_status(context: *mut c_void, status: i32) {
    // SAFETY: The registration holds the Arc until Bonjour stops invoking the callback.
    let state = unsafe { &*context.cast::<RegistrationStatus>() };
    if status != 0 {
        *state.lock().unwrap() = Some(status);
    }
}

pub(super) async fn advertise(mut desired: watch::Receiver<Option<NearbyReceiver>>) {
    loop {
        if desired.has_changed().is_err() {
            return;
        }
        let receiver = desired.borrow_and_update().clone();
        if let Some(receiver) = receiver
            && run_advertisement(&mut desired, receiver).await.is_ok()
        {
            continue;
        }
        tokio::select! {
            changed = desired.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(RETRY_DELAY), if desired.borrow().is_some() => {}
        }
    }
}

async fn run_advertisement(
    desired: &mut watch::Receiver<Option<NearbyReceiver>>,
    mut receiver: NearbyReceiver,
) -> io::Result<()> {
    let ip = receiver.address.ip();
    if receiver.address.port() == 0 || !usable_ip(ip) {
        return Err(io::ErrorKind::AddrNotAvailable.into());
    }
    let interface = if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|interface| interface.ip() == ip && !interface.is_p2p() && interface.is_oper_up())
        .find_map(|interface| interface.index.filter(|index| *index != 0))
        .ok_or(io::ErrorKind::AddrNotAvailable)?;

    // A private SRV target avoids publishing the machine's other IP addresses
    // when the listener accepts connections on a single address.
    let mut nonce = [0; 8];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("Cannot create Bonjour host name"))?;
    let host = CString::new(format!(
        "softscreen-{:016x}.local.",
        u64::from_ne_bytes(nonce)
    ))
    .unwrap();
    let (kind, data) = match ip {
        IpAddr::V4(ip) => (DNS_TYPE_A, ip.octets().to_vec()),
        IpAddr::V6(ip) => (DNS_TYPE_AAAA, ip.octets().to_vec()),
    };
    let address_status = Arc::new(RegistrationStatus::default());
    let mut connection = Connection::new()?;
    check(unsafe {
        let mut record = ptr::null_mut();
        DNSServiceRegisterRecord(
            connection.raw(),
            &mut record,
            UNIQUE,
            interface,
            host.as_ptr(),
            kind,
            DNS_CLASS_IN,
            data.len() as u16,
            data.as_ptr().cast(),
            0,
            address_registration_reply,
            Arc::as_ptr(&address_status).cast_mut().cast(),
        )
    })?;

    let name = CString::new(safe_name(&receiver.name)).unwrap();
    let kind = service_type();
    let txt = txt_data(receiver.require_pin);
    let service = Operation::start(&connection, None::<i32>, |raw, context| unsafe {
        DNSServiceRegister(
            raw,
            SHARE_CONNECTION,
            interface,
            name.as_ptr(),
            kind.as_ptr(),
            LOCAL.as_ptr(),
            host.as_ptr(),
            receiver.address.port().to_be(),
            txt.len() as u16,
            txt.as_ptr().cast(),
            registration_reply,
            context,
        )
    })?;

    loop {
        tokio::select! {
            biased;
            changed = desired.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let Some(next) = desired.borrow_and_update().clone() else {
                    return Ok(());
                };
                if next.name != receiver.name || next.address != receiver.address {
                    return Ok(());
                }
                if next.require_pin != receiver.require_pin {
                    let txt = txt_data(next.require_pin);
                    check(unsafe {
                        DNSServiceUpdateRecord(
                            service.reference.0, ptr::null_mut(), 0, txt.len() as u16,
                            txt.as_ptr().cast(), 0,
                        )
                    })?;
                    receiver.require_pin = next.require_pin;
                }
            }
            result = connection.process() => {
                result?;
                check(address_status.lock().unwrap().take().unwrap_or(0))?;
                check(service.state.lock().unwrap().take().unwrap_or(0))?;
            }
        }
    }
}

struct FoundService {
    fullname: CString,
    label: String,
}

#[derive(Default)]
struct BrowseResults {
    services: HashMap<(u32, Vec<u8>), FoundService>,
    error: Option<i32>,
}

extern "C" fn browse_reply(
    _: DnsRef,
    flags: u32,
    interface: u32,
    status: i32,
    name: *const c_char,
    service_type: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: The browse operation owns a live context and successful
    // callbacks supply NUL-terminated names for the duration of the call.
    let results = unsafe { &*context.cast::<Mutex<BrowseResults>>() };
    if status != 0 {
        results.lock().unwrap().error = Some(status);
        return;
    }
    if interface == 0
        || interface >= u32::MAX - 3
        || name.is_null()
        || domain.is_null()
        || service_type.is_null()
    {
        return;
    }
    let mut fullname = [0; MAX_DNS_NAME];
    if unsafe {
        DNSServiceConstructFullName(fullname.as_mut_ptr().cast(), name, service_type, domain)
    } != 0
    {
        return;
    }
    let Ok(fullname) = CStr::from_bytes_until_nul(&fullname) else {
        return;
    };
    let key = (interface, fullname.to_bytes().to_ascii_lowercase());
    let mut results = results.lock().unwrap();
    if flags & ADD == 0 {
        results.services.remove(&key);
    } else if results.services.len() < MAX_PEERS {
        results.services.entry(key).or_insert_with(|| FoundService {
            fullname: fullname.to_owned(),
            label: safe_name(&unsafe { CStr::from_ptr(name) }.to_string_lossy()),
        });
    }
}

struct Records {
    interface: u32,
    kind: u16,
    values: BTreeSet<Vec<u8>>,
    missing_txt: bool,
}

extern "C" fn query_reply(
    _: DnsRef,
    flags: u32,
    interface: u32,
    status: i32,
    _: *const c_char,
    kind: u16,
    _: u16,
    len: u16,
    data: *const c_void,
    _: u32,
    context: *mut c_void,
) {
    // SAFETY: The query operation owns a live context. A successful reply
    // provides len bytes of RDATA for the duration of the callback.
    let records = unsafe { &*context.cast::<Mutex<Records>>() };
    let mut records = records.lock().unwrap();
    if status != 0 {
        records.values.clear();
        records.missing_txt = records.kind == DNS_TYPE_TXT && status == NO_SUCH_RECORD;
        return;
    }
    if interface != records.interface || kind != records.kind {
        return;
    }
    let limit = match kind {
        DNS_TYPE_A if len == 4 => MAX_ADDRESS_RECORDS,
        DNS_TYPE_AAAA if len == 16 => MAX_ADDRESS_RECORDS,
        DNS_TYPE_SRV if (7..=261).contains(&len) => MAX_SERVICE_RECORDS,
        DNS_TYPE_TXT if len <= MAX_TXT_LEN => MAX_SERVICE_RECORDS,
        _ => return,
    };
    let bytes = if len == 0 {
        &[]
    } else if data.is_null() {
        return;
    } else {
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), usize::from(len)) }
    };
    if flags & ADD != 0 {
        records.missing_txt = false;
        if records.values.len() < limit {
            records.values.insert(bytes.to_vec());
        }
    } else {
        records.values.remove(bytes);
    }
}

fn query(
    connection: &Connection,
    interface: u32,
    name: &CStr,
    kind: u16,
) -> io::Result<Operation<Records>> {
    let records = Records {
        interface,
        kind,
        values: BTreeSet::new(),
        missing_txt: false,
    };
    Operation::start(connection, records, |raw, context| unsafe {
        DNSServiceQueryRecord(
            raw,
            SHARE_CONNECTION | FORCE_MULTICAST,
            interface,
            name.as_ptr(),
            kind,
            DNS_CLASS_IN,
            query_reply,
            context,
        )
    })
}

fn srv_endpoint(data: &[u8]) -> Option<(CString, u16)> {
    let port = u16::from_be_bytes(data.get(4..6)?.try_into().ok()?);
    let mut target = data.get(6..)?;
    if port == 0 || target.len() > 255 {
        return None;
    }
    let mut name = String::new();
    while let Some((&len, rest)) = target.split_first() {
        if len == 0 {
            return (rest.is_empty()
                && name.len() > LOCAL.to_bytes().len()
                && name.to_ascii_lowercase().ends_with(".local."))
            .then(|| (CString::new(name).unwrap(), port));
        }
        if len > 63 {
            return None;
        }
        let (label, rest) = rest.split_at_checked(usize::from(len))?;
        for &byte in label {
            if byte.is_ascii_graphic() && !matches!(byte, b'.' | b'\\') {
                name.push(char::from(byte));
            } else {
                use std::fmt::Write;
                write!(name, "\\{byte:03}").unwrap();
            }
        }
        name.push('.');
        target = rest;
    }
    None
}

struct Peer {
    kind: &'static str,
    label: String,
    srv: Operation<Records>,
    txt: Operation<Records>,
    host: Option<(CString, Operation<Records>, Operation<Records>)>,
}

impl Peer {
    fn new(
        connection: &Connection,
        interface: u32,
        kind: &'static str,
        service: &FoundService,
    ) -> io::Result<Self> {
        Ok(Self {
            kind,
            label: service.label.clone(),
            srv: query(connection, interface, &service.fullname, DNS_TYPE_SRV)?,
            txt: query(connection, interface, &service.fullname, DNS_TYPE_TXT)?,
            host: None,
        })
    }

    fn receivers(
        &mut self,
        connection: &Connection,
        interface: u32,
        receivers: &mut Vec<NearbyReceiver>,
    ) -> io::Result<()> {
        let endpoint = {
            let records = self.srv.state.lock().unwrap();
            // Conflicting SRV records have no single endpoint to display.
            if records.values.len() == 1 {
                records.values.first().and_then(|data| srv_endpoint(data))
            } else {
                None
            }
        };
        let Some((host, port)) = endpoint else {
            self.host = None;
            return Ok(());
        };
        if !self
            .host
            .as_ref()
            .is_some_and(|(current, ..)| *current == host)
        {
            self.host = None;
            let v4 = query(connection, interface, &host, DNS_TYPE_A)?;
            let v6 = query(connection, interface, &host, DNS_TYPE_AAAA)?;
            self.host = Some((host, v4, v6));
        }

        let txt = self.txt.state.lock().unwrap();
        if txt.values.is_empty() && !txt.missing_txt {
            return Ok(());
        }
        let Some(info) = Service::from_txt(self.kind, &self.label, |key| {
            if txt.values.len() != 1 {
                return None;
            }
            property(txt.values.first()?, key)
        }) else {
            return Ok(());
        };
        let (_, v4, v6) = self.host.as_ref().unwrap();
        let v4 = v4.state.lock().unwrap();
        let v6 = v6.state.lock().unwrap();
        let ips = v4
            .values
            .iter()
            .filter_map(|bytes| {
                <[u8; 4]>::try_from(bytes.as_slice())
                    .ok()
                    .map(|bytes| IpAddr::from(Ipv4Addr::from(bytes)))
            })
            .chain(v6.values.iter().filter_map(|bytes| {
                <[u8; 16]>::try_from(bytes.as_slice())
                    .ok()
                    .map(|bytes| IpAddr::from(Ipv6Addr::from(bytes)))
            }));
        receivers.extend(
            ips.filter(|&ip| usable_ip(ip))
                .map(|ip| info.at(SocketAddr::new(ip, port))),
        );
        Ok(())
    }
}

pub(super) async fn browse(
    mut active: watch::Receiver<bool>,
    updates: watch::Sender<Vec<NearbyReceiver>>,
) {
    updates.send_if_modified(|current| {
        let changed = !current.is_empty();
        current.clear();
        changed
    });
    loop {
        if active.has_changed().is_err() {
            return;
        }
        let enabled = *active.borrow_and_update();
        if enabled {
            tokio::select! {
                biased;
                changed = active.changed() => {
                    updates.send_replace(Vec::new());
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                _ = updates.closed() => return,
                _ = run_browse(&updates) => {}
            }
            updates.send_replace(Vec::new());
        }
        tokio::select! {
            changed = active.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = updates.closed() => return,
            _ = tokio::time::sleep(RETRY_DELAY), if enabled => {}
        }
    }
}

async fn run_browse(updates: &watch::Sender<Vec<NearbyReceiver>>) -> io::Result<()> {
    let mut connection = Connection::new()?;
    let mut browsers = Vec::new();
    for kind in SERVICE_TYPES {
        let service = CString::new(kind).unwrap();
        let browse = Operation::start(
            &connection,
            BrowseResults::default(),
            |raw, context| unsafe {
                DNSServiceBrowse(
                    raw,
                    SHARE_CONNECTION,
                    0,
                    service.as_ptr(),
                    LOCAL.as_ptr(),
                    browse_reply,
                    context,
                )
            },
        )?;
        browsers.push((kind, browse, HashMap::new()));
    }
    loop {
        connection.process().await?;
        let mut current = Vec::new();
        for (kind, browse, peers) in &mut browsers {
            let results = browse.state.lock().unwrap();
            if let Some(status) = results.error {
                return Err(io::Error::other(format!("Bonjour error {status}")));
            }
            peers.retain(|key, _| results.services.contains_key(key));
            for (key, service) in &results.services {
                if !peers.contains_key(key)
                    && let Ok(peer) = Peer::new(&connection, key.0, kind, service)
                {
                    peers.insert(key.clone(), peer);
                }
            }
            drop(results);
            for ((interface, _), peer) in peers {
                let _ = peer.receivers(&connection, *interface, &mut current);
            }
        }
        current.sort_unstable_by(|left, right| {
            (&left.name, left.address, left.require_pin).cmp(&(
                &right.name,
                right.address,
                right.require_pin,
            ))
        });
        current.dedup();
        updates.send_if_modified(|previous| {
            if *previous == current {
                return false;
            }
            *previous = current;
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_advertises_version_with_either_pin_setting() {
        assert_eq!(txt_data(false), *b"\x05pin=0\x03v=1");
        assert_eq!(txt_data(true), *b"\x05pin=1\x03v=1");
    }

    #[test]
    fn pin_hint_requires_a_valid_first_value() {
        let pin_required =
            |data: &[u8]| property(data, super::super::PIN_KEY).as_deref() == Some("1");
        assert!(pin_required(&txt_data(true)));
        assert!(!pin_required(&txt_data(false)));
        assert!(pin_required(b"\x03a=b\x05PIN=1"));
        assert!(pin_required(b"\x05v=bad\x05PIN=1"));
        assert!(!pin_required(b"\x03pin\x05pin=1"));
        assert!(!pin_required(b"\x06pin=1"));
    }

    #[test]
    fn srv_requires_a_complete_local_target_and_nonzero_port() {
        let record = b"\0\0\0\0\x1f\x90\x04name\x05local\0";
        assert_eq!(
            srv_endpoint(record),
            Some((CString::new("name.local.").unwrap(), 8080))
        );
        assert_eq!(srv_endpoint(&record[..record.len() - 1]), None);
        assert_eq!(srv_endpoint(b"\0\0\0\0\0\0\x04name\x05local\0"), None);
        assert_eq!(srv_endpoint(b"\0\0\0\0\x1f\x90\x04name\x03com\0"), None);
    }

    #[test]
    fn address_replies_are_bounded_to_the_browsed_interface() {
        let records = Mutex::new(Records {
            interface: 3,
            kind: DNS_TYPE_A,
            values: BTreeSet::new(),
            missing_txt: false,
        });
        let context = ptr::from_ref(&records).cast_mut().cast();
        let address = [192_u8, 0, 2, 1];
        let reply = |flags, interface, address: [u8; 4]| {
            query_reply(
                ptr::null_mut(),
                flags,
                interface,
                0,
                ptr::null(),
                DNS_TYPE_A,
                DNS_CLASS_IN,
                address.len() as u16,
                address.as_ptr().cast(),
                120,
                context,
            );
        };
        reply(ADD, 4, address);
        assert!(records.lock().unwrap().values.is_empty());
        reply(ADD, 3, address);
        assert!(records.lock().unwrap().values.contains(address.as_slice()));
        reply(0, 3, address);
        assert!(records.lock().unwrap().values.is_empty());
        for last_octet in 1..=MAX_ADDRESS_RECORDS as u8 {
            reply(ADD, 3, [192, 0, 2, last_octet]);
        }
        let extra = [192, 0, 2, 200];
        reply(ADD, 3, extra);
        assert_eq!(records.lock().unwrap().values.len(), MAX_ADDRESS_RECORDS);
        assert!(!records.lock().unwrap().values.contains(extra.as_slice()));
        reply(0, 3, address);
        reply(ADD, 3, extra);
        assert!(records.lock().unwrap().values.contains(extra.as_slice()));
    }
}
