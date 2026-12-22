use std::collections::VecDeque;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fake_usbd_protocol::{
    EpTransfer, MAX_EP_OUT_QUEUE_BYTES, MAX_EP_OUT_QUEUE_ITEMS,
};
use tokio::sync::{Notify, mpsc};

use crate::backend::{BackendError, EpHandle, GadgetSession, RawUsbEvent};
use crate::clock::{Clock, ClockInstant, WakeTarget};
use crate::tap::TapHub;

pub const EVENT_CHANNEL_CAP: usize = 64;
pub const IN_DONE_CHANNEL_CAP: usize = 512;

const INTERRUPT_POLL_INTERVAL: Duration = Duration::from_millis(15);
const WORKER_INTERRUPT_TIMEOUT: Duration = Duration::from_millis(1_000);
const EP0_TEARDOWN_PASSIVE_WAIT: Duration = Duration::from_millis(1_000);
const EP0_TEARDOWN_GRACE_WAIT: Duration = Duration::from_millis(250);

const MAX_TRANSFER_LEN: usize = 65_536;
const BULK_OUT_DEFAULT_LEN: usize = 4_096;

#[cfg(target_os = "linux")]
const ERRNO_EINVAL: i32 = libc::EINVAL;
#[cfg(not(target_os = "linux"))]
const ERRNO_EINVAL: i32 = 22;

#[cfg(target_os = "linux")]
const ERRNO_ENOMEM: i32 = libc::ENOMEM;
#[cfg(not(target_os = "linux"))]
const ERRNO_ENOMEM: i32 = 12;

#[cfg(target_os = "linux")]
const ERRNO_EFAULT: i32 = libc::EFAULT;
#[cfg(not(target_os = "linux"))]
const ERRNO_EFAULT: i32 = 14;

#[cfg(target_os = "linux")]
const ERRNO_EBUSY: i32 = libc::EBUSY;
#[cfg(not(target_os = "linux"))]
const ERRNO_EBUSY: i32 = 16;

#[cfg(target_os = "linux")]
const ERRNO_EOVERFLOW: i32 = libc::EOVERFLOW;
#[cfg(not(target_os = "linux"))]
const ERRNO_EOVERFLOW: i32 = 75;

#[inline]
fn block_worker_sigusr1() {
    #[cfg(target_os = "linux")]
    crate::backend::raw_gadget::block_sigusr1();
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait_unpoisoned<'a, T>(cond: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cond.wait(guard).unwrap_or_else(|e| e.into_inner())
}

fn wait_timeout_unpoisoned<'a, T>(
    cond: &Condvar,
    guard: MutexGuard<'a, T>,
    timeout: Duration,
) -> (MutexGuard<'a, T>, std::sync::WaitTimeoutResult) {
    cond.wait_timeout(guard, timeout)
        .unwrap_or_else(|e| e.into_inner())
}

fn is_ep0_pre_queue_error(err: &BackendError) -> bool {
    matches!(
        err,
        BackendError::Io { errno, .. }
            if *errno == ERRNO_EINVAL
                || *errno == ERRNO_ENOMEM
                || *errno == ERRNO_EFAULT
                || *errno == ERRNO_EBUSY
    )
}

fn is_overflow_error(err: &BackendError) -> bool {
    matches!(err, BackendError::Io { errno, .. } if *errno == ERRNO_EOVERFLOW)
}

/// Computes the effective per-microframe packet size from raw `wMaxPacketSize`.
/// Returns `None` if the base packet size (bits 10..0) is zero.
pub fn effective_max_packet_size(w_max_packet_size: u16) -> Option<usize> {
    let base = usize::from(w_max_packet_size & 0x07FF);
    if base == 0 {
        return None;
    }
    let mult = usize::from((w_max_packet_size >> 11) & 0x03);
    Some(base * (1 + mult))
}

/// Computes the `ep_read` buffer length for an `OUT` endpoint.
pub fn compute_out_transfer_len(transfer: EpTransfer, w_max_packet_size: u16) -> Option<usize> {
    let eff = effective_max_packet_size(w_max_packet_size)?;
    let len = match transfer {
        EpTransfer::Interrupt => eff.min(MAX_TRANSFER_LEN),
        EpTransfer::Bulk => {
            if eff > BULK_OUT_DEFAULT_LEN {
                eff.min(MAX_TRANSFER_LEN)
            } else {
                (BULK_OUT_DEFAULT_LEN / eff) * eff
            }
        }
    };
    Some(len)
}

struct ExitedState(Mutex<bool>, Condvar);

impl WakeTarget for ExitedState {
    fn wake(&self) {
        let _guard = lock_unpoisoned(&self.0);
        self.1.notify_all();
    }
}

/// Shared flag signaled automatically when a worker OS thread exits (including on panic).
#[derive(Clone)]
pub struct ExitedFlag {
    inner: Arc<ExitedState>,
}

pub struct ExitedSignal {
    inner: Arc<ExitedState>,
}

impl ExitedFlag {
    pub fn pair() -> (Self, ExitedSignal) {
        let inner = Arc::new(ExitedState(Mutex::new(false), Condvar::new()));
        (
            Self {
                inner: Arc::clone(&inner),
            },
            ExitedSignal { inner },
        )
    }

    pub fn is_exited(&self) -> bool {
        *lock_unpoisoned(&self.inner.0)
    }

    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut exited = lock_unpoisoned(&self.inner.0);
        if *exited {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return *exited;
            }
            let (guard, _) =
                wait_timeout_unpoisoned(&self.inner.1, exited, deadline.saturating_duration_since(now));
            exited = guard;
            if *exited {
                return true;
            }
        }
    }

    pub fn wait_timeout_with_clock(&self, clock: &Clock, timeout: Duration) -> bool {
        self.wait_until_with_clock(clock, clock.now() + timeout)
    }

    pub fn wait_until_with_clock(&self, clock: &Clock, deadline: ClockInstant) -> bool {
        let guard = lock_unpoisoned(&self.inner.0);
        if *guard {
            return true;
        }
        let (guard, exited) =
            clock.wait_condvar_until(&self.inner.1, guard, deadline, &self.inner, |flag| *flag);
        drop(guard);
        exited
    }
}

impl Drop for ExitedSignal {
    fn drop(&mut self) {
        let mut exited = lock_unpoisoned(&self.inner.0);
        *exited = true;
        self.inner.1.notify_all();
    }
}

#[derive(Clone, Debug)]
pub enum EventMsg {
    Event(RawUsbEvent),
    Fatal(BackendError),
}

pub struct EventReader {
    stop: Arc<AtomicBool>,
    exited: ExitedFlag,
    thread: Option<JoinHandle<()>>,
}

impl EventReader {
    pub fn spawn(session: Arc<dyn GadgetSession>) -> (Self, mpsc::Receiver<EventMsg>) {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAP);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let (exited, exited_signal) = ExitedFlag::pair();

        let thread = thread::Builder::new()
            .name("fake-usbd-events".to_owned())
            .spawn(move || {
                block_worker_sigusr1();
                let _exited_guard = exited_signal;

                loop {
                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }
                    match session.fetch_event() {
                        Ok(event) => {
                            if tx.blocking_send(EventMsg::Event(event)).is_err() {
                                break;
                            }
                        }
                        Err(BackendError::Interrupted) => {
                            if stop_clone.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        Err(err) => {
                            if stop_clone.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = tx.blocking_send(EventMsg::Fatal(err));
                            break;
                        }
                    }
                }
            })
            .expect("failed to spawn event_reader thread");

        (
            Self {
                stop,
                exited,
                thread: Some(thread),
            },
            rx,
        )
    }

    /// Stops and joins `event_reader`. Callers must drop the paired `Receiver`
    /// before calling this so a blocked `blocking_send` cannot deadlock.
    /// Returns `false` if the thread timed out and was detached.
    pub fn stop_and_join(mut self, session: &dyn GadgetSession) -> bool {
        self.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + WORKER_INTERRUPT_TIMEOUT;
        loop {
            if self.exited.is_exited() {
                if let Some(handle) = self.thread.take() {
                    let _ = handle.join();
                }
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            session.interrupt_waiters();
            let wait = (deadline - now).min(INTERRUPT_POLL_INTERVAL);
            if self.exited.wait_timeout(wait) {
                if let Some(handle) = self.thread.take() {
                    let _ = handle.join();
                }
                return true;
            }
        }
        tracing::warn!("event_reader thread did not exit within teardown timeout; detaching handle");
        drop(self.thread.take());
        false
    }
}

#[derive(Clone, Debug)]
pub enum Ep0Cmd {
    WriteIn {
        setup_gen: u64,
        data: Vec<u8>,
        zero: bool,
    },
    ReadOut {
        setup_gen: u64,
        max_len: usize,
    },
    Stall {
        setup_gen: u64,
    },
    CleanupStall {
        setup_gen: u64,
    },
}

impl Ep0Cmd {
    pub fn setup_gen(&self) -> u64 {
        match self {
            Self::WriteIn { setup_gen, .. }
            | Self::ReadOut { setup_gen, .. }
            | Self::Stall { setup_gen }
            | Self::CleanupStall { setup_gen } => *setup_gen,
        }
    }

    pub fn is_cleanup(&self) -> bool {
        matches!(self, Self::CleanupStall { .. })
    }
}

#[derive(Clone, Debug)]
pub enum Ep0Result {
    Written(usize),
    Read(Vec<u8>),
    Stalled,
    Error(BackendError),
}

#[derive(Clone, Debug)]
pub struct Ep0Done {
    pub setup_gen: u64,
    pub is_cleanup: bool,
    pub result: Ep0Result,
}

type Ep0Slot = Arc<(Mutex<(Option<Ep0Cmd>, bool)>, Condvar)>;

pub struct Ep0Worker {
    slot: Ep0Slot,
    exited: ExitedFlag,
    clock: Clock,
    thread: Option<JoinHandle<()>>,
}

impl Ep0Worker {
    pub fn spawn(
        session: Arc<dyn GadgetSession>,
        clock: Clock,
    ) -> (Self, mpsc::UnboundedReceiver<Ep0Done>) {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let slot = Arc::new((Mutex::new((None::<Ep0Cmd>, false)), Condvar::new()));
        let slot_clone = Arc::clone(&slot);
        let (exited, exited_signal) = ExitedFlag::pair();

        let thread = thread::Builder::new()
            .name("fake-usbd-ep0".to_owned())
            .spawn(move || {
                block_worker_sigusr1();
                let _exited_guard = exited_signal;

                loop {
                    let cmd = {
                        let mut guard = lock_unpoisoned(&slot_clone.0);
                        while guard.0.is_none() && !guard.1 {
                            guard = wait_unpoisoned(&slot_clone.1, guard);
                        }
                        if guard.1 {
                            guard.0 = None;
                            break;
                        }
                        guard.0.take().expect("command checked present")
                    };

                    let setup_gen = cmd.setup_gen();
                    let is_cleanup = cmd.is_cleanup();
                    let result = match cmd {
                        Ep0Cmd::WriteIn { data, zero, .. } => match session.ep0_write(&data, zero) {
                            Ok(written) => Ep0Result::Written(written),
                            Err(err) => {
                                if is_ep0_pre_queue_error(&err) {
                                    tracing::warn!(
                                        error = %err,
                                        "ep0_write pre-queue failure; issuing best-effort ep0_stall"
                                    );
                                    let _ = session.ep0_stall();
                                }
                                Ep0Result::Error(err)
                            }
                        },
                        Ep0Cmd::ReadOut { max_len, .. } => match session.ep0_read(max_len) {
                            Ok(data) => Ep0Result::Read(data),
                            Err(err) => {
                                if is_ep0_pre_queue_error(&err) {
                                    tracing::warn!(
                                        error = %err,
                                        "ep0_read pre-queue failure; issuing best-effort ep0_stall"
                                    );
                                    let _ = session.ep0_stall();
                                }
                                Ep0Result::Error(err)
                            }
                        },
                        Ep0Cmd::Stall { .. } | Ep0Cmd::CleanupStall { .. } => {
                            match session.ep0_stall() {
                                Ok(()) => Ep0Result::Stalled,
                                Err(err) => Ep0Result::Error(err),
                            }
                        }
                    };

                    if done_tx
                        .send(Ep0Done {
                            setup_gen,
                            is_cleanup,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("failed to spawn ep0_worker thread");

        (
            Self {
                slot,
                exited,
                clock,
                thread: Some(thread),
            },
            done_rx,
        )
    }

    pub fn is_slot_occupied(&self) -> bool {
        lock_unpoisoned(&self.slot.0).0.is_some()
    }

    pub fn submit(&self, cmd: Ep0Cmd) -> Result<(), Ep0Cmd> {
        let mut guard = lock_unpoisoned(&self.slot.0);
        if guard.1 || guard.0.is_some() {
            return Err(cmd);
        }
        guard.0 = Some(cmd);
        self.slot.1.notify_one();
        Ok(())
    }

    /// Replaces an un-popped command matching `expected_gen` with `CleanupStall`.
    /// Returns `true` if the un-popped slot was reclaimed, or `false` if the worker
    /// already popped the command (or holds a different generation / is empty).
    pub fn try_replace_with_cleanup_stall(&self, expected_gen: u64) -> bool {
        let mut guard = lock_unpoisoned(&self.slot.0);
        if guard.1 {
            return false;
        }
        if let Some(existing) = guard.0.as_ref()
            && existing.setup_gen() == expected_gen
        {
            guard.0 = Some(Ep0Cmd::CleanupStall {
                setup_gen: expected_gen,
            });
            self.slot.1.notify_one();
            return true;
        }
        false
    }

    /// Waits passively up to 1s for `ep0_worker` to exit, then retries single-shot
    /// `interrupt_ep0()` every 15ms for up to 250ms before detaching the handle.
    /// Returns `true` if joined cleanly, `false` if detached.
    pub fn stop_and_join(mut self, session: &dyn GadgetSession) -> bool {
        {
            let mut guard = lock_unpoisoned(&self.slot.0);
            guard.0 = None;
            guard.1 = true;
            self.slot.1.notify_all();
        }

        if self
            .exited
            .wait_timeout_with_clock(&self.clock, EP0_TEARDOWN_PASSIVE_WAIT)
        {
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            return true;
        }

        let deadline = self.clock.now() + EP0_TEARDOWN_GRACE_WAIT;
        loop {
            if self.exited.is_exited() {
                if let Some(handle) = self.thread.take() {
                    let _ = handle.join();
                }
                return true;
            }
            let now = self.clock.now();
            if now >= deadline {
                break;
            }
            session.interrupt_ep0();
            let poll_deadline = (now + INTERRUPT_POLL_INTERVAL).min(deadline);
            if self
                .exited
                .wait_until_with_clock(&self.clock, poll_deadline)
            {
                if let Some(handle) = self.thread.take() {
                    let _ = handle.join();
                }
                return true;
            }
        }

        tracing::warn!(
            "ep0_worker did not exit after passive wait and interrupt_ep0 grace window; \
             detaching handle (UDC remains bound until host reset or reboot)"
        );
        drop(self.thread.take());
        false
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WorkerFlags {
    pub stop: bool,
    pub halted: bool,
    pub client_detached: bool,
    pub parked: bool,
    pub dead: bool,
}

struct OutQueueInner {
    items: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    flags: WorkerFlags,
}

pub struct OutQueue {
    inner: Mutex<OutQueueInner>,
    condvar: Condvar,
}

impl OutQueue {
    pub fn new(client_detached: bool) -> Self {
        Self {
            inner: Mutex::new(OutQueueInner {
                items: VecDeque::new(),
                queued_bytes: 0,
                flags: WorkerFlags {
                    client_detached,
                    ..WorkerFlags::default()
                },
            }),
            condvar: Condvar::new(),
        }
    }

    pub fn push(&self, data: Vec<u8>) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.queued_bytes = inner.queued_bytes.saturating_add(data.len());
        inner.items.push_back(data);
    }

    pub fn try_pop(&self) -> Option<Vec<u8>> {
        let (pkt, wake) = {
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.flags.client_detached {
                return None;
            }
            let pkt = inner.items.pop_front()?;
            inner.queued_bytes = inner.queued_bytes.saturating_sub(pkt.len());
            (pkt, true)
        };
        if wake {
            self.condvar.notify_one();
        }
        Some(pkt)
    }

    pub fn clear(&self) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.items.clear();
        inner.queued_bytes = 0;
        self.condvar.notify_all();
    }

    pub fn set_client_detached(&self, detached: bool) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.flags.client_detached = detached;
        self.condvar.notify_all();
    }

    pub fn flags(&self) -> WorkerFlags {
        lock_unpoisoned(&self.inner).flags
    }

    pub fn queued_stats(&self) -> (usize, usize) {
        let inner = lock_unpoisoned(&self.inner);
        (inner.items.len(), inner.queued_bytes)
    }
}

struct OutRegistryInner {
    queues: Vec<(u8, Arc<OutQueue>)>,
    cursor: usize,
}

/// Daemon-lifetime registry of active `OUT` endpoint queues shared between
/// `engine.rs` and `Controller` tasks.
#[derive(Clone)]
pub struct OutRegistry {
    inner: Arc<Mutex<OutRegistryInner>>,
    notify: Arc<Notify>,
}

impl Default for OutRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl OutRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(OutRegistryInner {
                queues: Vec::new(),
                cursor: 0,
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn receiver(&self) -> OutPacketReceiver {
        OutPacketReceiver {
            inner: Arc::clone(&self.inner),
            notify: Arc::clone(&self.notify),
        }
    }

    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    pub fn register(&self, ep_addr: u8, queue: Arc<OutQueue>) {
        {
            let mut inner = lock_unpoisoned(&self.inner);
            if let Some(entry) = inner.queues.iter_mut().find(|(addr, _)| *addr == ep_addr) {
                entry.1 = queue;
            } else {
                inner.queues.push((ep_addr, queue));
            }
        }
        self.notify.notify_one();
    }

    pub fn remove(&self, ep_addr: u8) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.queues.retain(|(addr, _)| *addr != ep_addr);
        if inner.queues.is_empty() {
            inner.cursor = 0;
        } else {
            inner.cursor %= inner.queues.len();
        }
    }

    pub fn clear(&self) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.queues.clear();
        inner.cursor = 0;
    }

    pub fn notify_waiter(&self) {
        self.notify.notify_one();
    }
}

#[derive(Clone)]
pub struct OutPacketReceiver {
    inner: Arc<Mutex<OutRegistryInner>>,
    notify: Arc<Notify>,
}

impl OutPacketReceiver {
    pub fn is_parked(&self, ep_addr: u8) -> Option<bool> {
        let inner = lock_unpoisoned(&self.inner);
        let (_, queue) = inner.queues.iter().find(|(addr, _)| *addr == ep_addr)?;
        Some(lock_unpoisoned(&queue.inner).flags.parked)
    }

    /// Cancel-safely waits for and pops one `OUT` packet round-robin across active
    /// queues, waking the producing `OUT` worker's condvar after decrementing bytes.
    pub async fn recv_one(&mut self) -> (u8, Vec<u8>) {
        loop {
            let mut notified = pin!(self.notify.notified());
            notified.as_mut().enable();
            if let Some(item) = self.try_pop_round_robin() {
                return item;
            }
            notified.await;
        }
    }

    pub fn try_pop_round_robin(&self) -> Option<(u8, Vec<u8>)> {
        let mut inner = lock_unpoisoned(&self.inner);
        let len = inner.queues.len();
        if len == 0 {
            return None;
        }
        let start = inner.cursor % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let (ep_addr, ref queue) = inner.queues[idx];
            if let Some(data) = queue.try_pop() {
                inner.cursor = (idx + 1) % len;
                return Some((ep_addr, data));
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
pub struct InWriteJob {
    pub controller_id: u64,
    pub request_id: u32,
    pub data: Vec<u8>,
    pub zero: bool,
}

#[derive(Clone, Debug)]
pub struct InDone {
    pub controller_id: u64,
    pub ep_addr: u8,
    pub request_id: u32,
    pub ok: bool,
    pub bytes_written: u32,
    pub queued_len: usize,
    pub error: Option<String>,
    pub is_fatal: bool,
}

struct InQueueInner {
    items: VecDeque<InWriteJob>,
    flags: WorkerFlags,
}

pub struct InQueue {
    inner: Mutex<InQueueInner>,
    condvar: Condvar,
}

impl Default for InQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl InQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(InQueueInner {
                items: VecDeque::new(),
                flags: WorkerFlags::default(),
            }),
            condvar: Condvar::new(),
        }
    }

    pub fn try_push(&self, job: InWriteJob) -> Result<(), InWriteJob> {
        let mut inner = lock_unpoisoned(&self.inner);
        if inner.flags.dead {
            return Err(job);
        }
        inner.items.push_back(job);
        self.condvar.notify_one();
        Ok(())
    }

    pub fn drain_all(&self) -> Vec<InWriteJob> {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.items.drain(..).collect()
    }

    pub fn flags(&self) -> WorkerFlags {
        lock_unpoisoned(&self.inner).flags
    }
}

pub enum EpWorker {
    Out {
        ep_addr: u8,
        handle: EpHandle,
        queue: Arc<OutQueue>,
        exited: ExitedFlag,
        thread: Option<JoinHandle<()>>,
    },
    In {
        ep_addr: u8,
        handle: EpHandle,
        queue: Arc<InQueue>,
        exited: ExitedFlag,
        thread: Option<JoinHandle<()>>,
    },
}

impl EpWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_out(
        session: Arc<dyn GadgetSession>,
        handle: EpHandle,
        ep_addr: u8,
        transfer: EpTransfer,
        w_max_packet_size: u16,
        controller_detached: bool,
        registry_notify: Arc<Notify>,
        tap: TapHub,
    ) -> Result<Self, BackendError> {
        let transfer_len =
            compute_out_transfer_len(transfer, w_max_packet_size).ok_or(BackendError::InvalidEndpoint)?;
        let queue = Arc::new(OutQueue::new(controller_detached));
        let queue_clone = Arc::clone(&queue);
        let (exited, exited_signal) = ExitedFlag::pair();

        let thread = thread::Builder::new()
            .name(format!("fake-usbd-out-{ep_addr:02x}"))
            .spawn(move || {
                block_worker_sigusr1();
                let _exited_guard = exited_signal;

                loop {
                    {
                        let mut inner = lock_unpoisoned(&queue_clone.inner);
                        while !inner.flags.stop
                            && (inner.flags.dead
                                || inner.flags.halted
                                || inner.flags.client_detached
                                || inner.items.len() >= MAX_EP_OUT_QUEUE_ITEMS
                                || inner.queued_bytes >= MAX_EP_OUT_QUEUE_BYTES)
                        {
                            inner.flags.parked = true;
                            queue_clone.condvar.notify_all();
                            inner = wait_unpoisoned(&queue_clone.condvar, inner);
                        }
                        if inner.flags.stop {
                            inner.flags.parked = true;
                            queue_clone.condvar.notify_all();
                            break;
                        }
                        inner.flags.parked = false;
                    }

                    match session.ep_read(handle, transfer_len) {
                        Ok(data) => {
                            // Empty Vec is a valid USB ZLP.
                            tap.emit_ep_out(ep_addr, &data);
                            queue_clone.push(data);
                            registry_notify.notify_one();
                        }
                        Err(BackendError::Interrupted) => {}
                        Err(ref err) if is_overflow_error(err) => {
                            tracing::warn!(
                                ep_addr,
                                handle = handle.0,
                                error = %err,
                                "OUT endpoint EOVERFLOW; continuing"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                ep_addr,
                                handle = handle.0,
                                error = %err,
                                "OUT endpoint worker hit fatal error; parking until stop"
                            );
                            let mut inner = lock_unpoisoned(&queue_clone.inner);
                            inner.flags.dead = true;
                            inner.flags.parked = true;
                            queue_clone.condvar.notify_all();
                        }
                    }
                }
            })
            .expect("failed to spawn OUT endpoint worker");

        Ok(Self::Out {
            ep_addr,
            handle,
            queue,
            exited,
            thread: Some(thread),
        })
    }

    pub fn spawn_in(
        session: Arc<dyn GadgetSession>,
        handle: EpHandle,
        ep_addr: u8,
        in_done_tx: mpsc::Sender<InDone>,
        tap: TapHub,
    ) -> Self {
        let queue = Arc::new(InQueue::new());
        let queue_clone = Arc::clone(&queue);
        let (exited, exited_signal) = ExitedFlag::pair();

        let thread = thread::Builder::new()
            .name(format!("fake-usbd-in-{ep_addr:02x}"))
            .spawn(move || {
                block_worker_sigusr1();
                let _exited_guard = exited_signal;

                loop {
                    let job = {
                        let mut inner = lock_unpoisoned(&queue_clone.inner);
                        while !inner.flags.stop
                            && (inner.flags.dead || inner.flags.halted || inner.items.is_empty())
                        {
                            inner.flags.parked = true;
                            queue_clone.condvar.notify_all();
                            inner = wait_unpoisoned(&queue_clone.condvar, inner);
                        }
                        if inner.flags.stop {
                            inner.flags.parked = true;
                            queue_clone.condvar.notify_all();
                            break;
                        }
                        inner.flags.parked = false;
                        inner.items.pop_front().expect("IN queue checked non-empty")
                    };

                    let queued_len = job.data.len();
                    match session.ep_write(handle, &job.data, job.zero) {
                        Ok(written) => {
                            let _ = emit_in_done(
                                &in_done_tx,
                                &tap,
                                InDone {
                                    controller_id: job.controller_id,
                                    ep_addr,
                                    request_id: job.request_id,
                                    ok: true,
                                    bytes_written: written.min(u32::MAX as usize) as u32,
                                    queued_len,
                                    error: None,
                                    is_fatal: false,
                                },
                            );
                        }
                        Err(BackendError::PartialWrite {
                            bytes_written,
                            source,
                        }) => {
                            let is_fatal = !matches!(*source, BackendError::Interrupted);
                            let err_msg = format!("partial write after {bytes_written} bytes: {source}");
                            let _ = emit_in_done(
                                &in_done_tx,
                                &tap,
                                InDone {
                                    controller_id: job.controller_id,
                                    ep_addr,
                                    request_id: job.request_id,
                                    ok: false,
                                    bytes_written: bytes_written.min(u32::MAX as usize) as u32,
                                    queued_len,
                                    error: Some(err_msg.clone()),
                                    is_fatal,
                                },
                            );
                            if is_fatal {
                                fail_remaining_in_queue(
                                    &queue_clone,
                                    &in_done_tx,
                                    &tap,
                                    ep_addr,
                                    &err_msg,
                                );
                            }
                        }
                        Err(BackendError::Interrupted) => {
                            let _ = emit_in_done(
                                &in_done_tx,
                                &tap,
                                InDone {
                                    controller_id: job.controller_id,
                                    ep_addr,
                                    request_id: job.request_id,
                                    ok: false,
                                    bytes_written: 0,
                                    queued_len,
                                    error: Some(BackendError::Interrupted.to_string()),
                                    is_fatal: false,
                                },
                            );
                        }
                        Err(err) => {
                            let err_msg = err.to_string();
                            let _ = emit_in_done(
                                &in_done_tx,
                                &tap,
                                InDone {
                                    controller_id: job.controller_id,
                                    ep_addr,
                                    request_id: job.request_id,
                                    ok: false,
                                    bytes_written: 0,
                                    queued_len,
                                    error: Some(err_msg.clone()),
                                    is_fatal: true,
                                },
                            );
                            fail_remaining_in_queue(
                                &queue_clone,
                                &in_done_tx,
                                &tap,
                                ep_addr,
                                &err_msg,
                            );
                        }
                    }
                }
            })
            .expect("failed to spawn IN endpoint worker");

        Self::In {
            ep_addr,
            handle,
            queue,
            exited,
            thread: Some(thread),
        }
    }

    pub fn ep_addr(&self) -> u8 {
        match self {
            Self::Out { ep_addr, .. } | Self::In { ep_addr, .. } => *ep_addr,
        }
    }

    pub fn handle(&self) -> EpHandle {
        match self {
            Self::Out { handle, .. } | Self::In { handle, .. } => *handle,
        }
    }

    pub fn out_queue(&self) -> Option<Arc<OutQueue>> {
        match self {
            Self::Out { queue, .. } => Some(Arc::clone(queue)),
            Self::In { .. } => None,
        }
    }

    pub fn in_queue(&self) -> Option<Arc<InQueue>> {
        match self {
            Self::In { queue, .. } => Some(Arc::clone(queue)),
            Self::Out { .. } => None,
        }
    }

    pub fn is_dead(&self) -> bool {
        match self {
            Self::Out { queue, .. } => queue.flags().dead,
            Self::In { queue, .. } => queue.flags().dead,
        }
    }

    pub fn set_client_detached(&self, detached: bool) {
        if let Self::Out { queue, .. } = self {
            queue.set_client_detached(detached);
        }
    }

    pub fn drain_in_jobs(&self) -> Vec<InWriteJob> {
        match self {
            Self::In { queue, .. } => queue.drain_all(),
            Self::Out { .. } => Vec::new(),
        }
    }

    /// Sets `halted = true`, wakes the worker, and drives the 15 ms `wait_timeout`
    /// plus single-shot `interrupt_ep()` loop for up to 1s until parked/dead/exited.
    /// Returns the previous `halted` value on success.
    pub fn park(&self, session: &dyn GadgetSession) -> Result<bool, BackendError> {
        let deadline = Instant::now() + WORKER_INTERRUPT_TIMEOUT;
        match self {
            Self::Out {
                handle,
                queue,
                exited,
                ..
            } => {
                let was_halted = {
                    let mut inner = lock_unpoisoned(&queue.inner);
                    let prev = inner.flags.halted;
                    inner.flags.halted = true;
                    queue.condvar.notify_all();
                    prev
                };
                loop {
                    {
                        let inner = lock_unpoisoned(&queue.inner);
                        if inner.flags.parked
                            || inner.flags.dead
                            || inner.flags.stop
                            || exited.is_exited()
                        {
                            return Ok(was_halted);
                        }
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        let mut inner = lock_unpoisoned(&queue.inner);
                        inner.flags.halted = was_halted;
                        queue.condvar.notify_all();
                        return Err(BackendError::Busy);
                    }
                    session.interrupt_ep(*handle);
                    let wait = (deadline - now).min(INTERRUPT_POLL_INTERVAL);
                    let inner = lock_unpoisoned(&queue.inner);
                    if !(inner.flags.parked
                        || inner.flags.dead
                        || inner.flags.stop
                        || exited.is_exited())
                    {
                        let _ = wait_timeout_unpoisoned(&queue.condvar, inner, wait);
                    }
                }
            }
            Self::In {
                handle,
                queue,
                exited,
                ..
            } => {
                let was_halted = {
                    let mut inner = lock_unpoisoned(&queue.inner);
                    let prev = inner.flags.halted;
                    inner.flags.halted = true;
                    queue.condvar.notify_all();
                    prev
                };
                loop {
                    {
                        let inner = lock_unpoisoned(&queue.inner);
                        if inner.flags.parked
                            || inner.flags.dead
                            || inner.flags.stop
                            || exited.is_exited()
                        {
                            return Ok(was_halted);
                        }
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        let mut inner = lock_unpoisoned(&queue.inner);
                        inner.flags.halted = was_halted;
                        queue.condvar.notify_all();
                        return Err(BackendError::Busy);
                    }
                    session.interrupt_ep(*handle);
                    let wait = (deadline - now).min(INTERRUPT_POLL_INTERVAL);
                    let inner = lock_unpoisoned(&queue.inner);
                    if !(inner.flags.parked
                        || inner.flags.dead
                        || inner.flags.stop
                        || exited.is_exited())
                    {
                        let _ = wait_timeout_unpoisoned(&queue.condvar, inner, wait);
                    }
                }
            }
        }
    }

    pub fn set_halted(&self, halted: bool) {
        match self {
            Self::Out { queue, .. } => {
                let mut inner = lock_unpoisoned(&queue.inner);
                inner.flags.halted = halted;
                queue.condvar.notify_all();
            }
            Self::In { queue, .. } => {
                let mut inner = lock_unpoisoned(&queue.inner);
                inner.flags.halted = halted;
                queue.condvar.notify_all();
            }
        }
    }

    /// Stops and joins the worker (detaching on D-state timeout), drains queued
    /// `IN` jobs if any, and calls `session.ep_disable(handle)` only after exit.
    /// Returns `(joined_cleanly, disable_result, drained_in_jobs)`.
    pub fn stop_and_disable(
        mut self,
        session: &dyn GadgetSession,
    ) -> (bool, Result<(), BackendError>, Vec<InWriteJob>) {
        let handle = self.handle();
        let ep_addr = self.ep_addr();
        let out_queue = self.out_queue();
        let (exited, thread_slot, drained) = match &mut self {
            Self::Out {
                queue,
                exited,
                thread,
                ..
            } => {
                {
                    let mut inner = lock_unpoisoned(&queue.inner);
                    inner.flags.stop = true;
                    queue.condvar.notify_all();
                }
                (exited.clone(), thread, Vec::new())
            }
            Self::In {
                queue,
                exited,
                thread,
                ..
            } => {
                {
                    let mut inner = lock_unpoisoned(&queue.inner);
                    inner.flags.stop = true;
                    queue.condvar.notify_all();
                }
                (exited.clone(), thread, queue.drain_all())
            }
        };

        let deadline = Instant::now() + WORKER_INTERRUPT_TIMEOUT;
        let mut joined = false;
        loop {
            if exited.is_exited() {
                if let Some(t) = thread_slot.take() {
                    let _ = t.join();
                }
                joined = true;
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            session.interrupt_ep(handle);
            let wait = (deadline - now).min(INTERRUPT_POLL_INTERVAL);
            if exited.wait_timeout(wait) {
                if let Some(t) = thread_slot.take() {
                    let _ = t.join();
                }
                joined = true;
                break;
            }
        }

        if let Some(queue) = out_queue {
            queue.clear();
        }

        if joined {
            let disable_res = session.ep_disable(handle);
            (true, disable_res, drained)
        } else {
            tracing::warn!(
                ep_addr,
                handle = handle.0,
                "endpoint worker did not exit within teardown timeout; detaching handle"
            );
            drop(thread_slot.take());
            (false, Err(BackendError::Busy), drained)
        }
    }
}

fn emit_in_done(tx: &mpsc::Sender<InDone>, tap: &TapHub, done: InDone) -> bool {
    match tx.try_send(done) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(lost)) => {
            tap.emit_ep_in_complete(
                lost.ep_addr,
                lost.request_id,
                lost.ok,
                lost.bytes_written,
                lost.error,
            );
            false
        }
        Err(mpsc::error::TrySendError::Full(lost)) => {
            tracing::error!(
                ep_addr = lost.ep_addr,
                request_id = lost.request_id,
                "in_done channel unexpectedly full; engine item budget violated"
            );
            false
        }
    }
}

fn fail_remaining_in_queue(
    queue: &Arc<InQueue>,
    in_done_tx: &mpsc::Sender<InDone>,
    tap: &TapHub,
    ep_addr: u8,
    reason: &str,
) {
    let drained = {
        let mut inner = lock_unpoisoned(&queue.inner);
        inner.flags.dead = true;
        inner.flags.parked = true;
        let drained: Vec<InWriteJob> = inner.items.drain(..).collect();
        queue.condvar.notify_all();
        drained
    };
    for item in drained {
            let _ = emit_in_done(
            in_done_tx,
            tap,
            InDone {
                controller_id: item.controller_id,
                ep_addr,
                request_id: item.request_id,
                ok: false,
                bytes_written: 0,
                queued_len: item.data.len(),
                error: Some(format!("endpoint failed: {reason}")),
                is_fatal: false,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::backend::EpInfo;

    struct StuckInterruptIgnoringEp0 {
        entered: (Mutex<bool>, Condvar),
        release: (Mutex<bool>, Condvar),
        interrupt_calls: AtomicUsize,
        interrupt_notify: Condvar,
    }

    impl StuckInterruptIgnoringEp0 {
        fn new() -> Self {
            Self {
                entered: (Mutex::new(false), Condvar::new()),
                release: (Mutex::new(false), Condvar::new()),
                interrupt_calls: AtomicUsize::new(0),
                interrupt_notify: Condvar::new(),
            }
        }

        fn wait_entered(&self, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut flag = lock_unpoisoned(&self.entered.0);
            while !*flag {
                let now = Instant::now();
                assert!(now < deadline, "timed out waiting for stuck ep0_read entry");
                flag = wait_timeout_unpoisoned(
                    &self.entered.1,
                    flag,
                    deadline.saturating_duration_since(now),
                )
                .0;
            }
        }

        fn wait_interrupt_calls(&self, min_calls: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut flag = lock_unpoisoned(&self.release.0);
            while self.interrupt_calls.load(Ordering::Acquire) < min_calls {
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for interrupt_ep0 count >= {min_calls}"
                );
                flag = wait_timeout_unpoisoned(
                    &self.interrupt_notify,
                    flag,
                    deadline.saturating_duration_since(now),
                )
                .0;
            }
        }

        fn release_thread(&self) {
            let mut done = lock_unpoisoned(&self.release.0);
            *done = true;
            self.release.1.notify_all();
        }
    }

    impl GadgetSession for StuckInterruptIgnoringEp0 {
        fn eps_info(&self) -> Result<Vec<EpInfo>, BackendError> {
            Ok(Vec::new())
        }
        fn configure(&self) -> Result<(), BackendError> {
            Ok(())
        }
        fn vbus_draw(&self, _units_2ma: u8) -> Result<(), BackendError> {
            Ok(())
        }
        fn fetch_event(&self) -> Result<RawUsbEvent, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep0_write(&self, _data: &[u8], _zero: bool) -> Result<usize, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep0_read(&self, _max_len: usize) -> Result<Vec<u8>, BackendError> {
            {
                let mut entered = lock_unpoisoned(&self.entered.0);
                *entered = true;
                self.entered.1.notify_all();
            }
            let mut done = lock_unpoisoned(&self.release.0);
            while !*done {
                done = wait_unpoisoned(&self.release.1, done);
            }
            Err(BackendError::Interrupted)
        }
        fn ep0_stall(&self) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_enable(&self, _desc_9b: &[u8; 9]) -> Result<EpHandle, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_disable(&self, _handle: EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_read(&self, _handle: EpHandle, _max_len: usize) -> Result<Vec<u8>, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_write(
            &self,
            _handle: EpHandle,
            _data: &[u8],
            _zero: bool,
        ) -> Result<usize, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_set_halt(&self, _handle: EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_clear_halt(&self, _handle: EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_set_wedge(&self, _handle: EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn interrupt_waiters(&self) {}
        fn interrupt_ep(&self, _handle: EpHandle) {}
        fn interrupt_ep0(&self) {
            let _guard = lock_unpoisoned(&self.release.0);
            self.interrupt_calls.fetch_add(1, Ordering::Release);
            self.interrupt_notify.notify_all();
        }
    }

    #[test]
    fn ep0_worker_teardown_passive_grace_and_leak_report() {
        let (clock, manual) = Clock::manual();
        let session = Arc::new(StuckInterruptIgnoringEp0::new());
        let session_dyn: Arc<dyn GadgetSession> = Arc::clone(&session) as Arc<dyn GadgetSession>;
        let (worker, done_rx) = Ep0Worker::spawn(Arc::clone(&session_dyn), clock);

        worker
            .submit(Ep0Cmd::ReadOut {
                setup_gen: 1,
                max_len: 2,
            })
            .unwrap();
        session.wait_entered(Duration::from_secs(3));

        let session_teardown = Arc::clone(&session_dyn);
        let teardown = thread::spawn(move || {
            drop(done_rx);
            worker.stop_and_join(&*session_teardown)
        });

        struct ReleaseGuard<'a>(&'a StuckInterruptIgnoringEp0);
        impl Drop for ReleaseGuard<'_> {
            fn drop(&mut self) {
                self.0.release_thread();
            }
        }
        let _release_guard = ReleaseGuard(&session);

        manual.wait_for_sync_waiters(1, Duration::from_secs(3));
        manual.advance(Duration::from_millis(999));
        assert_eq!(manual.active_waiters(), (1, 0));
        assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 0);
        assert!(!teardown.is_finished());

        // Ending the 1 s passive wait enters the 250 ms grace window and retries every 15 ms.
        manual.advance(Duration::from_millis(1));
        session.wait_interrupt_calls(1, Duration::from_secs(3));
        manual.wait_for_sync_waiters(1, Duration::from_secs(3));

        for step in 2..=17usize {
            manual.advance(Duration::from_millis(15));
            session.wait_interrupt_calls(step, Duration::from_secs(3));
            manual.wait_for_sync_waiters(1, Duration::from_secs(3));
        }

        // 1000 + 16*15 = 1240 ms elapsed; final 10 ms expires the 250 ms grace window and leaks.
        manual.advance(Duration::from_millis(10));
        assert!(!teardown.join().unwrap());
        assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 17);
    }
}
