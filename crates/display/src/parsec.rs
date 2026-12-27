//! Parsec Virtual Display Driver (VDD) backend.
//!
//! Parsec VDD is a signed IddCx (Indirect Display) driver. It is controlled
//! from user mode through `DeviceIoControl` on its device interface; no admin
//! rights are needed for plugging and unplugging displays.
//!
//! Interface constants and call conventions follow the MIT-licensed reverse
//! engineering in <https://github.com/nomi-san/parsec-vdd> (`core/parsec-vdd.h`):
//!
//! * every IOCTL takes a zeroed 32-byte input buffer and returns one `u32`;
//! * `ADD` returns the index of the new display;
//! * `REMOVE` takes the index as a 16-bit **big-endian** value;
//! * `UPDATE` is a keep-alive ping. If pings stop for roughly a second the
//!   driver unplugs every display. We ping every 50 ms (the header recommends
//!   < 100 ms). This also gives us crash safety: if the host dies, the
//!   virtual monitors disappear on their own.
//!
//! The driver binary itself is Parsec's; see THIRD-PARTY-NOTICES.md.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing::{debug, info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{GUID, PCWSTR};

use crate::{BackendDisplayId, DisplayError, Result, VirtualDisplayBackend};

/// Device interface GUID of the Parsec Virtual Display Adapter.
const VDD_ADAPTER_GUID: GUID = GUID::from_u128(0x00b41627_04c4_429e_a26e_0265cf50c8fa);
/// Adapter description shown by Windows (`DISPLAY_DEVICEW::DeviceString`).
pub const VDD_ADAPTER_NAME: &str = "Parsec Virtual Display Adapter";

const IOCTL_ADD: u32 = 0x0022_e004;
const IOCTL_REMOVE: u32 = 0x0022_a008;
const IOCTL_UPDATE: u32 = 0x0022_a00c;
const IOCTL_VERSION: u32 = 0x0022_e010;

const IOCTL_TIMEOUT_MS: u32 = 5000;
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(50);

/// Owned device handle. The driver handle is opened for overlapped I/O and
/// each call uses its own OVERLAPPED + event, so it may be used from several
/// threads; we still serialize calls to keep driver interaction simple.
struct DeviceHandle(HANDLE);

// SAFETY: a kernel handle is a process-wide value; access is serialized by
// the Mutex in `Inner`.
unsafe impl Send for DeviceHandle {}
unsafe impl Sync for DeviceHandle {}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Inner {
    device: Mutex<DeviceHandle>,
    /// Indices of displays this process plugged in.
    plugged: Mutex<Vec<u32>>,
    stop: AtomicBool,
}

impl Inner {
    fn ioctl(&self, code: u32, data: &[u8]) -> Result<u32> {
        let device = self.device.lock().expect("vdd mutex poisoned");
        let mut input = [0u8; 32];
        let n = data.len().min(input.len());
        input[..n].copy_from_slice(&data[..n]);
        let mut output: u32 = 0;

        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR::null())?;
            let mut overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let issued = DeviceIoControl(
                device.0,
                code,
                Some(input.as_ptr() as *const c_void),
                input.len() as u32,
                Some(&mut output as *mut u32 as *mut c_void),
                size_of::<u32>() as u32,
                None,
                Some(&mut overlapped),
            );
            let result = match issued {
                Err(e) if e.code() != ERROR_IO_PENDING.to_hresult() => Err(e),
                _ => {
                    let mut transferred = 0u32;
                    GetOverlappedResultEx(
                        device.0,
                        &overlapped,
                        &mut transferred,
                        IOCTL_TIMEOUT_MS,
                        false,
                    )
                }
            };
            let _ = CloseHandle(event);
            result.map_err(|e| DisplayError::Driver(format!("IOCTL {code:#010x}: {e}")))?;
        }
        Ok(output)
    }
}

/// Handle to the Parsec VDD driver. Creating it starts the keep-alive thread;
/// dropping it unplugs every display this process created.
pub struct ParsecVdd {
    inner: Arc<Inner>,
    keepalive: Option<JoinHandle<()>>,
}

impl ParsecVdd {
    /// Opens the driver. Fails with [`DisplayError::DriverNotFound`] if the
    /// Parsec Virtual Display Adapter is not installed or not running.
    pub fn open() -> Result<Self> {
        let handle = open_device_interface(&VDD_ADAPTER_GUID)?;
        let inner = Arc::new(Inner {
            device: Mutex::new(DeviceHandle(handle)),
            plugged: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });

        let version = inner.ioctl(IOCTL_VERSION, &[])?;
        info!(minor_version = version, "opened Parsec VDD");

        let ka = Arc::clone(&inner);
        let keepalive = std::thread::Builder::new()
            .name("parsec-vdd-keepalive".into())
            .spawn(move || {
                while !ka.stop.load(Ordering::Acquire) {
                    if let Err(e) = ka.ioctl(IOCTL_UPDATE, &[]) {
                        warn!("Parsec VDD keep-alive failed: {e}");
                    }
                    std::thread::sleep(KEEPALIVE_INTERVAL);
                }
            })?;

        Ok(Self {
            inner,
            keepalive: Some(keepalive),
        })
    }

    /// Driver minor version (e.g. 45 for v0.45).
    pub fn version(&self) -> Result<u32> {
        self.inner.ioctl(IOCTL_VERSION, &[])
    }
}

impl VirtualDisplayBackend for ParsecVdd {
    fn name(&self) -> &str {
        "parsec-vdd"
    }

    fn owns_adapter(&self, adapter_description: &str) -> bool {
        adapter_description == VDD_ADAPTER_NAME
    }

    fn plug(&self) -> Result<BackendDisplayId> {
        let index = self.inner.ioctl(IOCTL_ADD, &[])?;
        if index == u32::MAX {
            return Err(DisplayError::Driver("ADD returned -1".into()));
        }
        self.inner.ioctl(IOCTL_UPDATE, &[])?;
        self.inner.plugged.lock().unwrap().push(index);
        info!(index, "Parsec VDD display plugged");
        Ok(BackendDisplayId(index))
    }

    fn unplug(&self, id: BackendDisplayId) -> Result<()> {
        let index = id.0 as u16;
        self.inner.ioctl(IOCTL_REMOVE, &index.to_be_bytes())?;
        self.inner.ioctl(IOCTL_UPDATE, &[])?;
        self.inner.plugged.lock().unwrap().retain(|&i| i != id.0);
        info!(index = id.0, "Parsec VDD display unplugged");
        Ok(())
    }
}

impl Drop for ParsecVdd {
    fn drop(&mut self) {
        let leftover: Vec<u32> = self.inner.plugged.lock().unwrap().clone();
        for index in leftover {
            debug!(index, "unplugging leftover display on shutdown");
            if let Err(e) = self.unplug(BackendDisplayId(index)) {
                warn!(index, "failed to unplug display on shutdown: {e}");
            }
        }
        self.inner.stop.store(true, Ordering::Release);
        if let Some(t) = self.keepalive.take() {
            let _ = t.join();
        }
    }
}

/// Opens the first present device interface of the given class.
fn open_device_interface(guid: &GUID) -> Result<HANDLE> {
    unsafe {
        let devinfo = SetupDiGetClassDevsW(
            Some(guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .map_err(|e| DisplayError::DriverNotFound(format!("SetupDiGetClassDevsW: {e}")))?;

        let mut found = None;
        let mut index = 0u32;
        loop {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(devinfo, None, guid, index, &mut iface).is_err() {
                break;
            }
            index += 1;

            let mut required = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                devinfo,
                &iface,
                None,
                0,
                Some(&mut required),
                None,
            );
            if required == 0 {
                continue;
            }
            // u64 backing store keeps the struct suitably aligned.
            let mut buf = vec![0u64; (required as usize).div_ceil(8)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                devinfo,
                &iface,
                Some(detail),
                required,
                None,
                None,
            )
            .is_err()
            {
                continue;
            }
            let path = PCWSTR((*detail).DevicePath.as_ptr());
            debug!(path = %path.display(), "found Parsec VDD interface");
            match CreateFileW(
                path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_NO_BUFFERING
                    | FILE_FLAG_OVERLAPPED
                    | FILE_FLAG_WRITE_THROUGH,
                None,
            ) {
                Ok(h) if !h.is_invalid() => {
                    found = Some(h);
                    break;
                }
                Ok(_) => {}
                Err(e) => warn!("CreateFileW on VDD interface failed: {e}"),
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(devinfo);
        found.ok_or_else(|| {
            DisplayError::DriverNotFound("no openable Parsec Virtual Display Adapter interface".into())
        })
    }
}
