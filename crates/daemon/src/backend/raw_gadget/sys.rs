use std::mem::size_of;

use fake_usbd_protocol::UsbSpeed;

use crate::backend::{BackendError, EpCaps, EpInfo, EpLimits};

pub const UDC_NAME_LENGTH_MAX: usize = 128;
pub const USB_RAW_EPS_NUM_MAX: usize = 30;
pub const USB_RAW_EP_NAME_MAX: usize = 16;
pub const USB_RAW_EP_ADDR_ANY: u32 = 0xFF;

pub const USB_RAW_IO_FLAGS_ZERO: u16 = 0x0001;

pub const USB_RAW_EVENT_INVALID: u32 = 0;
pub const USB_RAW_EVENT_CONNECT: u32 = 1;
pub const USB_RAW_EVENT_CONTROL: u32 = 2;
pub const USB_RAW_EVENT_SUSPEND: u32 = 3;
pub const USB_RAW_EVENT_RESUME: u32 = 4;
pub const USB_RAW_EVENT_RESET: u32 = 5;
pub const USB_RAW_EVENT_DISCONNECT: u32 = 6;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "riscv32",
)))]
compile_error!("ioctl bit layout verified only for standard asm-generic Linux targets");

const fn ioc(dir: u32, magic: u8, nr: u32, size: usize) -> u32 {
    debug_assert!(size < (1 << IOC_SIZEBITS));
    (dir << IOC_DIRSHIFT)
        | ((magic as u32) << IOC_TYPESHIFT)
        | (nr << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)
}

const fn io(magic: u8, nr: u32) -> u32 {
    ioc(IOC_NONE, magic, nr, 0)
}

const fn ior<T>(magic: u8, nr: u32) -> u32 {
    ioc(IOC_READ, magic, nr, size_of::<T>())
}

const fn iow<T>(magic: u8, nr: u32) -> u32 {
    ioc(IOC_WRITE, magic, nr, size_of::<T>())
}

const fn iowr<T>(magic: u8, nr: u32) -> u32 {
    ioc(IOC_READ | IOC_WRITE, magic, nr, size_of::<T>())
}

pub const USB_RAW_IOCTL_INIT: libc::Ioctl = iow::<UsbRawInit>(b'U', 0) as libc::Ioctl;
pub const USB_RAW_IOCTL_RUN: libc::Ioctl = io(b'U', 1) as libc::Ioctl;
pub const USB_RAW_IOCTL_EVENT_FETCH: libc::Ioctl = ior::<UsbRawEventHeader>(b'U', 2) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP0_WRITE: libc::Ioctl = iow::<UsbRawEpIoHeader>(b'U', 3) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP0_READ: libc::Ioctl = iowr::<UsbRawEpIoHeader>(b'U', 4) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_ENABLE: libc::Ioctl =
    iow::<UsbEndpointDescriptor>(b'U', 5) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_DISABLE: libc::Ioctl = iow::<u32>(b'U', 6) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_WRITE: libc::Ioctl = iow::<UsbRawEpIoHeader>(b'U', 7) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_READ: libc::Ioctl = iowr::<UsbRawEpIoHeader>(b'U', 8) as libc::Ioctl;
pub const USB_RAW_IOCTL_CONFIGURE: libc::Ioctl = io(b'U', 9) as libc::Ioctl;
pub const USB_RAW_IOCTL_VBUS_DRAW: libc::Ioctl = iow::<u32>(b'U', 10) as libc::Ioctl;
pub const USB_RAW_IOCTL_EPS_INFO: libc::Ioctl = ior::<UsbRawEpsInfo>(b'U', 11) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP0_STALL: libc::Ioctl = io(b'U', 12) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_SET_HALT: libc::Ioctl = iow::<u32>(b'U', 13) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_CLEAR_HALT: libc::Ioctl = iow::<u32>(b'U', 14) as libc::Ioctl;
pub const USB_RAW_IOCTL_EP_SET_WEDGE: libc::Ioctl = iow::<u32>(b'U', 15) as libc::Ioctl;

/// Matches `struct usb_raw_init` from `<uapi/linux/usb/raw_gadget.h>`.
/// `speed` is `__u8`, so the struct has alignment 1 and size 257 on AAPCS and SysV ABIs.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UsbRawInit {
    pub driver_name: [u8; UDC_NAME_LENGTH_MAX],
    pub device_name: [u8; UDC_NAME_LENGTH_MAX],
    pub speed: u8,
}

impl UsbRawInit {
    pub fn new(driver_name: &str, device_name: &str, speed: UsbSpeed) -> Result<Self, BackendError> {
        let mut init = Self {
            driver_name: [0; UDC_NAME_LENGTH_MAX],
            device_name: [0; UDC_NAME_LENGTH_MAX],
            speed: speed.as_u32() as u8,
        };
        copy_c_string(&mut init.driver_name, driver_name)?;
        copy_c_string(&mut init.device_name, device_name)?;
        Ok(init)
    }
}

fn copy_c_string(dst: &mut [u8; UDC_NAME_LENGTH_MAX], value: &str) -> Result<(), BackendError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() >= UDC_NAME_LENGTH_MAX || bytes.contains(&0) {
        return Err(BackendError::Failed);
    }
    dst[..bytes.len()].copy_from_slice(bytes);
    dst[bytes.len()] = 0;
    Ok(())
}

/// Fixed header prefix of `struct usb_raw_event` (`data[]` flexible array starts at byte 8).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UsbRawEventHeader {
    pub event_type: u32,
    pub length: u32,
}

/// Fixed header prefix of `struct usb_raw_ep_io` (`data[]` flexible array starts at byte 8).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UsbRawEpIoHeader {
    pub ep: u16,
    pub flags: u16,
    pub length: u32,
}

/// Matches 9-byte `struct usb_endpoint_descriptor` from `<uapi/linux/usb/ch9.h>`.
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct UsbEndpointDescriptor {
    pub b_length: u8,
    pub b_descriptor_type: u8,
    pub b_endpoint_address: u8,
    pub bm_attributes: u8,
    pub w_max_packet_size: u16,
    pub b_interval: u8,
    pub b_refresh: u8,
    pub b_synch_address: u8,
}

impl UsbEndpointDescriptor {
    pub fn from_bytes(raw: &[u8; 9]) -> Self {
        Self {
            b_length: raw[0],
            b_descriptor_type: raw[1],
            b_endpoint_address: raw[2],
            bm_attributes: raw[3],
            w_max_packet_size: u16::from_le_bytes([raw[4], raw[5]]),
            b_interval: raw[6],
            b_refresh: raw[7],
            b_synch_address: raw[8],
        }
    }
}

/// Matches `struct usb_raw_ep_caps` from `<uapi/linux/usb/raw_gadget.h>`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UsbRawEpCaps {
    pub bits: u32,
}

impl UsbRawEpCaps {
    #[cfg(target_endian = "little")]
    pub const fn to_caps(self) -> EpCaps {
        EpCaps {
            type_control: (self.bits & (1 << 0)) != 0,
            type_iso: (self.bits & (1 << 1)) != 0,
            type_bulk: (self.bits & (1 << 2)) != 0,
            type_int: (self.bits & (1 << 3)) != 0,
            dir_in: (self.bits & (1 << 4)) != 0,
            dir_out: (self.bits & (1 << 5)) != 0,
        }
    }

    #[cfg(not(target_endian = "little"))]
    compile_error!("UsbRawEpCaps bitfield layout is implemented for little-endian targets only");
}

/// Matches `struct usb_raw_ep_limits` from `<uapi/linux/usb/raw_gadget.h>`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UsbRawEpLimits {
    pub maxpacket_limit: u16,
    pub max_streams: u16,
    pub reserved: u32,
}

/// Matches `struct usb_raw_ep_info` from `<uapi/linux/usb/raw_gadget.h>`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UsbRawEpInfo {
    pub name: [u8; USB_RAW_EP_NAME_MAX],
    pub addr: u32,
    pub caps: UsbRawEpCaps,
    pub limits: UsbRawEpLimits,
}

/// Matches `struct usb_raw_eps_info` from `<uapi/linux/usb/raw_gadget.h>`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UsbRawEpsInfo {
    pub eps: [UsbRawEpInfo; USB_RAW_EPS_NUM_MAX],
}

impl Default for UsbRawEpsInfo {
    fn default() -> Self {
        Self {
            eps: [UsbRawEpInfo::default(); USB_RAW_EPS_NUM_MAX],
        }
    }
}

/// Converts raw kernel `eps_info` entries in `0..count`, keeping `kernel_index`
/// aligned with the kernel array index even when an entry is skipped.
pub fn parse_eps_info(info: &UsbRawEpsInfo, count: usize) -> Vec<EpInfo> {
    let mut parsed = Vec::with_capacity(count);
    for (idx, raw) in info.eps[..count].iter().enumerate() {
        let ep_num = match raw.addr {
            USB_RAW_EP_ADDR_ANY => None,
            1..=15 => Some(raw.addr as u8),
            other => {
                tracing::warn!(
                    kernel_index = idx,
                    addr = other,
                    "skipping raw_gadget endpoint with unexpected address"
                );
                continue;
            }
        };
        let name_end = raw
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw.name.len());
        let name = String::from_utf8_lossy(&raw.name[..name_end]).into_owned();
        parsed.push(EpInfo {
            kernel_index: idx as u32,
            name,
            ep_num,
            caps: raw.caps.to_caps(),
            limits: EpLimits {
                maxpacket_limit: raw.limits.maxpacket_limit,
                max_streams: raw.limits.max_streams,
            },
        });
    }
    parsed
}

/// Heap buffer guaranteed to have at least 4-byte alignment for `usb_raw_event`
/// and `usb_raw_ep_io` ioctl payloads.
pub struct AlignedBuffer {
    words: Vec<u32>,
    byte_len: usize,
}

impl AlignedBuffer {
    pub fn with_len(byte_len: usize) -> Self {
        Self {
            words: vec![0u32; byte_len.div_ceil(4)],
            byte_len,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `words` is initialized, `u32` has no padding bytes, and
        // `self.byte_len <= self.words.len() * 4`.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.byte_len) }
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `words` is uniquely borrowed and initialized, `u32` has no
        // padding bytes, and `self.byte_len <= self.words.len() * 4`.
        unsafe {
            std::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), self.byte_len)
        }
    }

    pub fn as_mut_ptr(&mut self) -> *mut libc::c_void {
        self.words.as_mut_ptr().cast::<libc::c_void>()
    }

    pub fn write_event_header(&mut self, event_type: u32, length: u32) {
        let bytes = self.as_bytes_mut();
        bytes[0..4].copy_from_slice(&event_type.to_ne_bytes());
        bytes[4..8].copy_from_slice(&length.to_ne_bytes());
    }

    pub fn read_event_header(&self) -> UsbRawEventHeader {
        let bytes = self.as_bytes();
        UsbRawEventHeader {
            event_type: u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            length: u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }

    pub fn write_ep_io_header(&mut self, ep: u16, flags: u16, length: u32) {
        let bytes = self.as_bytes_mut();
        bytes[0..2].copy_from_slice(&ep.to_ne_bytes());
        bytes[2..4].copy_from_slice(&flags.to_ne_bytes());
        bytes[4..8].copy_from_slice(&length.to_ne_bytes());
    }
}

pub fn effective_max_packet_size(desc_9b: &[u8; 9]) -> usize {
    let w_max_packet_size = u16::from_le_bytes([desc_9b[4], desc_9b[5]]);
    let base = usize::from(w_max_packet_size & 0x07FF);
    let mult = usize::from((w_max_packet_size >> 11) & 0x03);
    base * (1 + mult)
}

pub fn map_errno(op: &'static str, errno: i32) -> BackendError {
    match errno {
        libc::ESHUTDOWN | libc::ECONNRESET | libc::ENODEV => BackendError::Disconnected,
        libc::EINTR => BackendError::Interrupted,
        libc::EBUSY => BackendError::Busy,
        libc::EACCES | libc::EPERM => BackendError::PermissionDenied,
        libc::ENOENT => BackendError::DeviceMissing,
        libc::EOPNOTSUPP => BackendError::Unsupported,
        other => BackendError::Io { op, errno: other },
    }
}

pub fn last_errno(op: &'static str) -> BackendError {
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    map_errno(op, errno)
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_init(fd: libc::c_int, init: &UsbRawInit) -> Result<(), BackendError> {
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_INIT, init as *const UsbRawInit) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_INIT"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open, initialized `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_run(fd: libc::c_int) -> Result<(), BackendError> {
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_RUN, 0 as libc::c_ulong) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_RUN"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open, running `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_configure(fd: libc::c_int) -> Result<(), BackendError> {
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_CONFIGURE, 0 as libc::c_ulong) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_CONFIGURE"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open, running `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_vbus_draw(fd: libc::c_int, units_2ma: u8) -> Result<(), BackendError> {
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_VBUS_DRAW,
            libc::c_ulong::from(units_2ma),
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_VBUS_DRAW"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open, connected `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_eps_info(fd: libc::c_int) -> Result<Vec<EpInfo>, BackendError> {
    let mut info = UsbRawEpsInfo::default();
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EPS_INFO, &mut info as *mut UsbRawEpsInfo) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EPS_INFO"));
    }
    let count = usize::try_from(ret).map_err(|_| BackendError::Failed)?;
    if count > USB_RAW_EPS_NUM_MAX {
        return Err(BackendError::Failed);
    }
    Ok(parse_eps_info(&info, count))
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor, and `buf` must hold
/// at least `8 + payload_cap as usize` initialized bytes.
pub unsafe fn ioctl_event_fetch(
    fd: libc::c_int,
    buf: &mut AlignedBuffer,
    payload_cap: u32,
) -> Result<(u32, u32), BackendError> {
    buf.write_event_header(USB_RAW_EVENT_INVALID, payload_cap);
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EVENT_FETCH, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EVENT_FETCH"));
    }
    let header = buf.read_event_header();
    Ok((header.event_type, header.length))
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep0_write(
    fd: libc::c_int,
    data: &[u8],
    zero: bool,
) -> Result<usize, BackendError> {
    let len = u32::try_from(data.len()).map_err(|_| BackendError::Failed)?;
    let mut buf = AlignedBuffer::with_len(8 + data.len());
    let flags = if zero { USB_RAW_IO_FLAGS_ZERO } else { 0 };
    buf.write_ep_io_header(0, flags, len);
    buf.as_bytes_mut()[8..].copy_from_slice(data);
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EP0_WRITE, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP0_WRITE"));
    }
    usize::try_from(ret).map_err(|_| BackendError::Failed)
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep0_read(fd: libc::c_int, max_len: usize) -> Result<Vec<u8>, BackendError> {
    let len = u32::try_from(max_len).map_err(|_| BackendError::Failed)?;
    let mut buf = AlignedBuffer::with_len(8 + max_len);
    buf.write_ep_io_header(0, 0, len);
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EP0_READ, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP0_READ"));
    }
    let n = usize::try_from(ret).map_err(|_| BackendError::Failed)?;
    if n > max_len {
        return Err(BackendError::Failed);
    }
    Ok(buf.as_bytes()[8..8 + n].to_vec())
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep0_stall(fd: libc::c_int) -> Result<(), BackendError> {
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EP0_STALL, 0 as libc::c_ulong) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP0_STALL"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open, connected `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_enable(fd: libc::c_int, desc_9b: &[u8; 9]) -> Result<u32, BackendError> {
    let desc = UsbEndpointDescriptor::from_bytes(desc_9b);
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_EP_ENABLE,
            &desc as *const UsbEndpointDescriptor,
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_ENABLE"));
    }
    let handle = u32::try_from(ret).map_err(|_| BackendError::Failed)?;
    if (handle as usize) >= USB_RAW_EPS_NUM_MAX {
        return Err(BackendError::Failed);
    }
    Ok(handle)
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_disable(fd: libc::c_int, handle: u32) -> Result<(), BackendError> {
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_EP_DISABLE,
            handle as libc::c_ulong,
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_DISABLE"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_read(
    fd: libc::c_int,
    handle: u32,
    max_len: usize,
) -> Result<Vec<u8>, BackendError> {
    let ep = u16::try_from(handle).map_err(|_| BackendError::InvalidEndpoint)?;
    let len = u32::try_from(max_len).map_err(|_| BackendError::Failed)?;
    let mut buf = AlignedBuffer::with_len(8 + max_len);
    buf.write_ep_io_header(ep, 0, len);
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EP_READ, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_READ"));
    }
    let n = usize::try_from(ret).map_err(|_| BackendError::Failed)?;
    if n > max_len {
        return Err(BackendError::Failed);
    }
    Ok(buf.as_bytes()[8..8 + n].to_vec())
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_write(
    fd: libc::c_int,
    handle: u32,
    data: &[u8],
    zero: bool,
) -> Result<usize, BackendError> {
    let ep = u16::try_from(handle).map_err(|_| BackendError::InvalidEndpoint)?;
    let len = u32::try_from(data.len()).map_err(|_| BackendError::Failed)?;
    let mut buf = AlignedBuffer::with_len(8 + data.len());
    let flags = if zero { USB_RAW_IO_FLAGS_ZERO } else { 0 };
    buf.write_ep_io_header(ep, flags, len);
    buf.as_bytes_mut()[8..].copy_from_slice(data);
    let ret = unsafe { libc::ioctl(fd, USB_RAW_IOCTL_EP_WRITE, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_WRITE"));
    }
    usize::try_from(ret).map_err(|_| BackendError::Failed)
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_set_halt(fd: libc::c_int, handle: u32) -> Result<(), BackendError> {
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_EP_SET_HALT,
            handle as libc::c_ulong,
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_SET_HALT"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_clear_halt(fd: libc::c_int, handle: u32) -> Result<(), BackendError> {
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_EP_CLEAR_HALT,
            handle as libc::c_ulong,
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_CLEAR_HALT"));
    }
    Ok(())
}

/// # Safety
///
/// `fd` must be an open `/dev/raw-gadget` file descriptor.
pub unsafe fn ioctl_ep_set_wedge(fd: libc::c_int, handle: u32) -> Result<(), BackendError> {
    let ret = unsafe {
        libc::ioctl(
            fd,
            USB_RAW_IOCTL_EP_SET_WEDGE,
            handle as libc::c_ulong,
        )
    };
    if ret < 0 {
        return Err(last_errno("USB_RAW_IOCTL_EP_SET_WEDGE"));
    }
    Ok(())
}

const _: () = assert!(size_of::<UsbRawInit>() == 257);
const _: () = assert!(size_of::<UsbRawEventHeader>() == 8);
const _: () = assert!(size_of::<UsbRawEpIoHeader>() == 8);
const _: () = assert!(size_of::<UsbEndpointDescriptor>() == 9);
const _: () = assert!(size_of::<UsbRawEpCaps>() == 4);
const _: () = assert!(size_of::<UsbRawEpLimits>() == 8);
const _: () = assert!(size_of::<UsbRawEpInfo>() == 32);
const _: () = assert!(size_of::<UsbRawEpsInfo>() == 960);
