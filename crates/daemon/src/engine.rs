use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use fake_usbd_protocol::{
    BinaryFrame, BusEvent, CompiledDescriptors, DeviceProfile, DeviceState, DisconnectPolicy,
    Ep0Outcome, Ep0ReplyKind, Ep0SetupAction, Ep0Source, ErrorCode, FallbackAction,
    MAX_EP_IN_PAYLOAD_BYTES, MAX_EP_IN_QUEUE_BYTES, MAX_EP_IN_QUEUE_ITEMS,
    MAX_TAP_PAYLOAD_BYTES, MAX_TOTAL_IN_QUEUE_ITEMS, RECONNECT_SETTLE_MS, ServerMessage,
    SetupPacket, USB_DIR_IN, UsbSpeed,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Instant, Sleep};

use crate::allocator::{self, ResolvedEndpointPlan};
use crate::backend::{BackendError, EpInfo, GadgetSession, RawUsbEvent, UdcEntry, UsbBackend};
use crate::clock::Clock;
use crate::router::{self, Ep0Action, RouteDecision, RouterState};
use crate::tap::{CommandResultTap, ConfigureCommandTap, Ep0CompleteTap, Ep0ReplyTap, TapHub};
use crate::workers::{
    Ep0Cmd, Ep0Done, Ep0Result, Ep0Worker, EpWorker, EventMsg, EventReader, IN_DONE_CHANNEL_CAP,
    InDone, InWriteJob, OutPacketReceiver, OutRegistry,
};

pub const CMD_CHANNEL_CAP: usize = 256;
pub const URGENT_CHANNEL_CAP: usize = 256;
pub const LANE1_CHANNEL_CAP: usize = 512;
const BUFFER_WRITTEN_MIN_CAPACITY: usize = 64;
const BUFFER_WRITTEN_MAX_PREVIEW_BYTES: usize = 256;
const DEFERRED_CONTROL_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Debug)]
pub enum Lane1Item {
    Json(ServerMessage),
    Binary(Vec<u8>),
}

#[derive(Debug)]
pub enum EngineCmd {
    ListUdcs {
        controller_id: u64,
        request_id: Option<u32>,
    },
    GetStatus {
        controller_id: u64,
        request_id: Option<u32>,
    },
    Configure {
        controller_id: u64,
        request_id: Option<u32>,
        profile: Box<DeviceProfile>,
        attach: bool,
    },
    Attach {
        controller_id: u64,
        request_id: Option<u32>,
    },
    Detach {
        controller_id: u64,
        request_id: Option<u32>,
    },
    UpdateBuffer {
        controller_id: u64,
        request_id: Option<u32>,
        buffer_id: String,
        data: Vec<u8>,
    },
    EpSetHalt {
        controller_id: u64,
        request_id: Option<u32>,
        ep_addr: u8,
    },
    EpClearHalt {
        controller_id: u64,
        request_id: Option<u32>,
        ep_addr: u8,
    },
    EpSetWedge {
        controller_id: u64,
        request_id: Option<u32>,
        ep_addr: u8,
    },
    EpInData {
        controller_id: u64,
        ep_addr: u8,
        request_id: u32,
        zero: bool,
        data: Vec<u8>,
    },
    StartupAttach {
        reply: oneshot::Sender<Result<(), (ErrorCode, String)>>,
    },
}

#[derive(Debug)]
pub enum UrgentCmd {
    ControllerConnected {
        controller_id: u64,
        lane1_tx: mpsc::Sender<Lane1Item>,
        permit: OwnedSemaphorePermit,
    },
    ControllerDisconnected {
        controller_id: u64,
    },
    Ep0Response {
        controller_id: u64,
        request_id: u32,
        action: fake_usbd_protocol::Ep0ReplyAction,
    },
    Ep0InData {
        controller_id: u64,
        request_id: u32,
        zero: bool,
        data: Vec<u8>,
    },
    Shutdown {
        done: oneshot::Sender<()>,
    },
}

pub struct EngineConfig {
    pub backend: Arc<dyn UsbBackend>,
    pub default_udc_driver: Option<String>,
    pub default_udc_device: Option<String>,
    pub startup_profile: Option<(DeviceProfile, CompiledDescriptors, Vec<String>)>,
    pub clock: Clock,
}

#[derive(Clone)]
pub struct EngineHandles {
    pub backend: Arc<dyn UsbBackend>,
    pub cmd_tx: mpsc::Sender<EngineCmd>,
    pub urgent_tx: mpsc::Sender<UrgentCmd>,
    pub status_rx: watch::Receiver<fake_usbd_protocol::DaemonStatus>,
    pub controller_sem: Arc<Semaphore>,
    pub out_rx: OutPacketReceiver,
    pub tap: TapHub,
    next_controller_id: Arc<AtomicU64>,
    controller_connected: Arc<AtomicBool>,
}

impl EngineHandles {
    pub fn alloc_controller_id(&self) -> u64 {
        self.next_controller_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns whether `active_controller` is currently registered.
    /// Not cleared by `evict_controller` until `ControllerDisconnected` runs.
    pub fn is_controller_connected(&self) -> bool {
        self.controller_connected.load(Ordering::Acquire)
    }

    pub async fn attach_startup(&self) -> Result<(), (ErrorCode, String)> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(EngineCmd::StartupAttach { reply: tx })
            .await
            .map_err(|_| (ErrorCode::BackendError, "engine task stopped".to_owned()))?;
        rx.await
            .map_err(|_| (ErrorCode::BackendError, "engine dropped attach reply".to_owned()))?
    }
}

pub fn spawn(config: EngineConfig) -> (EngineHandles, tokio::task::JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
    let (urgent_tx, urgent_rx) = mpsc::channel(URGENT_CHANNEL_CAP);
    let out_registry = OutRegistry::new();
    let out_rx = out_registry.receiver();
    let controller_sem = Arc::new(Semaphore::new(1));
    let tap = TapHub::new();
    let backend = Arc::clone(&config.backend);

    let (state, initial_status) = match config.startup_profile {
        Some((profile, compiled, _warnings)) => {
            let router = RouterState::new(&profile);
            let status = fake_usbd_protocol::DaemonStatus {
                state: DeviceState::Configured,
                active_profile: Some(profile.name.clone()),
                active_config: None,
                active_alt_settings: BTreeMap::new(),
                disconnect_policy: profile.disconnect_policy,
                resolved_endpoints: Vec::new(),
                error: None,
            };
            (
                EngineState {
                    device_state: DeviceState::Configured,
                    loaded_profile: Some(LoadedProfile { profile, compiled }),
                    router,
                    status_error: None,
                },
                status,
            )
        }
        None => (
            EngineState {
                device_state: DeviceState::Idle,
                loaded_profile: None,
                router: RouterState::new(&empty_placeholder_profile()),
                status_error: None,
            },
            fake_usbd_protocol::DaemonStatus::default(),
        ),
    };

    let (status_tx, status_rx) = watch::channel(initial_status);
    let controller_connected = Arc::new(AtomicBool::new(false));

    let engine = Engine::new(EngineInit {
        backend: config.backend,
        clock: config.clock,
        default_udc_driver: config.default_udc_driver,
        default_udc_device: config.default_udc_device,
        cmd_rx,
        urgent_rx,
        status_tx,
        out_registry,
        tap: tap.clone(),
        state,
        controller_connected: Arc::clone(&controller_connected),
    });

    let task = tokio::spawn(engine.run());

    let handles = EngineHandles {
        backend,
        cmd_tx,
        urgent_tx,
        status_rx,
        controller_sem,
        out_rx,
        tap,
        next_controller_id: Arc::new(AtomicU64::new(1)),
        controller_connected,
    };

    (handles, task)
}

struct LoadedProfile {
    profile: DeviceProfile,
    compiled: CompiledDescriptors,
}

struct EngineState {
    device_state: DeviceState,
    loaded_profile: Option<LoadedProfile>,
    router: RouterState,
    status_error: Option<String>,
}

impl EngineState {
    fn disconnect_policy(&self) -> DisconnectPolicy {
        self.loaded_profile
            .as_ref()
            .map_or(DisconnectPolicy::Detach, |p| p.profile.disconnect_policy)
    }

    fn snapshot(&self) -> fake_usbd_protocol::DaemonStatus {
        let active_config = if self.router.active_config() == 0 {
            None
        } else {
            Some(self.router.active_config())
        };
        fake_usbd_protocol::DaemonStatus {
            state: self.device_state,
            active_profile: self.loaded_profile.as_ref().map(|p| p.profile.name.clone()),
            active_config,
            active_alt_settings: self.router.alt_settings().clone(),
            disconnect_policy: self.disconnect_policy(),
            resolved_endpoints: self.router.snapshot_endpoints(),
            error: self.status_error.clone(),
        }
    }
}

struct ActiveSession {
    session: Arc<dyn GadgetSession>,
    eps_info: Vec<EpInfo>,
    event_reader: EventReader,
    event_rx: mpsc::Receiver<EventMsg>,
    ep0_worker: Ep0Worker,
    ep0_done_rx: mpsc::UnboundedReceiver<Ep0Done>,
    in_done_tx: mpsc::Sender<InDone>,
    in_done_rx: mpsc::Receiver<InDone>,
    workers: BTreeMap<u8, EpWorker>,
}

struct ControllerSlot {
    id: u64,
    lane1_tx: Option<mpsc::Sender<Lane1Item>>,
    permit: OwnedSemaphorePermit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ep0State {
    Idle,
    AwaitingDecision(u64),
    InFlight {
        setup_gen: u64,
        stale: bool,
        is_cleanup: bool,
    },
}

struct PendingForward {
    request_id: u32,
    setup_gen: u64,
    setup: SetupPacket,
    fallback: FallbackAction,
    deadline: Instant,
}

struct ActiveEp0Trace {
    tx_id: u64,
    setup_gen: u64,
    setup: SetupPacket,
    zero: bool,
    in_data: Option<Arc<[u8]>>,
}

enum PendingEp0Commit {
    BufferWrite {
        setup_gen: u64,
        buffer_id: String,
        setup: SetupPacket,
        notify_on_write: bool,
    },
    ForwardNotify {
        setup_gen: u64,
        setup: SetupPacket,
    },
}

#[derive(Default)]
struct TeardownReport {
    any_worker_leak: bool,
    event_leak: bool,
    ep0_leak: bool,
}

impl TeardownReport {
    fn has_leak(&self) -> bool {
        self.any_worker_leak || self.event_leak || self.ep0_leak
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.any_worker_leak {
            parts.push("endpoint worker");
        }
        if self.event_leak {
            parts.push("event_reader");
        }
        if self.ep0_leak {
            parts.push("ep0_worker (UDC remains bound until host reset or reboot)");
        }
        format!("teardown timed out waiting for {}", parts.join(", "))
    }
}

enum DetachKind {
    ExplicitDetach {
        request_id: Option<u32>,
    },
    AutoError {
        code: ErrorCode,
        message: String,
    },
    DisconnectDetach,
    Shutdown {
        done: oneshot::Sender<()>,
    },
    Reconfigure {
        request_id: Option<u32>,
        profile: Box<DeviceProfile>,
        compiled: Box<CompiledDescriptors>,
        warnings: Vec<String>,
        next_udc: Option<UdcEntry>,
        cancel_attach: bool,
    },
    CancelAttach,
}

type OpenedSessionResult = Result<(Arc<dyn GadgetSession>, Vec<EpInfo>), BackendError>;

enum LifecycleOp {
    PrecheckConfigure {
        request_id: Option<u32>,
        profile: Box<DeviceProfile>,
        compiled: Box<CompiledDescriptors>,
        warnings: Vec<String>,
        cancel_attach: bool,
        reply_rx: oneshot::Receiver<Result<UdcEntry, (ErrorCode, String)>>,
    },
    PrecheckAttach {
        request_id: Option<u32>,
        startup_reply: Option<oneshot::Sender<Result<(), (ErrorCode, String)>>>,
        cancel_attach: bool,
        reply_rx: oneshot::Receiver<Result<UdcEntry, (ErrorCode, String)>>,
    },
    Detaching {
        kind: DetachKind,
        reply_rx: oneshot::Receiver<TeardownReport>,
    },
    SettleBeforeOpen {
        request_id: Option<u32>,
        udc: UdcEntry,
        speed: UsbSpeed,
        config_warnings: Option<Vec<String>>,
        cancel_attach: bool,
        sleep_fut: Pin<Box<Sleep>>,
    },
    OpeningSession {
        request_id: Option<u32>,
        config_warnings: Option<Vec<String>>,
        startup_reply: Option<oneshot::Sender<Result<(), (ErrorCode, String)>>>,
        cancel_attach: bool,
        reply_rx: oneshot::Receiver<OpenedSessionResult>,
    },
}

struct SessionOpResult {
    workers: BTreeMap<u8, EpWorker>,
    drained_in_jobs: Vec<(u8, InWriteJob)>,
    outcome: SessionOpOutcome,
}

enum SessionOpOutcome {
    ResetOrDisconnect {
        is_reset: bool,
        leaked: bool,
        vbus_err: Option<BackendError>,
    },
    SetConfiguration {
        setup_gen: u64,
        value: u8,
        hw_names: Vec<(u8, u8, u8, u8, String)>,
        restore_to: Option<(u8, BTreeMap<u8, u8>)>,
        fatal_error: Option<String>,
        leaked: bool,
    },
    SetInterface {
        setup_gen: u64,
        interface: u8,
        alt_setting: u8,
        hw_names: Vec<(u8, u8, u8, u8, String)>,
        restored_alt: Option<u8>,
        reset_to_unconfigured: bool,
        error: Option<String>,
        leaked: bool,
    },
    HostSetHalt {
        setup_gen: u64,
        ep_addr: u8,
        result: Result<(), BackendError>,
    },
    HostClearHalt {
        setup_gen: u64,
        ep_addr: u8,
        result: Result<(), BackendError>,
    },
    ClientEpControl {
        controller_id: u64,
        request_id: Option<u32>,
        ep_addr: u8,
        kind: EpControlKind,
        result: Result<(), BackendError>,
    },
}

#[derive(Clone, Copy, Debug)]
enum EpControlKind {
    SetHalt,
    ClearHalt,
    SetWedge,
}

impl EpControlKind {
    fn command_name(self) -> &'static str {
        match self {
            Self::SetHalt => "ep_set_halt",
            Self::ClearHalt => "ep_clear_halt",
            Self::SetWedge => "ep_set_wedge",
        }
    }
}

struct EngineInit {
    backend: Arc<dyn UsbBackend>,
    clock: Clock,
    default_udc_driver: Option<String>,
    default_udc_device: Option<String>,
    cmd_rx: mpsc::Receiver<EngineCmd>,
    urgent_rx: mpsc::Receiver<UrgentCmd>,
    status_tx: watch::Sender<fake_usbd_protocol::DaemonStatus>,
    out_registry: OutRegistry,
    tap: TapHub,
    state: EngineState,
    controller_connected: Arc<AtomicBool>,
}

struct Engine {
    backend: Arc<dyn UsbBackend>,
    clock: Clock,
    default_udc_driver: Option<String>,
    default_udc_device: Option<String>,
    cmd_rx: mpsc::Receiver<EngineCmd>,
    urgent_rx: mpsc::Receiver<UrgentCmd>,
    status_tx: watch::Sender<fake_usbd_protocol::DaemonStatus>,
    out_registry: OutRegistry,
    tap: TapHub,
    state: EngineState,
    controller_connected: Arc<AtomicBool>,
    active_session: Option<ActiveSession>,
    lifecycle_op: Option<LifecycleOp>,
    session_op: Option<oneshot::Receiver<SessionOpResult>>,
    active_controller: Option<ControllerSlot>,
    disconnected_holding_permit: Option<OwnedSemaphorePermit>,
    pending_disconnect_detach: bool,
    pending_shutdown: Option<oneshot::Sender<()>>,
    ep0_state: Ep0State,
    setup_gen: u64,
    next_ep0_tx_id: u64,
    active_ep0_trace: Option<ActiveEp0Trace>,
    next_ep0_req_id: u32,
    pending_forward: Option<PendingForward>,
    pending_ep0_commit: Option<PendingEp0Commit>,
    deferred_control: Option<SetupPacket>,
    deferred_control_deadline: Option<Instant>,
    global_in_items: usize,
    ep_in_items: BTreeMap<u8, usize>,
    ep_in_bytes: BTreeMap<u8, usize>,
}

impl Engine {
    fn new(init: EngineInit) -> Self {
        Self {
            backend: init.backend,
            clock: init.clock,
            default_udc_driver: init.default_udc_driver,
            default_udc_device: init.default_udc_device,
            cmd_rx: init.cmd_rx,
            urgent_rx: init.urgent_rx,
            status_tx: init.status_tx,
            out_registry: init.out_registry,
            tap: init.tap,
            state: init.state,
            controller_connected: init.controller_connected,
            active_session: None,
            lifecycle_op: None,
            session_op: None,
            active_controller: None,
            disconnected_holding_permit: None,
            pending_disconnect_detach: false,
            pending_shutdown: None,
            ep0_state: Ep0State::Idle,
            setup_gen: 0,
            next_ep0_tx_id: 1,
            active_ep0_trace: None,
            next_ep0_req_id: 1,
            pending_forward: None,
            pending_ep0_commit: None,
            deferred_control: None,
            deferred_control_deadline: None,
            global_in_items: 0,
            ep_in_items: BTreeMap::new(),
            ep_in_bytes: BTreeMap::new(),
        }
    }

    async fn run(self) {
        let connected = Arc::clone(&self.controller_connected);
        self.run_loop().await;
        connected.store(false, Ordering::Release);
    }

    async fn run_loop(mut self) {
        loop {
            if self.pending_shutdown.is_some()
                && self.lifecycle_op.is_none()
                && self.session_op.is_none()
            {
                let done = self.pending_shutdown.take().expect("checked Some");
                if self.active_session.is_some() {
                    self.start_detach(DetachKind::Shutdown { done });
                } else {
                    let _ = done.send(());
                    return;
                }
            }

            if self.pending_disconnect_detach
                && self.lifecycle_op.is_none()
                && self.session_op.is_none()
            {
                self.pending_disconnect_detach = false;
                if self.active_session.is_some() {
                    self.start_detach(DetachKind::DisconnectDetach);
                } else {
                    self.disconnected_holding_permit = None;
                }
            }

            if let Some(LifecycleOp::SettleBeforeOpen {
                cancel_attach: true, ..
            }) = self.lifecycle_op.as_ref()
            {
                let Some(LifecycleOp::SettleBeforeOpen {
                    request_id,
                    config_warnings,
                    ..
                }) = self.lifecycle_op.take()
                else {
                    unreachable!("checked SettleBeforeOpen");
                };
                let command = if config_warnings.is_some() {
                    "configure"
                } else {
                    "attach"
                };
                self.emit_cmd_err(command, request_id, None, None, self.cancel_reason());
                self.state.device_state = DeviceState::Configured;
                self.disconnected_holding_permit = None;
                self.publish_status();
                continue;
            }

            let session_op_active = self.session_op.is_some();
            let lifecycle_op_active = self.lifecycle_op.is_some();
            let has_session = self.active_session.is_some();
            let forward_deadline = self.pending_forward.as_ref().map(|p| p.deadline);
            let deferred_deadline = self.deferred_control_deadline;
            let (ep0_rx_opt, in_rx_opt, ev_rx_opt) = match self.active_session.as_mut() {
                Some(s) => (
                    Some(&mut s.ep0_done_rx),
                    Some(&mut s.in_done_rx),
                    Some(&mut s.event_rx),
                ),
                None => (None, None, None),
            };

            enum Step {
                Ep0Done(Option<Ep0Done>),
                Urgent(Option<UrgentCmd>),
                Lifecycle(LifecycleReady),
                SessionOp(Result<SessionOpResult, oneshot::error::RecvError>),
                InDone(Option<InDone>),
                ForwardTimeout,
                DeferredTimeout,
                Event(Option<EventMsg>),
                Cmd(Option<EngineCmd>),
            }

            let step = tokio::select! {
                biased;

                done = recv_opt_unbounded(ep0_rx_opt) => Step::Ep0Done(done),
                urgent = self.urgent_rx.recv() => Step::Urgent(urgent),
                ready = wait_lifecycle_op(&mut self.lifecycle_op), if lifecycle_op_active => Step::Lifecycle(ready),
                res = wait_session_op(&mut self.session_op), if session_op_active => Step::SessionOp(res),
                in_done = recv_opt_mpsc(in_rx_opt) => Step::InDone(in_done),
                _ = tokio::time::sleep_until(forward_deadline.unwrap_or_else(Instant::now)), if forward_deadline.is_some() => Step::ForwardTimeout,
                _ = tokio::time::sleep_until(deferred_deadline.unwrap_or_else(Instant::now)), if deferred_deadline.is_some() && !session_op_active && !lifecycle_op_active => Step::DeferredTimeout,
                ev = recv_opt_mpsc(ev_rx_opt), if has_session && !session_op_active && !lifecycle_op_active => Step::Event(ev),
                cmd = self.cmd_rx.recv(), if !session_op_active => Step::Cmd(cmd),
            };

            match step {
                Step::Ep0Done(Some(done)) => self.handle_ep0_done(done),
                Step::Ep0Done(None) => {}
                Step::Urgent(Some(cmd)) => {
                    if self.handle_urgent(cmd) {
                        return;
                    }
                }
                Step::Urgent(None) => {
                    self.drain_in_done_events();
                    self.clear_ep0_tracking();
                    if let Some(session) = self.active_session.take() {
                        let _ = spawn_teardown(session, &self.out_registry, &self.tap).await;
                    }
                    return;
                }
                Step::Lifecycle(ready) => {
                    if let Some(op) = self.lifecycle_op.take()
                        && let Some(done) = self.handle_lifecycle_completion(op, ready)
                    {
                        let _ = done.send(());
                        return;
                    }
                }
                Step::SessionOp(res) => {
                    let _ = self.session_op.take();
                    if let Ok(result) = res {
                        self.handle_session_op_done(result);
                    }
                }
                Step::InDone(Some(done)) => self.handle_in_done(done),
                Step::InDone(None) => {}
                Step::ForwardTimeout => self.handle_forward_timeout(),
                Step::DeferredTimeout => self.handle_deferred_control_timeout(),
                Step::Event(Some(msg)) => self.handle_event_msg(msg),
                Step::Event(None) => {}
                Step::Cmd(Some(cmd)) => self.handle_cmd(cmd),
                Step::Cmd(None) => {
                    self.drain_in_done_events();
                    self.clear_ep0_tracking();
                    if let Some(session) = self.active_session.take() {
                        let _ = spawn_teardown(session, &self.out_registry, &self.tap).await;
                    }
                    return;
                }
            }
        }
    }

    fn publish_status(&self) {
        let _ = self.status_tx.send(self.state.snapshot());
    }

    fn is_controller_detached(&self) -> bool {
        self.active_controller
            .as_ref()
            .is_none_or(|c| c.lane1_tx.is_none())
    }

    fn active_controller_id(&self) -> Option<u64> {
        self.active_controller.as_ref().map(|c| c.id)
    }

    fn next_setup_gen(&mut self) -> u64 {
        self.setup_gen = self.setup_gen.wrapping_add(1);
        if self.setup_gen == 0 {
            self.setup_gen = 1;
        }
        self.setup_gen
    }

    fn next_ep0_tx_id(&mut self) -> u64 {
        let id = self.next_ep0_tx_id;
        self.next_ep0_tx_id = self.next_ep0_tx_id.wrapping_add(1);
        if self.next_ep0_tx_id == 0 {
            self.next_ep0_tx_id = 1;
        }
        id
    }

    fn cancel_reason(&self) -> &'static str {
        if self.pending_shutdown.is_some() {
            "cancelled by daemon shutdown"
        } else {
            "cancelled by controller disconnect"
        }
    }

    fn emit_cmd_ok(
        &self,
        command: &'static str,
        request_id: Option<u32>,
        ep_addr: Option<u8>,
        warnings: Vec<String>,
    ) {
        self.tap.emit_command_result(CommandResultTap {
            command,
            request_id,
            ep_addr,
            ok: true,
            error_code: None,
            message: None,
            warnings,
        });
    }

    fn emit_cmd_err(
        &self,
        command: &'static str,
        request_id: Option<u32>,
        ep_addr: Option<u8>,
        error_code: Option<ErrorCode>,
        message: impl Into<String>,
    ) {
        self.tap.emit_command_result(CommandResultTap {
            command,
            request_id,
            ep_addr,
            ok: false,
            error_code,
            message: Some(message.into()),
            warnings: Vec::new(),
        });
    }

    fn emit_deferred_dropped(&mut self, setup: SetupPacket) {
        if !self.tap.has_subscribers() {
            return;
        }
        let tx_id = self.next_ep0_tx_id();
        self.tap.emit_ep0_setup(
            tx_id,
            setup,
            Ep0Source::Unrouted,
            Ep0SetupAction::DeferredDropped,
        );
        self.tap.emit_ep0_complete(Ep0CompleteTap {
            tx_id,
            setup,
            outcome: Ep0Outcome::Stale,
            zero: false,
            in_data: None,
            kept_len: 0,
            data_len: 0,
            truncated: false,
            error: Some("deferred SETUP dropped".to_owned()),
        });
    }

    fn close_active_ep0_trace(&mut self, outcome: Ep0Outcome, error: Option<&str>) {
        if let Some(trace) = self.active_ep0_trace.take() {
            self.tap.emit_ep0_complete(Ep0CompleteTap {
                tx_id: trace.tx_id,
                setup: trace.setup,
                outcome,
                zero: false,
                in_data: None,
                kept_len: 0,
                data_len: 0,
                truncated: false,
                error: error.map(str::to_owned),
            });
        }
    }

    fn emit_ep0_fallback_setup(&self, setup_gen: u64, setup: SetupPacket, action: &Ep0Action) {
        if let Some(trace) = self
            .active_ep0_trace
            .as_ref()
            .filter(|t| t.setup_gen == setup_gen)
        {
            self.tap.emit_ep0_setup(
                trace.tx_id,
                setup,
                Ep0Source::Fallback,
                ep0_setup_action_for_ep0_action(action),
            );
        }
    }

    fn next_ep0_request_id(&mut self) -> u32 {
        let id = self.next_ep0_req_id;
        self.next_ep0_req_id = self.next_ep0_req_id.wrapping_add(1);
        if self.next_ep0_req_id == 0 {
            self.next_ep0_req_id = 1;
        }
        id
    }

    fn send_lane1(&mut self, item: Lane1Item) {
        let Some(ctrl) = self.active_controller.as_mut() else {
            return;
        };
        let Some(tx) = ctrl.lane1_tx.as_ref() else {
            return;
        };
        match tx.try_send(item) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) | Err(mpsc::error::TrySendError::Closed(_)) => {
                self.evict_controller("outbound Lane 1 queue overflow");
            }
        }
    }

    fn send_json(&mut self, msg: ServerMessage) {
        self.send_lane1(Lane1Item::Json(msg));
    }

    fn send_error(&mut self, code: ErrorCode, message: impl Into<String>, request_id: Option<u32>) {
        self.send_json(ServerMessage::Error {
            code,
            message: message.into(),
            request_id,
        });
    }

    fn send_ack(&mut self, request_id: Option<u32>, command: &'static str) {
        self.send_json(ServerMessage::CommandAck {
            request_id,
            command: command.to_owned(),
        });
    }

    fn send_bus_event(&mut self, event: BusEvent) {
        if self.tap.has_subscribers() {
            self.tap.emit_bus(&event);
        }
        self.send_json(ServerMessage::UsbEvent { event });
    }

    fn send_buffer_written(&mut self, event: BusEvent) {
        if self.tap.has_subscribers() {
            self.tap.emit_bus(&event);
        }
        let Some(ctrl) = self.active_controller.as_ref() else {
            return;
        };
        let Some(tx) = ctrl.lane1_tx.as_ref() else {
            return;
        };
        if tx.capacity() > BUFFER_WRITTEN_MIN_CAPACITY {
            let _ = tx.try_send(Lane1Item::Json(ServerMessage::UsbEvent { event }));
        }
    }

    fn evict_controller(&mut self, reason: &str) {
        if let Some(ctrl) = self.active_controller.as_mut()
            && ctrl.lane1_tx.take().is_some()
        {
            tracing::warn!(controller_id = ctrl.id, reason, "evicting controller");
        }
    }

    fn effective_udc_filter(&self, profile: &DeviceProfile) -> (Option<String>, Option<String>) {
        let driver = profile
            .udc_driver
            .clone()
            .or_else(|| self.default_udc_driver.clone());
        let device = profile
            .udc_device
            .clone()
            .or_else(|| self.default_udc_device.clone());
        (driver, device)
    }

    fn spawn_udc_precheck(
        &self,
        profile: &DeviceProfile,
    ) -> oneshot::Receiver<Result<UdcEntry, (ErrorCode, String)>> {
        let backend = Arc::clone(&self.backend);
        let (driver, device) = self.effective_udc_filter(profile);
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let res = backend
                .list_udcs()
                .map_err(|err| (err.to_error_code(), err.to_string()))
                .and_then(|udcs| select_udc(&udcs, driver.as_deref(), device.as_deref()));
            let _ = tx.send(res);
        });
        rx
    }

    fn handle_urgent(&mut self, cmd: UrgentCmd) -> bool {
        match cmd {
            UrgentCmd::ControllerConnected {
                controller_id,
                lane1_tx,
                permit,
            } => {
                self.active_controller = Some(ControllerSlot {
                    id: controller_id,
                    lane1_tx: Some(lane1_tx),
                    permit,
                });
                self.controller_connected.store(true, Ordering::Release);
                // Resume any OUT workers parked during KeepAttached disconnect.
                if let Some(session) = self.active_session.as_ref() {
                    for worker in session.workers.values() {
                        worker.set_client_detached(false);
                    }
                    self.out_registry.notify_waiter();
                }
            }
            UrgentCmd::ControllerDisconnected { controller_id } => {
                let matches = self
                    .active_controller
                    .as_ref()
                    .is_some_and(|c| c.id == controller_id);
                if !matches {
                    return false;
                }
                let ctrl = self.active_controller.take().expect("checked matching");
                drop(ctrl.lane1_tx);

                let policy = self.disconnect_policy_for_disconnect();
                match policy {
                    DisconnectPolicy::KeepAttached => {
                        if let Some(session) = self.active_session.as_ref() {
                            for worker in session.workers.values() {
                                worker.set_client_detached(true);
                            }
                        }
                        self.controller_connected.store(false, Ordering::Release);
                        drop(ctrl.permit);
                        if self.pending_forward.is_some() {
                            self.apply_pending_forward_fallback();
                        }
                    }
                    DisconnectPolicy::Detach => {
                        self.pending_forward = None;
                        if let Some(op) = self.lifecycle_op.as_mut() {
                            self.disconnected_holding_permit = Some(ctrl.permit);
                            match op {
                                LifecycleOp::PrecheckConfigure { cancel_attach, .. }
                                | LifecycleOp::PrecheckAttach { cancel_attach, .. }
                                | LifecycleOp::SettleBeforeOpen { cancel_attach, .. }
                                | LifecycleOp::OpeningSession { cancel_attach, .. } => {
                                    *cancel_attach = true;
                                }
                                LifecycleOp::Detaching { kind, .. } => {
                                    if let DetachKind::Reconfigure { cancel_attach, .. } = kind {
                                        *cancel_attach = true;
                                    }
                                }
                            }
                            self.controller_connected.store(false, Ordering::Release);
                        } else if self.session_op.is_some() {
                            self.disconnected_holding_permit = Some(ctrl.permit);
                            self.pending_disconnect_detach = true;
                            self.controller_connected.store(false, Ordering::Release);
                        } else if self.active_session.is_some() {
                            self.disconnected_holding_permit = Some(ctrl.permit);
                            self.start_detach(DetachKind::DisconnectDetach);
                            self.controller_connected.store(false, Ordering::Release);
                        } else {
                            self.controller_connected.store(false, Ordering::Release);
                            drop(ctrl.permit);
                        }
                    }
                }
            }
            UrgentCmd::Ep0Response {
                controller_id,
                request_id,
                action,
            } => {
                if self.active_controller_id() != Some(controller_id) || self.is_controller_detached()
                {
                    return false;
                }
                self.handle_ep0_response(request_id, action);
            }
            UrgentCmd::Ep0InData {
                controller_id,
                request_id,
                zero,
                data,
            } => {
                if self.active_controller_id() != Some(controller_id) || self.is_controller_detached()
                {
                    return false;
                }
                self.handle_ep0_in_data(request_id, zero, data);
            }
            UrgentCmd::Shutdown { done } => {
                if self.lifecycle_op.is_none() && self.session_op.is_none() {
                    if self.active_session.is_some() {
                        self.start_detach(DetachKind::Shutdown { done });
                    } else {
                        let _ = done.send(());
                        return true;
                    }
                } else {
                    self.pending_shutdown = Some(done);
                    if let Some(op) = self.lifecycle_op.as_mut() {
                        match op {
                            LifecycleOp::PrecheckConfigure { cancel_attach, .. }
                            | LifecycleOp::PrecheckAttach { cancel_attach, .. }
                            | LifecycleOp::SettleBeforeOpen { cancel_attach, .. }
                            | LifecycleOp::OpeningSession { cancel_attach, .. } => {
                                *cancel_attach = true;
                            }
                            LifecycleOp::Detaching { kind, .. } => {
                                if let DetachKind::Reconfigure { cancel_attach, .. } = kind {
                                    *cancel_attach = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        false
    }

    fn disconnect_policy_for_disconnect(&self) -> DisconnectPolicy {
        if self.active_session.is_some() {
            return self.state.disconnect_policy();
        }
        if let Some(op) = self.lifecycle_op.as_ref() {
            match op {
                LifecycleOp::PrecheckConfigure { profile, .. } => return profile.disconnect_policy,
                LifecycleOp::Detaching {
                    kind: DetachKind::Reconfigure { profile, .. },
                    ..
                } => return profile.disconnect_policy,
                _ => {}
            }
        }
        self.state.disconnect_policy()
    }

    fn handle_cmd(&mut self, cmd: EngineCmd) {
        if let Some(controller_id) = cmd_controller_id(&cmd)
            && self.active_controller_id() != Some(controller_id)
        {
            return;
        }
        let _ = emit_cmd_tap(&self.tap, &cmd);

        match cmd {
            EngineCmd::StartupAttach { reply } => {
                let Some(loaded) = self.state.loaded_profile.as_ref() else {
                    let _ = reply.send(Err((
                        ErrorCode::NotConfigured,
                        "no startup profile loaded".to_owned(),
                    )));
                    return;
                };
                self.state.status_error = None;
                let reply_rx = self.spawn_udc_precheck(&loaded.profile);
                self.state.device_state = DeviceState::Attaching;
                self.publish_status();
                self.lifecycle_op = Some(LifecycleOp::PrecheckAttach {
                    request_id: None,
                    startup_reply: Some(reply),
                    cancel_attach: false,
                    reply_rx,
                });
            }
            EngineCmd::ListUdcs { request_id, .. } => {
                let Some(tx) = self
                    .active_controller
                    .as_ref()
                    .and_then(|c| c.lane1_tx.clone())
                else {
                    return;
                };
                let backend = Arc::clone(&self.backend);
                tokio::task::spawn_blocking(move || {
                    let msg = match backend.list_udcs() {
                        Ok(udcs) => ServerMessage::Udcs { request_id, udcs },
                        Err(err) => ServerMessage::Error {
                            code: err.to_error_code(),
                            message: err.to_string(),
                            request_id,
                        },
                    };
                    let _ = tx.try_send(Lane1Item::Json(msg));
                });
            }
            EngineCmd::GetStatus { request_id, .. } => {
                let status = self.state.snapshot();
                self.send_json(ServerMessage::Status { request_id, status });
            }
            EngineCmd::Configure {
                request_id,
                profile,
                attach,
                ..
            } => {
                if self.lifecycle_op.is_some() {
                    let msg = "lifecycle operation in progress";
                    self.emit_cmd_err("configure", request_id, None, Some(ErrorCode::Busy), msg);
                    self.send_error(ErrorCode::Busy, msg, request_id);
                    return;
                }
                let compiled_res = match profile.validate_and_compile() {
                    Ok(res) => res,
                    Err(err) => {
                        let msg = err.to_string();
                        self.emit_cmd_err(
                            "configure",
                            request_id,
                            None,
                            Some(ErrorCode::InvalidProfile),
                            msg.clone(),
                        );
                        self.send_error(ErrorCode::InvalidProfile, msg, request_id);
                        return;
                    }
                };
                let compiled = compiled_res.descriptors;
                let warnings = compiled_res.warnings;

                if attach {
                    let reply_rx = self.spawn_udc_precheck(&profile);
                    if self.active_session.is_none() {
                        self.state.status_error = None;
                        self.state.device_state = DeviceState::Attaching;
                        self.publish_status();
                    }
                    self.lifecycle_op = Some(LifecycleOp::PrecheckConfigure {
                        request_id,
                        profile,
                        compiled: Box::new(compiled),
                        warnings,
                        cancel_attach: false,
                        reply_rx,
                    });
                } else if self.active_session.is_some() {
                    self.start_detach(DetachKind::Reconfigure {
                        request_id,
                        profile,
                        compiled: Box::new(compiled),
                        warnings,
                        next_udc: None,
                        cancel_attach: false,
                    });
                } else {
                    self.load_profile(*profile, compiled);
                    self.state.status_error = None;
                    self.state.device_state = DeviceState::Configured;
                    self.publish_status();
                    self.emit_cmd_ok("configure", request_id, None, warnings.clone());
                    self.send_json(ServerMessage::Configured {
                        request_id,
                        warnings,
                    });
                }
            }
            EngineCmd::Attach { request_id, .. } => {
                if self.lifecycle_op.is_some() {
                    let msg = "lifecycle operation in progress";
                    self.emit_cmd_err("attach", request_id, None, Some(ErrorCode::Busy), msg);
                    self.send_error(ErrorCode::Busy, msg, request_id);
                    return;
                }
                match self.state.device_state {
                    DeviceState::Idle => {
                        let msg = "no profile loaded";
                        self.emit_cmd_err(
                            "attach",
                            request_id,
                            None,
                            Some(ErrorCode::NotConfigured),
                            msg,
                        );
                        self.send_error(ErrorCode::NotConfigured, msg, request_id);
                    }
                    DeviceState::Attached | DeviceState::Suspended => {
                        let msg = "already attached";
                        self.emit_cmd_err(
                            "attach",
                            request_id,
                            None,
                            Some(ErrorCode::InvalidRequest),
                            msg,
                        );
                        self.send_error(ErrorCode::InvalidRequest, msg, request_id);
                    }
                    DeviceState::Attaching | DeviceState::Detaching => {
                        let msg = "lifecycle operation in progress";
                        self.emit_cmd_err("attach", request_id, None, Some(ErrorCode::Busy), msg);
                        self.send_error(ErrorCode::Busy, msg, request_id);
                    }
                    DeviceState::Configured => {
                        let Some(loaded) = self.state.loaded_profile.as_ref() else {
                            let msg = "no profile loaded";
                            self.emit_cmd_err(
                                "attach",
                                request_id,
                                None,
                                Some(ErrorCode::NotConfigured),
                                msg,
                            );
                            self.send_error(ErrorCode::NotConfigured, msg, request_id);
                            return;
                        };
                        self.state.status_error = None;
                        let reply_rx = self.spawn_udc_precheck(&loaded.profile);
                        self.state.device_state = DeviceState::Attaching;
                        self.publish_status();
                        self.lifecycle_op = Some(LifecycleOp::PrecheckAttach {
                            request_id,
                            startup_reply: None,
                            cancel_attach: false,
                            reply_rx,
                        });
                    }
                }
            }
            EngineCmd::Detach { request_id, .. } => {
                if self.lifecycle_op.is_some() {
                    let msg = "lifecycle operation in progress";
                    self.emit_cmd_err("detach", request_id, None, Some(ErrorCode::Busy), msg);
                    self.send_error(ErrorCode::Busy, msg, request_id);
                    return;
                }
                match self.state.device_state {
                    DeviceState::Idle | DeviceState::Configured => {
                        self.emit_cmd_ok("detach", request_id, None, Vec::new());
                        self.send_ack(request_id, "detach");
                    }
                    DeviceState::Attaching | DeviceState::Detaching => {
                        let msg = "lifecycle operation in progress";
                        self.emit_cmd_err("detach", request_id, None, Some(ErrorCode::Busy), msg);
                        self.send_error(ErrorCode::Busy, msg, request_id);
                    }
                    DeviceState::Attached | DeviceState::Suspended => {
                        self.start_detach(DetachKind::ExplicitDetach { request_id });
                    }
                }
            }
            EngineCmd::UpdateBuffer {
                request_id,
                buffer_id,
                data,
                ..
            } => {
                if self.lifecycle_op.is_some() {
                    let msg = "lifecycle operation in progress";
                    self.emit_cmd_err(
                        "update_buffer",
                        request_id,
                        None,
                        Some(ErrorCode::Busy),
                        msg,
                    );
                    self.send_error(ErrorCode::Busy, msg, request_id);
                    return;
                }
                if self.state.device_state == DeviceState::Idle {
                    let msg = "no profile loaded";
                    self.emit_cmd_err(
                        "update_buffer",
                        request_id,
                        None,
                        Some(ErrorCode::NotConfigured),
                        msg,
                    );
                    self.send_error(ErrorCode::NotConfigured, msg, request_id);
                    return;
                }
                match self.state.router.update_buffer(&buffer_id, data) {
                    Ok(()) => {
                        self.emit_cmd_ok("update_buffer", request_id, None, Vec::new());
                        self.send_ack(request_id, "update_buffer");
                    }
                    Err(code) => {
                        let msg = match code {
                            ErrorCode::UnknownBuffer => format!("unknown buffer '{buffer_id}'"),
                            ErrorCode::PayloadTooLarge => {
                                "buffer payload exceeds 4096 bytes".to_owned()
                            }
                            _ => "failed to update buffer".to_owned(),
                        };
                        self.emit_cmd_err("update_buffer", request_id, None, Some(code), msg.clone());
                        self.send_error(code, msg, request_id);
                    }
                }
            }
            EngineCmd::EpSetHalt {
                controller_id,
                request_id,
                ep_addr,
            } => {
                self.handle_client_ep_control(
                    controller_id,
                    request_id,
                    ep_addr,
                    EpControlKind::SetHalt,
                );
            }
            EngineCmd::EpClearHalt {
                controller_id,
                request_id,
                ep_addr,
            } => {
                self.handle_client_ep_control(
                    controller_id,
                    request_id,
                    ep_addr,
                    EpControlKind::ClearHalt,
                );
            }
            EngineCmd::EpSetWedge {
                controller_id,
                request_id,
                ep_addr,
            } => {
                self.handle_client_ep_control(
                    controller_id,
                    request_id,
                    ep_addr,
                    EpControlKind::SetWedge,
                );
            }
            EngineCmd::EpInData {
                controller_id,
                ep_addr,
                request_id,
                zero,
                data,
            } => {
                self.handle_ep_in_data(controller_id, ep_addr, request_id, zero, data);
            }
        }
    }

    fn load_profile(&mut self, profile: DeviceProfile, compiled: CompiledDescriptors) {
        self.state.router = RouterState::new(&profile);
        self.state.loaded_profile = Some(LoadedProfile { profile, compiled });
    }

    fn start_detach(&mut self, kind: DetachKind) {
        self.state.device_state = DeviceState::Detaching;
        self.clear_ep0_tracking();
        self.publish_status();

        self.drain_in_done_events();
        let Some(session) = self.active_session.take() else {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(TeardownReport::default());
            self.lifecycle_op = Some(LifecycleOp::Detaching { kind, reply_rx: rx });
            return;
        };

        self.reset_in_budgets();
        let reply_rx = spawn_teardown(session, &self.out_registry, &self.tap);
        self.lifecycle_op = Some(LifecycleOp::Detaching { kind, reply_rx });
    }

    fn clear_ep0_tracking(&mut self) {
        self.ep0_state = Ep0State::Idle;
        self.pending_forward = None;
        self.pending_ep0_commit = None;
        if let Some(prev) = self.deferred_control.take() {
            self.emit_deferred_dropped(prev);
        }
        self.deferred_control_deadline = None;
        self.close_active_ep0_trace(Ep0Outcome::Stale, Some("cancelled by detach"));
    }

    fn reset_in_budgets(&mut self) {
        self.global_in_items = 0;
        self.ep_in_items.clear();
        self.ep_in_bytes.clear();
    }

    fn account_in_enqueue(&mut self, ep_addr: u8, len: usize) {
        self.global_in_items = self.global_in_items.saturating_add(1);
        *self.ep_in_items.entry(ep_addr).or_insert(0) += 1;
        *self.ep_in_bytes.entry(ep_addr).or_insert(0) += len;
    }

    fn account_in_complete(&mut self, ep_addr: u8, len: usize) {
        self.global_in_items = self.global_in_items.saturating_sub(1);
        if let Some(count) = self.ep_in_items.get_mut(&ep_addr) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.ep_in_items.remove(&ep_addr);
            }
        }
        if let Some(bytes) = self.ep_in_bytes.get_mut(&ep_addr) {
            *bytes = bytes.saturating_sub(len);
            if *bytes == 0 {
                self.ep_in_bytes.remove(&ep_addr);
            }
        }
    }

    fn fail_drained_in_jobs(&mut self, ep_addr: u8, jobs: Vec<InWriteJob>, reason: &str) {
        for job in jobs {
            self.account_in_complete(ep_addr, job.data.len());
            self.tap.emit_ep_in_complete(
                ep_addr,
                job.request_id,
                false,
                0,
                Some(reason.to_owned()),
            );
            if self.active_controller_id() == Some(job.controller_id)
                && !self.is_controller_detached()
            {
                self.send_json(ServerMessage::EpWriteResult {
                    ep_addr,
                    request_id: job.request_id,
                    ok: false,
                    bytes_written: 0,
                    error: Some(reason.to_owned()),
                });
            }
        }
    }

    fn handle_lifecycle_completion(
        &mut self,
        op: LifecycleOp,
        ready: LifecycleReady,
    ) -> Option<oneshot::Sender<()>> {
        match (op, ready) {
            (
                LifecycleOp::PrecheckConfigure {
                    request_id,
                    profile,
                    compiled,
                    warnings,
                    cancel_attach,
                    ..
                },
                LifecycleReady::UdcCheck(res),
            ) => {
                let udc = match res {
                    Ok(udc) => udc,
                    Err((code, msg)) => {
                        if self.active_session.is_none() {
                            self.state.device_state = if self.state.loaded_profile.is_some() {
                                DeviceState::Configured
                            } else {
                                DeviceState::Idle
                            };
                            self.publish_status();
                        }
                        if !cancel_attach && self.pending_shutdown.is_none() {
                            self.emit_cmd_err("configure", request_id, None, Some(code), msg.clone());
                            self.send_error(code, msg, request_id);
                        } else {
                            self.emit_cmd_err(
                                "configure",
                                request_id,
                                None,
                                None,
                                self.cancel_reason(),
                            );
                        }
                        if cancel_attach {
                            self.disconnected_holding_permit = None;
                        }
                        return None;
                    }
                };

                if self.active_session.is_some() {
                    self.start_detach(DetachKind::Reconfigure {
                        request_id,
                        profile,
                        compiled,
                        warnings,
                        next_udc: Some(udc),
                        cancel_attach,
                    });
                    return None;
                }

                let speed = profile.speed;
                self.load_profile(*profile, *compiled);
                self.state.status_error = None;
                if cancel_attach || self.pending_shutdown.is_some() {
                    self.emit_cmd_err(
                        "configure",
                        request_id,
                        None,
                        None,
                        self.cancel_reason(),
                    );
                    self.state.device_state = DeviceState::Configured;
                    self.disconnected_holding_permit = None;
                    self.publish_status();
                    return None;
                }
                self.state.device_state = DeviceState::Attaching;
                self.publish_status();
                self.start_open_session(request_id, udc, speed, Some(warnings), None, false);
                None
            }
            (
                LifecycleOp::PrecheckAttach {
                    request_id,
                    startup_reply,
                    cancel_attach,
                    ..
                },
                LifecycleReady::UdcCheck(res),
            ) => {
                let udc = match res {
                    Ok(udc) => udc,
                    Err((code, msg)) => {
                        self.state.device_state = DeviceState::Configured;
                        self.state.status_error = Some(msg.clone());
                        self.publish_status();
                        if let Some(reply) = startup_reply {
                            let _ = reply.send(Err((code, msg)));
                        } else if !cancel_attach && self.pending_shutdown.is_none() {
                            self.emit_cmd_err("attach", request_id, None, Some(code), msg.clone());
                            self.send_error(code, msg, request_id);
                        } else {
                            self.emit_cmd_err(
                                "attach",
                                request_id,
                                None,
                                None,
                                self.cancel_reason(),
                            );
                        }
                        if cancel_attach {
                            self.disconnected_holding_permit = None;
                        }
                        return None;
                    }
                };
                if cancel_attach || self.pending_shutdown.is_some() {
                    self.state.device_state = DeviceState::Configured;
                    self.disconnected_holding_permit = None;
                    self.publish_status();
                    if let Some(reply) = startup_reply {
                        let _ = reply.send(Err((ErrorCode::BackendError, "attach cancelled".to_owned())));
                    } else {
                        self.emit_cmd_err(
                            "attach",
                            request_id,
                            None,
                            None,
                            self.cancel_reason(),
                        );
                    }
                    return None;
                }
                let speed = self
                    .state
                    .loaded_profile
                    .as_ref()
                    .map_or(UsbSpeed::High, |p| p.profile.speed);
                self.start_open_session(request_id, udc, speed, None, startup_reply, false);
                None
            }
            (LifecycleOp::Detaching { kind, .. }, LifecycleReady::Teardown(report)) => {
                let leak_msg = report.has_leak().then(|| report.describe());

                // Clear active bus state while preserving buffers.
                self.state.router.set_resolved(None);
                self.state.router.apply_reset_or_disconnect();
                self.out_registry.clear();
                self.reset_in_budgets();
                self.clear_ep0_tracking();

                match kind {
                    DetachKind::ExplicitDetach { request_id } => {
                        self.state.device_state = if self.state.loaded_profile.is_some() {
                            DeviceState::Configured
                        } else {
                            DeviceState::Idle
                        };
                        if let Some(msg) = leak_msg {
                            self.state.status_error = Some(msg.clone());
                            self.publish_status();
                            self.emit_cmd_err(
                                "detach",
                                request_id,
                                None,
                                Some(ErrorCode::BackendError),
                                msg.clone(),
                            );
                            self.send_error(ErrorCode::BackendError, msg, request_id);
                        } else {
                            self.publish_status();
                            self.emit_cmd_ok("detach", request_id, None, Vec::new());
                            self.send_ack(request_id, "detach");
                        }
                        None
                    }
                    DetachKind::AutoError { code, message } => {
                        self.state.device_state = if self.state.loaded_profile.is_some() {
                            DeviceState::Configured
                        } else {
                            DeviceState::Idle
                        };
                        let full_msg = match leak_msg {
                            Some(leak) => format!("{message}; {leak}"),
                            None => message,
                        };
                        self.state.status_error = Some(full_msg.clone());
                        self.publish_status();
                        self.send_error(code, full_msg, None);
                        None
                    }
                    DetachKind::DisconnectDetach => {
                        self.state.device_state = if self.state.loaded_profile.is_some() {
                            DeviceState::Configured
                        } else {
                            DeviceState::Idle
                        };
                        if let Some(msg) = leak_msg {
                            self.state.status_error = Some(msg);
                        }
                        self.disconnected_holding_permit = None;
                        self.publish_status();
                        None
                    }
                    DetachKind::CancelAttach => {
                        self.state.device_state = if self.state.loaded_profile.is_some() {
                            DeviceState::Configured
                        } else {
                            DeviceState::Idle
                        };
                        if let Some(msg) = leak_msg {
                            self.state.status_error = Some(msg);
                        }
                        self.disconnected_holding_permit = None;
                        self.publish_status();
                        None
                    }
                    DetachKind::Shutdown { done } => {
                        self.state.device_state = if self.state.loaded_profile.is_some() {
                            DeviceState::Configured
                        } else {
                            DeviceState::Idle
                        };
                        if let Some(msg) = leak_msg {
                            tracing::warn!(error = %msg, "shutdown teardown hit leak");
                        }
                        self.disconnected_holding_permit = None;
                        self.publish_status();
                        Some(done)
                    }
                    DetachKind::Reconfigure {
                        request_id,
                        profile,
                        compiled,
                        warnings,
                        next_udc,
                        cancel_attach,
                    } => {
                        let speed = profile.speed;
                        self.load_profile(*profile, *compiled);
                        self.state.device_state = DeviceState::Configured;

                        if let Some(msg) = leak_msg {
                            self.state.status_error = Some(msg.clone());
                            self.disconnected_holding_permit = None;
                            self.publish_status();
                            if !cancel_attach && self.pending_shutdown.is_none() {
                                self.emit_cmd_err(
                                    "configure",
                                    request_id,
                                    None,
                                    Some(ErrorCode::BackendError),
                                    msg.clone(),
                                );
                                self.send_error(ErrorCode::BackendError, msg, request_id);
                            } else {
                                self.emit_cmd_err(
                                    "configure",
                                    request_id,
                                    None,
                                    None,
                                    self.cancel_reason(),
                                );
                            }
                            return None;
                        }

                        let Some(udc) = next_udc else {
                            self.state.status_error = None;
                            self.publish_status();
                            if !cancel_attach && self.pending_shutdown.is_none() {
                                self.emit_cmd_ok("configure", request_id, None, warnings.clone());
                                self.send_json(ServerMessage::Configured {
                                    request_id,
                                    warnings,
                                });
                            } else {
                                self.emit_cmd_err(
                                    "configure",
                                    request_id,
                                    None,
                                    None,
                                    self.cancel_reason(),
                                );
                            }
                            return None;
                        };

                        if cancel_attach || self.pending_shutdown.is_some() {
                            self.emit_cmd_err(
                                "configure",
                                request_id,
                                None,
                                None,
                                self.cancel_reason(),
                            );
                            self.state.status_error = None;
                            self.disconnected_holding_permit = None;
                            self.publish_status();
                            return None;
                        }

                        self.state.status_error = None;
                        self.state.device_state = DeviceState::Attaching;
                        self.publish_status();
                        let sleep_fut =
                            Box::pin(tokio::time::sleep(Duration::from_millis(RECONNECT_SETTLE_MS)));
                        self.lifecycle_op = Some(LifecycleOp::SettleBeforeOpen {
                            request_id,
                            udc,
                            speed,
                            config_warnings: Some(warnings),
                            cancel_attach: false,
                            sleep_fut,
                        });
                        None
                    }
                }
            }
            (
                LifecycleOp::SettleBeforeOpen {
                    request_id,
                    udc,
                    speed,
                    config_warnings,
                    cancel_attach,
                    ..
                },
                LifecycleReady::Settled,
            ) => {
                if cancel_attach || self.pending_shutdown.is_some() {
                    let command = if config_warnings.is_some() {
                        "configure"
                    } else {
                        "attach"
                    };
                    self.emit_cmd_err(command, request_id, None, None, self.cancel_reason());
                    self.state.device_state = DeviceState::Configured;
                    self.disconnected_holding_permit = None;
                    self.publish_status();
                    return None;
                }
                self.start_open_session(request_id, udc, speed, config_warnings, None, false);
                None
            }
            (
                LifecycleOp::OpeningSession {
                    request_id,
                    config_warnings,
                    startup_reply,
                    cancel_attach,
                    ..
                },
                LifecycleReady::SessionOpened(res),
            ) => {
                let (session, eps_info) = match res {
                    Ok(pair) => pair,
                    Err(err) => {
                        let msg = err.to_string();
                        let code = err.to_error_code();
                        self.state.device_state = DeviceState::Configured;
                        self.state.status_error = Some(msg.clone());
                        self.disconnected_holding_permit = None;
                        self.publish_status();
                        if let Some(reply) = startup_reply {
                            let _ = reply.send(Err((code, msg)));
                        } else {
                            let command = if config_warnings.is_some() {
                                "configure"
                            } else {
                                "attach"
                            };
                            if !cancel_attach && self.pending_shutdown.is_none() {
                                self.emit_cmd_err(command, request_id, None, Some(code), msg.clone());
                                self.send_error(code, msg, request_id);
                            } else {
                                self.emit_cmd_err(
                                    command,
                                    request_id,
                                    None,
                                    None,
                                    self.cancel_reason(),
                                );
                            }
                        }
                        return None;
                    }
                };

                if cancel_attach || self.pending_shutdown.is_some() {
                    let (event_reader, event_rx) = EventReader::spawn(Arc::clone(&session));
                    let (ep0_worker, ep0_done_rx) =
                        Ep0Worker::spawn(Arc::clone(&session), self.clock.clone());
                    let (in_done_tx, in_done_rx) = mpsc::channel(IN_DONE_CHANNEL_CAP);
                    self.active_session = Some(ActiveSession {
                        session,
                        eps_info: Vec::new(),
                        event_reader,
                        event_rx,
                        ep0_worker,
                        ep0_done_rx,
                        in_done_tx,
                        in_done_rx,
                        workers: BTreeMap::new(),
                    });
                    if let Some(reply) = startup_reply {
                        let _ = reply.send(Err((
                            ErrorCode::BackendError,
                            "attach cancelled".to_owned(),
                        )));
                    } else {
                        let command = if config_warnings.is_some() {
                            "configure"
                        } else {
                            "attach"
                        };
                        self.emit_cmd_err(command, request_id, None, None, self.cancel_reason());
                    }
                    self.start_detach(DetachKind::CancelAttach);
                    return None;
                }

                let (event_reader, event_rx) = EventReader::spawn(Arc::clone(&session));
                let (ep0_worker, ep0_done_rx) =
                    Ep0Worker::spawn(Arc::clone(&session), self.clock.clone());
                let (in_done_tx, in_done_rx) = mpsc::channel(IN_DONE_CHANNEL_CAP);

                self.active_session = Some(ActiveSession {
                    session,
                    eps_info,
                    event_reader,
                    event_rx,
                    ep0_worker,
                    ep0_done_rx,
                    in_done_tx,
                    in_done_rx,
                    workers: BTreeMap::new(),
                });
                self.state.device_state = DeviceState::Attached;
                self.state.status_error = None;
                self.publish_status();

                if let Some(reply) = startup_reply {
                    let _ = reply.send(Ok(()));
                } else if let Some(warnings) = config_warnings {
                    self.emit_cmd_ok("configure", request_id, None, warnings.clone());
                    self.send_json(ServerMessage::Configured {
                        request_id,
                        warnings,
                    });
                } else {
                    self.emit_cmd_ok("attach", request_id, None, Vec::new());
                    self.send_ack(request_id, "attach");
                }
                None
            }
            _ => unreachable!("lifecycle completion variant matches active op"),
        }
    }

    fn start_open_session(
        &mut self,
        request_id: Option<u32>,
        udc: UdcEntry,
        speed: UsbSpeed,
        config_warnings: Option<Vec<String>>,
        startup_reply: Option<oneshot::Sender<Result<(), (ErrorCode, String)>>>,
        cancel_attach: bool,
    ) {
        let backend = Arc::clone(&self.backend);
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let res = backend.open_session(&udc, speed).and_then(|session| {
                let eps_info = session.eps_info()?;
                Ok((session, eps_info))
            });
            let _ = tx.send(res);
        });
        self.lifecycle_op = Some(LifecycleOp::OpeningSession {
            request_id,
            config_warnings,
            startup_reply,
            cancel_attach,
            reply_rx: rx,
        });
    }

    fn handle_event_msg(&mut self, msg: EventMsg) {
        if matches!(
            &msg,
            EventMsg::Fatal(_) | EventMsg::Event(RawUsbEvent::Reset | RawUsbEvent::Disconnect)
        ) {
            if let Some(prev) = self.deferred_control.take() {
                self.emit_deferred_dropped(prev);
            }
            self.deferred_control_deadline = None;
        }

        // Strictly prioritize completed EP0 ops before handling any new event.
        while let Some(done) = try_recv_ep0_done(&mut self.active_session) {
            self.handle_ep0_done(done);
        }

        match msg {
            EventMsg::Fatal(err) => {
                let message = format!("event_reader fatal error: {err}");
                tracing::error!(error = %err, "event_reader failed; auto-tearing down session");
                self.start_detach(DetachKind::AutoError {
                    code: ErrorCode::BackendError,
                    message,
                });
            }
            EventMsg::Event(event) => self.handle_usb_event(event),
        }
    }

    fn handle_usb_event(&mut self, event: RawUsbEvent) {
        match event {
            RawUsbEvent::Connect => {
                let Some(loaded) = self.state.loaded_profile.as_ref() else {
                    return;
                };
                let Some(session) = self.active_session.as_ref() else {
                    return;
                };
                match allocator::allocate(&loaded.compiled, &session.eps_info) {
                    Ok(resolved) => {
                        self.state.router.set_resolved(Some(resolved));
                        let resolved_endpoints = self.state.router.snapshot_endpoints();
                        self.publish_status();
                        self.send_bus_event(BusEvent::Connect { resolved_endpoints });
                    }
                    Err(err) => {
                        let message = err.to_string();
                        self.start_detach(DetachKind::AutoError {
                            code: ErrorCode::EndpointAllocationFailed,
                            message,
                        });
                    }
                }
            }
            RawUsbEvent::Suspend => {
                if self.state.device_state == DeviceState::Attached {
                    self.state.device_state = DeviceState::Suspended;
                    self.publish_status();
                }
                self.send_bus_event(BusEvent::Suspend);
            }
            RawUsbEvent::Resume => {
                if self.state.device_state == DeviceState::Suspended {
                    self.state.device_state = DeviceState::Attached;
                    self.publish_status();
                }
                self.send_bus_event(BusEvent::Resume);
            }
            RawUsbEvent::Reset => {
                self.handle_reset_or_disconnect(true);
            }
            RawUsbEvent::Disconnect => {
                self.handle_reset_or_disconnect(false);
            }
            RawUsbEvent::Control(setup) => {
                if self.state.device_state == DeviceState::Suspended {
                    self.state.device_state = DeviceState::Attached;
                    self.publish_status();
                }
                self.handle_control_event(setup);
            }
        }
    }

    fn handle_reset_or_disconnect(&mut self, is_reset: bool) {
        if let Some(prev) = self.deferred_control.take() {
            self.emit_deferred_dropped(prev);
        }
        self.deferred_control_deadline = None;
        self.pending_forward = None;
        self.pending_ep0_commit = None;

        while let Some(done) = try_recv_ep0_done(&mut self.active_session) {
            self.handle_ep0_done(done);
        }

        // Update EP0 state per raw_gadget.c semantics without signaling ep0.
        match self.ep0_state {
            Ep0State::Idle => {}
            Ep0State::AwaitingDecision(setup_gen) => {
                let submitted = self.active_session.as_ref().is_some_and(|s| {
                    s.ep0_worker
                        .submit(Ep0Cmd::CleanupStall { setup_gen })
                        .is_ok()
                });
                self.ep0_state = if submitted {
                    Ep0State::InFlight {
                        setup_gen,
                        stale: true,
                        is_cleanup: true,
                    }
                } else {
                    let reason = if is_reset { "reset" } else { "disconnect" };
                    if self
                        .active_ep0_trace
                        .as_ref()
                        .is_some_and(|t| t.setup_gen == setup_gen)
                    {
                        self.close_active_ep0_trace(Ep0Outcome::Stale, Some(reason));
                    }
                    Ep0State::Idle
                };
            }
            Ep0State::InFlight {
                setup_gen,
                is_cleanup,
                ..
            } => {
                let reclaimed = self
                    .active_session
                    .as_ref()
                    .is_some_and(|s| s.ep0_worker.try_replace_with_cleanup_stall(setup_gen));
                self.ep0_state = Ep0State::InFlight {
                    setup_gen,
                    stale: true,
                    is_cleanup: is_cleanup || reclaimed,
                };
            }
        }

        let Some(active) = self.active_session.as_mut() else {
            return;
        };
        self.out_registry.clear();
        let workers = std::mem::take(&mut active.workers);
        let session = Arc::clone(&active.session);

        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let mut drained_in_jobs = Vec::new();
            let mut leaked = false;
            for (ep_addr, worker) in workers {
                let (joined, _disable_res, drained) = worker.stop_and_disable(&*session);
                if !joined {
                    leaked = true;
                }
                for job in drained {
                    drained_in_jobs.push((ep_addr, job));
                }
            }
            let vbus_err = match session.vbus_draw(0) {
                Ok(()) | Err(BackendError::Unsupported) => None,
                Err(err) => Some(err),
            };
            let _ = tx.send(SessionOpResult {
                workers: BTreeMap::new(),
                drained_in_jobs,
                outcome: SessionOpOutcome::ResetOrDisconnect {
                    is_reset,
                    leaked,
                    vbus_err,
                },
            });
        });
        self.session_op = Some(rx);
    }

    fn handle_control_event(&mut self, setup: SetupPacket) {
        match self.ep0_state {
            Ep0State::InFlight { .. } => {
                // Keep event_rx readable so Reset/Disconnect preempt immediately.
                if let Some(prev) = self.deferred_control.replace(setup) {
                    self.emit_deferred_dropped(prev);
                }
                self.deferred_control_deadline = Some(Instant::now() + DEFERRED_CONTROL_TIMEOUT);
            }
            Ep0State::Idle | Ep0State::AwaitingDecision(_) => {
                // Superseding Control drops any pending Forward without calling ep0_*.
                self.pending_forward = None;
                self.pending_ep0_commit = None;
                self.close_active_ep0_trace(Ep0Outcome::Stale, Some("superseded by new SETUP"));
                self.dispatch_control(setup);
            }
        }
    }

    fn handle_deferred_control_timeout(&mut self) {
        self.deferred_control_deadline = None;
        let Some(next_setup) = self.deferred_control.take() else {
            return;
        };
        if self
            .active_session
            .as_ref()
            .is_some_and(|s| s.ep0_worker.is_slot_occupied())
        {
            // Keep the queued second SETUP and its state intact behind a stuck first call.
            self.emit_deferred_dropped(next_setup);
            return;
        }
        // Mark the timed-out in-flight op superseded; late completion is discarded by gen check.
        self.pending_ep0_commit = None;
        self.close_active_ep0_trace(
            Ep0Outcome::Stale,
            Some("superseded by deferred SETUP timeout"),
        );
        self.ep0_state = Ep0State::Idle;
        self.dispatch_control(next_setup);
    }

    fn dispatch_control(&mut self, setup: SetupPacket) {
        let setup_gen = self.next_setup_gen();
        let tx_id = self.next_ep0_tx_id();
        self.ep0_state = Ep0State::AwaitingDecision(setup_gen);

        let (decision, source) = router::decide_with_source(setup, &self.state.router);
        self.tap.emit_ep0_setup(
            tx_id,
            setup,
            source,
            ep0_setup_action_for_decision(&decision),
        );
        self.active_ep0_trace = Some(ActiveEp0Trace {
            tx_id,
            setup_gen,
            setup,
            zero: false,
            in_data: None,
        });
        match decision {
            RouteDecision::Ep0(action) => self.execute_ep0_action(setup_gen, setup, action),
            RouteDecision::SetConfiguration { value } => {
                self.start_set_configuration(setup_gen, value);
            }
            RouteDecision::SetInterface {
                interface,
                alt_setting,
            } => {
                self.start_set_interface(setup_gen, interface, alt_setting);
            }
            RouteDecision::SetEndpointHalt { ep_addr } => {
                if self.state.router.halted_eps().contains(&ep_addr) {
                    self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                        setup_gen,
                        max_len: 0,
                    });
                } else {
                    self.start_host_set_halt(setup_gen, ep_addr);
                }
            }
            RouteDecision::ClearEndpointHalt { ep_addr } => {
                self.start_host_clear_halt(setup_gen, ep_addr);
            }
        }
    }

    fn execute_ep0_action(&mut self, setup_gen: u64, setup: SetupPacket, action: Ep0Action) {
        match action {
            Ep0Action::WriteIn { data, zero } => {
                self.submit_ep0_cmd(Ep0Cmd::WriteIn {
                    setup_gen,
                    data,
                    zero,
                });
            }
            Ep0Action::ReadOut(len) => {
                self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                    setup_gen,
                    max_len: usize::from(len),
                });
            }
            Ep0Action::ReadOutAndStoreBuffer {
                len,
                buffer_id,
                notify_on_write,
            } => {
                self.pending_ep0_commit = Some(PendingEp0Commit::BufferWrite {
                    setup_gen,
                    buffer_id,
                    setup,
                    notify_on_write,
                });
                self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                    setup_gen,
                    max_len: usize::from(len),
                });
            }
            Ep0Action::ReadOutAndNotify { len, setup } => {
                self.pending_ep0_commit = Some(PendingEp0Commit::ForwardNotify {
                    setup_gen,
                    setup,
                });
                self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                    setup_gen,
                    max_len: usize::from(len),
                });
            }
            Ep0Action::Stall => {
                self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            }
            Ep0Action::Forward {
                setup,
                timeout_ms,
                fallback,
            } => {
                if self.is_controller_detached() {
                    let fb = router::resolve_fallback(
                        setup,
                        &fallback,
                        self.state.router.ep0_max_packet_size(),
                    );
                    self.emit_ep0_fallback_setup(setup_gen, setup, &fb);
                    self.execute_ep0_action(setup_gen, setup, fb);
                    return;
                }
                let request_id = self.next_ep0_request_id();
                let frame = BinaryFrame::Ep0Request {
                    request_id,
                    expect_reply: true,
                    timeout_ms,
                    setup,
                    out_data: Vec::new(),
                };
                match frame.encode() {
                    Ok(bytes) => {
                        let sent = self
                            .active_controller
                            .as_ref()
                            .and_then(|c| c.lane1_tx.as_ref())
                            .is_some_and(|tx| tx.try_send(Lane1Item::Binary(bytes)).is_ok());
                        if !sent {
                            self.evict_controller("outbound Lane 1 queue overflow");
                            let fb = router::resolve_fallback(
                                setup,
                                &fallback,
                                self.state.router.ep0_max_packet_size(),
                            );
                            self.emit_ep0_fallback_setup(setup_gen, setup, &fb);
                            self.execute_ep0_action(setup_gen, setup, fb);
                            return;
                        }
                        if let Some(trace) = self
                            .active_ep0_trace
                            .as_ref()
                            .filter(|t| t.setup_gen == setup_gen)
                        {
                            self.tap.emit_ep0_forwarded(
                                trace.tx_id,
                                request_id,
                                true,
                                timeout_ms,
                                setup,
                                &[],
                            );
                        }
                        self.pending_forward = Some(PendingForward {
                            request_id,
                            setup_gen,
                            setup,
                            fallback,
                            deadline: Instant::now() + Duration::from_millis(u64::from(timeout_ms)),
                        });
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to encode Ep0Request frame");
                        let fb = router::resolve_fallback(
                            setup,
                            &fallback,
                            self.state.router.ep0_max_packet_size(),
                        );
                        self.emit_ep0_fallback_setup(setup_gen, setup, &fb);
                        self.execute_ep0_action(setup_gen, setup, fb);
                    }
                }
            }
        }
    }

    fn submit_ep0_cmd(&mut self, cmd: Ep0Cmd) {
        let setup_gen = cmd.setup_gen();
        let is_cleanup = cmd.is_cleanup();
        let Some(session) = self.active_session.as_ref() else {
            if !is_cleanup
                && self
                    .active_ep0_trace
                    .as_ref()
                    .is_some_and(|t| t.setup_gen == setup_gen)
            {
                self.close_active_ep0_trace(Ep0Outcome::Error, Some("no active session"));
            }
            self.ep0_state = Ep0State::Idle;
            return;
        };
        if self.tap.has_subscribers()
            && let Ep0Cmd::WriteIn { data, zero, .. } = &cmd
            && let Some(trace) = self
                .active_ep0_trace
                .as_mut()
                .filter(|t| t.setup_gen == setup_gen)
        {
            trace.zero = *zero;
            let clamped = data.len().min(MAX_TAP_PAYLOAD_BYTES);
            trace.in_data = Some(Arc::<[u8]>::from(&data[..clamped]));
        }
        match session.ep0_worker.submit(cmd) {
            Ok(()) => {
                self.ep0_state = Ep0State::InFlight {
                    setup_gen,
                    stale: is_cleanup,
                    is_cleanup,
                };
            }
            Err(cmd) => {
                tracing::warn!(
                    setup_gen = cmd.setup_gen(),
                    "ep0_worker slot still occupied; dropping command"
                );
                if self
                    .active_ep0_trace
                    .as_ref()
                    .is_some_and(|t| t.setup_gen == setup_gen)
                {
                    self.close_active_ep0_trace(
                        Ep0Outcome::Error,
                        Some("ep0_worker slot still occupied"),
                    );
                }
                self.pending_ep0_commit = None;
                self.ep0_state = Ep0State::Idle;
            }
        }
    }

    fn handle_ep0_done(&mut self, done: Ep0Done) {
        let Ep0State::InFlight {
            setup_gen,
            stale,
            is_cleanup,
        } = self.ep0_state
        else {
            return;
        };
        if done.setup_gen != setup_gen {
            return;
        }

        self.ep0_state = Ep0State::Idle;
        let matched_trace = self
            .active_ep0_trace
            .take_if(|t| t.setup_gen == done.setup_gen);
        let ep0_tx_id = matched_trace.as_ref().map(|t| t.tx_id);

        if let Some(trace) = matched_trace {
            match &done.result {
                Ep0Result::Written(written) => {
                    let outcome = if stale {
                        Ep0Outcome::Stale
                    } else {
                        Ep0Outcome::Written
                    };
                    let kept_len = trace
                        .in_data
                        .as_ref()
                        .map_or(0, |arc| (*written).min(arc.len()));
                    self.tap.emit_ep0_complete(Ep0CompleteTap {
                        tx_id: trace.tx_id,
                        setup: trace.setup,
                        outcome,
                        zero: trace.zero,
                        in_data: trace.in_data,
                        kept_len,
                        data_len: (*written).min(u32::MAX as usize) as u32,
                        truncated: kept_len < *written,
                        error: stale.then(|| "stale".to_owned()),
                    });
                }
                Ep0Result::Read(bytes) => {
                    let outcome = if stale {
                        Ep0Outcome::Stale
                    } else {
                        Ep0Outcome::Read
                    };
                    self.tap.emit_ep0_complete_read(
                        trace.tx_id,
                        trace.setup,
                        outcome,
                        bytes,
                        stale.then(|| "stale".to_owned()),
                    );
                }
                Ep0Result::Stalled => {
                    let outcome = if stale {
                        Ep0Outcome::Stale
                    } else {
                        Ep0Outcome::Stalled
                    };
                    self.tap.emit_ep0_complete(Ep0CompleteTap {
                        tx_id: trace.tx_id,
                        setup: trace.setup,
                        outcome,
                        zero: false,
                        in_data: None,
                        kept_len: 0,
                        data_len: 0,
                        truncated: false,
                        error: stale.then(|| "stale".to_owned()),
                    });
                }
                Ep0Result::Error(err) => {
                    let outcome = if stale {
                        Ep0Outcome::Stale
                    } else {
                        Ep0Outcome::Error
                    };
                    self.tap.emit_ep0_complete(Ep0CompleteTap {
                        tx_id: trace.tx_id,
                        setup: trace.setup,
                        outcome,
                        zero: false,
                        in_data: None,
                        kept_len: 0,
                        data_len: 0,
                        truncated: false,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        let commit = self
            .pending_ep0_commit
            .take()
            .filter(|c| match c {
                PendingEp0Commit::BufferWrite { setup_gen: g, .. }
                | PendingEp0Commit::ForwardNotify { setup_gen: g, .. } => *g == setup_gen,
            });

        if !stale && !is_cleanup {
            match (commit, done.result) {
                (
                    Some(PendingEp0Commit::BufferWrite {
                        buffer_id,
                        setup,
                        notify_on_write,
                        ..
                    }),
                    Ep0Result::Read(bytes),
                ) => {
                    self.state
                        .router
                        .commit_buffer_write(&buffer_id, bytes.clone());
                    if notify_on_write {
                        let total_len = bytes.len() as u32;
                        let truncated = bytes.len() > BUFFER_WRITTEN_MAX_PREVIEW_BYTES;
                        let preview = if truncated {
                            bytes[..BUFFER_WRITTEN_MAX_PREVIEW_BYTES].to_vec()
                        } else {
                            bytes
                        };
                        self.send_buffer_written(BusEvent::BufferWritten {
                            buffer_id,
                            setup,
                            data: fake_usbd_protocol::HexBytes(preview),
                            total_len,
                            truncated,
                        });
                    }
                }
                (
                    Some(PendingEp0Commit::ForwardNotify { setup, .. }),
                    Ep0Result::Read(bytes),
                ) => {
                    if !self.is_controller_detached() {
                        let request_id = self.next_ep0_request_id();
                        let frame = BinaryFrame::Ep0Request {
                            request_id,
                            expect_reply: false,
                            timeout_ms: 0,
                            setup,
                            out_data: bytes,
                        };
                        if let Ok(encoded) = frame.encode() {
                            let sent = self
                                .active_controller
                                .as_ref()
                                .and_then(|c| c.lane1_tx.as_ref())
                                .is_some_and(|tx| tx.try_send(Lane1Item::Binary(encoded)).is_ok());
                            if !sent {
                                self.evict_controller("outbound Lane 1 queue overflow");
                            } else if let (Some(tx_id), BinaryFrame::Ep0Request { out_data, .. }) =
                                (ep0_tx_id, &frame)
                            {
                                self.tap.emit_ep0_forwarded(
                                    tx_id,
                                    request_id,
                                    false,
                                    0,
                                    setup,
                                    out_data,
                                );
                            }
                        }
                    }
                }
                (_, Ep0Result::Error(err)) => {
                    tracing::warn!(error = %err, "EP0 operation failed");
                }
                _ => {}
            }
        } else if stale
            && !is_cleanup
            && matches!(
                &done.result,
                Ep0Result::Error(BackendError::Disconnected | BackendError::Io { .. })
            )
            && self.deferred_control.is_none()
        {
            let cleanup_gen = self.next_setup_gen();
            self.submit_ep0_cmd(Ep0Cmd::CleanupStall {
                setup_gen: cleanup_gen,
            });
            return;
        }

        if self.ep0_state == Ep0State::Idle
            && self.session_op.is_none()
            && self.lifecycle_op.is_none()
            && let Some(next_setup) = self.deferred_control.take()
        {
            self.deferred_control_deadline = None;
            self.dispatch_control(next_setup);
        }
    }

    fn handle_forward_timeout(&mut self) {
        self.apply_pending_forward_fallback();
    }

    fn apply_pending_forward_fallback(&mut self) {
        let Some(pending) = self.pending_forward.take() else {
            return;
        };
        if self.ep0_state != Ep0State::AwaitingDecision(pending.setup_gen) {
            return;
        }
        let fb = router::resolve_fallback(
            pending.setup,
            &pending.fallback,
            self.state.router.ep0_max_packet_size(),
        );
        self.emit_ep0_fallback_setup(pending.setup_gen, pending.setup, &fb);
        self.execute_ep0_action(pending.setup_gen, pending.setup, fb);
    }

    fn handle_ep0_response(&mut self, request_id: u32, action: fake_usbd_protocol::Ep0ReplyAction) {
        let reply_kind = match action {
            fake_usbd_protocol::Ep0ReplyAction::Ack => Ep0ReplyKind::Ack,
            fake_usbd_protocol::Ep0ReplyAction::Stall => Ep0ReplyKind::Stall,
        };
        let Some(pending) = self.pending_forward.as_ref() else {
            let msg = "unknown or expired EP0 request_id";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id: None,
                request_id,
                ep_addr: None,
                action: reply_kind,
                zero: false,
                data: &[],
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::UnknownRequest, msg, Some(request_id));
            return;
        };
        if pending.request_id != request_id {
            let msg = "unknown or expired EP0 request_id";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id: None,
                request_id,
                ep_addr: None,
                action: reply_kind,
                zero: false,
                data: &[],
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::UnknownRequest, msg, Some(request_id));
            return;
        }
        let tx_id = self
            .active_ep0_trace
            .as_ref()
            .filter(|t| t.setup_gen == pending.setup_gen)
            .map(|t| t.tx_id);
        let ep_addr = Some(pending.setup.bm_request_type & USB_DIR_IN);
        let is_in_with_data = pending.setup.is_in() && pending.setup.w_length > 0;
        match (is_in_with_data, action) {
            (true, fake_usbd_protocol::Ep0ReplyAction::Ack) => {
                // Keep Forward pending until a valid reply or timeout.
                let msg = "IN EP0 request with wLength > 0 requires Ep0InData or Stall";
                self.tap.emit_ep0_reply(Ep0ReplyTap {
                    tx_id,
                    request_id,
                    ep_addr,
                    action: reply_kind,
                    zero: false,
                    data: &[],
                    accepted: false,
                    error: Some(msg.to_owned()),
                });
                self.send_error(ErrorCode::InvalidRequest, msg, Some(request_id));
            }
            (_, fake_usbd_protocol::Ep0ReplyAction::Stall) => {
                let pending = self.pending_forward.take().expect("checked Some");
                self.tap.emit_ep0_reply(Ep0ReplyTap {
                    tx_id,
                    request_id,
                    ep_addr,
                    action: reply_kind,
                    zero: false,
                    data: &[],
                    accepted: true,
                    error: None,
                });
                self.submit_ep0_cmd(Ep0Cmd::Stall {
                    setup_gen: pending.setup_gen,
                });
            }
            (false, fake_usbd_protocol::Ep0ReplyAction::Ack) => {
                let pending = self.pending_forward.take().expect("checked Some");
                self.tap.emit_ep0_reply(Ep0ReplyTap {
                    tx_id,
                    request_id,
                    ep_addr,
                    action: reply_kind,
                    zero: false,
                    data: &[],
                    accepted: true,
                    error: None,
                });
                self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                    setup_gen: pending.setup_gen,
                    max_len: 0,
                });
            }
        }
    }

    fn handle_ep0_in_data(&mut self, request_id: u32, zero: bool, data: Vec<u8>) {
        let Some(pending) = self.pending_forward.as_ref() else {
            let msg = "unknown or expired EP0 request_id";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id: None,
                request_id,
                ep_addr: Some(USB_DIR_IN),
                action: Ep0ReplyKind::InData,
                zero,
                data: &data,
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::UnknownRequest, msg, Some(request_id));
            return;
        };
        if pending.request_id != request_id {
            let msg = "unknown or expired EP0 request_id";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id: None,
                request_id,
                ep_addr: Some(USB_DIR_IN),
                action: Ep0ReplyKind::InData,
                zero,
                data: &data,
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::UnknownRequest, msg, Some(request_id));
            return;
        }
        let tx_id = self
            .active_ep0_trace
            .as_ref()
            .filter(|t| t.setup_gen == pending.setup_gen)
            .map(|t| t.tx_id);
        if !pending.setup.is_in() || pending.setup.w_length == 0 {
            let msg = "Ep0InData is only valid for IN EP0 requests with wLength > 0";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id,
                request_id,
                ep_addr: Some(USB_DIR_IN),
                action: Ep0ReplyKind::InData,
                zero,
                data: &data,
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::InvalidRequest, msg, Some(request_id));
            return;
        }
        if data.len() > usize::from(pending.setup.w_length) {
            let msg = "Ep0InData length exceeds wLength";
            self.tap.emit_ep0_reply(Ep0ReplyTap {
                tx_id,
                request_id,
                ep_addr: Some(USB_DIR_IN),
                action: Ep0ReplyKind::InData,
                zero,
                data: &data,
                accepted: false,
                error: Some(msg.to_owned()),
            });
            self.send_error(ErrorCode::InvalidRequest, msg, Some(request_id));
            return;
        }
        let pending = self.pending_forward.take().expect("checked Some");
        self.tap.emit_ep0_reply(Ep0ReplyTap {
            tx_id,
            request_id,
            ep_addr: Some(USB_DIR_IN),
            action: Ep0ReplyKind::InData,
            zero,
            data: &data,
            accepted: true,
            error: None,
        });
        self.submit_ep0_cmd(Ep0Cmd::WriteIn {
            setup_gen: pending.setup_gen,
            data,
            zero,
        });
    }

    fn handle_ep_in_data(
        &mut self,
        controller_id: u64,
        ep_addr: u8,
        request_id: u32,
        zero: bool,
        data: Vec<u8>,
    ) {
        self.tap.emit_ep_in_submit(ep_addr, request_id, zero, &data);
        let reject = |engine: &mut Self, err: &str| {
            engine
                .tap
                .emit_ep_in_complete(ep_addr, request_id, false, 0, Some(err.to_owned()));
            engine.send_json(ServerMessage::EpWriteResult {
                ep_addr,
                request_id,
                ok: false,
                bytes_written: 0,
                error: Some(err.to_owned()),
            });
        };

        if !matches!(self.state.device_state, DeviceState::Attached) {
            reject(self, "device not attached or currently suspended");
            return;
        }
        if self.state.router.active_config() == 0 {
            reject(self, "device not configured");
            return;
        }
        if (ep_addr & 0x80) == 0 || (ep_addr & 0x0F) == 0 {
            reject(self, "invalid IN endpoint address");
            return;
        }
        if data.len() > MAX_EP_IN_PAYLOAD_BYTES {
            reject(self, "IN payload exceeds 64 KiB limit");
            return;
        }
        if self.state.router.halted_eps().contains(&ep_addr) {
            reject(self, "endpoint is halted");
            return;
        }
        if self.global_in_items >= MAX_TOTAL_IN_QUEUE_ITEMS {
            reject(self, "global IN queue limit reached");
            return;
        }
        let ep_items = self.ep_in_items.get(&ep_addr).copied().unwrap_or(0);
        if ep_items >= MAX_EP_IN_QUEUE_ITEMS {
            reject(self, "endpoint IN queue item limit reached");
            return;
        }
        let ep_bytes = self.ep_in_bytes.get(&ep_addr).copied().unwrap_or(0);
        if ep_bytes.saturating_add(data.len()) > MAX_EP_IN_QUEUE_BYTES {
            reject(self, "endpoint IN queue byte limit reached");
            return;
        }

        let Some(in_queue) = self
            .active_session
            .as_ref()
            .and_then(|s| s.workers.get(&ep_addr))
            .and_then(EpWorker::in_queue)
        else {
            reject(self, "endpoint not active or unknown");
            return;
        };

        let len = data.len();
        if in_queue
            .try_push(InWriteJob {
                controller_id,
                request_id,
                data,
                zero,
            })
            .is_err()
        {
            reject(self, "endpoint worker is dead");
            return;
        }
        self.account_in_enqueue(ep_addr, len);
    }

    fn handle_in_done(&mut self, done: InDone) {
        self.account_in_complete(done.ep_addr, done.queued_len);
        if self.tap.has_subscribers() {
            self.tap.emit_ep_in_complete(
                done.ep_addr,
                done.request_id,
                done.ok,
                done.bytes_written,
                done.error.clone(),
            );
        }
        if self.active_controller_id() == Some(done.controller_id) && !self.is_controller_detached()
        {
            self.send_json(ServerMessage::EpWriteResult {
                ep_addr: done.ep_addr,
                request_id: done.request_id,
                ok: done.ok,
                bytes_written: done.bytes_written,
                error: done.error,
            });
        }
    }

    fn start_set_configuration(&mut self, setup_gen: u64, value: u8) {
        let controller_detached = self.is_controller_detached();
        let Some(active) = self.active_session.as_mut() else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };
        let prev_config = self.state.router.active_config();
        let prev_alts = self.state.router.alt_settings().clone();
        let resolved_opt = self.state.router.resolved().cloned();
        let session = Arc::clone(&active.session);
        let eps_info = active.eps_info.clone();
        let in_done_tx = active.in_done_tx.clone();
        let out_registry = self.out_registry.clone();
        let tap = self.tap.clone();
        let old_workers = std::mem::take(&mut active.workers);
        out_registry.clear();

        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let spawn_ctx = EndpointSpawnCtx {
                session: &session,
                eps_info: &eps_info,
                in_done_tx: &in_done_tx,
                out_registry: &out_registry,
                tap: &tap,
                controller_detached,
            };
            let mut drained_in_jobs = Vec::new();
            let mut leaked = false;
            for (ep_addr, worker) in old_workers {
                let (joined, _disable_res, drained) = worker.stop_and_disable(&*session);
                if !joined {
                    leaked = true;
                }
                for job in drained {
                    drained_in_jobs.push((ep_addr, job));
                }
            }

            if value == 0 {
                let _ = session.vbus_draw(0);
                let _ = tx.send(SessionOpResult {
                    workers: BTreeMap::new(),
                    drained_in_jobs,
                    outcome: SessionOpOutcome::SetConfiguration {
                        setup_gen,
                        value: 0,
                        hw_names: Vec::new(),
                        restore_to: None,
                        fatal_error: None,
                        leaked,
                    },
                });
                return;
            }

            let Some(resolved) = resolved_opt.as_ref() else {
                let _ = tx.send(SessionOpResult {
                    workers: BTreeMap::new(),
                    drained_in_jobs,
                    outcome: SessionOpOutcome::SetConfiguration {
                        setup_gen,
                        value: 0,
                        hw_names: Vec::new(),
                        restore_to: None,
                        fatal_error: Some("missing resolved descriptors".to_owned()),
                        leaked,
                    },
                });
                return;
            };

            let Some(config) = resolved.config(value) else {
                let _ = tx.send(SessionOpResult {
                    workers: BTreeMap::new(),
                    drained_in_jobs,
                    outcome: SessionOpOutcome::SetConfiguration {
                        setup_gen,
                        value: 0,
                        hw_names: Vec::new(),
                        restore_to: None,
                        fatal_error: Some(format!("unknown configuration {value}")),
                        leaked,
                    },
                });
                return;
            };

            let alt0_eps: Vec<ResolvedEndpointPlan> = config
                .endpoints
                .iter()
                .filter(|ep| ep.alt_setting == 0)
                .cloned()
                .collect();

            let enable_res = enable_endpoint_set(&spawn_ctx, &alt0_eps);

            match enable_res {
                Ok((new_workers, hw_names)) => {
                    let units = (config.max_power_ma / 2).min(255) as u8;
                    if let Err(err) = session.vbus_draw(units)
                        && !matches!(err, BackendError::Unsupported)
                    {
                        tracing::warn!(error = %err, units, "vbus_draw failed");
                    }
                    if let Err(cfg_err) = session.configure() {
                        out_registry.clear();
                        for (ep_addr, worker) in new_workers {
                            let (joined, _, drained) = worker.stop_and_disable(&*session);
                            if !joined {
                                leaked = true;
                            }
                            for job in drained {
                                drained_in_jobs.push((ep_addr, job));
                            }
                        }
                        let (restored_workers, restored_hw, restore_to, err_msg, restore_leak) =
                            attempt_restore_config(
                                &spawn_ctx,
                                resolved,
                                prev_config,
                                &prev_alts,
                                cfg_err.to_string(),
                            );
                        let _ = tx.send(SessionOpResult {
                            workers: restored_workers,
                            drained_in_jobs,
                            outcome: SessionOpOutcome::SetConfiguration {
                                setup_gen,
                                value,
                                hw_names: restored_hw,
                                restore_to,
                                fatal_error: Some(err_msg),
                                leaked: leaked || restore_leak,
                            },
                        });
                    } else {
                        let _ = tx.send(SessionOpResult {
                            workers: new_workers,
                            drained_in_jobs,
                            outcome: SessionOpOutcome::SetConfiguration {
                                setup_gen,
                                value,
                                hw_names,
                                restore_to: None,
                                fatal_error: None,
                                leaked,
                            },
                        });
                    }
                }
                Err((partial_workers, err_msg, partial_leak)) => {
                    out_registry.clear();
                    leaked |= partial_leak;
                    for (ep_addr, worker) in partial_workers {
                        let (joined, _, drained) = worker.stop_and_disable(&*session);
                        if !joined {
                            leaked = true;
                        }
                        for job in drained {
                            drained_in_jobs.push((ep_addr, job));
                        }
                    }
                    let (restored_workers, restored_hw, restore_to, final_err, restore_leak) =
                        attempt_restore_config(
                            &spawn_ctx,
                            resolved,
                            prev_config,
                            &prev_alts,
                            err_msg,
                        );
                    let _ = tx.send(SessionOpResult {
                        workers: restored_workers,
                        drained_in_jobs,
                        outcome: SessionOpOutcome::SetConfiguration {
                            setup_gen,
                            value,
                            hw_names: restored_hw,
                            restore_to,
                            fatal_error: Some(final_err),
                            leaked: leaked || restore_leak,
                        },
                    });
                }
            }
        });
        self.session_op = Some(rx);
    }

    fn start_set_interface(&mut self, setup_gen: u64, interface: u8, alt_setting: u8) {
        let Some(active) = self.active_session.as_mut() else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };
        let active_config = self.state.router.active_config();
        let prev_alt = self.state.router.alt_settings().get(&interface).copied();
        let Some(resolved) = self.state.router.resolved().cloned() else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };
        let Some(config) = resolved.config(active_config) else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };

        let old_iface_addrs: BTreeSet<u8> = config
            .endpoints
            .iter()
            .filter(|ep| ep.interface == interface)
            .map(|ep| ep.ep_addr)
            .collect();

        // Separate target interface workers from the rest so restore failure can disable all EPs.
        let mut all_workers = std::mem::take(&mut active.workers);
        let mut iface_workers = BTreeMap::new();
        for addr in &old_iface_addrs {
            self.out_registry.remove(*addr);
            if let Some(w) = all_workers.remove(addr) {
                iface_workers.insert(*addr, w);
            }
        }

        let target_eps: Vec<ResolvedEndpointPlan> = config
            .endpoints
            .iter()
            .filter(|ep| ep.interface == interface && ep.alt_setting == alt_setting)
            .cloned()
            .collect();
        let restore_eps: Vec<ResolvedEndpointPlan> = match prev_alt {
            Some(pa) => config
                .endpoints
                .iter()
                .filter(|ep| ep.interface == interface && ep.alt_setting == pa)
                .cloned()
                .collect(),
            None => Vec::new(),
        };

        let session = Arc::clone(&active.session);
        let eps_info = active.eps_info.clone();
        let in_done_tx = active.in_done_tx.clone();
        let out_registry = self.out_registry.clone();
        let tap = self.tap.clone();
        let controller_detached = self.is_controller_detached();

        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let spawn_ctx = EndpointSpawnCtx {
                session: &session,
                eps_info: &eps_info,
                in_done_tx: &in_done_tx,
                out_registry: &out_registry,
                tap: &tap,
                controller_detached,
            };
            let mut drained_in_jobs = Vec::new();
            let mut leaked = false;

            for (ep_addr, worker) in iface_workers {
                let (joined, _res, drained) = worker.stop_and_disable(&*session);
                if !joined {
                    leaked = true;
                }
                for job in drained {
                    drained_in_jobs.push((ep_addr, job));
                }
            }

            match enable_endpoint_set(&spawn_ctx, &target_eps) {
                Ok((new_iface_workers, hw_names)) => {
                    for (addr, w) in new_iface_workers {
                        all_workers.insert(addr, w);
                    }
                    let _ = tx.send(SessionOpResult {
                        workers: all_workers,
                        drained_in_jobs,
                        outcome: SessionOpOutcome::SetInterface {
                            setup_gen,
                            interface,
                            alt_setting,
                            hw_names,
                            restored_alt: None,
                            reset_to_unconfigured: false,
                            error: None,
                            leaked,
                        },
                    });
                }
                Err((partial_workers, err_msg, partial_leak)) => {
                    leaked |= partial_leak;
                    for (addr, worker) in partial_workers {
                        out_registry.remove(addr);
                        let (joined, _, drained) = worker.stop_and_disable(&*session);
                        if !joined {
                            leaked = true;
                        }
                        for job in drained {
                            drained_in_jobs.push((addr, job));
                        }
                    }

                    let restore_res = if let Some(pa) = prev_alt {
                        enable_endpoint_set(&spawn_ctx, &restore_eps)
                            .map(|(w, hw)| (pa, w, hw))
                    } else {
                        Err((BTreeMap::new(), "no previous alt setting".to_owned(), false))
                    };

                    match restore_res {
                        Ok((pa, restored_iface_workers, hw_names)) => {
                            for (addr, w) in restored_iface_workers {
                                all_workers.insert(addr, w);
                            }
                            let _ = tx.send(SessionOpResult {
                                workers: all_workers,
                                drained_in_jobs,
                                outcome: SessionOpOutcome::SetInterface {
                                    setup_gen,
                                    interface,
                                    alt_setting,
                                    hw_names,
                                    restored_alt: Some(pa),
                                    reset_to_unconfigured: false,
                                    error: Some(err_msg),
                                    leaked,
                                },
                            });
                        }
                        Err((partial_restore, restore_err, restore_leak)) => {
                            leaked |= restore_leak;
                            out_registry.clear();
                            for (ep_addr, worker) in partial_restore {
                                let (joined, _, drained) = worker.stop_and_disable(&*session);
                                if !joined {
                                    leaked = true;
                                }
                                for job in drained {
                                    drained_in_jobs.push((ep_addr, job));
                                }
                            }
                            // Restore failed: disable ALL remaining active EPs across all interfaces.
                            for (ep_addr, worker) in all_workers {
                                let (joined, _, drained) = worker.stop_and_disable(&*session);
                                if !joined {
                                    leaked = true;
                                }
                                for job in drained {
                                    drained_in_jobs.push((ep_addr, job));
                                }
                            }
                            let _ = session.vbus_draw(0);
                            let _ = tx.send(SessionOpResult {
                                workers: BTreeMap::new(),
                                drained_in_jobs,
                                outcome: SessionOpOutcome::SetInterface {
                                    setup_gen,
                                    interface,
                                    alt_setting,
                                    hw_names: Vec::new(),
                                    restored_alt: None,
                                    reset_to_unconfigured: true,
                                    error: Some(format!("{err_msg}; restore failed: {restore_err}")),
                                    leaked,
                                },
                            });
                        }
                    }
                }
            }
        });
        self.session_op = Some(rx);
    }

    fn start_host_set_halt(&mut self, setup_gen: u64, ep_addr: u8) {
        let Some(active) = self.active_session.as_mut() else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };
        let workers = std::mem::take(&mut active.workers);
        let session = Arc::clone(&active.session);
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let mut drained_in_jobs = Vec::new();
            let result = if let Some(worker) = workers.get(&ep_addr) {
                match worker.park(&*session) {
                    Ok(was_halted) => {
                        let res = session.ep_set_halt(worker.handle());
                        if res.is_ok() {
                            for job in worker.drain_in_jobs() {
                                drained_in_jobs.push((ep_addr, job));
                            }
                        } else {
                            worker.set_halted(was_halted);
                        }
                        res
                    }
                    Err(err) => Err(err),
                }
            } else {
                Err(BackendError::InvalidEndpoint)
            };
            let _ = tx.send(SessionOpResult {
                workers,
                drained_in_jobs,
                outcome: SessionOpOutcome::HostSetHalt {
                    setup_gen,
                    ep_addr,
                    result,
                },
            });
        });
        self.session_op = Some(rx);
    }

    fn start_host_clear_halt(&mut self, setup_gen: u64, ep_addr: u8) {
        let Some(active) = self.active_session.as_mut() else {
            self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
            return;
        };
        let workers = std::mem::take(&mut active.workers);
        let session = Arc::clone(&active.session);
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let result = if let Some(worker) = workers.get(&ep_addr) {
                match worker.park(&*session) {
                    Ok(was_halted) => {
                        let res = session.ep_clear_halt(worker.handle());
                        if res.is_ok() {
                            worker.set_halted(false);
                        } else {
                            worker.set_halted(was_halted);
                        }
                        res
                    }
                    Err(err) => Err(err),
                }
            } else {
                Err(BackendError::InvalidEndpoint)
            };
            let _ = tx.send(SessionOpResult {
                workers,
                drained_in_jobs: Vec::new(),
                outcome: SessionOpOutcome::HostClearHalt {
                    setup_gen,
                    ep_addr,
                    result,
                },
            });
        });
        self.session_op = Some(rx);
    }

    fn handle_client_ep_control(
        &mut self,
        controller_id: u64,
        request_id: Option<u32>,
        ep_addr: u8,
        kind: EpControlKind,
    ) {
        if self.lifecycle_op.is_some() {
            let msg = "lifecycle operation in progress";
            self.emit_cmd_err(
                kind.command_name(),
                request_id,
                Some(ep_addr),
                Some(ErrorCode::Busy),
                msg,
            );
            self.send_error(ErrorCode::Busy, msg, request_id);
            return;
        }
        if !matches!(
            self.state.device_state,
            DeviceState::Attached | DeviceState::Suspended
        ) {
            let msg = "device not attached";
            self.emit_cmd_err(
                kind.command_name(),
                request_id,
                Some(ep_addr),
                Some(ErrorCode::NotAttached),
                msg,
            );
            self.send_error(ErrorCode::NotAttached, msg, request_id);
            return;
        }
        if !self.state.router.is_active_endpoint(ep_addr) {
            let msg = format!("endpoint 0x{ep_addr:02x} is unknown, EP0, or inactive");
            self.emit_cmd_err(
                kind.command_name(),
                request_id,
                Some(ep_addr),
                Some(ErrorCode::InvalidRequest),
                msg.clone(),
            );
            self.send_error(ErrorCode::InvalidRequest, msg, request_id);
            return;
        }
        if matches!(kind, EpControlKind::SetHalt)
            && self.state.router.halted_eps().contains(&ep_addr)
        {
            self.emit_cmd_ok(kind.command_name(), request_id, Some(ep_addr), Vec::new());
            self.send_ack(request_id, kind.command_name());
            return;
        }

        let Some(active) = self.active_session.as_mut() else {
            let msg = "device not attached";
            self.emit_cmd_err(
                kind.command_name(),
                request_id,
                Some(ep_addr),
                Some(ErrorCode::NotAttached),
                msg,
            );
            self.send_error(ErrorCode::NotAttached, msg, request_id);
            return;
        };
        let workers = std::mem::take(&mut active.workers);
        let session = Arc::clone(&active.session);
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let mut drained_in_jobs = Vec::new();
            let result = if let Some(worker) = workers.get(&ep_addr) {
                match worker.park(&*session) {
                    Ok(was_halted) => {
                        let res = match kind {
                            EpControlKind::SetHalt => session.ep_set_halt(worker.handle()),
                            EpControlKind::SetWedge => session.ep_set_wedge(worker.handle()),
                            EpControlKind::ClearHalt => session.ep_clear_halt(worker.handle()),
                        };
                        match (kind, &res) {
                            (EpControlKind::SetHalt | EpControlKind::SetWedge, Ok(())) => {
                                for job in worker.drain_in_jobs() {
                                    drained_in_jobs.push((ep_addr, job));
                                }
                            }
                            (EpControlKind::ClearHalt, Ok(())) => {
                                worker.set_halted(false);
                            }
                            (_, Err(_)) => {
                                worker.set_halted(was_halted);
                            }
                        }
                        res
                    }
                    Err(err) => Err(err),
                }
            } else {
                Err(BackendError::InvalidEndpoint)
            };
            let _ = tx.send(SessionOpResult {
                workers,
                drained_in_jobs,
                outcome: SessionOpOutcome::ClientEpControl {
                    controller_id,
                    request_id,
                    ep_addr,
                    kind,
                    result,
                },
            });
        });
        self.session_op = Some(rx);
    }

    fn handle_session_op_done(&mut self, result: SessionOpResult) {
        let detached = self.is_controller_detached();
        if let Some(active) = self.active_session.as_mut() {
            active.workers = result.workers;
            for worker in active.workers.values() {
                worker.set_client_detached(detached);
            }
        }
        if !detached {
            self.out_registry.notify_waiter();
        }

        let drain_reason = match &result.outcome {
            SessionOpOutcome::ResetOrDisconnect { is_reset: true, .. } => {
                "cancelled by USB reset"
            }
            SessionOpOutcome::ResetOrDisconnect {
                is_reset: false, ..
            } => "cancelled by USB disconnect",
            SessionOpOutcome::SetConfiguration { .. } => "cancelled by SET_CONFIGURATION",
            SessionOpOutcome::SetInterface { .. } => "cancelled by SET_INTERFACE",
            SessionOpOutcome::HostSetHalt { .. } => "endpoint halted by host",
            SessionOpOutcome::ClientEpControl {
                kind: EpControlKind::SetWedge,
                ..
            } => "endpoint wedged",
            _ => "endpoint halted",
        };
        let mut by_ep: BTreeMap<u8, Vec<InWriteJob>> = BTreeMap::new();
        for (ep_addr, job) in result.drained_in_jobs {
            by_ep.entry(ep_addr).or_default().push(job);
        }
        for (ep_addr, jobs) in by_ep {
            self.fail_drained_in_jobs(ep_addr, jobs, drain_reason);
        }

        match result.outcome {
            SessionOpOutcome::ResetOrDisconnect {
                is_reset,
                leaked,
                vbus_err,
            } => {
                self.drain_in_done_events();
                self.reset_in_budgets();
                self.state.router.apply_reset_or_disconnect();
                if self.state.device_state == DeviceState::Suspended {
                    self.state.device_state = DeviceState::Attached;
                }
                if let Some(err) = vbus_err {
                    tracing::warn!(error = %err, "vbus_draw(0) failed during reset/disconnect");
                }
                self.publish_status();
                let event = if is_reset {
                    BusEvent::Reset
                } else {
                    BusEvent::Disconnect
                };
                self.send_bus_event(event);
                if leaked {
                    self.start_detach(DetachKind::AutoError {
                        code: ErrorCode::BackendError,
                        message: "endpoint worker leaked during reset/disconnect".to_owned(),
                    });
                }
            }
            SessionOpOutcome::SetConfiguration {
                setup_gen,
                value,
                hw_names,
                restore_to,
                fatal_error,
                leaked,
            } => {
                self.update_hw_names(&hw_names);
                if let Some(err_msg) = fatal_error {
                    self.state.status_error = Some(err_msg.clone());
                    if let Some((prev_cfg, prev_alts)) = restore_to {
                        self.state.router.apply_set_configuration(prev_cfg);
                        for (iface, alt) in prev_alts {
                            self.state.router.apply_set_interface(iface, alt);
                        }
                    } else {
                        self.state.router.apply_set_configuration(0);
                    }
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
                } else {
                    self.state.router.apply_set_configuration(value);
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                        setup_gen,
                        max_len: 0,
                    });
                    self.send_bus_event(BusEvent::SetConfiguration { value });
                }
                if leaked {
                    self.start_detach(DetachKind::AutoError {
                        code: ErrorCode::BackendError,
                        message: "endpoint worker leaked during SET_CONFIGURATION".to_owned(),
                    });
                }
            }
            SessionOpOutcome::SetInterface {
                setup_gen,
                interface,
                alt_setting,
                hw_names,
                restored_alt,
                reset_to_unconfigured,
                error,
                leaked,
            } => {
                self.update_hw_names(&hw_names);
                if let Some(err_msg) = error {
                    self.state.status_error = Some(err_msg);
                    if reset_to_unconfigured {
                        self.drain_in_done_events();
                        self.reset_in_budgets();
                        self.state.router.apply_set_configuration(0);
                    } else if let Some(pa) = restored_alt {
                        self.state.router.apply_set_interface(interface, pa);
                    }
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
                } else {
                    self.state
                        .router
                        .apply_set_interface(interface, alt_setting);
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                        setup_gen,
                        max_len: 0,
                    });
                    self.send_bus_event(BusEvent::SetInterface {
                        interface,
                        alt_setting,
                    });
                }
                if leaked {
                    self.start_detach(DetachKind::AutoError {
                        code: ErrorCode::BackendError,
                        message: "endpoint worker leaked during SET_INTERFACE".to_owned(),
                    });
                }
            }
            SessionOpOutcome::HostSetHalt {
                setup_gen,
                ep_addr,
                result,
            } => match result {
                Ok(()) => {
                    self.state.router.apply_set_halt(ep_addr, true);
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                        setup_gen,
                        max_len: 0,
                    });
                }
                Err(err) => {
                    tracing::warn!(ep_addr, error = %err, "host SET_FEATURE(ENDPOINT_HALT) failed");
                    self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
                }
            },
            SessionOpOutcome::HostClearHalt {
                setup_gen,
                ep_addr,
                result,
            } => match result {
                Ok(()) => {
                    self.state.router.apply_clear_halt_and_wedge(ep_addr);
                    self.publish_status();
                    self.submit_ep0_cmd(Ep0Cmd::ReadOut {
                        setup_gen,
                        max_len: 0,
                    });
                }
                Err(err) => {
                    tracing::warn!(ep_addr, error = %err, "host CLEAR_FEATURE(ENDPOINT_HALT) failed");
                    self.submit_ep0_cmd(Ep0Cmd::Stall { setup_gen });
                }
            },
            SessionOpOutcome::ClientEpControl {
                controller_id,
                request_id,
                ep_addr,
                kind,
                result,
            } => {
                let notify_client = self.active_controller_id() == Some(controller_id)
                    && !self.is_controller_detached();
                match result {
                    Ok(()) => {
                        match kind {
                            EpControlKind::SetHalt => self.state.router.apply_set_halt(ep_addr, true),
                            EpControlKind::SetWedge => self.state.router.apply_set_wedge(ep_addr),
                            EpControlKind::ClearHalt => {
                                self.state.router.apply_clear_halt_and_wedge(ep_addr);
                            }
                        }
                        self.publish_status();
                        self.emit_cmd_ok(kind.command_name(), request_id, Some(ep_addr), Vec::new());
                        if notify_client {
                            self.send_ack(request_id, kind.command_name());
                        }
                    }
                    Err(err) => {
                        let code = err.to_error_code();
                        let msg = err.to_string();
                        self.emit_cmd_err(
                            kind.command_name(),
                            request_id,
                            Some(ep_addr),
                            Some(code),
                            msg.clone(),
                        );
                        if notify_client {
                            self.send_error(code, msg, request_id);
                        }
                    }
                }
            }
        }

        if self.ep0_state == Ep0State::Idle
            && self.session_op.is_none()
            && self.lifecycle_op.is_none()
            && let Some(next_setup) = self.deferred_control.take()
        {
            self.deferred_control_deadline = None;
            self.dispatch_control(next_setup);
        }
    }

    fn drain_in_done_events(&mut self) {
        let mut pending = Vec::new();
        if let Some(session) = self.active_session.as_mut() {
            while let Ok(done) = session.in_done_rx.try_recv() {
                pending.push(done);
            }
        }
        for done in pending {
            self.handle_in_done(done);
        }
    }

    fn update_hw_names(&mut self, hw_names: &[(u8, u8, u8, u8, String)]) {
        if hw_names.is_empty() {
            return;
        }
        let Some(resolved) = self.state.router.resolved_mut() else {
            return;
        };
        for (cfg_val, iface, alt, ep_addr, name) in hw_names {
            if let Some(cfg) = resolved.configs.iter_mut().find(|c| c.config_value == *cfg_val)
                && let Some(ep) = cfg.endpoints.iter_mut().find(|e| {
                    e.interface == *iface && e.alt_setting == *alt && e.ep_addr == *ep_addr
                })
            {
                ep.hw_name = name.clone();
            }
        }
    }
}

fn empty_placeholder_profile() -> DeviceProfile {
    use fake_usbd_protocol::{
        ControlAction, DescriptorSpec, DeviceDescriptorInput, StringsSpec,
    };
    DeviceProfile {
        name: String::new(),
        speed: UsbSpeed::High,
        udc_driver: None,
        udc_device: None,
        disconnect_policy: DisconnectPolicy::Detach,
        allow_nonstandard: false,
        descriptors: DescriptorSpec {
            device: DeviceDescriptorInput::Structured {
                bcd_usb: 0x0200,
                device_class: 0,
                device_subclass: 0,
                device_protocol: 0,
                max_packet_size0: 64,
                vendor_id: 0,
                product_id: 0,
                bcd_device: 0,
                manufacturer_index: 0,
                product_index: 0,
                serial_index: 0,
                num_configurations: Some(0),
            },
            configs: Vec::new(),
            strings: StringsSpec::default(),
            extra_descriptors: Vec::new(),
        },
        control_rules: Vec::new(),
        default_unmatched: ControlAction::Stall,
        initial_buffers: BTreeMap::new(),
    }
}

fn select_udc(
    udcs: &[UdcEntry],
    driver: Option<&str>,
    device: Option<&str>,
) -> Result<UdcEntry, (ErrorCode, String)> {
    let matches: Vec<&UdcEntry> = udcs
        .iter()
        .filter(|u| {
            driver.is_none_or(|d| u.driver_name == d) && device.is_none_or(|d| u.device_name == d)
        })
        .collect();
    match matches.len() {
        0 => Err((
            ErrorCode::UdcNotFound,
            "no matching USB device controller found".to_owned(),
        )),
        1 => Ok(matches[0].clone()),
        n => Err((
            ErrorCode::InvalidRequest,
            format!("ambiguous UDC selection: {n} controllers matched; specify --udc-driver/--udc-device"),
        )),
    }
}

fn cmd_controller_id(cmd: &EngineCmd) -> Option<u64> {
    match cmd {
        EngineCmd::ListUdcs { controller_id, .. }
        | EngineCmd::GetStatus { controller_id, .. }
        | EngineCmd::Configure { controller_id, .. }
        | EngineCmd::Attach { controller_id, .. }
        | EngineCmd::Detach { controller_id, .. }
        | EngineCmd::UpdateBuffer { controller_id, .. }
        | EngineCmd::EpSetHalt { controller_id, .. }
        | EngineCmd::EpClearHalt { controller_id, .. }
        | EngineCmd::EpSetWedge { controller_id, .. }
        | EngineCmd::EpInData { controller_id, .. } => Some(*controller_id),
        EngineCmd::StartupAttach { .. } => None,
    }
}

fn emit_cmd_tap(tap: &TapHub, cmd: &EngineCmd) -> Option<(&'static str, Option<u32>, Option<u8>)> {
    match cmd {
        EngineCmd::Configure {
            request_id,
            profile,
            attach,
            ..
        } => {
            tap.emit_command_configure(
                *request_id,
                ConfigureCommandTap {
                    profile_name: &profile.name,
                    attach: *attach,
                    speed: profile.speed,
                    disconnect_policy: profile.disconnect_policy,
                    num_configs: profile.descriptors.configs.len().min(u32::MAX as usize) as u32,
                    num_rules: profile.control_rules.len().min(u32::MAX as usize) as u32,
                },
            );
            Some(("configure", *request_id, None))
        }
        EngineCmd::Attach { request_id, .. } => {
            tap.emit_command_simple("attach", *request_id);
            Some(("attach", *request_id, None))
        }
        EngineCmd::Detach { request_id, .. } => {
            tap.emit_command_simple("detach", *request_id);
            Some(("detach", *request_id, None))
        }
        EngineCmd::UpdateBuffer {
            request_id,
            buffer_id,
            data,
            ..
        } => {
            tap.emit_command_update_buffer(*request_id, buffer_id, data);
            Some(("update_buffer", *request_id, None))
        }
        EngineCmd::EpSetHalt {
            request_id,
            ep_addr,
            ..
        } => {
            tap.emit_command_endpoint("ep_set_halt", *request_id, *ep_addr);
            Some(("ep_set_halt", *request_id, Some(*ep_addr)))
        }
        EngineCmd::EpClearHalt {
            request_id,
            ep_addr,
            ..
        } => {
            tap.emit_command_endpoint("ep_clear_halt", *request_id, *ep_addr);
            Some(("ep_clear_halt", *request_id, Some(*ep_addr)))
        }
        EngineCmd::EpSetWedge {
            request_id,
            ep_addr,
            ..
        } => {
            tap.emit_command_endpoint("ep_set_wedge", *request_id, *ep_addr);
            Some(("ep_set_wedge", *request_id, Some(*ep_addr)))
        }
        EngineCmd::ListUdcs { .. }
        | EngineCmd::GetStatus { .. }
        | EngineCmd::EpInData { .. }
        | EngineCmd::StartupAttach { .. } => None,
    }
}

pub(crate) fn emit_cmd_busy_tap(tap: &TapHub, cmd: &EngineCmd) {
    if !tap.has_subscribers() {
        return;
    }
    if let Some((command, request_id, ep_addr)) = emit_cmd_tap(tap, cmd) {
        tap.emit_command_result(CommandResultTap {
            command,
            request_id,
            ep_addr,
            ok: false,
            error_code: Some(ErrorCode::Busy),
            message: Some("daemon command queue full".to_owned()),
            warnings: Vec::new(),
        });
    }
}

fn ep0_setup_action_for_ep0_action(action: &Ep0Action) -> Ep0SetupAction {
    match action {
        Ep0Action::WriteIn { .. } => Ep0SetupAction::WriteIn,
        Ep0Action::ReadOut(_) => Ep0SetupAction::ReadOut,
        Ep0Action::ReadOutAndStoreBuffer { .. } => Ep0SetupAction::ReadOutBuffer,
        Ep0Action::ReadOutAndNotify { .. } => Ep0SetupAction::ReadOutNotify,
        Ep0Action::Stall => Ep0SetupAction::Stall,
        Ep0Action::Forward { .. } => Ep0SetupAction::Forward,
    }
}

fn ep0_setup_action_for_decision(decision: &RouteDecision) -> Ep0SetupAction {
    match decision {
        RouteDecision::Ep0(action) => ep0_setup_action_for_ep0_action(action),
        RouteDecision::SetConfiguration { .. } => Ep0SetupAction::SetConfiguration,
        RouteDecision::SetInterface { .. } => Ep0SetupAction::SetInterface,
        RouteDecision::SetEndpointHalt { .. } => Ep0SetupAction::SetEndpointHalt,
        RouteDecision::ClearEndpointHalt { .. } => Ep0SetupAction::ClearEndpointHalt,
    }
}

fn spawn_teardown(
    session: ActiveSession,
    out_registry: &OutRegistry,
    tap: &TapHub,
) -> oneshot::Receiver<TeardownReport> {
    out_registry.clear();
    // Drop receivers before joining threads so blocking sends can never deadlock.
    let ActiveSession {
        session,
        event_reader,
        event_rx,
        ep0_worker,
        ep0_done_rx,
        in_done_tx,
        mut in_done_rx,
        workers,
        ..
    } = session;
    drop(event_rx);
    drop(ep0_done_rx);
    // Close before draining so concurrent worker sends linearize into either this drain or
    // workers' TrySendError::Closed tap fallback.
    in_done_rx.close();
    while let Ok(done) = in_done_rx.try_recv() {
        tap.emit_ep_in_complete(
            done.ep_addr,
            done.request_id,
            done.ok,
            done.bytes_written,
            done.error,
        );
    }
    drop(in_done_rx);
    drop(in_done_tx);

    let tap = tap.clone();
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let mut report = TeardownReport::default();
        for (ep_addr, worker) in workers {
            let (joined, _res, drained) = worker.stop_and_disable(&*session);
            if !joined {
                report.any_worker_leak = true;
            }
            for job in drained {
                tap.emit_ep_in_complete(
                    ep_addr,
                    job.request_id,
                    false,
                    0,
                    Some("cancelled by detach".to_owned()),
                );
            }
        }
        if !event_reader.stop_and_join(&*session) {
            report.event_leak = true;
        }
        if !ep0_worker.stop_and_join(&*session) {
            report.ep0_leak = true;
        }
        if !report.has_leak() {
            let _ = session.vbus_draw(0);
        }
        drop(session);
        let _ = tx.send(report);
    });
    rx
}

struct EndpointSpawnCtx<'a> {
    session: &'a Arc<dyn GadgetSession>,
    eps_info: &'a [EpInfo],
    in_done_tx: &'a mpsc::Sender<InDone>,
    out_registry: &'a OutRegistry,
    tap: &'a TapHub,
    controller_detached: bool,
}

type EnableSetSuccess = (BTreeMap<u8, EpWorker>, Vec<(u8, u8, u8, u8, String)>);
type EnableSetFailure = (BTreeMap<u8, EpWorker>, String, bool);

fn enable_endpoint_set(
    ctx: &EndpointSpawnCtx<'_>,
    eps: &[ResolvedEndpointPlan],
) -> Result<EnableSetSuccess, EnableSetFailure> {
    let sorted = allocator::sort_endpoints_for_enable(eps);
    let mut workers = BTreeMap::new();
    let mut hw_names = Vec::with_capacity(sorted.len());

    for ep in sorted {
        let handle = match ctx.session.ep_enable(&ep.desc_9b) {
            Ok(h) => h,
            Err(err) => {
                return Err((
                    workers,
                    format!("ep_enable failed for 0x{:02x}: {err}", ep.ep_addr),
                    false,
                ));
            }
        };
        let hw_name = ctx
            .eps_info
            .iter()
            .find(|info| info.kernel_index == handle.0)
            .map_or_else(|| ep.hw_name.clone(), |info| info.name.clone());
        hw_names.push((
            ep.config_value,
            ep.interface,
            ep.alt_setting,
            ep.ep_addr,
            hw_name,
        ));

        let worker = if (ep.ep_addr & 0x80) != 0 {
            EpWorker::spawn_in(
                Arc::clone(ctx.session),
                handle,
                ep.ep_addr,
                ctx.in_done_tx.clone(),
                ctx.tap.clone(),
            )
        } else {
            match EpWorker::spawn_out(
                Arc::clone(ctx.session),
                handle,
                ep.ep_addr,
                ep.transfer,
                ep.max_packet_size,
                ctx.controller_detached,
                ctx.out_registry.notifier(),
                ctx.tap.clone(),
            ) {
                Ok(w) => {
                    if let Some(q) = w.out_queue() {
                        ctx.out_registry.register(ep.ep_addr, q);
                    }
                    w
                }
                Err(err) => {
                    let _ = ctx.session.ep_disable(handle);
                    return Err((
                        workers,
                        format!("failed to spawn OUT worker for 0x{:02x}: {err}", ep.ep_addr),
                        false,
                    ));
                }
            }
        };
        workers.insert(ep.ep_addr, worker);
    }

    Ok((workers, hw_names))
}

type HwNamePatch = (u8, u8, u8, u8, String);
type RestoreResult = (
    BTreeMap<u8, EpWorker>,
    Vec<HwNamePatch>,
    Option<(u8, BTreeMap<u8, u8>)>,
    String,
    bool,
);

fn attempt_restore_config(
    ctx: &EndpointSpawnCtx<'_>,
    resolved: &allocator::ResolvedDescriptors,
    prev_config: u8,
    prev_alts: &BTreeMap<u8, u8>,
    original_err: String,
) -> RestoreResult {
    if prev_config == 0 {
        let _ = ctx.session.vbus_draw(0);
        return (BTreeMap::new(), Vec::new(), None, original_err, false);
    }
    let Some(prev_cfg) = resolved.config(prev_config) else {
        let _ = ctx.session.vbus_draw(0);
        return (BTreeMap::new(), Vec::new(), None, original_err, false);
    };
    let restore_eps: Vec<ResolvedEndpointPlan> = prev_cfg
        .endpoints
        .iter()
        .filter(|ep| prev_alts.get(&ep.interface).copied().unwrap_or(0) == ep.alt_setting)
        .cloned()
        .collect();
    match enable_endpoint_set(ctx, &restore_eps) {
        Ok((workers, hw_names)) => {
            let units = (prev_cfg.max_power_ma / 2).min(255) as u8;
            let _ = ctx.session.vbus_draw(units);
            if let Err(err) = ctx.session.configure() {
                ctx.out_registry.clear();
                let mut leaked = false;
                for (_, w) in workers {
                    let (joined, _, _) = w.stop_and_disable(&**ctx.session);
                    if !joined {
                        leaked = true;
                    }
                }
                let _ = ctx.session.vbus_draw(0);
                return (
                    BTreeMap::new(),
                    Vec::new(),
                    None,
                    format!("{original_err}; restore configure failed: {err}"),
                    leaked,
                );
            }
            (
                workers,
                hw_names,
                Some((prev_config, prev_alts.clone())),
                original_err,
                false,
            )
        }
        Err((partial, restore_err, mut leaked)) => {
            ctx.out_registry.clear();
            for (_, w) in partial {
                let (joined, _, _) = w.stop_and_disable(&**ctx.session);
                if !joined {
                    leaked = true;
                }
            }
            let _ = ctx.session.vbus_draw(0);
            (
                BTreeMap::new(),
                Vec::new(),
                None,
                format!("{original_err}; restore failed: {restore_err}"),
                leaked,
            )
        }
    }
}

enum LifecycleReady {
    UdcCheck(Result<UdcEntry, (ErrorCode, String)>),
    Teardown(TeardownReport),
    Settled,
    SessionOpened(OpenedSessionResult),
}

async fn recv_opt_unbounded<T>(rx: Option<&mut mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_opt_mpsc<T>(rx: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn try_recv_ep0_done(session: &mut Option<ActiveSession>) -> Option<Ep0Done> {
    session.as_mut()?.ep0_done_rx.try_recv().ok()
}

async fn wait_session_op(
    slot: &mut Option<oneshot::Receiver<SessionOpResult>>,
) -> Result<SessionOpResult, oneshot::error::RecvError> {
    match slot.as_mut() {
        Some(rx) => rx.await,
        None => std::future::pending().await,
    }
}

async fn wait_lifecycle_op(slot: &mut Option<LifecycleOp>) -> LifecycleReady {
    let Some(op) = slot.as_mut() else {
        std::future::pending().await
    };
    match op {
        LifecycleOp::PrecheckConfigure { reply_rx, .. }
        | LifecycleOp::PrecheckAttach { reply_rx, .. } => {
            let res = reply_rx.await.unwrap_or_else(|_| {
                Err((ErrorCode::BackendError, "UDC check cancelled".to_owned()))
            });
            LifecycleReady::UdcCheck(res)
        }
        LifecycleOp::Detaching { reply_rx, .. } => {
            let report = reply_rx.await.unwrap_or_default();
            LifecycleReady::Teardown(report)
        }
        LifecycleOp::SettleBeforeOpen { sleep_fut, .. } => {
            sleep_fut.as_mut().await;
            LifecycleReady::Settled
        }
        LifecycleOp::OpeningSession { reply_rx, .. } => {
            let res = reply_rx.await.unwrap_or(Err(BackendError::Failed));
            LifecycleReady::SessionOpened(res)
        }
    }
}

#[cfg(test)]
mod tests {
    use fake_usbd_protocol::{ControlAction, ControlRule, HexBytes, SetupMatcher};

    use super::*;
    use crate::backend::mock::MockBackend;

    fn buffer_round_trip_profile() -> DeviceProfile {
        let mut profile = empty_placeholder_profile();
        profile.name = "deferred-control-unit".to_owned();
        profile.allow_nonstandard = true;
        profile.initial_buffers = BTreeMap::from([("ctrl_buf".to_owned(), HexBytes(vec![0xAA, 0xBB]))]);
        profile.control_rules = vec![
            ControlRule {
                name: Some("set_ctrl_buf".to_owned()),
                matcher: SetupMatcher {
                    bm_request_type: Some(0x21),
                    bm_request_type_mask: None,
                    b_request: Some(0x09),
                    w_value: Some(0x0200),
                    w_value_mask: None,
                    w_index: Some(0),
                    w_index_mask: None,
                    w_length_min: None,
                    w_length_max: None,
                },
                action: ControlAction::Buffer {
                    buffer_id: "ctrl_buf".to_owned(),
                    notify_on_write: true,
                },
            },
            ControlRule {
                name: Some("get_ctrl_buf".to_owned()),
                matcher: SetupMatcher {
                    bm_request_type: Some(0xA1),
                    bm_request_type_mask: None,
                    b_request: Some(0x01),
                    w_value: Some(0x0100),
                    w_value_mask: None,
                    w_index: Some(0),
                    w_index_mask: None,
                    w_length_min: None,
                    w_length_max: None,
                },
                action: ControlAction::Buffer {
                    buffer_id: "ctrl_buf".to_owned(),
                    notify_on_write: false,
                },
            },
        ];
        profile
    }

    #[tokio::test]
    async fn deferred_control_queues_while_in_flight_and_dispatches_after_commit() {
        let (mock_backend, mock) = MockBackend::with_musb_hdrc();
        let udc = mock_backend.list_udcs().unwrap().remove(0);
        let session = mock_backend.open_session(&udc, UsbSpeed::High).unwrap();
        let eps_info = session.eps_info().unwrap();

        let profile = buffer_round_trip_profile();
        let compiled = profile.validate_and_compile().unwrap().descriptors;
        let router = RouterState::new(&profile);
        let (_cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
        let (_urgent_tx, urgent_rx) = mpsc::channel(URGENT_CHANNEL_CAP);
        let (status_tx, _status_rx) = watch::channel(fake_usbd_protocol::DaemonStatus::default());
        let (lane1_tx, mut lane1_rx) = mpsc::channel(LANE1_CHANNEL_CAP);
        let controller_sem = Arc::new(Semaphore::new(1));
        let permit = controller_sem.try_acquire_owned().unwrap();
        // Use a dedicated noop EventReader so no background thread consumes mock events.
        let noop_event_session = Arc::new(NoopEventSession::default());
        let (event_reader, event_rx) = EventReader::spawn(Arc::clone(&noop_event_session) as Arc<dyn GadgetSession>);
        let (ep0_worker, ep0_done_rx) = Ep0Worker::spawn(Arc::clone(&session), Clock::real());
        let (in_done_tx, in_done_rx) = mpsc::channel(IN_DONE_CHANNEL_CAP);
        let out_registry = OutRegistry::new();
        let tap = TapHub::new();

        let mut engine = Engine::new(EngineInit {
            backend: Arc::new(mock_backend),
            clock: Clock::real(),
            default_udc_driver: None,
            default_udc_device: None,
            cmd_rx,
            urgent_rx,
            status_tx,
            out_registry: out_registry.clone(),
            tap: tap.clone(),
            state: EngineState {
                device_state: DeviceState::Attached,
                loaded_profile: Some(LoadedProfile { profile, compiled }),
                router,
                status_error: None,
            },
            controller_connected: Arc::new(AtomicBool::new(true)),
        });
        engine.active_session = Some(ActiveSession {
            session: Arc::clone(&session),
            eps_info,
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            in_done_tx,
            in_done_rx,
            workers: BTreeMap::new(),
        });
        engine.active_controller = Some(ControllerSlot {
            id: 1,
            lane1_tx: Some(lane1_tx),
            permit,
        });

        let set_buf = SetupPacket {
            bm_request_type: 0x21,
            b_request: 0x09,
            w_value: 0x0200,
            w_index: 0,
            w_length: 2,
        };
        let get_buf = SetupPacket {
            bm_request_type: 0xA1,
            b_request: 0x01,
            w_value: 0x0100,
            w_index: 0,
            w_length: 2,
        };

        mock.hold_next_ep0();
        mock.inject_ep0_out_data(vec![0x77, 0x88]);
        mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
        let _ = session.fetch_event().unwrap();
        engine.handle_control_event(set_buf);
        let first_gen = match engine.ep0_state {
            Ep0State::InFlight {
                setup_gen,
                stale: false,
                is_cleanup: false,
            } => setup_gen,
            other => panic!("expected in-flight SET_REPORT, got {other:?}"),
        };
        assert!(mock.wait_for_ep0_held(Duration::from_secs(3)));

        // Second SETUP arriving while ep0_read is in flight must be deferred without overwriting commit state.
        engine.handle_control_event(get_buf);
        assert_eq!(engine.deferred_control, Some(get_buf));
        assert!(engine.deferred_control_deadline.is_some());
        assert_eq!(
            engine.ep0_state,
            Ep0State::InFlight {
                setup_gen: first_gen,
                stale: false,
                is_cleanup: false,
            }
        );

        // Release SET_REPORT, stage GET_REPORT pending state, and complete the first op.
        assert!(mock.release_ep0());
        let first_done = engine
            .active_session
            .as_mut()
            .unwrap()
            .ep0_done_rx
            .recv()
            .await
            .unwrap();
        mock.inject_event(RawUsbEvent::Control(get_buf)).unwrap();
        let _ = session.fetch_event().unwrap();
        engine.handle_ep0_done(first_done);

        assert!(engine.deferred_control.is_none());
        assert!(engine.deferred_control_deadline.is_none());
        assert!(matches!(
            lane1_rx.try_recv(),
            Ok(Lane1Item::Json(ServerMessage::UsbEvent {
                event: BusEvent::BufferWritten { buffer_id, .. }
            })) if buffer_id == "ctrl_buf"
        ));

        let second_done = engine
            .active_session
            .as_mut()
            .unwrap()
            .ep0_done_rx
            .recv()
            .await
            .unwrap();
        assert!(matches!(second_done.result, Ep0Result::Written(2)));
        assert_eq!(mock.captured_ep0_writes(), vec![(vec![0x77, 0x88], false)]);

        let ActiveSession {
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            ..
        } = engine.active_session.take().unwrap();
        drop(event_rx);
        drop(ep0_done_rx);
        assert!(event_reader.stop_and_join(&*noop_event_session));
        assert!(ep0_worker.stop_and_join(&*session));
    }

    #[tokio::test]
    async fn failed_cleanup_stall_after_stale_disconnected_does_not_loop() {
        let (mock_backend, mock) = MockBackend::with_musb_hdrc();
        let udc = mock_backend.list_udcs().unwrap().remove(0);
        let session = mock_backend.open_session(&udc, UsbSpeed::High).unwrap();
        let eps_info = session.eps_info().unwrap();

        let profile = buffer_round_trip_profile();
        let compiled = profile.validate_and_compile().unwrap().descriptors;
        let router = RouterState::new(&profile);
        let (_cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
        let (_urgent_tx, urgent_rx) = mpsc::channel(URGENT_CHANNEL_CAP);
        let (status_tx, _status_rx) = watch::channel(fake_usbd_protocol::DaemonStatus::default());
        let noop_event_session = Arc::new(NoopEventSession::default());
        let (event_reader, event_rx) =
            EventReader::spawn(Arc::clone(&noop_event_session) as Arc<dyn GadgetSession>);
        let (ep0_worker, ep0_done_rx) = Ep0Worker::spawn(Arc::clone(&session), Clock::real());
        let (in_done_tx, in_done_rx) = mpsc::channel(IN_DONE_CHANNEL_CAP);

        let mut engine = Engine::new(EngineInit {
            backend: Arc::new(mock_backend),
            clock: Clock::real(),
            default_udc_driver: None,
            default_udc_device: None,
            cmd_rx,
            urgent_rx,
            status_tx,
            out_registry: OutRegistry::new(),
            tap: TapHub::new(),
            state: EngineState {
                device_state: DeviceState::Attached,
                loaded_profile: Some(LoadedProfile { profile, compiled }),
                router,
                status_error: None,
            },
            controller_connected: Arc::new(AtomicBool::new(false)),
        });
        engine.active_session = Some(ActiveSession {
            session: Arc::clone(&session),
            eps_info,
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            in_done_tx,
            in_done_rx,
            workers: BTreeMap::new(),
        });

        let set_buf = SetupPacket {
            bm_request_type: 0x21,
            b_request: 0x09,
            w_value: 0x0200,
            w_index: 0,
            w_length: 2,
        };
        mock.hold_next_ep0();
        mock.inject_ep0_stall_error(BackendError::Failed);
        mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
        let _ = session.fetch_event().unwrap();
        engine.handle_control_event(set_buf);
        let first_gen = match engine.ep0_state {
            Ep0State::InFlight {
                setup_gen,
                stale: false,
                is_cleanup: false,
            } => setup_gen,
            other => panic!("expected in-flight SET_REPORT, got {other:?}"),
        };
        assert!(mock.wait_for_ep0_held(Duration::from_secs(3)));

        // Mark the in-flight operation stale, then complete it with Disconnected.
        engine.ep0_state = Ep0State::InFlight {
            setup_gen: first_gen,
            stale: true,
            is_cleanup: false,
        };
        // inject_ep0_error already wakes and aborts the held ep0_read.
        mock.inject_ep0_error(BackendError::Disconnected);
        let first_done = engine
            .active_session
            .as_mut()
            .unwrap()
            .ep0_done_rx
            .recv()
            .await
            .unwrap();
        assert!(matches!(
            first_done.result,
            Ep0Result::Error(BackendError::Disconnected)
        ));
        mock.take_calls();
        engine.handle_ep0_done(first_done);

        assert!(matches!(
            engine.ep0_state,
            Ep0State::InFlight {
                stale: true,
                is_cleanup: true,
                ..
            }
        ));
        let cleanup_done = engine
            .active_session
            .as_mut()
            .unwrap()
            .ep0_done_rx
            .recv()
            .await
            .unwrap();
        assert!(cleanup_done.is_cleanup);
        assert!(matches!(
            cleanup_done.result,
            Ep0Result::Error(BackendError::Failed)
        ));
        engine.handle_ep0_done(cleanup_done);

        assert_eq!(engine.ep0_state, Ep0State::Idle);
        let stall_count = mock
            .calls()
            .iter()
            .filter(|c| matches!(c, crate::backend::mock::MockCall::Ep0Stall))
            .count();
        assert_eq!(stall_count, 1, "failed CleanupStall must never chain/loop");

        let ActiveSession {
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            ..
        } = engine.active_session.take().unwrap();
        drop(event_rx);
        drop(ep0_done_rx);
        assert!(event_reader.stop_and_join(&*noop_event_session));
        assert!(ep0_worker.stop_and_join(&*session));
    }

    #[tokio::test]
    async fn deferred_control_double_timeout_drops_third_without_clobbering_second() {
        let (mock_backend, mock) = MockBackend::with_musb_hdrc();
        let udc = mock_backend.list_udcs().unwrap().remove(0);
        let session = mock_backend.open_session(&udc, UsbSpeed::High).unwrap();
        let eps_info = session.eps_info().unwrap();

        let profile = buffer_round_trip_profile();
        let compiled = profile.validate_and_compile().unwrap().descriptors;
        let router = RouterState::new(&profile);
        let (_cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
        let (_urgent_tx, urgent_rx) = mpsc::channel(URGENT_CHANNEL_CAP);
        let (status_tx, _status_rx) = watch::channel(fake_usbd_protocol::DaemonStatus::default());
        let noop_event_session = Arc::new(NoopEventSession::default());
        let (event_reader, event_rx) =
            EventReader::spawn(Arc::clone(&noop_event_session) as Arc<dyn GadgetSession>);
        let (ep0_worker, ep0_done_rx) = Ep0Worker::spawn(Arc::clone(&session), Clock::real());
        let (in_done_tx, in_done_rx) = mpsc::channel(IN_DONE_CHANNEL_CAP);
        let tap = TapHub::new();
        let mut tap_sub = tap
            .try_subscribe(fake_usbd_protocol::ObserveFilter::default())
            .unwrap();

        let mut engine = Engine::new(EngineInit {
            backend: Arc::new(mock_backend),
            clock: Clock::real(),
            default_udc_driver: None,
            default_udc_device: None,
            cmd_rx,
            urgent_rx,
            status_tx,
            out_registry: OutRegistry::new(),
            tap,
            state: EngineState {
                device_state: DeviceState::Attached,
                loaded_profile: Some(LoadedProfile { profile, compiled }),
                router,
                status_error: None,
            },
            controller_connected: Arc::new(AtomicBool::new(false)),
        });
        engine.active_session = Some(ActiveSession {
            session: Arc::clone(&session),
            eps_info,
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            in_done_tx,
            in_done_rx,
            workers: BTreeMap::new(),
        });

        let set_buf = SetupPacket {
            bm_request_type: 0x21,
            b_request: 0x09,
            w_value: 0x0200,
            w_index: 0,
            w_length: 2,
        };
        let get_buf = SetupPacket {
            bm_request_type: 0xA1,
            b_request: 0x01,
            w_value: 0x0100,
            w_index: 0,
            w_length: 2,
        };

        // Hold SETUP #1 in flight inside ep0_read.
        mock.hold_next_ep0();
        mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
        let _ = session.fetch_event().unwrap();
        engine.handle_control_event(set_buf);
        assert!(mock.wait_for_ep0_held(Duration::from_secs(3)));

        // Defer SETUP #2, then time out #1 so #2 occupies ep0_worker's 1-deep slot.
        engine.handle_control_event(set_buf);
        engine.handle_deferred_control_timeout();
        let second_state = engine.ep0_state;
        assert!(matches!(second_state, Ep0State::InFlight { .. }));
        assert!(engine.pending_ep0_commit.is_some());
        assert!(
            engine
                .active_session
                .as_ref()
                .unwrap()
                .ep0_worker
                .is_slot_occupied()
        );

        // Defer SETUP #3, then trigger a second timeout while #1 is still held.
        // #3 must be dropped without clobbering #2's state or pending buffer commit.
        engine.handle_control_event(get_buf);
        engine.handle_deferred_control_timeout();
        assert_eq!(engine.ep0_state, second_state);
        assert!(engine.pending_ep0_commit.is_some());
        assert!(engine.deferred_control.is_none());
        let saw_dropped = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(rec) = tap_sub.recv().await {
                if matches!(
                    rec.payload,
                    fake_usbd_protocol::TapPayload::Ep0Setup {
                        setup,
                        action: Ep0SetupAction::DeferredDropped,
                        ..
                    } if setup == get_buf
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("timed out waiting for DeferredDropped tap record");
        assert!(saw_dropped, "expected DeferredDropped for third SETUP");

        // Release #1 and #2 cleanly so worker teardown joins without waiting.
        assert!(mock.release_ep0());
        let ActiveSession {
            event_reader,
            event_rx,
            ep0_worker,
            ep0_done_rx,
            ..
        } = engine.active_session.take().unwrap();
        drop(event_rx);
        drop(ep0_done_rx);
        assert!(event_reader.stop_and_join(&*noop_event_session));
        assert!(ep0_worker.stop_and_join(&*session));
    }

    #[derive(Default)]
    struct NoopEventSession {
        interrupted: std::sync::Mutex<bool>,
        cond: std::sync::Condvar,
    }

    impl GadgetSession for NoopEventSession {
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
            let mut flag = self.interrupted.lock().unwrap();
            while !*flag {
                flag = self.cond.wait(flag).unwrap();
            }
            *flag = false;
            Err(BackendError::Interrupted)
        }
        fn ep0_write(&self, _data: &[u8], _zero: bool) -> Result<usize, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep0_read(&self, _max_len: usize) -> Result<Vec<u8>, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep0_stall(&self) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_enable(&self, _desc_9b: &[u8; 9]) -> Result<crate::backend::EpHandle, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_disable(&self, _handle: crate::backend::EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_read(
            &self,
            _handle: crate::backend::EpHandle,
            _max_len: usize,
        ) -> Result<Vec<u8>, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_write(
            &self,
            _handle: crate::backend::EpHandle,
            _data: &[u8],
            _zero: bool,
        ) -> Result<usize, BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_set_halt(&self, _handle: crate::backend::EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_clear_halt(&self, _handle: crate::backend::EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn ep_set_wedge(&self, _handle: crate::backend::EpHandle) -> Result<(), BackendError> {
            Err(BackendError::Unsupported)
        }
        fn interrupt_waiters(&self) {
            *self.interrupted.lock().unwrap() = true;
            self.cond.notify_all();
        }
        fn interrupt_ep(&self, _handle: crate::backend::EpHandle) {}
        fn interrupt_ep0(&self) {}
    }
}
