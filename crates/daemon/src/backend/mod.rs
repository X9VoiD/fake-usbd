use std::sync::Arc;

use fake_usbd_protocol::{ErrorCode, SetupPacket, UsbSpeed};
use thiserror::Error;

pub use fake_usbd_protocol::UdcEntry;

pub mod chunking;
pub mod mock;
#[cfg(target_os = "linux")]
pub mod raw_gadget;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EpCaps {
    pub type_control: bool,
    pub type_iso: bool,
    pub type_bulk: bool,
    pub type_int: bool,
    pub dir_in: bool,
    pub dir_out: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EpLimits {
    pub maxpacket_limit: u16,
    pub max_streams: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EpInfo {
    pub kernel_index: u32,
    pub name: String,
    /// `None` represents `USB_RAW_EP_ADDR_ANY` (`0xFF`).
    /// `Some(1..=15)` stores the endpoint number without the `0x80` direction bit.
    pub ep_num: Option<u8>,
    pub caps: EpCaps,
    pub limits: EpLimits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EpHandle(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawUsbEvent {
    Connect,
    Control(SetupPacket),
    Suspend,
    Resume,
    Reset,
    Disconnect,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum BackendError {
    #[error("raw gadget device is missing")]
    DeviceMissing,
    #[error("permission denied accessing raw gadget device")]
    PermissionDenied,
    #[error("backend resource is busy")]
    Busy,
    #[error("operation is unsupported")]
    Unsupported,
    #[error("backend entered failed state")]
    Failed,
    #[error("usb host or gadget disconnected")]
    Disconnected,
    #[error("invalid endpoint handle or descriptor")]
    InvalidEndpoint,
    #[error("blocking backend operation interrupted")]
    Interrupted,
    #[error("partial write after {bytes_written} bytes: {source}")]
    PartialWrite {
        bytes_written: usize,
        #[source]
        source: Box<BackendError>,
    },
    #[error("ioctl {op} failed with errno {errno}")]
    Io { op: &'static str, errno: i32 },
}

impl BackendError {
    pub const fn to_error_code(&self) -> ErrorCode {
        match self {
            Self::Busy => ErrorCode::Busy,
            Self::InvalidEndpoint => ErrorCode::InvalidRequest,
            Self::DeviceMissing
            | Self::PermissionDenied
            | Self::Unsupported
            | Self::Failed
            | Self::Disconnected
            | Self::Interrupted
            | Self::PartialWrite { .. }
            | Self::Io { .. } => ErrorCode::BackendError,
        }
    }
}

pub trait GadgetSession: Send + Sync {
    fn eps_info(&self) -> Result<Vec<EpInfo>, BackendError>;
    fn configure(&self) -> Result<(), BackendError>;
    fn vbus_draw(&self, units_2ma: u8) -> Result<(), BackendError>;
    fn fetch_event(&self) -> Result<RawUsbEvent, BackendError>;
    fn ep0_write(&self, data: &[u8], zero: bool) -> Result<usize, BackendError>;
    fn ep0_read(&self, max_len: usize) -> Result<Vec<u8>, BackendError>;
    fn ep0_stall(&self) -> Result<(), BackendError>;
    fn ep_enable(&self, desc_9b: &[u8; 9]) -> Result<EpHandle, BackendError>;
    fn ep_disable(&self, handle: EpHandle) -> Result<(), BackendError>;
    fn ep_read(&self, handle: EpHandle, max_len: usize) -> Result<Vec<u8>, BackendError>;
    fn ep_write(
        &self,
        handle: EpHandle,
        data: &[u8],
        zero: bool,
    ) -> Result<usize, BackendError>;
    fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError>;
    fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError>;
    fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError>;

    /// Single-shot wake signal for `fetch_event` and non-EP0 endpoint workers.
    /// Does not signal `ep0`.
    fn interrupt_waiters(&self);
    /// Single-shot wake signal for a blocking operation on `handle`.
    fn interrupt_ep(&self, handle: EpHandle);
    /// Single-shot wake signal for a blocking `ep0_*` operation.
    fn interrupt_ep0(&self);
}

pub trait UsbBackend: Send + Sync {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError>;
    fn open_session(
        &self,
        udc: &UdcEntry,
        speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError>;
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct StubBackend;

#[cfg(not(target_os = "linux"))]
impl UsbBackend for StubBackend {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
        Ok(Vec::new())
    }

    fn open_session(
        &self,
        _udc: &UdcEntry,
        _speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError> {
        Err(BackendError::Unsupported)
    }
}
