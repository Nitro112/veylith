//! Finds Veylith hosts on the LAN: browses the DNS-SD service type `_veylith._tcp.local` (what
//! `veylith-host serve` advertises, host/src/discovery.rs) with the Windows DNS-SD API
//! `DnsServiceBrowse` (windns.h, Windows 10 1809+; learn.microsoft.com/windows/win32/api/windns/
//! nf-windns-dnsservicebrowse). The callback receives a DNS_RECORD list per answer (PTR → instance,
//! SRV → target host and port, A → IPv4, TXT → `fp=` hint), which the caller frees with
//! `DnsFree(.., DnsFreeRecordList)` (as the docs require). Results are display hints only: trust
//! comes from pairing and the pinned certificate fingerprint.

use std::collections::HashMap;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::Mutex;

use windows::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_RECORDW, DNS_SERVICE_BROWSE_REQUEST, DNS_SERVICE_BROWSE_REQUEST_0, DNS_SERVICE_CANCEL,
    DNS_TYPE_A, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TEXT, DnsFree, DnsFreeRecordList, DnsServiceBrowse, DnsServiceBrowseCancel,
};
use windows::core::{HSTRING, PCWSTR};

const SERVICE: &str = "_veylith._tcp.local";
/// winerror.h `DNS_REQUEST_PENDING`.
const DNS_REQUEST_PENDING: i32 = 9506;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Found {
    /// Instance label (the host's computer name).
    pub name: String,
    /// `ip:port`.
    pub addr: String,
    /// First 16 hex digits of the host's certificate fingerprint (TXT `fp`), if advertised.
    pub fp_hint: String,
}

#[derive(Default)]
struct Partial {
    target: Option<String>,
    port: u16,
    fp: String,
}

static FOUND: Mutex<Vec<Found>> = Mutex::new(Vec::new());
static PARTIAL: Mutex<Option<HashMap<String, Partial>>> = Mutex::new(None);
static HOST_IPS: Mutex<Option<HashMap<String, Ipv4Addr>>> = Mutex::new(None);
static UNRESOLVED: std::sync::LazyLock<Mutex<HashMap<String, (String, u16)>>> = std::sync::LazyLock::new(Default::default);

/// A running browse; cancelled on drop.
pub struct Browse {
    _req: Box<DNS_SERVICE_BROWSE_REQUEST>,
    _name: HSTRING,
    cancel: Box<DNS_SERVICE_CANCEL>,
}

unsafe impl Send for Browse {}

impl Browse {
    pub fn start() -> anyhow::Result<Self> {
        let name = HSTRING::from(SERVICE);
        let req = Box::new(DNS_SERVICE_BROWSE_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0 as u32,
            InterfaceIndex: 0,
            QueryName: PCWSTR(name.as_ptr()),
            Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 { pBrowseCallback: Some(on_browse) },
            pQueryContext: std::ptr::null_mut(),
        });
        let mut cancel = Box::new(DNS_SERVICE_CANCEL::default());
        let status = unsafe { DnsServiceBrowse(&*req, &mut *cancel) };
        if status != DNS_REQUEST_PENDING {
            anyhow::bail!("DnsServiceBrowse returned {status}");
        }
        Ok(Self { _req: req, _name: name, cancel })
    }
}

impl Drop for Browse {
    fn drop(&mut self) {
        unsafe {
            let _ = DnsServiceBrowseCancel(&*self.cancel);
        }
    }
}

/// Hosts seen so far (newest answer per instance). Answers without an A record are resolved here
/// (`<host>.local` through the system resolver, which uses mDNS), not in the DNS callback.
pub fn found() -> Vec<Found> {
    let unresolved: Vec<(String, String, u16)> = UNRESOLVED.lock().unwrap().drain().map(|(k, (t, p))| (k, t, p)).collect();
    for (name, target, port) in unresolved {
        if let Some(ip) = resolve(&target, port) {
            let mut all = FOUND.lock().unwrap();
            if let Some(f) = all.iter_mut().find(|f| f.name == name) {
                f.addr = SocketAddr::new(ip, port).to_string();
            }
        }
    }
    FOUND.lock().unwrap().iter().filter(|f| !f.addr.is_empty()).cloned().collect()
}

fn wide(p: windows::core::PWSTR) -> String {
    if p.is_null() { String::new() } else { unsafe { p.to_string().unwrap_or_default() } }
}

unsafe extern "system" fn on_browse(status: u32, _ctx: *const c_void, records: *const DNS_RECORDW) {
    if status != 0 || records.is_null() {
        if !records.is_null() {
            unsafe { DnsFree(Some(records as *const c_void), DnsFreeRecordList) };
        }
        return;
    }
    let mut partial = PARTIAL.lock().unwrap();
    let partial = partial.get_or_insert_with(HashMap::new);
    let mut ips = HOST_IPS.lock().unwrap();
    let ips = ips.get_or_insert_with(HashMap::new);
    let mut r = records;
    while !r.is_null() {
        let rec = unsafe { &*r };
        let owner = wide(rec.pName).to_ascii_lowercase();
        match rec.wType {
            t if t == DNS_TYPE_PTR.0 => {
                let inst = wide(unsafe { rec.Data.PTR.pNameHost });
                partial.entry(inst.to_ascii_lowercase()).or_default();
            }
            t if t == DNS_TYPE_SRV.0 => {
                let srv = unsafe { rec.Data.SRV };
                let p = partial.entry(owner.clone()).or_default();
                p.target = Some(wide(srv.pNameTarget).to_ascii_lowercase());
                p.port = srv.wPort;
            }
            t if t == DNS_TYPE_A.0 => {
                let ip = unsafe { rec.Data.A.IpAddress };
                ips.insert(owner, Ipv4Addr::from(ip.to_ne_bytes()));
            }
            t if t == DNS_TYPE_TEXT.0 => {
                let txt = unsafe { &rec.Data.TXT };
                let strings = unsafe { std::slice::from_raw_parts(txt.pStringArray.as_ptr(), txt.dwStringCount as usize) };
                for s in strings {
                    if let Some(fp) = wide(*s).strip_prefix("fp=") {
                        partial.entry(owner.clone()).or_default().fp = fp.to_string();
                    }
                }
            }
            _ => {}
        }
        r = rec.pNext;
    }
    unsafe { DnsFree(Some(records as *const c_void), DnsFreeRecordList) };
    for inst in partial.keys().cloned().collect::<Vec<_>>() {
        let p = &partial[&inst];
        let Some(target) = p.target.clone() else { continue };
        if p.port == 0 {
            continue;
        }
        let name = inst.split("._veylith").next().unwrap_or(&inst).to_string();
        let addr = match ips.get(&target) {
            Some(ip) => SocketAddr::new(IpAddr::V4(*ip), p.port).to_string(),
            None => {
                UNRESOLVED.lock().unwrap().insert(name.clone(), (target.clone(), p.port));
                // keep the address resolved earlier, if any
                FOUND.lock().unwrap().iter().find(|f| f.name == name).map(|f| f.addr.clone()).unwrap_or_default()
            }
        };
        let f = Found { name, addr, fp_hint: p.fp.clone() };
        let mut all = FOUND.lock().unwrap();
        all.retain(|x| !(x.name.eq_ignore_ascii_case(&f.name)));
        all.push(f);
    }
}

/// `<name>.local` through the system resolver (which asks mDNS for .local names).
fn resolve(host: &str, port: u16) -> Option<IpAddr> {
    let h = host.trim_end_matches('.');
    (h, port).to_socket_addrs().ok()?.map(|a| a.ip()).find(|ip| ip.is_ipv4())
}
