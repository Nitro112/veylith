//! LAN discovery: advertises `veylith-host serve` as a DNS-SD service
//! `<COMPUTERNAME>._veylith._tcp.local` over mDNS using the Windows
//! DNS-SD API (`DnsServiceRegister`, windns.h, Windows 10 1809+; documented
//! at learn.microsoft.com/windows/win32/api/windns/nf-windns-dnsserviceregister).
//! The OS mDNS responder answers queries, so no extra socket is opened here.
//!
//! TXT: `proto=1`, `fp=<first 16 hex digits of the host certificate
//! fingerprint>` (display hint only; trust still comes from pairing).
//! Advertising carries no secrets; clients must still pair and pin.

use std::ffi::c_void;
use std::net::IpAddr;

use anyhow::{Result, bail};
use windows::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_INSTANCE, DNS_SERVICE_REGISTER_REQUEST,
    DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
};
use windows::core::{HSTRING, PCWSTR};

/// winerror.h `DNS_REQUEST_PENDING` (9506): asynchronous registration started.
const DNS_REQUEST_PENDING: u32 = 9506;

pub const SERVICE_TYPE: &str = "_veylith._tcp.local";

pub struct Advertisement {
    req: Box<DNS_SERVICE_REGISTER_REQUEST>,
    instance: *mut DNS_SERVICE_INSTANCE,
}

// The request/instance are only touched from Drop; the OS copies what it needs.
unsafe impl Send for Advertisement {}

unsafe extern "system" fn on_complete(status: u32, _ctx: *const c_void, instance: *const DNS_SERVICE_INSTANCE) {
    if status == 0 {
        tracing::info!("mDNS service registered");
    } else {
        tracing::warn!(status, "mDNS service registration failed");
    }
    if !instance.is_null() {
        // The callback receives its own copy (per docs it must be freed).
        unsafe { DnsServiceFreeInstance(instance) };
    }
}

impl Advertisement {
    pub fn start(instance_name: &str, ip: IpAddr, port: u16, fingerprint_hex: &str) -> Result<Self> {
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "veylith-host".into());
        // DNS-SD instance labels may contain spaces etc. but not dots.
        let label: String = instance_name.chars().map(|c| if c == '.' { '-' } else { c }).take(63).collect();
        let service = HSTRING::from(format!("{label}.{SERVICE_TYPE}"));
        let hostname = HSTRING::from(format!("{host}.local"));
        let keys = [HSTRING::from("proto"), HSTRING::from("fp")];
        let fp_short: String = fingerprint_hex.chars().take(16).collect();
        let values = [HSTRING::from("1"), HSTRING::from(fp_short)];
        let key_ptrs: Vec<PCWSTR> = keys.iter().map(|k| PCWSTR(k.as_ptr())).collect();
        let value_ptrs: Vec<PCWSTR> = values.iter().map(|v| PCWSTR(v.as_ptr())).collect();
        // IPv4 in network byte order, as an IP4_ADDRESS (u32).
        let ip4 = match ip {
            IpAddr::V4(v) if !v.is_unspecified() => Some(u32::from_ne_bytes(v.octets())),
            _ => None,
        };
        let instance = unsafe {
            DnsServiceConstructInstance(
                &service,
                &hostname,
                ip4.as_ref().map(|p| p as *const u32),
                None,
                port,
                0,
                0,
                key_ptrs.len() as u32,
                key_ptrs.as_ptr(),
                value_ptrs.as_ptr(),
            )
        };
        if instance.is_null() {
            bail!("DnsServiceConstructInstance failed");
        }
        let mut req = Box::new(DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0 as u32,
            InterfaceIndex: 0,
            pServiceInstance: instance,
            pRegisterCompletionCallback: Some(on_complete),
            ..Default::default()
        });
        let status = unsafe { DnsServiceRegister(&mut *req, None) };
        if status != DNS_REQUEST_PENDING {
            unsafe { DnsServiceFreeInstance(instance) };
            bail!("DnsServiceRegister returned {status}");
        }
        tracing::info!(service = %service.to_string_lossy(), port, "advertising on the LAN via mDNS");
        Ok(Self { req, instance })
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        // Deregistration completes asynchronously through the same callback
        // (which frees its copy). Our instance may still be referenced by the
        // pending request, so it is intentionally not freed (once per run).
        let _ = self.instance;
        unsafe {
            let _ = DnsServiceDeRegister(&*self.req, None);
        }
    }
}
