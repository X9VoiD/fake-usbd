use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fake_usbd_protocol::{SetupPacket, UdcEntry, UsbSpeed};

use crate::backend::{BackendError, EpCaps, EpHandle, EpInfo, EpLimits, GadgetSession, RawUsbEvent, UsbBackend};

pub const RAW_EVENT_QUEUE_SIZE: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockCall {
    OpenSession {
        driver_name: String,
        device_name: String,
        speed: UsbSpeed,
    },
    EpsInfo,
    Configure,
    VbusDraw(u8),
    Ep0Write {
        data: Vec<u8>,
        zero: bool,
    },
    Ep0Read {
        max_len: usize,
    },
    Ep0Stall,
    EpEnable {
        desc_9b: [u8; 9],
        handle: EpHandle,
    },
    EpDisable(EpHandle),
    EpRead {
        handle: EpHandle,
        max_len: usize,
    },
    EpWrite {
        handle: EpHandle,
        data: Vec<u8>,
        zero: bool,
    },
    EpSetHalt(EpHandle),
    EpClearHalt(EpHandle),
    EpSetWedge(EpHandle),
    InterruptWaiters,
    InterruptEp(EpHandle),
    InterruptEp0,
}

#[derive(Debug)]
struct MockEpSlot {
    info: EpInfo,
    enabled: bool,
    ep_addr: u8,
    urb_queued: bool,
    in_io: bool,
    halted: bool,
    wedged: bool,
    interrupt_pending: bool,
    hold_next_write: bool,
    pending_errors: VecDeque<BackendError>,
    pending_control_errors: VecDeque<BackendError>,
    pending_out: VecDeque<Vec<u8>>,
}

impl MockEpSlot {
    fn new(info: EpInfo) -> Self {
        Self {
            info,
            enabled: false,
            ep_addr: 0,
            urb_queued: false,
            in_io: false,
            halted: false,
            wedged: false,
            interrupt_pending: false,
            hold_next_write: false,
            pending_errors: VecDeque::new(),
            pending_control_errors: VecDeque::new(),
            pending_out: VecDeque::new(),
        }
    }
}

struct MockSessionState {
    eps: Vec<MockEpSlot>,
    event_queue: VecDeque<RawUsbEvent>,
    event_queue_failed: bool,
    in_fetch_event: bool,
    fetch_interrupt_pending: bool,
    pending_fetch_errors: VecDeque<BackendError>,
    pending_vbus_errors: VecDeque<BackendError>,
    ep0_in_pending: bool,
    ep0_out_pending: bool,
    ep0_in_seq: u64,
    ep0_out_seq: u64,
    ep0_in_flight: bool,
    ep0_held: bool,
    ep0_release_requested: bool,
    ep0_interrupt_pending: bool,
    hold_next_ep0: bool,
    pending_ep0_errors: VecDeque<BackendError>,
    pending_ep0_stall_errors: VecDeque<BackendError>,
    pending_ep0_out: VecDeque<Vec<u8>>,
    pending_out_by_addr: BTreeMap<u8, VecDeque<Vec<u8>>>,
    closed: bool,
}

impl MockSessionState {
    fn new(eps_info: Vec<EpInfo>) -> Self {
        Self {
            eps: eps_info.into_iter().map(MockEpSlot::new).collect(),
            event_queue: VecDeque::new(),
            event_queue_failed: false,
            in_fetch_event: false,
            fetch_interrupt_pending: false,
            pending_fetch_errors: VecDeque::new(),
            pending_vbus_errors: VecDeque::new(),
            ep0_in_pending: false,
            ep0_out_pending: false,
            ep0_in_seq: 0,
            ep0_out_seq: 0,
            ep0_in_flight: false,
            ep0_held: false,
            ep0_release_requested: false,
            ep0_interrupt_pending: false,
            hold_next_ep0: false,
            pending_ep0_errors: VecDeque::new(),
            pending_ep0_stall_errors: VecDeque::new(),
            pending_ep0_out: VecDeque::new(),
            pending_out_by_addr: BTreeMap::new(),
            closed: false,
        }
    }

    fn slot_ref(&self, handle: EpHandle) -> Option<&MockEpSlot> {
        self.eps.iter().find(|slot| slot.info.kernel_index == handle.0)
    }

    fn slot_mut(&mut self, handle: EpHandle) -> Result<&mut MockEpSlot, BackendError> {
        self.eps
            .iter_mut()
            .find(|slot| slot.info.kernel_index == handle.0)
            .ok_or(BackendError::InvalidEndpoint)
    }

    fn pop_out_for_slot(
        pending_out_by_addr: &mut BTreeMap<u8, VecDeque<Vec<u8>>>,
        slot: &mut MockEpSlot,
    ) -> Option<Vec<u8>> {
        if let Some(pkt) = slot.pending_out.pop_front() {
            return Some(pkt);
        }
        if let Some(queue) = pending_out_by_addr.get_mut(&slot.ep_addr) {
            let pkt = queue.pop_front();
            if queue.is_empty() {
                pending_out_by_addr.remove(&slot.ep_addr);
            }
            return pkt;
        }
        None
    }

    fn apply_fetched_event(&mut self, event: RawUsbEvent) {
        if let RawUsbEvent::Control(setup) = event {
            if setup.w_length == 0 || !setup.is_in() {
                self.ep0_in_pending = false;
                self.ep0_out_pending = true;
                self.ep0_out_seq = self.ep0_out_seq.wrapping_add(1);
            } else {
                self.ep0_in_pending = true;
                self.ep0_in_seq = self.ep0_in_seq.wrapping_add(1);
                self.ep0_out_pending = false;
            }
        }
        // Reset and Disconnect intentionally do not clear ep0_*_pending so
        // callers reproduce raw_gadget.c's pending EP0 semantics.
    }
}

pub struct MockSession {
    shared: Arc<MockShared>,
    state: Mutex<MockSessionState>,
    cond: Condvar,
}

impl MockSession {
    fn new(shared: Arc<MockShared>, eps_info: Vec<EpInfo>) -> Self {
        Self {
            shared,
            state: Mutex::new(MockSessionState::new(eps_info)),
            cond: Condvar::new(),
        }
    }

    fn ep_matches_desc(info: &EpInfo, ep_num: u8, dir_in: bool, bm_attributes: u8, base: u16) -> bool {
        if let Some(fixed_num) = info.ep_num
            && fixed_num != ep_num
        {
            return false;
        }
        if dir_in && !info.caps.dir_in {
            return false;
        }
        if !dir_in && !info.caps.dir_out {
            return false;
        }
        let type_ok = match bm_attributes & 0x03 {
            0x02 => info.caps.type_bulk,
            0x03 => info.caps.type_int || info.caps.type_bulk,
            _ => false,
        };
        if !type_ok {
            return false;
        }
        info.limits.maxpacket_limit >= base
    }
}

struct Ep0FlightReset<'a> {
    state: &'a Mutex<MockSessionState>,
    cond: &'a Condvar,
}

impl Drop for Ep0FlightReset<'_> {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(self.state);
        state.ep0_in_flight = false;
        state.ep0_held = false;
        state.ep0_release_requested = false;
        self.cond.notify_all();
    }
}

impl GadgetSession for MockSession {
    fn eps_info(&self) -> Result<Vec<EpInfo>, BackendError> {
        self.shared.record_call(MockCall::EpsInfo);
        let state = lock_unpoisoned(&self.state);
        Ok(state.eps.iter().map(|slot| slot.info.clone()).collect())
    }

    fn configure(&self) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::Configure);
        Ok(())
    }

    fn vbus_draw(&self, units_2ma: u8) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::VbusDraw(units_2ma));
        let mut state = lock_unpoisoned(&self.state);
        if let Some(err) = state.pending_vbus_errors.pop_front() {
            return Err(err);
        }
        Ok(())
    }

    fn fetch_event(&self) -> Result<RawUsbEvent, BackendError> {
        let mut state = lock_unpoisoned(&self.state);
        state.in_fetch_event = true;
        loop {
            if state.fetch_interrupt_pending {
                state.fetch_interrupt_pending = false;
                state.in_fetch_event = false;
                return Err(BackendError::Interrupted);
            }
            if let Some(err) = state.pending_fetch_errors.pop_front() {
                state.in_fetch_event = false;
                return Err(err);
            }
            if state.event_queue_failed {
                state.in_fetch_event = false;
                return Err(BackendError::Failed);
            }
            if let Some(event) = state.event_queue.pop_front() {
                state.apply_fetched_event(event);
                state.in_fetch_event = false;
                return Ok(event);
            }
            if state.closed {
                state.in_fetch_event = false;
                return Err(BackendError::Disconnected);
            }
            state = wait_unpoisoned(&self.cond, state);
        }
    }

    fn ep0_write(&self, data: &[u8], zero: bool) -> Result<usize, BackendError> {
        self.shared.record_call(MockCall::Ep0Write {
            data: data.to_vec(),
            zero,
        });
        let entry_seq = {
            let mut state = lock_unpoisoned(&self.state);
            if state.ep0_in_flight || !state.ep0_in_pending {
                return Err(BackendError::Failed);
            }
            state.ep0_in_flight = true;
            state.ep0_in_seq
        };
        let _flight = Ep0FlightReset {
            state: &self.state,
            cond: &self.cond,
        };

        let mut state = lock_unpoisoned(&self.state);
        if state.hold_next_ep0 {
            state.hold_next_ep0 = false;
            if let Some(err) = state.pending_ep0_errors.pop_front() {
                return Err(err);
            }
            if state.ep0_interrupt_pending {
                state.ep0_interrupt_pending = false;
                return Err(BackendError::Interrupted);
            }
            if state.closed {
                return Err(BackendError::Disconnected);
            }
            state.ep0_held = true;
            state.ep0_release_requested = false;
            self.cond.notify_all();
            while state.ep0_in_flight
                && !state.ep0_release_requested
                && !state.ep0_interrupt_pending
                && !state.closed
            {
                if let Some(err) = state.pending_ep0_errors.pop_front() {
                    return Err(err);
                }
                state = wait_unpoisoned(&self.cond, state);
            }
            if state.ep0_interrupt_pending {
                state.ep0_interrupt_pending = false;
                return Err(BackendError::Interrupted);
            }
        }

        if let Some(err) = state.pending_ep0_errors.pop_front() {
            return Err(err);
        }
        if state.closed {
            return Err(BackendError::Disconnected);
        }

        if state.ep0_in_seq == entry_seq {
            state.ep0_in_pending = false;
        }
        drop(state);
        self.shared.record_ep0_write(data.to_vec(), zero);
        Ok(data.len())
    }

    fn ep0_read(&self, max_len: usize) -> Result<Vec<u8>, BackendError> {
        self.shared.record_call(MockCall::Ep0Read { max_len });
        let entry_seq = {
            let mut state = lock_unpoisoned(&self.state);
            if state.ep0_in_flight || !state.ep0_out_pending {
                return Err(BackendError::Failed);
            }
            state.ep0_in_flight = true;
            state.ep0_out_seq
        };
        let _flight = Ep0FlightReset {
            state: &self.state,
            cond: &self.cond,
        };

        let mut state = lock_unpoisoned(&self.state);
        if state.hold_next_ep0 {
            state.hold_next_ep0 = false;
            if let Some(err) = state.pending_ep0_errors.pop_front() {
                return Err(err);
            }
            if state.ep0_interrupt_pending {
                state.ep0_interrupt_pending = false;
                return Err(BackendError::Interrupted);
            }
            if state.closed {
                return Err(BackendError::Disconnected);
            }
            state.ep0_held = true;
            state.ep0_release_requested = false;
            self.cond.notify_all();
            while state.ep0_in_flight
                && !state.ep0_release_requested
                && !state.ep0_interrupt_pending
                && !state.closed
            {
                if let Some(err) = state.pending_ep0_errors.pop_front() {
                    return Err(err);
                }
                state = wait_unpoisoned(&self.cond, state);
            }
            if state.ep0_interrupt_pending {
                state.ep0_interrupt_pending = false;
                return Err(BackendError::Interrupted);
            }
        }

        if let Some(err) = state.pending_ep0_errors.pop_front() {
            return Err(err);
        }
        if state.closed {
            return Err(BackendError::Disconnected);
        }

        if state.ep0_out_seq == entry_seq {
            state.ep0_out_pending = false;
        }
        let mut data = state.pending_ep0_out.pop_front().unwrap_or_default();
        if data.len() > max_len {
            data.truncate(max_len);
        }
        Ok(data)
    }

    fn ep0_stall(&self) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::Ep0Stall);
        let mut state = lock_unpoisoned(&self.state);
        if state.ep0_in_flight {
            return Err(BackendError::Failed);
        }
        if !state.ep0_in_pending && !state.ep0_out_pending {
            return Err(BackendError::Failed);
        }
        if let Some(err) = state.pending_ep0_stall_errors.pop_front() {
            return Err(err);
        }
        state.ep0_in_pending = false;
        state.ep0_out_pending = false;
        Ok(())
    }

    fn ep_enable(&self, desc_9b: &[u8; 9]) -> Result<EpHandle, BackendError> {
        let ep_addr = desc_9b[2];
        let ep_num = ep_addr & 0x0F;
        let dir_in = (ep_addr & 0x80) != 0;
        let bm_attributes = desc_9b[3];
        let w_max_packet_size = u16::from_le_bytes([desc_9b[4], desc_9b[5]]);
        let base = w_max_packet_size & 0x07FF;

        if desc_9b[1] != 0x05 || ep_num == 0 || (ep_addr & 0x70) != 0 || base == 0 {
            return Err(BackendError::InvalidEndpoint);
        }
        if !matches!(bm_attributes & 0x03, 0x02 | 0x03) {
            return Err(BackendError::InvalidEndpoint);
        }

        let mut state = lock_unpoisoned(&self.state);
        let slot = state
            .eps
            .iter_mut()
            .find(|slot| !slot.enabled && Self::ep_matches_desc(&slot.info, ep_num, dir_in, bm_attributes, base))
            .ok_or(BackendError::InvalidEndpoint)?;

        slot.enabled = true;
        slot.ep_addr = ep_addr;
        slot.urb_queued = false;
        slot.in_io = false;
        slot.halted = false;
        slot.wedged = false;
        slot.interrupt_pending = false;
        let handle = EpHandle(slot.info.kernel_index);
        drop(state);

        self.shared.record_call(MockCall::EpEnable {
            desc_9b: *desc_9b,
            handle,
        });
        Ok(handle)
    }

    fn ep_disable(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::EpDisable(handle));
        let mut state = lock_unpoisoned(&self.state);
        let slot = state.slot_mut(handle)?;
        if !slot.enabled {
            return Err(BackendError::InvalidEndpoint);
        }
        if slot.urb_queued {
            return Err(BackendError::Busy);
        }
        if let Some(err) = slot.pending_control_errors.pop_front() {
            return Err(err);
        }
        slot.enabled = false;
        slot.ep_addr = 0;
        slot.halted = false;
        slot.wedged = false;
        slot.interrupt_pending = false;
        slot.hold_next_write = false;
        Ok(())
    }

    fn ep_read(&self, handle: EpHandle, max_len: usize) -> Result<Vec<u8>, BackendError> {
        self.shared.record_call(MockCall::EpRead { handle, max_len });
        let mut state = lock_unpoisoned(&self.state);
        {
            let slot = state.slot_mut(handle)?;
            if !slot.enabled || (slot.ep_addr & 0x80) != 0 {
                return Err(BackendError::InvalidEndpoint);
            }
            if slot.urb_queued {
                return Err(BackendError::Busy);
            }
            slot.urb_queued = true;
            slot.in_io = true;
        }

        let mut notified_queued = false;
        loop {
            let outcome = {
                let state_ref = &mut *state;
                let slot = state_ref
                    .eps
                    .iter_mut()
                    .find(|s| s.info.kernel_index == handle.0)
                    .expect("slot validated before loop");
                if slot.interrupt_pending {
                    slot.interrupt_pending = false;
                    slot.urb_queued = false;
                    slot.in_io = false;
                    Some(Err(BackendError::Interrupted))
                } else if let Some(err) = slot.pending_errors.pop_front() {
                    slot.urb_queued = false;
                    slot.in_io = false;
                    Some(Err(err))
                } else if let Some(mut pkt) =
                    MockSessionState::pop_out_for_slot(&mut state_ref.pending_out_by_addr, slot)
                {
                    slot.urb_queued = false;
                    slot.in_io = false;
                    if pkt.len() > max_len {
                        pkt.truncate(max_len);
                    }
                    Some(Ok(pkt))
                } else if state_ref.closed {
                    slot.urb_queued = false;
                    slot.in_io = false;
                    Some(Err(BackendError::Disconnected))
                } else {
                    None
                }
            };

            if let Some(res) = outcome {
                return res;
            }
            if !notified_queued {
                notified_queued = true;
                self.cond.notify_all();
            }
            state = wait_unpoisoned(&self.cond, state);
        }
    }

    fn ep_write(
        &self,
        handle: EpHandle,
        data: &[u8],
        zero: bool,
    ) -> Result<usize, BackendError> {
        self.shared.record_call(MockCall::EpWrite {
            handle,
            data: data.to_vec(),
            zero,
        });
        let mut state = lock_unpoisoned(&self.state);
        let held = {
            let slot = state.slot_mut(handle)?;
            if !slot.enabled || (slot.ep_addr & 0x80) == 0 {
                return Err(BackendError::InvalidEndpoint);
            }
            if slot.urb_queued {
                return Err(BackendError::Busy);
            }
            slot.urb_queued = true;
            slot.in_io = true;
            let held = slot.hold_next_write;
            slot.hold_next_write = false;
            if held {
                self.cond.notify_all();
            }
            held
        };

        if held {
            loop {
                let outcome = {
                    let closed = state.closed;
                    let slot = state
                        .eps
                        .iter_mut()
                        .find(|s| s.info.kernel_index == handle.0)
                        .expect("slot validated before loop");
                    if slot.interrupt_pending {
                        slot.interrupt_pending = false;
                        slot.urb_queued = false;
                        slot.in_io = false;
                        Some(Err(BackendError::Interrupted))
                    } else if let Some(err) = slot.pending_errors.pop_front() {
                        slot.urb_queued = false;
                        slot.in_io = false;
                        Some(Err(err))
                    } else if !slot.urb_queued {
                        slot.in_io = false;
                        Some(Ok(data.len()))
                    } else if closed {
                        slot.urb_queued = false;
                        slot.in_io = false;
                        Some(Err(BackendError::Disconnected))
                    } else {
                        None
                    }
                };
                if let Some(res) = outcome {
                    if res.is_ok() {
                        self.shared.record_in_write(handle, data.to_vec(), zero);
                    }
                    return res;
                }
                state = wait_unpoisoned(&self.cond, state);
            }
        }

        let err = {
            let slot = state
                .eps
                .iter_mut()
                .find(|s| s.info.kernel_index == handle.0)
                .expect("slot validated before check");
            let err = slot.pending_errors.pop_front();
            slot.urb_queued = false;
            slot.in_io = false;
            err
        };
        if let Some(err) = err {
            return Err(err);
        }
        if state.closed {
            return Err(BackendError::Disconnected);
        }
        self.shared.record_in_write(handle, data.to_vec(), zero);
        Ok(data.len())
    }

    fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::EpSetHalt(handle));
        let mut state = lock_unpoisoned(&self.state);
        let slot = state.slot_mut(handle)?;
        if !slot.enabled {
            return Err(BackendError::InvalidEndpoint);
        }
        if slot.urb_queued {
            return Err(BackendError::Busy);
        }
        if let Some(err) = slot.pending_control_errors.pop_front() {
            return Err(err);
        }
        slot.halted = true;
        Ok(())
    }

    fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::EpClearHalt(handle));
        let mut state = lock_unpoisoned(&self.state);
        let slot = state.slot_mut(handle)?;
        if !slot.enabled {
            return Err(BackendError::InvalidEndpoint);
        }
        if slot.urb_queued {
            return Err(BackendError::Busy);
        }
        if let Some(err) = slot.pending_control_errors.pop_front() {
            return Err(err);
        }
        slot.halted = false;
        slot.wedged = false;
        Ok(())
    }

    fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.shared.record_call(MockCall::EpSetWedge(handle));
        let mut state = lock_unpoisoned(&self.state);
        let slot = state.slot_mut(handle)?;
        if !slot.enabled {
            return Err(BackendError::InvalidEndpoint);
        }
        if slot.urb_queued {
            return Err(BackendError::Busy);
        }
        // Mirrors musb_gadget_set_wedge setting wedged before attempting halt.
        slot.wedged = true;
        if let Some(err) = slot.pending_control_errors.pop_front() {
            return Err(err);
        }
        slot.halted = true;
        Ok(())
    }

    fn interrupt_waiters(&self) {
        self.shared.record_call(MockCall::InterruptWaiters);
        let mut state = lock_unpoisoned(&self.state);
        if state.in_fetch_event {
            state.fetch_interrupt_pending = true;
        }
        for slot in &mut state.eps {
            if slot.in_io {
                slot.interrupt_pending = true;
            }
        }
        self.cond.notify_all();
    }

    fn interrupt_ep(&self, handle: EpHandle) {
        self.shared.record_call(MockCall::InterruptEp(handle));
        let mut state = lock_unpoisoned(&self.state);
        if let Some(slot) = state
            .eps
            .iter_mut()
            .find(|slot| slot.info.kernel_index == handle.0)
            && slot.in_io
        {
            slot.interrupt_pending = true;
        }
        self.cond.notify_all();
    }

    fn interrupt_ep0(&self) {
        self.shared.record_call(MockCall::InterruptEp0);
        let mut state = lock_unpoisoned(&self.state);
        if state.ep0_in_flight {
            state.ep0_interrupt_pending = true;
        }
        self.cond.notify_all();
    }
}

struct MockConfig {
    udcs: Vec<UdcEntry>,
    eps_info: Vec<EpInfo>,
    open_errors: VecDeque<BackendError>,
    sessions: Vec<Arc<MockSession>>,
}

struct MockShared {
    config: Mutex<MockConfig>,
    calls: Mutex<Vec<MockCall>>,
    in_writes: Mutex<Vec<(EpHandle, Vec<u8>, bool)>>,
    ep0_writes: Mutex<Vec<(Vec<u8>, bool)>>,
}

impl MockShared {
    fn new(udcs: Vec<UdcEntry>, eps_info: Vec<EpInfo>) -> Self {
        Self {
            config: Mutex::new(MockConfig {
                udcs,
                eps_info,
                open_errors: VecDeque::new(),
                sessions: Vec::new(),
            }),
            calls: Mutex::new(Vec::new()),
            in_writes: Mutex::new(Vec::new()),
            ep0_writes: Mutex::new(Vec::new()),
        }
    }

    fn record_call(&self, call: MockCall) {
        lock_unpoisoned(&self.calls).push(call);
    }

    fn record_in_write(&self, handle: EpHandle, data: Vec<u8>, zero: bool) {
        lock_unpoisoned(&self.in_writes).push((handle, data, zero));
    }

    fn record_ep0_write(&self, data: Vec<u8>, zero: bool) {
        lock_unpoisoned(&self.ep0_writes).push((data, zero));
    }

    fn current_session(&self) -> Option<Arc<MockSession>> {
        lock_unpoisoned(&self.config).sessions.last().cloned()
    }
}

#[derive(Clone)]
pub struct MockBackend {
    shared: Arc<MockShared>,
}

impl MockBackend {
    pub fn new(udcs: Vec<UdcEntry>, eps_info: Vec<EpInfo>) -> (Self, MockController) {
        let shared = Arc::new(MockShared::new(udcs, eps_info));
        (
            Self {
                shared: Arc::clone(&shared),
            },
            MockController { shared },
        )
    }

    pub fn with_musb_hdrc() -> (Self, MockController) {
        let udc = UdcEntry {
            driver_name: "musb-hdrc.1.auto".to_owned(),
            device_name: "musb-hdrc.1.auto".to_owned(),
        };
        Self::new(vec![udc], Self::musb_hdrc_eps())
    }

    pub fn with_dummy_udc() -> (Self, MockController) {
        let udc = UdcEntry {
            driver_name: "dummy_udc".to_owned(),
            device_name: "dummy_udc.0".to_owned(),
        };
        Self::new(vec![udc], Self::dummy_udc_eps())
    }

    /// Allwinner H3 `musb_hdrc`-style 4-pair endpoint layout (512-byte FIFOs).
    pub fn musb_hdrc_eps() -> Vec<EpInfo> {
        let mut eps = Vec::with_capacity(8);
        for num in 1u8..=4 {
            let idx = u32::from(num - 1) * 2;
            eps.push(EpInfo {
                kernel_index: idx,
                name: format!("ep{num}in"),
                ep_num: Some(num),
                caps: EpCaps {
                    type_control: false,
                    type_iso: true,
                    type_bulk: true,
                    type_int: true,
                    dir_in: true,
                    dir_out: false,
                },
                limits: EpLimits {
                    maxpacket_limit: 512,
                    max_streams: 0,
                },
            });
            eps.push(EpInfo {
                kernel_index: idx + 1,
                name: format!("ep{num}out"),
                ep_num: Some(num),
                caps: EpCaps {
                    type_control: false,
                    type_iso: true,
                    type_bulk: true,
                    type_int: true,
                    dir_in: false,
                    dir_out: true,
                },
                limits: EpLimits {
                    maxpacket_limit: 512,
                    max_streams: 0,
                },
            });
        }
        eps
    }

    /// `dummy_udc`-style mixed endpoint layout with fixed `ep1in-bulk` and `ANY` slots.
    pub fn dummy_udc_eps() -> Vec<EpInfo> {
        let mut eps = vec![
            EpInfo {
                kernel_index: 0,
                name: "ep1in-bulk".to_owned(),
                ep_num: Some(1),
                caps: EpCaps {
                    type_control: false,
                    type_iso: false,
                    type_bulk: true,
                    type_int: false,
                    dir_in: true,
                    dir_out: false,
                },
                limits: EpLimits {
                    maxpacket_limit: 1024,
                    max_streams: 0,
                },
            },
            EpInfo {
                kernel_index: 1,
                name: "ep2out-bulk".to_owned(),
                ep_num: Some(2),
                caps: EpCaps {
                    type_control: false,
                    type_iso: false,
                    type_bulk: true,
                    type_int: false,
                    dir_in: false,
                    dir_out: true,
                },
                limits: EpLimits {
                    maxpacket_limit: 1024,
                    max_streams: 0,
                },
            },
            EpInfo {
                kernel_index: 2,
                name: "ep3in-int".to_owned(),
                ep_num: Some(3),
                caps: EpCaps {
                    type_control: false,
                    type_iso: false,
                    type_bulk: false,
                    type_int: true,
                    dir_in: true,
                    dir_out: false,
                },
                limits: EpLimits {
                    maxpacket_limit: 1024,
                    max_streams: 0,
                },
            },
        ];
        for (offset, suffix) in ['a', 'b', 'c', 'd', 'e', 'f'].iter().enumerate() {
            eps.push(EpInfo {
                kernel_index: (3 + offset) as u32,
                name: format!("ep-{suffix}"),
                ep_num: None,
                caps: EpCaps {
                    type_control: false,
                    type_iso: true,
                    type_bulk: true,
                    type_int: true,
                    dir_in: true,
                    dir_out: true,
                },
                limits: EpLimits {
                    maxpacket_limit: 1024,
                    max_streams: 0,
                },
            });
        }
        eps
    }
}

impl UsbBackend for MockBackend {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
        Ok(lock_unpoisoned(&self.shared.config).udcs.clone())
    }

    fn open_session(
        &self,
        udc: &UdcEntry,
        speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError> {
        self.shared.record_call(MockCall::OpenSession {
            driver_name: udc.driver_name.clone(),
            device_name: udc.device_name.clone(),
            speed,
        });
        let mut config = lock_unpoisoned(&self.shared.config);
        if let Some(err) = config.open_errors.pop_front() {
            return Err(err);
        }
        let session = Arc::new(MockSession::new(
            Arc::clone(&self.shared),
            config.eps_info.clone(),
        ));
        config.sessions.push(Arc::clone(&session));
        Ok(session)
    }
}

#[derive(Clone)]
pub struct MockController {
    shared: Arc<MockShared>,
}

impl MockController {
    pub fn set_udcs(&self, udcs: Vec<UdcEntry>) {
        lock_unpoisoned(&self.shared.config).udcs = udcs;
    }

    pub fn set_eps_info(&self, eps_info: Vec<EpInfo>) {
        lock_unpoisoned(&self.shared.config).eps_info = eps_info;
    }

    pub fn inject_open_session_error(&self, err: BackendError) {
        lock_unpoisoned(&self.shared.config)
            .open_errors
            .push_back(err);
    }

    pub fn session_count(&self) -> usize {
        lock_unpoisoned(&self.shared.config).sessions.len()
    }

    pub fn latest_session(&self) -> Option<Arc<MockSession>> {
        self.shared.current_session()
    }

    fn require_session(&self) -> Arc<MockSession> {
        self.shared
            .current_session()
            .expect("mock session has not been opened yet")
    }

    pub fn inject_event(&self, event: RawUsbEvent) -> Result<(), BackendError> {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        if state.event_queue.len() >= RAW_EVENT_QUEUE_SIZE {
            state.event_queue_failed = true;
            session.cond.notify_all();
            return Err(BackendError::Failed);
        }
        state.event_queue.push_back(event);
        session.cond.notify_all();
        Ok(())
    }

    pub fn inject_out_packet(&self, ep_addr: u8, data: Vec<u8>) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state
            .pending_out_by_addr
            .entry(ep_addr)
            .or_default()
            .push_back(data);
        session.cond.notify_all();
    }

    pub fn inject_out_packet_handle(&self, handle: EpHandle, data: Vec<u8>) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        let slot = state
            .slot_mut(handle)
            .expect("valid endpoint handle for injected OUT packet");
        slot.pending_out.push_back(data);
        session.cond.notify_all();
    }

    pub fn inject_fetch_error(&self, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.pending_fetch_errors.push_back(err);
        session.cond.notify_all();
    }

    pub fn inject_vbus_draw_error(&self, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.pending_vbus_errors.push_back(err);
    }

    pub fn inject_ep0_error(&self, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.pending_ep0_errors.push_back(err);
        session.cond.notify_all();
    }

    pub fn inject_ep0_stall_error(&self, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.pending_ep0_stall_errors.push_back(err);
    }

    pub fn inject_ep0_out_data(&self, data: Vec<u8>) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.pending_ep0_out.push_back(data);
    }

    pub fn inject_ep_error(&self, handle: EpHandle, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        let slot = state
            .slot_mut(handle)
            .expect("valid endpoint handle for injected error");
        slot.pending_errors.push_back(err);
        session.cond.notify_all();
    }

    pub fn inject_ep_control_error(&self, handle: EpHandle, err: BackendError) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        let slot = state
            .slot_mut(handle)
            .expect("valid endpoint handle for injected control error");
        slot.pending_control_errors.push_back(err);
    }

    pub fn hold_next_ep0(&self) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.hold_next_ep0 = true;
    }

    #[must_use]
    pub fn release_ep0(&self) -> bool {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        if state.ep0_held {
            state.ep0_release_requested = true;
            session.cond.notify_all();
            return true;
        }
        false
    }

    pub fn ep0_is_held(&self) -> bool {
        let session = self.require_session();
        lock_unpoisoned(&session.state).ep0_held
    }

    pub fn ep0_in_flight(&self) -> bool {
        let session = self.require_session();
        lock_unpoisoned(&session.state).ep0_in_flight
    }

    fn wait_state(&self, timeout: Duration, pred: impl Fn(&MockSessionState) -> bool) -> bool {
        let session = self.require_session();
        let deadline = Instant::now()
            .checked_add(timeout)
            .expect("wait_state timeout overflow");
        let mut state = lock_unpoisoned(&session.state);
        loop {
            if pred(&state) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = session
                .cond
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    pub fn wait_for_ep0_held(&self, timeout: Duration) -> bool {
        self.wait_state(timeout, |state| state.ep0_held)
    }

    pub fn wait_for_ep_urb_queued(&self, handle: EpHandle, timeout: Duration) -> bool {
        self.wait_state(timeout, |state| {
            state
                .slot_ref(handle)
                .expect("valid endpoint handle for wait_for_ep_urb_queued")
                .urb_queued
        })
    }

    pub fn hold_next_ep_write(&self, handle: EpHandle) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        let slot = state
            .slot_mut(handle)
            .expect("valid endpoint handle for hold_next_ep_write");
        slot.hold_next_write = true;
    }

    pub fn release_ep_write(&self, handle: EpHandle) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        let slot = state
            .slot_mut(handle)
            .expect("valid endpoint handle for release_ep_write");
        slot.urb_queued = false;
        session.cond.notify_all();
    }

    pub fn close_session(&self) {
        let session = self.require_session();
        let mut state = lock_unpoisoned(&session.state);
        state.closed = true;
        session.cond.notify_all();
    }

    pub fn wake_waiters(&self) {
        if let Some(session) = self.shared.current_session() {
            session.cond.notify_all();
        }
    }

    pub fn calls(&self) -> Vec<MockCall> {
        lock_unpoisoned(&self.shared.calls).clone()
    }

    pub fn take_calls(&self) -> Vec<MockCall> {
        std::mem::take(&mut *lock_unpoisoned(&self.shared.calls))
    }

    pub fn captured_in_writes(&self) -> Vec<(EpHandle, Vec<u8>, bool)> {
        lock_unpoisoned(&self.shared.in_writes).clone()
    }

    pub fn captured_ep0_writes(&self) -> Vec<(Vec<u8>, bool)> {
        lock_unpoisoned(&self.shared.ep0_writes).clone()
    }

    pub fn ep0_pending(&self) -> (bool, bool) {
        let session = self.require_session();
        let state = lock_unpoisoned(&session.state);
        (state.ep0_in_pending, state.ep0_out_pending)
    }

    pub fn ep_flags(&self, handle: EpHandle) -> Option<(bool, bool, bool, bool)> {
        let session = self.require_session();
        let state = lock_unpoisoned(&session.state);
        state
            .eps
            .iter()
            .find(|slot| slot.info.kernel_index == handle.0)
            .map(|slot| (slot.enabled, slot.urb_queued, slot.halted, slot.wedged))
    }

    /// Helper returning a standard setup packet for convenience in tests.
    pub fn control_setup(
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
    ) -> SetupPacket {
        SetupPacket {
            bm_request_type,
            b_request,
            w_value,
            w_index,
            w_length,
        }
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wait_unpoisoned<'a, T>(cond: &Condvar, guard: std::sync::MutexGuard<'a, T>) -> std::sync::MutexGuard<'a, T> {
    cond.wait(guard)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use fake_usbd_protocol::{ErrorCode, USB_DIR_IN, USB_DIR_OUT, USB_REQ_GET_DESCRIPTOR, USB_REQ_SET_CONFIGURATION};

    fn ep_desc(addr: u8, attrs: u8, mps: u16, interval: u8) -> [u8; 9] {
        let [lo, hi] = mps.to_le_bytes();
        [7, 0x05, addr, attrs, lo, hi, interval, 0, 0]
    }

    #[test]
    fn backend_error_maps_to_expected_wire_error_codes() {
        assert_eq!(BackendError::Busy.to_error_code(), ErrorCode::Busy);
        assert_eq!(
            BackendError::InvalidEndpoint.to_error_code(),
            ErrorCode::InvalidRequest
        );
        for err in [
            BackendError::DeviceMissing,
            BackendError::PermissionDenied,
            BackendError::Unsupported,
            BackendError::Failed,
            BackendError::Disconnected,
            BackendError::Interrupted,
            BackendError::PartialWrite {
                bytes_written: 4,
                source: Box::new(BackendError::Failed),
            },
            BackendError::Io {
                op: "ep_read",
                errno: 11,
            },
        ] {
            assert_eq!(err.to_error_code(), ErrorCode::BackendError);
        }
    }

    #[test]
    fn event_queue_overflow_fails_on_seventeenth_unconsumed_event() {
        let (backend, controller) = MockBackend::with_musb_hdrc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        for _ in 0..RAW_EVENT_QUEUE_SIZE {
            controller.inject_event(RawUsbEvent::Suspend).unwrap();
        }
        let err = controller.inject_event(RawUsbEvent::Resume).unwrap_err();
        assert_eq!(err, BackendError::Failed);
        assert_eq!(session.fetch_event(), Err(BackendError::Failed));
    }

    #[test]
    fn ep0_rejects_write_on_out_or_zero_length_and_preserves_pending_across_reset() {
        let (backend, controller) = MockBackend::with_musb_hdrc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        // wLength == 0 (IN direction bit set) must still reject ep0_write.
        controller
            .inject_event(RawUsbEvent::Control(MockController::control_setup(
                USB_DIR_IN,
                USB_REQ_GET_DESCRIPTOR,
                0,
                0,
                0,
            )))
            .unwrap();
        let _ = session.fetch_event().unwrap();
        assert_eq!(session.ep0_write(&[], false), Err(BackendError::Failed));
        assert_eq!(session.ep0_read(0).unwrap(), Vec::<u8>::new());
        // Duplicate ep0_read after completion fails.
        assert_eq!(session.ep0_read(0), Err(BackendError::Failed));

        // OUT with wLength > 0 rejects ep0_write and survives Reset without clearing pending.
        controller
            .inject_event(RawUsbEvent::Control(MockController::control_setup(
                USB_DIR_OUT,
                USB_REQ_SET_CONFIGURATION,
                0,
                0,
                4,
            )))
            .unwrap();
        let _ = session.fetch_event().unwrap();
        assert_eq!(session.ep0_write(&[1, 2, 3, 4], false), Err(BackendError::Failed));

        controller.inject_event(RawUsbEvent::Reset).unwrap();
        assert_eq!(session.fetch_event().unwrap(), RawUsbEvent::Reset);
        assert_eq!(controller.ep0_pending(), (false, true));
        assert_eq!(session.ep0_stall(), Ok(()));
        assert_eq!(controller.ep0_pending(), (false, false));
        assert_eq!(session.ep0_stall(), Err(BackendError::Failed));
    }

    #[test]
    fn ep0_hold_tracks_in_flight_until_exit_and_ignores_early_release() {
        let (backend, controller) = MockBackend::with_musb_hdrc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        controller.hold_next_ep0();
        assert!(!controller.release_ep0());
        assert!(!controller.ep0_is_held());
        assert!(!controller.ep0_in_flight());

        controller.inject_ep0_out_data(vec![0xAB, 0xCD]);
        controller
            .inject_event(RawUsbEvent::Control(MockController::control_setup(
                USB_DIR_OUT,
                0x09,
                0x0200,
                0,
                2,
            )))
            .unwrap();
        let _ = session.fetch_event().unwrap();

        let session_bg = Arc::clone(&session);
        let reader = thread::spawn(move || session_bg.ep0_read(2));
        assert!(controller.wait_for_ep0_held(Duration::from_secs(3)));
        assert!(controller.ep0_in_flight());

        assert!(controller.release_ep0());
        assert_eq!(reader.join().unwrap().unwrap(), vec![0xAB, 0xCD]);
        assert!(!controller.ep0_is_held());
        assert!(!controller.ep0_in_flight());

        // Injected error during hold aborts the call and clears hold/in-flight flags.
        controller.hold_next_ep0();
        controller
            .inject_event(RawUsbEvent::Control(MockController::control_setup(
                USB_DIR_OUT,
                0x09,
                0x0200,
                0,
                2,
            )))
            .unwrap();
        let _ = session.fetch_event().unwrap();
        let session_bg2 = Arc::clone(&session);
        let reader2 = thread::spawn(move || session_bg2.ep0_read(2));
        assert!(controller.wait_for_ep0_held(Duration::from_secs(3)));
        controller.inject_ep0_error(BackendError::Disconnected);
        assert_eq!(reader2.join().unwrap(), Err(BackendError::Disconnected));
        assert!(!controller.ep0_is_held());
        assert!(!controller.ep0_in_flight());
    }

    #[test]
    fn ep0_overlapping_same_direction_setup_preserves_new_pending_flag() {
        let (backend, controller) = MockBackend::with_musb_hdrc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        let out_setup = MockController::control_setup(USB_DIR_OUT, 0x09, 0x0200, 0, 2);
        controller.hold_next_ep0();
        controller.inject_ep0_out_data(vec![0x11, 0x22]);
        controller.inject_event(RawUsbEvent::Control(out_setup)).unwrap();
        let _ = session.fetch_event().unwrap();

        let session_bg = Arc::clone(&session);
        let reader = thread::spawn(move || session_bg.ep0_read(2));
        assert!(controller.wait_for_ep0_held(Duration::from_secs(3)));

        // Fetching a second OUT SETUP while the first ep0_read is held must survive exit.
        controller.inject_event(RawUsbEvent::Control(out_setup)).unwrap();
        let _ = session.fetch_event().unwrap();
        assert!(controller.release_ep0());
        assert_eq!(reader.join().unwrap().unwrap(), vec![0x11, 0x22]);
        assert_eq!(controller.ep0_pending(), (false, true));
    }

    #[test]
    fn ep_enable_uses_linear_first_fit_and_interrupt_can_bind_bulk_slot() {
        let (backend, _controller) = MockBackend::with_dummy_udc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        // Interrupt IN on ep1 matches ep1in-bulk (slot 0) because Interrupt can bind a Bulk slot.
        let h_int_on_ep1 = session.ep_enable(&ep_desc(0x81, 0x03, 64, 7)).unwrap();
        assert_eq!(h_int_on_ep1, EpHandle(0));

        // Bulk IN on ep2 skips fixed ep1/ep2/ep3 slots and binds ep-a (slot 3).
        let h_bulk_ep2 = session.ep_enable(&ep_desc(0x82, 0x02, 512, 0)).unwrap();
        assert_eq!(h_bulk_ep2, EpHandle(3));

        // High-bandwidth Interrupt (mult = 1, base = 512, total = 1024) checks base <= maxpacket_limit (512).
        let (musb, _musb_ctrl) = MockBackend::with_musb_hdrc();
        let musb_udc = musb.list_udcs().unwrap().remove(0);
        let musb_session = musb.open_session(&musb_udc, UsbSpeed::High).unwrap();
        let h_hb = musb_session
            .ep_enable(&ep_desc(0x81, 0x03, 0x0800 | 512, 1))
            .unwrap();
        assert_eq!(h_hb, EpHandle(0));
    }

    #[test]
    fn ep_disable_halt_and_wedge_fail_while_urb_queued() {
        let (backend, controller) = MockBackend::with_musb_hdrc();
        let udc = backend.list_udcs().unwrap().remove(0);
        let session = backend.open_session(&udc, UsbSpeed::High).unwrap();

        let h_out = session.ep_enable(&ep_desc(0x01, 0x02, 512, 0)).unwrap();
        let session_bg = Arc::clone(&session);
        let reader = thread::spawn(move || session_bg.ep_read(h_out, 512));

        // Wait until ep_read marks urb_queued = true.
        assert!(controller.wait_for_ep_urb_queued(h_out, Duration::from_secs(3)));

        assert_eq!(session.ep_disable(h_out), Err(BackendError::Busy));
        assert_eq!(session.ep_set_halt(h_out), Err(BackendError::Busy));
        assert_eq!(session.ep_clear_halt(h_out), Err(BackendError::Busy));
        assert_eq!(session.ep_set_wedge(h_out), Err(BackendError::Busy));

        // Deliver a valid 0-byte ZLP.
        controller.inject_out_packet(0x01, Vec::new());
        assert_eq!(reader.join().unwrap().unwrap(), Vec::<u8>::new());

        assert_eq!(session.ep_set_wedge(h_out), Ok(()));
        assert_eq!(controller.ep_flags(h_out), Some((true, false, true, true)));
        assert_eq!(session.ep_clear_halt(h_out), Ok(()));
        assert_eq!(controller.ep_flags(h_out), Some((true, false, false, false)));
        assert_eq!(session.ep_disable(h_out), Ok(()));
    }

    #[test]
    fn stub_backend_lists_no_udcs_and_rejects_open() {
        #[cfg(not(target_os = "linux"))]
        {
            use crate::backend::StubBackend;
            let udc = UdcEntry {
                driver_name: "dummy_udc".to_owned(),
                device_name: "dummy_udc.0".to_owned(),
            };
            assert_eq!(StubBackend.list_udcs(), Ok(Vec::new()));
            let err = match StubBackend.open_session(&udc, UsbSpeed::High) {
                Ok(_) => panic!("StubBackend must reject open_session"),
                Err(err) => err,
            };
            assert_eq!(err, BackendError::Unsupported);
        }
    }
}
