use std::ffi::CString;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};

use fake_usbd_protocol::{SetupPacket, UdcEntry, UsbSpeed};

use crate::backend::chunking::write_with_page_size_fallback;
use crate::backend::{BackendError, EpHandle, EpInfo, GadgetSession, RawUsbEvent, UsbBackend};

pub mod sys;

const RAW_GADGET_PATH: &str = "/dev/raw-gadget";
const UDC_CLASS_DIR: &str = "/sys/class/udc";
const EVENT_PAYLOAD_CAP: u32 = 8;
const MAX_CONSECUTIVE_UNKNOWN_EVENTS: u32 = 8;

static INSTALL_SIGUSR1_ONCE: Once = Once::new();

extern "C" fn sigusr1_noop_handler(_sig: libc::c_int) {}

fn sigusr1_set() -> libc::sigset_t {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigaddset(set.as_mut_ptr(), libc::SIGUSR1);
        set.assume_init()
    }
}

/// Blocks `SIGUSR1` on the calling thread and ensures the empty interrupting
/// handler is installed (without `SA_RESTART` or `SA_NODEFER`). Call before
/// spawning Tokio worker threads and at the start of every backend worker thread.
pub fn block_sigusr1() {
    install_sigusr1_handler();
    let set = sigusr1_set();
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        tracing::warn!(errno = rc, "pthread_sigmask(SIG_BLOCK, SIGUSR1) failed");
    }
}

fn install_sigusr1_handler() {
    INSTALL_SIGUSR1_ONCE.call_once(|| {
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = sigusr1_noop_handler as *const () as libc::sighandler_t;
        act.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&mut act.sa_mask);
            let rc = libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut());
            if rc != 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                tracing::warn!(errno, "sigaction(SIGUSR1) failed");
            }
        }
    });
}

fn unblock_sigusr1() {
    let set = sigusr1_set();
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        tracing::warn!(errno = rc, "pthread_sigmask(SIG_UNBLOCK, SIGUSR1) failed");
    }
}

fn drain_pending_sigusr1() {
    let set = sigusr1_set();
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    loop {
        let rc = unsafe { libc::sigtimedwait(&set, std::ptr::null_mut(), &timeout) };
        if rc == libc::SIGUSR1 {
            continue;
        }
        if rc < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
        }
        break;
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn signal_slot(slot: &Mutex<Option<libc::pthread_t>>) {
    let guard = lock_unpoisoned(slot);
    if let Some(tid) = *guard {
        let rc = unsafe { libc::pthread_kill(tid, libc::SIGUSR1) };
        if rc != 0 && rc != libc::ESRCH {
            tracing::warn!(errno = rc, "pthread_kill(SIGUSR1) failed");
        }
    }
}

struct IoctlSignalGuard<'a> {
    slot: &'a Mutex<Option<libc::pthread_t>>,
}

impl<'a> IoctlSignalGuard<'a> {
    fn enter(slot: &'a Mutex<Option<libc::pthread_t>>) -> Self {
        install_sigusr1_handler();
        {
            let mut guard = lock_unpoisoned(slot);
            *guard = Some(unsafe { libc::pthread_self() });
        }
        unblock_sigusr1();
        Self { slot }
    }
}

impl Drop for IoctlSignalGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = lock_unpoisoned(self.slot);
            *guard = None;
        }
        let set = sigusr1_set();
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
        if rc != 0 {
            tracing::warn!(errno = rc, "pthread_sigmask(SIG_BLOCK, SIGUSR1) failed");
        }
        drain_pending_sigusr1();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RawGadgetBackend;

impl RawGadgetBackend {
    pub fn discover_udcs_in(dir: &Path) -> Result<Vec<UdcEntry>, BackendError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                let errno = err.raw_os_error().unwrap_or(0);
                return Err(sys::map_errno("read_dir /sys/class/udc", errno));
            }
        };

        let mut udcs = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unreadable UDC directory entry");
                    continue;
                }
            };
            let device_name = entry.file_name().to_string_lossy().into_owned();
            let uevent_path = entry.path().join("uevent");
            let uevent = match fs::read_to_string(&uevent_path) {
                Ok(contents) => contents,
                Err(err) => {
                    tracing::warn!(path = %uevent_path.display(), error = %err, "skipping UDC with unreadable uevent");
                    continue;
                }
            };
            let driver_name = uevent
                .lines()
                .find_map(|line| line.strip_prefix("USB_UDC_NAME="))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match driver_name {
                Some(driver_name) => udcs.push(UdcEntry {
                    driver_name: driver_name.to_owned(),
                    device_name,
                }),
                None => tracing::warn!(
                    path = %uevent_path.display(),
                    "skipping UDC missing USB_UDC_NAME in uevent"
                ),
            }
        }

        udcs.sort_by(|a, b| a.device_name.cmp(&b.device_name));
        Ok(udcs)
    }
}

impl UsbBackend for RawGadgetBackend {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
        Self::discover_udcs_in(Path::new(UDC_CLASS_DIR))
    }

    fn open_session(
        &self,
        udc: &UdcEntry,
        speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError> {
        let path = CString::new(RAW_GADGET_PATH).map_err(|_| BackendError::Failed)?;
        let raw_fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw_fd < 0 {
            return Err(sys::last_errno("open /dev/raw-gadget"));
        }
        // SAFETY: `raw_fd` is a newly opened, uniquely owned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let init = sys::UsbRawInit::new(&udc.driver_name, &udc.device_name, speed)?;
        unsafe { sys::ioctl_init(fd.as_raw_fd(), &init) }?;
        if let Err(err) = unsafe { sys::ioctl_run(fd.as_raw_fd()) } {
            if matches!(err, BackendError::Io { errno: libc::EINVAL, .. })
                && speed.as_u32() < UsbSpeed::High.as_u32()
            {
                tracing::warn!(
                    driver = %udc.driver_name,
                    device = %udc.device_name,
                    ?speed,
                    "USB_RAW_IOCTL_RUN returned EINVAL; controllers such as musb_hdrc require speed: \"high\""
                );
            }
            return Err(err);
        }

        Ok(Arc::new(RawGadgetSession::new(fd)))
    }
}

pub struct RawGadgetSession {
    fd: OwnedFd,
    event_tid: Mutex<Option<libc::pthread_t>>,
    ep0_tid: Mutex<Option<libc::pthread_t>>,
    ep_tids: [Mutex<Option<libc::pthread_t>>; sys::USB_RAW_EPS_NUM_MAX],
    ep_eff_mps: [AtomicUsize; sys::USB_RAW_EPS_NUM_MAX],
    page_size_capped: AtomicBool,
}

impl RawGadgetSession {
    fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            event_tid: Mutex::new(None),
            ep0_tid: Mutex::new(None),
            ep_tids: std::array::from_fn(|_| Mutex::new(None)),
            ep_eff_mps: std::array::from_fn(|_| AtomicUsize::new(0)),
            page_size_capped: AtomicBool::new(false),
        }
    }

    fn slot_index(handle: EpHandle) -> Result<usize, BackendError> {
        let idx = handle.0 as usize;
        if idx >= sys::USB_RAW_EPS_NUM_MAX {
            return Err(BackendError::InvalidEndpoint);
        }
        Ok(idx)
    }
}

impl GadgetSession for RawGadgetSession {
    fn eps_info(&self) -> Result<Vec<EpInfo>, BackendError> {
        unsafe { sys::ioctl_eps_info(self.fd.as_raw_fd()) }
    }

    fn configure(&self) -> Result<(), BackendError> {
        unsafe { sys::ioctl_configure(self.fd.as_raw_fd()) }
    }

    fn vbus_draw(&self, units_2ma: u8) -> Result<(), BackendError> {
        unsafe { sys::ioctl_vbus_draw(self.fd.as_raw_fd(), units_2ma) }
    }

    fn fetch_event(&self) -> Result<RawUsbEvent, BackendError> {
        let mut buf = sys::AlignedBuffer::with_len(8 + EVENT_PAYLOAD_CAP as usize);
        let mut unknown_streak = 0u32;

        loop {
            let (event_type, length) = {
                let _guard = IoctlSignalGuard::enter(&self.event_tid);
                unsafe { sys::ioctl_event_fetch(self.fd.as_raw_fd(), &mut buf, EVENT_PAYLOAD_CAP) }?
            };

            match event_type {
                sys::USB_RAW_EVENT_INVALID => return Err(BackendError::Failed),
                sys::USB_RAW_EVENT_CONNECT => return Ok(RawUsbEvent::Connect),
                sys::USB_RAW_EVENT_CONTROL => {
                    if length != 8 {
                        return Err(BackendError::Failed);
                    }
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&buf.as_bytes()[8..16]);
                    return Ok(RawUsbEvent::Control(SetupPacket::from_bytes(raw)));
                }
                sys::USB_RAW_EVENT_SUSPEND => return Ok(RawUsbEvent::Suspend),
                sys::USB_RAW_EVENT_RESUME => return Ok(RawUsbEvent::Resume),
                sys::USB_RAW_EVENT_RESET => return Ok(RawUsbEvent::Reset),
                sys::USB_RAW_EVENT_DISCONNECT => return Ok(RawUsbEvent::Disconnect),
                other => {
                    unknown_streak += 1;
                    tracing::warn!(
                        event_type = other,
                        length,
                        streak = unknown_streak,
                        "ignoring unknown raw_gadget event type"
                    );
                    if unknown_streak >= MAX_CONSECUTIVE_UNKNOWN_EVENTS {
                        return Err(BackendError::Unsupported);
                    }
                }
            }
        }
    }

    fn ep0_write(&self, data: &[u8], zero: bool) -> Result<usize, BackendError> {
        let _guard = IoctlSignalGuard::enter(&self.ep0_tid);
        unsafe { sys::ioctl_ep0_write(self.fd.as_raw_fd(), data, zero) }
    }

    fn ep0_read(&self, max_len: usize) -> Result<Vec<u8>, BackendError> {
        let _guard = IoctlSignalGuard::enter(&self.ep0_tid);
        unsafe { sys::ioctl_ep0_read(self.fd.as_raw_fd(), max_len) }
    }

    fn ep0_stall(&self) -> Result<(), BackendError> {
        unsafe { sys::ioctl_ep0_stall(self.fd.as_raw_fd()) }
    }

    fn ep_enable(&self, desc_9b: &[u8; 9]) -> Result<EpHandle, BackendError> {
        let handle = unsafe { sys::ioctl_ep_enable(self.fd.as_raw_fd(), desc_9b) }?;
        let eff = sys::effective_max_packet_size(desc_9b);
        self.ep_eff_mps[handle as usize].store(eff, Ordering::Release);
        Ok(EpHandle(handle))
    }

    fn ep_disable(&self, handle: EpHandle) -> Result<(), BackendError> {
        let idx = Self::slot_index(handle)?;
        let res = unsafe { sys::ioctl_ep_disable(self.fd.as_raw_fd(), handle.0) };
        if res.is_ok() {
            self.ep_eff_mps[idx].store(0, Ordering::Release);
        }
        res
    }

    fn ep_read(&self, handle: EpHandle, max_len: usize) -> Result<Vec<u8>, BackendError> {
        let idx = Self::slot_index(handle)?;
        let _guard = IoctlSignalGuard::enter(&self.ep_tids[idx]);
        unsafe { sys::ioctl_ep_read(self.fd.as_raw_fd(), handle.0, max_len) }
    }

    fn ep_write(&self, handle: EpHandle, data: &[u8], zero: bool) -> Result<usize, BackendError> {
        let idx = Self::slot_index(handle)?;
        let eff = self.ep_eff_mps[idx].load(Ordering::Acquire);
        write_with_page_size_fallback(
            data,
            zero,
            eff,
            &self.page_size_capped,
            |err| matches!(err, BackendError::Io { errno: libc::EINVAL, .. }),
            |chunk, chunk_zero| {
                let _guard = IoctlSignalGuard::enter(&self.ep_tids[idx]);
                unsafe { sys::ioctl_ep_write(self.fd.as_raw_fd(), handle.0, chunk, chunk_zero) }
            },
        )
    }

    fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        let _idx = Self::slot_index(handle)?;
        unsafe { sys::ioctl_ep_set_halt(self.fd.as_raw_fd(), handle.0) }
    }

    fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        let _idx = Self::slot_index(handle)?;
        unsafe { sys::ioctl_ep_clear_halt(self.fd.as_raw_fd(), handle.0) }
    }

    fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError> {
        let _idx = Self::slot_index(handle)?;
        unsafe { sys::ioctl_ep_set_wedge(self.fd.as_raw_fd(), handle.0) }
    }

    fn interrupt_waiters(&self) {
        signal_slot(&self.event_tid);
        for slot in &self.ep_tids {
            signal_slot(slot);
        }
    }

    fn interrupt_ep(&self, handle: EpHandle) {
        if let Ok(idx) = Self::slot_index(handle) {
            signal_slot(&self.ep_tids[idx]);
        }
    }

    fn interrupt_ep0(&self) {
        signal_slot(&self.ep0_tid);
    }
}
