use std::collections::VecDeque;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fake_usbd_protocol::{
    BusEvent, CommandTapDetail, DisconnectPolicy, Ep0Outcome, Ep0ReplyKind, Ep0SetupAction,
    Ep0Source, ErrorCode, HexBytes, MAX_TAP_PAYLOAD_BYTES, MAX_TAP_STRING_BYTES, ObserveCategory,
    ObserveFilter, SetupPacket, TapPayload, TapRecord, USB_DIR_IN, UsbSpeed, truncate_tap_string,
};
use tokio::sync::Notify;

pub const TAP_MAX_SUBSCRIBERS: usize = 6;
pub const TAP_QUEUE_CAP: usize = 512;
pub const TAP_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;
const TAP_ITEM_OVERHEAD_BYTES: usize = 256;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[derive(Clone)]
enum BytesSource {
    Shared(Arc<[u8]>),
    Inline(Vec<u8>),
    Empty,
}

impl BytesSource {
    fn len(&self) -> usize {
        match self {
            Self::Shared(arc) => arc.len(),
            Self::Inline(v) => v.len(),
            Self::Empty => 0,
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Shared(arc) => arc.as_ref(),
            Self::Inline(v) => v.as_slice(),
            Self::Empty => &[],
        }
    }

    fn into_hex(self) -> HexBytes {
        match self {
            Self::Shared(arc) => HexBytes(arc.to_vec()),
            Self::Inline(v) => HexBytes(v),
            Self::Empty => HexBytes(Vec::new()),
        }
    }
}

#[derive(Clone)]
struct SharedBytes {
    source: BytesSource,
    original_len: u32,
    truncated: bool,
}

impl SharedBytes {
    fn from_slice(raw: &[u8]) -> Self {
        Self::from_slice_with_meta(
            raw,
            raw.len().min(u32::MAX as usize) as u32,
            false,
        )
    }

    fn from_slice_with_meta(raw: &[u8], original_len: u32, existing_truncated: bool) -> Self {
        let clamped_len = raw.len().min(MAX_TAP_PAYLOAD_BYTES);
        let source = if clamped_len == 0 {
            BytesSource::Empty
        } else {
            BytesSource::Shared(Arc::<[u8]>::from(&raw[..clamped_len]))
        };
        Self {
            source,
            original_len,
            truncated: existing_truncated || raw.len() > MAX_TAP_PAYLOAD_BYTES,
        }
    }

    fn from_optional_arc_prefix(
        arc: Option<Arc<[u8]>>,
        kept_len: usize,
        original_len: u32,
        existing_truncated: bool,
    ) -> Self {
        let Some(arc) = arc else {
            return Self {
                source: BytesSource::Empty,
                original_len,
                truncated: existing_truncated || original_len > 0,
            };
        };
        let bounded = kept_len.min(arc.len()).min(MAX_TAP_PAYLOAD_BYTES);
        if bounded == 0 {
            return Self {
                source: BytesSource::Empty,
                original_len,
                truncated: existing_truncated || (original_len as usize) > 0,
            };
        }
        if bounded == arc.len() {
            Self {
                source: BytesSource::Shared(arc),
                original_len,
                truncated: existing_truncated || (original_len as usize) > bounded,
            }
        } else {
            Self {
                source: BytesSource::Shared(Arc::<[u8]>::from(&arc[..bounded])),
                original_len,
                truncated: existing_truncated || (original_len as usize) > bounded,
            }
        }
    }

    fn stored_len(&self) -> usize {
        self.source.len()
    }

    fn for_filter(&self, filter: &ObserveFilter) -> Self {
        let effective_cap = filter
            .max_payload_bytes
            .map(|n| (n as usize).min(MAX_TAP_PAYLOAD_BYTES))
            .unwrap_or(MAX_TAP_PAYLOAD_BYTES);
        if !filter.include_payload {
            return Self {
                source: BytesSource::Empty,
                original_len: self.original_len,
                truncated: self.truncated || self.original_len > 0,
            };
        }
        let stored_len = self.source.len();
        if stored_len > effective_cap {
            let source = if effective_cap == 0 {
                BytesSource::Empty
            } else {
                BytesSource::Inline(self.source.as_slice()[..effective_cap].to_vec())
            };
            return Self {
                source,
                original_len: self.original_len,
                truncated: true,
            };
        }
        self.clone()
    }

    fn into_parts(self) -> (HexBytes, u32, bool) {
        (self.source.into_hex(), self.original_len, self.truncated)
    }
}

#[derive(Clone)]
enum TapCommandDetailData {
    Configure {
        profile_name: String,
        attach: bool,
        speed: UsbSpeed,
        disconnect_policy: DisconnectPolicy,
        num_configs: u32,
        num_rules: u32,
    },
    UpdateBuffer {
        buffer_id: String,
        data: SharedBytes,
    },
    Endpoint {
        ep_addr: u8,
    },
    None,
}

impl TapCommandDetailData {
    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Configure { profile_name, .. } => profile_name.len(),
            Self::UpdateBuffer { buffer_id, data } => buffer_id.len() + data.stored_len(),
            Self::Endpoint { .. } | Self::None => 0,
        }
    }

    fn ep_addr(&self) -> Option<u8> {
        match self {
            Self::Endpoint { ep_addr } => Some(*ep_addr),
            _ => None,
        }
    }

    fn for_filter(&self, filter: &ObserveFilter) -> Self {
        match self {
            Self::UpdateBuffer { buffer_id, data } => Self::UpdateBuffer {
                buffer_id: buffer_id.clone(),
                data: data.for_filter(filter),
            },
            other => other.clone(),
        }
    }

    fn into_wire(self) -> CommandTapDetail {
        match self {
            Self::Configure {
                profile_name,
                attach,
                speed,
                disconnect_policy,
                num_configs,
                num_rules,
            } => CommandTapDetail::Configure {
                profile_name,
                attach,
                speed,
                disconnect_policy,
                num_configs,
                num_rules,
            },
            Self::UpdateBuffer { buffer_id, data } => {
                let (data, data_len, truncated) = data.into_parts();
                CommandTapDetail::UpdateBuffer {
                    buffer_id,
                    data,
                    data_len,
                    truncated,
                }
            }
            Self::Endpoint { ep_addr } => CommandTapDetail::Endpoint { ep_addr },
            Self::None => CommandTapDetail::None,
        }
    }
}

#[derive(Clone)]
enum TapBusEventData {
    Raw(BusEvent),
    BufferWritten {
        buffer_id: String,
        setup: SetupPacket,
        data: SharedBytes,
    },
}

impl TapBusEventData {
    fn from_bus_event(event: &BusEvent) -> Self {
        match event {
            BusEvent::BufferWritten {
                buffer_id,
                setup,
                data,
                total_len,
                truncated,
            } => Self::BufferWritten {
                buffer_id: truncate_tap_string(buffer_id, MAX_TAP_STRING_BYTES),
                setup: *setup,
                data: SharedBytes::from_slice_with_meta(data.as_slice(), *total_len, *truncated),
            },
            other => Self::Raw(other.clone()),
        }
    }

    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Raw(BusEvent::Connect { resolved_endpoints }) => resolved_endpoints
                .iter()
                .map(|ep| 64usize.saturating_add(ep.hw_name.len()))
                .sum(),
            Self::Raw(_) => 0,
            Self::BufferWritten {
                buffer_id, data, ..
            } => buffer_id.len() + data.stored_len(),
        }
    }

    fn for_filter(&self, filter: &ObserveFilter) -> Self {
        match self {
            Self::BufferWritten {
                buffer_id,
                setup,
                data,
            } => Self::BufferWritten {
                buffer_id: buffer_id.clone(),
                setup: *setup,
                data: data.for_filter(filter),
            },
            Self::Raw(ev) => Self::Raw(ev.clone()),
        }
    }

    fn into_wire(self) -> BusEvent {
        match self {
            Self::Raw(ev) => ev,
            Self::BufferWritten {
                buffer_id,
                setup,
                data,
            } => {
                let (data, total_len, truncated) = data.into_parts();
                BusEvent::BufferWritten {
                    buffer_id,
                    setup,
                    data,
                    total_len,
                    truncated,
                }
            }
        }
    }
}

#[derive(Clone)]
enum TapEventData {
    Bus(TapBusEventData),
    Ep0Setup {
        tx_id: u64,
        setup: SetupPacket,
        source: Ep0Source,
        action: Ep0SetupAction,
    },
    Ep0Forwarded {
        tx_id: u64,
        request_id: u32,
        expect_reply: bool,
        timeout_ms: u32,
        setup: SetupPacket,
        data: SharedBytes,
    },
    Ep0Reply {
        tx_id: Option<u64>,
        request_id: u32,
        ep_addr: Option<u8>,
        action: Ep0ReplyKind,
        zero: bool,
        data: SharedBytes,
        accepted: bool,
        error: Option<String>,
    },
    Ep0Complete {
        tx_id: u64,
        setup: SetupPacket,
        outcome: Ep0Outcome,
        zero: bool,
        data: SharedBytes,
        error: Option<String>,
    },
    EpInSubmit {
        ep_addr: u8,
        request_id: u32,
        zero: bool,
        data: SharedBytes,
    },
    EpInComplete {
        ep_addr: u8,
        request_id: u32,
        ok: bool,
        bytes_written: u32,
        error: Option<String>,
    },
    EpOutData {
        ep_addr: u8,
        data: SharedBytes,
    },
    Command {
        command: String,
        request_id: Option<u32>,
        detail: TapCommandDetailData,
    },
    CommandResult {
        command: String,
        request_id: Option<u32>,
        ep_addr: Option<u8>,
        ok: bool,
        error_code: Option<ErrorCode>,
        message: Option<String>,
        warnings: Vec<String>,
    },
}

impl TapEventData {
    fn category(&self) -> ObserveCategory {
        match self {
            Self::Bus(_) => ObserveCategory::Bus,
            Self::Ep0Setup { .. }
            | Self::Ep0Forwarded { .. }
            | Self::Ep0Reply { .. }
            | Self::Ep0Complete { .. } => ObserveCategory::Ep0,
            Self::EpInSubmit { .. } | Self::EpInComplete { .. } => ObserveCategory::EpIn,
            Self::EpOutData { .. } => ObserveCategory::EpOut,
            Self::Command { .. } | Self::CommandResult { .. } => ObserveCategory::Control,
        }
    }

    fn ep_addr(&self) -> Option<u8> {
        match self {
            Self::Ep0Setup { setup, .. }
            | Self::Ep0Forwarded { setup, .. }
            | Self::Ep0Complete { setup, .. } => Some(setup.bm_request_type & USB_DIR_IN),
            Self::Ep0Reply { ep_addr, .. } | Self::CommandResult { ep_addr, .. } => *ep_addr,
            Self::EpInSubmit { ep_addr, .. }
            | Self::EpInComplete { ep_addr, .. }
            | Self::EpOutData { ep_addr, .. } => Some(*ep_addr),
            Self::Command { detail, .. } => detail.ep_addr(),
            Self::Bus(_) => None,
        }
    }

    fn matches(&self, filter: &ObserveFilter) -> bool {
        if let Some(categories) = &filter.categories
            && !categories.contains(&self.category())
        {
            return false;
        }
        if let Some(endpoints) = &filter.endpoints {
            return self.ep_addr().is_some_and(|ep| endpoints.contains(&ep));
        }
        true
    }

    fn for_filter(&self, filter: &ObserveFilter) -> Self {
        match self {
            Self::Bus(ev) => Self::Bus(ev.for_filter(filter)),
            Self::Ep0Forwarded {
                tx_id,
                request_id,
                expect_reply,
                timeout_ms,
                setup,
                data,
            } => Self::Ep0Forwarded {
                tx_id: *tx_id,
                request_id: *request_id,
                expect_reply: *expect_reply,
                timeout_ms: *timeout_ms,
                setup: *setup,
                data: data.for_filter(filter),
            },
            Self::Ep0Reply {
                tx_id,
                request_id,
                ep_addr,
                action,
                zero,
                data,
                accepted,
                error,
            } => Self::Ep0Reply {
                tx_id: *tx_id,
                request_id: *request_id,
                ep_addr: *ep_addr,
                action: *action,
                zero: *zero,
                data: data.for_filter(filter),
                accepted: *accepted,
                error: error.clone(),
            },
            Self::Ep0Complete {
                tx_id,
                setup,
                outcome,
                zero,
                data,
                error,
            } => Self::Ep0Complete {
                tx_id: *tx_id,
                setup: *setup,
                outcome: *outcome,
                zero: *zero,
                data: data.for_filter(filter),
                error: error.clone(),
            },
            Self::EpInSubmit {
                ep_addr,
                request_id,
                zero,
                data,
            } => Self::EpInSubmit {
                ep_addr: *ep_addr,
                request_id: *request_id,
                zero: *zero,
                data: data.for_filter(filter),
            },
            Self::EpOutData { ep_addr, data } => Self::EpOutData {
                ep_addr: *ep_addr,
                data: data.for_filter(filter),
            },
            Self::Command {
                command,
                request_id,
                detail,
            } => Self::Command {
                command: command.clone(),
                request_id: *request_id,
                detail: detail.for_filter(filter),
            },
            other => other.clone(),
        }
    }

    fn estimated_bytes(&self) -> usize {
        let extra = match self {
            Self::Bus(ev) => ev.estimated_bytes(),
            Self::Ep0Setup { .. } => 0,
            Self::Ep0Forwarded { data, .. } => data.stored_len(),
            Self::Ep0Reply { data, error, .. } => {
                data.stored_len() + error.as_ref().map_or(0, String::len)
            }
            Self::Ep0Complete { data, error, .. } => {
                data.stored_len() + error.as_ref().map_or(0, String::len)
            }
            Self::EpInSubmit { data, .. } => data.stored_len(),
            Self::EpInComplete { error, .. } => error.as_ref().map_or(0, String::len),
            Self::EpOutData { data, .. } => data.stored_len(),
            Self::Command {
                command, detail, ..
            } => command.len() + detail.estimated_bytes(),
            Self::CommandResult {
                command,
                message,
                warnings,
                ..
            } => {
                command.len()
                    + message.as_ref().map_or(0, String::len)
                    + warnings.iter().map(String::len).sum::<usize>()
            }
        };
        TAP_ITEM_OVERHEAD_BYTES.saturating_add(extra)
    }

    fn into_payload(self) -> TapPayload {
        match self {
            Self::Bus(ev) => TapPayload::Bus {
                event: ev.into_wire(),
            },
            Self::Ep0Setup {
                tx_id,
                setup,
                source,
                action,
            } => TapPayload::Ep0Setup {
                tx_id,
                setup,
                source,
                action,
            },
            Self::Ep0Forwarded {
                tx_id,
                request_id,
                expect_reply,
                timeout_ms,
                setup,
                data,
            } => {
                let (data, data_len, truncated) = data.into_parts();
                TapPayload::Ep0Forwarded {
                    tx_id,
                    request_id,
                    expect_reply,
                    timeout_ms,
                    setup,
                    data,
                    data_len,
                    truncated,
                }
            }
            Self::Ep0Reply {
                tx_id,
                request_id,
                ep_addr,
                action,
                zero,
                data,
                accepted,
                error,
            } => {
                let (data, data_len, truncated) = data.into_parts();
                TapPayload::Ep0Reply {
                    tx_id,
                    request_id,
                    ep_addr,
                    action,
                    zero,
                    data,
                    data_len,
                    truncated,
                    accepted,
                    error,
                }
            }
            Self::Ep0Complete {
                tx_id,
                setup,
                outcome,
                zero,
                data,
                error,
            } => {
                let (data, data_len, truncated) = data.into_parts();
                TapPayload::Ep0Complete {
                    tx_id,
                    setup,
                    outcome,
                    zero,
                    data,
                    data_len,
                    truncated,
                    error,
                }
            }
            Self::EpInSubmit {
                ep_addr,
                request_id,
                zero,
                data,
            } => {
                let (data, data_len, truncated) = data.into_parts();
                TapPayload::EpInSubmit {
                    ep_addr,
                    request_id,
                    zero,
                    data,
                    data_len,
                    truncated,
                }
            }
            Self::EpInComplete {
                ep_addr,
                request_id,
                ok,
                bytes_written,
                error,
            } => TapPayload::EpInComplete {
                ep_addr,
                request_id,
                ok,
                bytes_written,
                error,
            },
            Self::EpOutData { ep_addr, data } => {
                let (data, data_len, truncated) = data.into_parts();
                TapPayload::EpOutData {
                    ep_addr,
                    data,
                    data_len,
                    truncated,
                }
            }
            Self::Command {
                command,
                request_id,
                detail,
            } => TapPayload::Command {
                command,
                request_id,
                detail: detail.into_wire(),
            },
            Self::CommandResult {
                command,
                request_id,
                ep_addr,
                ok,
                error_code,
                message,
                warnings,
            } => TapPayload::CommandResult {
                command,
                request_id,
                ep_addr,
                ok,
                error_code,
                message,
                warnings,
            },
        }
    }
}

struct TapQueuedItem {
    seq: u64,
    ts_unix_ms: u64,
    mono_us: u64,
    estimated_bytes: usize,
    data: TapEventData,
}

impl TapQueuedItem {
    fn into_record(self) -> TapRecord {
        TapRecord {
            seq: self.seq,
            ts_unix_ms: self.ts_unix_ms,
            mono_us: self.mono_us,
            payload: self.data.into_payload(),
        }
    }
}

struct SubQueueInner {
    items: VecDeque<(u64, TapQueuedItem)>,
    queued_bytes: usize,
    trailing_dropped: u64,
    last_dropped_ts: (u64, u64),
    closed: bool,
}

struct SubQueue {
    inner: Mutex<SubQueueInner>,
    notify: Notify,
}

impl SubQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(SubQueueInner {
                items: VecDeque::new(),
                queued_bytes: 0,
                trailing_dropped: 0,
                last_dropped_ts: (0, 0),
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    fn push(&self, item: TapQueuedItem) {
        let mut q = lock_unpoisoned(&self.inner);
        if q.closed {
            return;
        }
        let item_bytes = item.estimated_bytes;
        if q.items.len() >= TAP_QUEUE_CAP
            || (!q.items.is_empty() && q.queued_bytes.saturating_add(item_bytes) > TAP_QUEUE_MAX_BYTES)
        {
            q.trailing_dropped = q.trailing_dropped.saturating_add(1);
            q.last_dropped_ts = (item.ts_unix_ms, item.mono_us);
            return;
        }
        let dropped_before = std::mem::take(&mut q.trailing_dropped);
        q.queued_bytes = q.queued_bytes.saturating_add(item_bytes);
        q.items.push_back((dropped_before, item));
        drop(q);
        self.notify.notify_one();
    }

    fn close(&self) {
        let mut q = lock_unpoisoned(&self.inner);
        q.closed = true;
        drop(q);
        self.notify.notify_waiters();
    }
}

struct SubscriberEntry {
    id: u64,
    filter: ObserveFilter,
    queue: Arc<SubQueue>,
}

struct TapHubState {
    next_seq: u64,
    next_sub_id: u64,
    subscribers: Vec<SubscriberEntry>,
}

struct TapHubInner {
    subscriber_count: AtomicUsize,
    start_instant: Instant,
    state: Mutex<TapHubState>,
}

#[derive(Clone)]
pub struct TapHub {
    inner: Arc<TapHubInner>,
}

impl Default for TapHub {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Ep0ReplyTap<'a> {
    pub tx_id: Option<u64>,
    pub request_id: u32,
    pub ep_addr: Option<u8>,
    pub action: Ep0ReplyKind,
    pub zero: bool,
    pub data: &'a [u8],
    pub accepted: bool,
    pub error: Option<String>,
}

pub struct Ep0CompleteTap {
    pub tx_id: u64,
    pub setup: SetupPacket,
    pub outcome: Ep0Outcome,
    pub zero: bool,
    pub in_data: Option<Arc<[u8]>>,
    pub kept_len: usize,
    pub data_len: u32,
    pub truncated: bool,
    pub error: Option<String>,
}

pub struct CommandResultTap {
    pub command: &'static str,
    pub request_id: Option<u32>,
    pub ep_addr: Option<u8>,
    pub ok: bool,
    pub error_code: Option<ErrorCode>,
    pub message: Option<String>,
    pub warnings: Vec<String>,
}

pub struct ConfigureCommandTap<'a> {
    pub profile_name: &'a str,
    pub attach: bool,
    pub speed: UsbSpeed,
    pub disconnect_policy: DisconnectPolicy,
    pub num_configs: u32,
    pub num_rules: u32,
}

impl TapHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TapHubInner {
                subscriber_count: AtomicUsize::new(0),
                start_instant: Instant::now(),
                state: Mutex::new(TapHubState {
                    next_seq: 1,
                    next_sub_id: 1,
                    subscribers: Vec::new(),
                }),
            }),
        }
    }

    pub fn has_subscribers(&self) -> bool {
        self.inner.subscriber_count.load(Ordering::Acquire) > 0
    }

    pub fn subscriber_count(&self) -> usize {
        self.inner.subscriber_count.load(Ordering::Acquire)
    }

    #[allow(clippy::result_unit_err)]
    pub fn try_subscribe(&self, filter: ObserveFilter) -> Result<TapSubscription, ()> {
        let queue = Arc::new(SubQueue::new());
        let id = {
            let mut state = lock_unpoisoned(&self.inner.state);
            if state.subscribers.len() >= TAP_MAX_SUBSCRIBERS {
                return Err(());
            }
            let id = state.next_sub_id;
            state.next_sub_id = state.next_sub_id.wrapping_add(1);
            state.subscribers.push(SubscriberEntry {
                id,
                filter,
                queue: Arc::clone(&queue),
            });
            self.inner
                .subscriber_count
                .store(state.subscribers.len(), Ordering::Release);
            id
        };
        Ok(TapSubscription {
            hub: self.clone(),
            id,
            queue,
            pending_item: None,
        })
    }

    fn now_timestamps(&self) -> (u64, u64) {
        let mono_us = self
            .inner
            .start_instant
            .elapsed()
            .as_micros()
            .min(u64::MAX as u128) as u64;
        (unix_ms_now(), mono_us)
    }

    fn publish(&self, event: TapEventData) {
        if !self.has_subscribers() {
            return;
        }
        let mut state = lock_unpoisoned(&self.inner.state);
        if state.subscribers.is_empty() {
            return;
        }
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        if state.next_seq == 0 {
            state.next_seq = 1;
        }
        let (ts_unix_ms, mono_us) = self.now_timestamps();

        for sub in &state.subscribers {
            if !event.matches(&sub.filter) {
                continue;
            }
            let filtered = event.for_filter(&sub.filter);
            let estimated_bytes = filtered.estimated_bytes();
            sub.queue.push(TapQueuedItem {
                seq,
                ts_unix_ms,
                mono_us,
                estimated_bytes,
                data: filtered,
            });
        }
    }

    pub fn emit_bus(&self, event: &BusEvent) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Bus(TapBusEventData::from_bus_event(event)));
    }

    pub fn emit_ep0_setup(
        &self,
        tx_id: u64,
        setup: SetupPacket,
        source: Ep0Source,
        action: Ep0SetupAction,
    ) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Ep0Setup {
            tx_id,
            setup,
            source,
            action,
        });
    }

    pub fn emit_ep0_forwarded(
        &self,
        tx_id: u64,
        request_id: u32,
        expect_reply: bool,
        timeout_ms: u32,
        setup: SetupPacket,
        data: &[u8],
    ) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Ep0Forwarded {
            tx_id,
            request_id,
            expect_reply,
            timeout_ms,
            setup,
            data: SharedBytes::from_slice(data),
        });
    }

    pub fn emit_ep0_reply(&self, reply: Ep0ReplyTap<'_>) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Ep0Reply {
            tx_id: reply.tx_id,
            request_id: reply.request_id,
            ep_addr: reply.ep_addr,
            action: reply.action,
            zero: reply.zero,
            data: SharedBytes::from_slice(reply.data),
            accepted: reply.accepted,
            error: reply
                .error
                .map(|e| truncate_tap_string(&e, MAX_TAP_STRING_BYTES)),
        });
    }

    pub fn emit_ep0_complete(&self, complete: Ep0CompleteTap) {
        if !self.has_subscribers() {
            return;
        }
        let data = SharedBytes::from_optional_arc_prefix(
            complete.in_data,
            complete.kept_len,
            complete.data_len,
            complete.truncated,
        );
        self.publish(TapEventData::Ep0Complete {
            tx_id: complete.tx_id,
            setup: complete.setup,
            outcome: complete.outcome,
            zero: complete.zero,
            data,
            error: complete
                .error
                .map(|e| truncate_tap_string(&e, MAX_TAP_STRING_BYTES)),
        });
    }

    pub fn emit_ep0_complete_read(
        &self,
        tx_id: u64,
        setup: SetupPacket,
        outcome: Ep0Outcome,
        data: &[u8],
        error: Option<String>,
    ) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Ep0Complete {
            tx_id,
            setup,
            outcome,
            zero: false,
            data: SharedBytes::from_slice(data),
            error: error.map(|e| truncate_tap_string(&e, MAX_TAP_STRING_BYTES)),
        });
    }

    pub fn emit_ep_in_submit(&self, ep_addr: u8, request_id: u32, zero: bool, data: &[u8]) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::EpInSubmit {
            ep_addr,
            request_id,
            zero,
            data: SharedBytes::from_slice(data),
        });
    }

    pub fn emit_ep_in_complete(
        &self,
        ep_addr: u8,
        request_id: u32,
        ok: bool,
        bytes_written: u32,
        error: Option<String>,
    ) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::EpInComplete {
            ep_addr,
            request_id,
            ok,
            bytes_written,
            error: error.map(|e| truncate_tap_string(&e, MAX_TAP_STRING_BYTES)),
        });
    }

    pub fn emit_ep_out(&self, ep_addr: u8, data: &[u8]) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::EpOutData {
            ep_addr,
            data: SharedBytes::from_slice(data),
        });
    }

    pub fn emit_command_configure(&self, request_id: Option<u32>, detail: ConfigureCommandTap<'_>) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Command {
            command: "configure".to_owned(),
            request_id,
            detail: TapCommandDetailData::Configure {
                profile_name: truncate_tap_string(detail.profile_name, MAX_TAP_STRING_BYTES),
                attach: detail.attach,
                speed: detail.speed,
                disconnect_policy: detail.disconnect_policy,
                num_configs: detail.num_configs,
                num_rules: detail.num_rules,
            },
        });
    }

    pub fn emit_command_update_buffer(&self, request_id: Option<u32>, buffer_id: &str, data: &[u8]) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Command {
            command: "update_buffer".to_owned(),
            request_id,
            detail: TapCommandDetailData::UpdateBuffer {
                buffer_id: truncate_tap_string(buffer_id, MAX_TAP_STRING_BYTES),
                data: SharedBytes::from_slice(data),
            },
        });
    }

    pub fn emit_command_endpoint(&self, command: &'static str, request_id: Option<u32>, ep_addr: u8) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Command {
            command: command.to_owned(),
            request_id,
            detail: TapCommandDetailData::Endpoint { ep_addr },
        });
    }

    pub fn emit_command_simple(&self, command: &'static str, request_id: Option<u32>) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::Command {
            command: command.to_owned(),
            request_id,
            detail: TapCommandDetailData::None,
        });
    }

    pub fn emit_command_result(&self, result: CommandResultTap) {
        if !self.has_subscribers() {
            return;
        }
        self.publish(TapEventData::CommandResult {
            command: result.command.to_owned(),
            request_id: result.request_id,
            ep_addr: result.ep_addr,
            ok: result.ok,
            error_code: result.error_code,
            message: result
                .message
                .map(|m| truncate_tap_string(&m, MAX_TAP_STRING_BYTES)),
            warnings: result
                .warnings
                .into_iter()
                .map(|w| truncate_tap_string(&w, MAX_TAP_STRING_BYTES))
                .collect(),
        });
    }

    fn remove_subscriber(&self, id: u64) {
        let mut state = lock_unpoisoned(&self.inner.state);
        state.subscribers.retain(|sub| sub.id != id);
        self.inner
            .subscriber_count
            .store(state.subscribers.len(), Ordering::Release);
    }
}

pub struct TapSubscription {
    hub: TapHub,
    id: u64,
    queue: Arc<SubQueue>,
    pending_item: Option<TapRecord>,
}

impl TapSubscription {
    /// Cancel-safely waits for the next tap record or synthesized `dropped` notice.
    pub async fn recv(&mut self) -> Option<TapRecord> {
        if let Some(record) = self.pending_item.take() {
            return Some(record);
        }
        loop {
            let mut notified = pin!(self.queue.notify.notified());
            notified.as_mut().enable();
            if let Some(result) = try_pop_next(&self.queue, &mut self.pending_item) {
                return result;
            }
            notified.await;
        }
    }
}

fn try_pop_next(queue: &SubQueue, pending_item: &mut Option<TapRecord>) -> Option<Option<TapRecord>> {
    let mut q = lock_unpoisoned(&queue.inner);
    if let Some((dropped_before, item)) = q.items.pop_front() {
        q.queued_bytes = q.queued_bytes.saturating_sub(item.estimated_bytes);
        drop(q);
        if dropped_before > 0 {
            let ts_unix_ms = item.ts_unix_ms;
            let mono_us = item.mono_us;
            *pending_item = Some(item.into_record());
            return Some(Some(TapRecord {
                seq: 0,
                ts_unix_ms,
                mono_us,
                payload: TapPayload::Dropped {
                    count: dropped_before,
                },
            }));
        }
        return Some(Some(item.into_record()));
    }
    if q.trailing_dropped > 0 {
        let count = std::mem::take(&mut q.trailing_dropped);
        let (ts_unix_ms, mono_us) = q.last_dropped_ts;
        return Some(Some(TapRecord {
            seq: 0,
            ts_unix_ms,
            mono_us,
            payload: TapPayload::Dropped { count },
        }));
    }
    if q.closed {
        return Some(None);
    }
    None
}

impl Drop for TapSubscription {
    fn drop(&mut self) {
        self.queue.close();
        self.hub.remove_subscriber(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_bytes_drops_arc_when_include_payload_false_and_copies_prefix_when_capped() {
        let raw = vec![0xAA; 1024];
        let shared = SharedBytes::from_slice(&raw);
        let BytesSource::Shared(arc) = &shared.source else {
            panic!("expected Shared source");
        };
        assert_eq!(Arc::strong_count(arc), 1);

        let metadata_only = ObserveFilter {
            include_payload: false,
            ..ObserveFilter::default()
        };
        let stripped = shared.for_filter(&metadata_only);
        assert_eq!(Arc::strong_count(arc), 1);
        assert!(matches!(stripped.source, BytesSource::Empty));
        assert_eq!(stripped.original_len, 1024);
        assert!(stripped.truncated);

        let capped = ObserveFilter {
            max_payload_bytes: Some(16),
            ..ObserveFilter::default()
        };
        let prefix = shared.for_filter(&capped);
        assert_eq!(Arc::strong_count(arc), 1);
        assert!(matches!(prefix.source, BytesSource::Inline(_)));
        assert_eq!(prefix.source.len(), 16);
        assert_eq!(prefix.original_len, 1024);
        assert!(prefix.truncated);

        let full = shared.for_filter(&ObserveFilter::default());
        assert_eq!(Arc::strong_count(arc), 2);
        assert!(!full.truncated);
        assert_eq!(full.original_len, 1024);
    }

    #[tokio::test]
    async fn subscriber_cap_and_drop_decrement_count() {
        let hub = TapHub::new();
        let mut subs = Vec::new();
        for _ in 0..TAP_MAX_SUBSCRIBERS {
            subs.push(hub.try_subscribe(ObserveFilter::default()).unwrap());
        }
        assert_eq!(hub.subscriber_count(), TAP_MAX_SUBSCRIBERS);
        assert!(hub.try_subscribe(ObserveFilter::default()).is_err());

        subs.pop();
        assert_eq!(hub.subscriber_count(), TAP_MAX_SUBSCRIBERS - 1);
        let _replacement = hub.try_subscribe(ObserveFilter::default()).unwrap();
        assert_eq!(hub.subscriber_count(), TAP_MAX_SUBSCRIBERS);

        drop(_replacement);
        drop(subs);
        assert_eq!(hub.subscriber_count(), 0);
        assert!(!hub.has_subscribers());
    }

    #[tokio::test]
    async fn queue_overflow_reports_trailing_dropped_without_consuming_global_seq() {
        let hub = TapHub::new();
        let mut slow = hub.try_subscribe(ObserveFilter::default()).unwrap();
        let mut fast = hub.try_subscribe(ObserveFilter::default()).unwrap();

        let total = TAP_QUEUE_CAP + 5;
        for i in 0..total {
            hub.emit_ep_out(0x02, &[i as u8]);
            if i < TAP_QUEUE_CAP {
                let rec = fast.recv().await.unwrap();
                assert_eq!(rec.seq, (i + 1) as u64);
            }
        }
        for i in TAP_QUEUE_CAP..total {
            let rec = fast.recv().await.unwrap();
            assert_eq!(rec.seq, (i + 1) as u64);
        }

        // Slow subscriber kept the first 512 items and dropped the trailing 5.
        for i in 0..TAP_QUEUE_CAP {
            let rec = slow.recv().await.unwrap();
            assert_eq!(rec.seq, (i + 1) as u64);
        }
        let dropped = slow.recv().await.unwrap();
        assert_eq!(dropped.seq, 0);
        assert_eq!(dropped.payload, TapPayload::Dropped { count: 5 });

        // Subsequent item keeps monotonic global seq without skipping for drops.
        hub.emit_ep_out(0x02, &[0xFF]);
        let next_fast = fast.recv().await.unwrap();
        let next_slow = slow.recv().await.unwrap();
        assert_eq!(next_fast.seq, (total + 1) as u64);
        assert_eq!(next_slow.seq, (total + 1) as u64);
        assert!(next_slow.mono_us >= dropped.mono_us);
    }

    #[tokio::test]
    async fn byte_budget_overflow_and_dropped_before_pending_item_preserve_monotonicity() {
        let hub = TapHub::new();
        let mut sub = hub.try_subscribe(ObserveFilter::default()).unwrap();

        // Queue accepts one large item while empty even if it exceeds TAP_QUEUE_MAX_BYTES.
        let oversized = vec![0xBB; MAX_TAP_PAYLOAD_BYTES];
        sub.queue.push(TapQueuedItem {
            seq: 1,
            ts_unix_ms: 1000,
            mono_us: 100,
            estimated_bytes: TAP_QUEUE_MAX_BYTES + 1,
            data: TapEventData::EpOutData {
                ep_addr: 0x02,
                data: SharedBytes::from_slice(&oversized),
            },
        });
        let first = sub.recv().await.unwrap();
        assert_eq!(first.seq, 1);

        // Fill by byte budget, then overflow with a timestamp strictly earlier than a later reader poll.
        let chunk_bytes = 60 * 1024;
        let items_to_fill = TAP_QUEUE_MAX_BYTES / chunk_bytes;
        for i in 0..items_to_fill {
            sub.queue.push(TapQueuedItem {
                seq: (i + 2) as u64,
                ts_unix_ms: 1000,
                mono_us: 200 + i as u64,
                estimated_bytes: chunk_bytes,
                data: TapEventData::EpOutData {
                    ep_addr: 0x02,
                    data: SharedBytes::from_slice(&[i as u8]),
                },
            });
        }
        let drop_ts = 500u64;
        sub.queue.push(TapQueuedItem {
            seq: 900,
            ts_unix_ms: 1001,
            mono_us: drop_ts,
            estimated_bytes: chunk_bytes,
            data: TapEventData::EpOutData {
                ep_addr: 0x02,
                data: SharedBytes::from_slice(&[0xEE]),
            },
        });

        // Drain queued items and confirm tail Dropped uses the dropped item's timestamp.
        let mut last_mono = 0;
        for _ in 0..items_to_fill {
            let rec = sub.recv().await.unwrap();
            assert!(rec.mono_us >= last_mono);
            last_mono = rec.mono_us;
        }
        let tail_dropped = sub.recv().await.unwrap();
        assert_eq!(tail_dropped.seq, 0);
        assert_eq!(tail_dropped.mono_us, drop_ts);
        assert_eq!(tail_dropped.payload, TapPayload::Dropped { count: 1 });

        // Test dropped_before + pending_item delivery and cancel safety.
        sub.queue.push(TapQueuedItem {
            seq: 901,
            ts_unix_ms: 1002,
            mono_us: 600,
            estimated_bytes: TAP_QUEUE_MAX_BYTES,
            data: TapEventData::EpOutData {
                ep_addr: 0x02,
                data: SharedBytes::from_slice(&[0x01]),
            },
        });
        sub.queue.push(TapQueuedItem {
            seq: 902,
            ts_unix_ms: 1002,
            mono_us: 601,
            estimated_bytes: 512,
            data: TapEventData::EpOutData {
                ep_addr: 0x02,
                data: SharedBytes::from_slice(&[0x02]),
            },
        });
        let _ = sub.recv().await.unwrap();
        sub.queue.push(TapQueuedItem {
            seq: 903,
            ts_unix_ms: 1003,
            mono_us: 602,
            estimated_bytes: 512,
            data: TapEventData::EpOutData {
                ep_addr: 0x02,
                data: SharedBytes::from_slice(&[0x03]),
            },
        });
        let gap = sub.recv().await.unwrap();
        assert_eq!(gap.seq, 0);
        assert_eq!(gap.mono_us, 602);
        assert_eq!(gap.payload, TapPayload::Dropped { count: 1 });

        // Simulate cancellation before reading pending_item; next recv() must still yield seq 903.
        let resumed = tokio::select! {
            biased;
            r = sub.recv() => r.unwrap(),
            _ = std::future::pending::<()>() => unreachable!(),
        };
        assert_eq!(resumed.seq, 903);
        assert_eq!(resumed.mono_us, 602);
    }

    #[test]
    fn connect_estimated_bytes_includes_hw_name() {
        let ep = fake_usbd_protocol::ResolvedEndpoint {
            ep_addr: 0x81,
            config_value: 1,
            interface: 0,
            alt_setting: 0,
            transfer: fake_usbd_protocol::EpTransfer::Interrupt,
            max_packet_size: 8,
            hw_name: "ep1in-bulk".to_owned(),
            halted: false,
            wedged: false,
        };
        let ev = TapBusEventData::from_bus_event(&BusEvent::Connect {
            resolved_endpoints: vec![ep],
        });
        assert_eq!(ev.estimated_bytes(), 64 + "ep1in-bulk".len());
    }
}
