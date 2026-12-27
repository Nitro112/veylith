//! Virtual display management for the headless game-streaming host.
//!
//! The crate separates three concerns:
//!
//! * [`VirtualDisplayBackend`]: a driver-specific way to plug and unplug a
//!   virtual monitor (currently [`parsec::ParsecVdd`]). Swapping the driver
//!   later means adding a new backend, nothing else.
//! * [`gdi`]: driver-independent enumeration of Windows displays and mode
//!   setting through documented user-mode APIs.
//! * [`topology`]: snapshot and restore of the Windows display configuration
//!   (CCD API), persisted to disk so a crashed host can be recovered.
//!
//! [`manager::DisplayManager`] ties them together into the lifecycle used by
//! a streaming session.

pub mod gdi;
pub mod manager;
pub mod parsec;
pub mod topology;
mod wide;

use serde::{Deserialize, Serialize};

pub use manager::{DisplayManager, VirtualDisplay};

/// A display mode requested for a streaming session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl std::fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}Hz", self.width, self.height, self.refresh_hz)
    }
}

/// Screen-space rectangle in virtual desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
    pub fn contains(&self, other: &Rect) -> bool {
        other.left >= self.left
            && other.top >= self.top
            && other.right <= self.right
            && other.bottom <= self.bottom
    }
    pub fn intersects(&self, other: &Rect) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

/// Opaque identifier a backend uses for a display it has plugged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BackendDisplayId(pub u32);

#[derive(Debug, thiserror::Error)]
pub enum DisplayError {
    #[error("virtual display driver not found: {0}")]
    DriverNotFound(String),
    #[error("virtual display driver call failed: {0}")]
    Driver(String),
    #[error("virtual display did not appear in Windows within {0:?}")]
    DisplayDidNotAppear(std::time::Duration),
    #[error("display mode {mode} is not offered by {device}")]
    ModeUnsupported { device: String, mode: DisplayMode },
    #[error("changing display mode of {device} failed with DISP_CHANGE code {code}")]
    ModeChangeFailed { device: String, code: i32 },
    #[error("display topology operation failed: {0}")]
    Topology(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Windows API error: {0}")]
    Windows(#[from] windows::core::Error),
}

pub type Result<T> = std::result::Result<T, DisplayError>;

/// A driver that can create virtual monitors.
///
/// Implementations must make sure displays they created disappear when the
/// owning process dies (Parsec VDD does this through its keep-alive ping),
/// so that a crashed host never leaves a phantom monitor behind.
pub trait VirtualDisplayBackend: Send + Sync {
    /// Human readable backend name, for logs.
    fn name(&self) -> &str;
    /// Returns true if a Windows display adapter description
    /// (`DISPLAY_DEVICEW::DeviceString`) belongs to this backend.
    fn owns_adapter(&self, adapter_description: &str) -> bool;
    /// Plug in one virtual monitor.
    fn plug(&self) -> Result<BackendDisplayId>;
    /// Unplug a monitor previously returned by [`plug`](Self::plug).
    fn unplug(&self, id: BackendDisplayId) -> Result<()>;
}
