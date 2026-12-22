use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fake_usbd_protocol::{
    BinaryFrame, ClientMessage, ClientRole, ErrorCode, MAX_PRE_AUTH_MESSAGE_BYTES,
    MAX_WS_MESSAGE_BYTES, ObserveFilter, PROTOCOL_VERSION, ServerMessage, TapRecord,
};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_hdr_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::clock::Clock;
use crate::engine::{EngineCmd, EngineHandles, LANE1_CHANNEL_CAP, Lane1Item, UrgentCmd};
use crate::tap::TapSubscription;
use crate::workers::OutPacketReceiver;

pub const PRE_AUTH_MAX_TOTAL: usize = 8;
pub const PRE_AUTH_MAX_PER_IP: usize = 2;
pub const OBSERVER_MAX_TOTAL: usize = 8;
pub const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_PRE_AUTH_PINGS: u8 = 8;
pub const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
pub const WS_PING_INTERVAL: Duration = Duration::from_secs(10);
pub const WS_PONG_TIMEOUT: Duration = Duration::from_secs(25);
const LANE1_BATCH_LIMIT: usize = 8;

#[derive(Clone)]
pub struct ServerConfig {
    pub auth_token: Option<String>,
    pub engine: EngineHandles,
    pub clock: Clock,
    /// Optional active pre-auth connection count. Because decrements run after
    /// releasing `per_ip` and `permit`, the value can transiently exceed the cap
    /// under concurrent connect/disconnect churn; `0` implies all slots are free.
    pub pre_auth_active: Option<Arc<AtomicUsize>>,
}

#[derive(Clone)]
struct AuthState {
    expected_digest: Option<[u8; 32]>,
}

impl AuthState {
    fn new(token: Option<&str>) -> Self {
        Self {
            expected_digest: token.map(digest_token),
        }
    }

    fn is_enabled(&self) -> bool {
        self.expected_digest.is_some()
    }
}

pub fn digest_token(token: &str) -> [u8; 32] {
    let hash = Sha256::digest(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&hash);
    out
}

/// Compares `candidate` against a SHA-256 token digest using a branchless
/// XOR-fold wrapped in `std::hint::black_box`.
pub fn verify_token(expected_digest: &[u8; 32], candidate: &str) -> bool {
    let actual = Sha256::digest(candidate.as_bytes());
    let mut diff: u8 = 0;
    for (a, b) in expected_digest.iter().zip(actual.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

struct PreAuthTracker {
    sem: Arc<Semaphore>,
    per_ip: Mutex<HashMap<IpAddr, usize>>,
    active_counter: Option<Arc<AtomicUsize>>,
}

impl PreAuthTracker {
    fn new(active_counter: Option<Arc<AtomicUsize>>) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(PRE_AUTH_MAX_TOTAL)),
            per_ip: Mutex::new(HashMap::new()),
            active_counter,
        }
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<PreAuthGuard> {
        let permit = self.sem.clone().try_acquire_owned().ok()?;
        let canonical = ip.to_canonical();
        {
            let mut map = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
            let count = map.entry(canonical).or_insert(0);
            if *count >= PRE_AUTH_MAX_PER_IP {
                return None;
            }
            *count += 1;
            if let Some(counter) = self.active_counter.as_ref() {
                counter.fetch_add(1, Ordering::Release);
            }
        }
        Some(PreAuthGuard {
            tracker: Arc::clone(self),
            canonical_ip: canonical,
            permit: Some(permit),
        })
    }
}

struct PreAuthGuard {
    tracker: Arc<PreAuthTracker>,
    canonical_ip: IpAddr,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for PreAuthGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .tracker
                .per_ip
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(count) = map.get_mut(&self.canonical_ip) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.canonical_ip);
                }
            }
        }
        drop(self.permit.take());
        if let Some(counter) = self.tracker.active_counter.as_ref() {
            counter.fetch_sub(1, Ordering::Release);
        }
    }
}

fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg
}

pub async fn serve(
    listener: TcpListener,
    config: ServerConfig,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    let auth = AuthState::new(config.auth_token.as_deref());
    let engine = config.engine;
    let pre_auth = Arc::new(PreAuthTracker::new(config.pre_auth_active));
    let clock = config.clock;
    let observer_sem = Arc::new(Semaphore::new(OBSERVER_MAX_TOTAL));

    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                break;
            }
            accept_res = listener.accept() => {
                let (stream, peer_addr) = match accept_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(error = %err, "TCP accept error");
                        continue;
                    }
                };
                // Drop excess TCP connections immediately without spawning a task.
                let Some(pre_auth_guard) = pre_auth.try_acquire(peer_addr.ip()) else {
                    drop(stream);
                    continue;
                };
                let auth_clone = auth.clone();
                let engine_clone = engine.clone();
                let observer_sem_clone = Arc::clone(&observer_sem);
                let clock_clone = clock.clone();
                tokio::spawn(async move {
                    handle_connection(
                        stream,
                        pre_auth_guard,
                        auth_clone,
                        engine_clone,
                        observer_sem_clone,
                        &clock_clone,
                    )
                    .await;
                });
            }
        }
    }

    let (tx, rx) = oneshot::channel();
    if engine.urgent_tx.send(UrgentCmd::Shutdown { done: tx }).await.is_ok() {
        let _ = rx.await;
    }
    Ok(())
}

async fn handle_connection(
    stream: TcpStream,
    pre_auth_guard: PreAuthGuard,
    auth: AuthState,
    engine: EngineHandles,
    observer_sem: Arc<Semaphore>,
    clock: &Clock,
) {
    let deadline = clock.now() + PRE_AUTH_TIMEOUT;
    let auth_enabled = auth.is_enabled();

    let handshake_res = clock
        .timeout_at(
            deadline,
            accept_hdr_async_with_config(
                stream,
                move |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
                    if !auth_enabled && req.headers().contains_key("origin") {
                        let mut err_resp = ErrorResponse::new(Some(
                            "Origin header rejected without authentication".to_owned(),
                        ));
                        *err_resp.status_mut() = StatusCode::FORBIDDEN;
                        return Err(err_resp);
                    }
                    Ok(response)
                },
                Some(ws_config()),
            ),
        )
        .await;

    let mut ws = match handshake_res {
        Ok(Ok(ws)) => ws,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "WebSocket handshake rejected");
            return;
        }
        Err(_) => {
            tracing::debug!("pre-auth handshake timed out");
            return;
        }
    };

    let hello_res = clock.timeout_at(deadline, read_hello(&mut ws, &auth)).await;
    let (read_only, observe) = match hello_res {
        Ok(Some(pair)) => pair,
        Ok(None) => return,
        Err(_) => {
            tracing::debug!("pre-auth Hello timed out");
            let _ = ws.close(None).await;
            return;
        }
    };

    if read_only {
        let Ok(observer_permit) = observer_sem.try_acquire_owned() else {
            send_error_and_close(&mut ws, ErrorCode::Busy, "observer limit reached").await;
            return;
        };
        drop(pre_auth_guard);

        let tap_sub = match observe {
            Some(filter) => match engine.tap.try_subscribe(filter) {
                Ok(sub) => Some(sub),
                Err(()) => {
                    send_error_and_close(&mut ws, ErrorCode::Busy, "tap subscriber limit reached")
                        .await;
                    return;
                }
            },
            None => None,
        };

        let welcome = ServerMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            auth_required: auth.is_enabled(),
            role: ClientRole::Observer,
            status: engine.status_rx.borrow().clone(),
        };
        if send_json_message(&mut ws, &welcome).await.is_err() {
            return;
        }
        run_observer(ws, engine, observer_permit, tap_sub).await;
    } else {
        let Ok(controller_permit) = engine.controller_sem.clone().try_acquire_owned() else {
            send_error_and_close(&mut ws, ErrorCode::Busy, "another controller is active").await;
            return;
        };
        drop(pre_auth_guard);

        let controller_id = engine.alloc_controller_id();
        let (lane1_tx, lane1_rx) = mpsc::channel(LANE1_CHANNEL_CAP);
        if engine
            .urgent_tx
            .send(UrgentCmd::ControllerConnected {
                controller_id,
                lane1_tx,
                permit: controller_permit,
            })
            .await
            .is_err()
        {
            return;
        }

        let welcome = ServerMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            auth_required: auth.is_enabled(),
            role: ClientRole::Controller,
            status: engine.status_rx.borrow().clone(),
        };
        if send_json_message(&mut ws, &welcome).await.is_ok() {
            let out_rx = engine.out_rx.clone();
            run_controller(ws, controller_id, lane1_rx, out_rx, &engine).await;
        }

        let _ = engine
            .urgent_tx
            .send(UrgentCmd::ControllerDisconnected { controller_id })
            .await;
    }
}

async fn read_hello(
    ws: &mut WebSocketStream<TcpStream>,
    auth: &AuthState,
) -> Option<(bool, Option<ObserveFilter>)> {
    let mut ping_count: u8 = 0;

    while let Some(item) = ws.next().await {
        let msg = match item {
            Ok(msg) => msg,
            Err(_) => return None,
        };
        match msg {
            Message::Ping(_) => {
                ping_count = ping_count.saturating_add(1);
                if ping_count > MAX_PRE_AUTH_PINGS {
                    let _ = ws.close(None).await;
                    return None;
                }
                if ws.flush().await.is_err() {
                    return None;
                }
            }
            Message::Pong(_) => {}
            Message::Text(text) => {
                if text.len() > MAX_PRE_AUTH_MESSAGE_BYTES {
                    send_error_and_close(
                        ws,
                        ErrorCode::PayloadTooLarge,
                        "pre-auth message exceeds 4096 bytes",
                    )
                    .await;
                    return None;
                }
                let parsed = match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(m) => m,
                    Err(err) => {
                        send_error_and_close(ws, ErrorCode::InvalidRequest, &err.to_string()).await;
                        return None;
                    }
                };
                let ClientMessage::Hello {
                    protocol_version,
                    token,
                    read_only,
                    observe,
                } = parsed
                else {
                    send_error_and_close(ws, ErrorCode::AuthRequired, "expected hello message")
                        .await;
                    return None;
                };

                // Check auth token before protocol version.
                if let Some(expected_digest) = auth.expected_digest.as_ref() {
                    let Some(candidate) = token.as_deref() else {
                        send_error_and_close(
                            ws,
                            ErrorCode::AuthRequired,
                            "authentication token required",
                        )
                        .await;
                        return None;
                    };
                    if !verify_token(expected_digest, candidate) {
                        send_error_and_close(
                            ws,
                            ErrorCode::AuthFailed,
                            "invalid authentication token",
                        )
                        .await;
                        return None;
                    }
                }

                if protocol_version != PROTOCOL_VERSION {
                    send_error_and_close(
                        ws,
                        ErrorCode::VersionMismatch,
                        &format!(
                            "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
                        ),
                    )
                    .await;
                    return None;
                }

                if !read_only && observe.is_some() {
                    send_error_and_close(
                        ws,
                        ErrorCode::InvalidRequest,
                        "observe is only allowed for read_only observers",
                    )
                    .await;
                    return None;
                }

                return Some((read_only, observe));
            }
            Message::Binary(bin) => {
                if bin.len() > MAX_PRE_AUTH_MESSAGE_BYTES {
                    send_error_and_close(
                        ws,
                        ErrorCode::PayloadTooLarge,
                        "pre-auth message exceeds 4096 bytes",
                    )
                    .await;
                } else {
                    send_error_and_close(
                        ws,
                        ErrorCode::InvalidRequest,
                        "binary frames are not allowed before hello",
                    )
                    .await;
                }
                return None;
            }
            Message::Close(_) => return None,
            Message::Frame(_) => {}
        }
    }
    None
}

async fn recv_opt_tap(sub: Option<&mut TapSubscription>) -> Option<TapRecord> {
    match sub {
        Some(sub) => sub.recv().await,
        None => std::future::pending().await,
    }
}

async fn run_observer(
    mut ws: WebSocketStream<TcpStream>,
    engine: EngineHandles,
    _permit: OwnedSemaphorePermit,
    mut tap_sub: Option<TapSubscription>,
) {
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.tick().await;
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            msg_opt = ws.next() => {
                let Some(Ok(msg)) = msg_opt else {
                    break;
                };
                last_activity = Instant::now();
                match msg {
                    Message::Ping(_) => {
                        if tokio::time::timeout(WS_SEND_TIMEOUT, ws.flush()).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                    Message::Binary(_) => {
                        let err = ServerMessage::Error {
                            code: ErrorCode::InvalidRequest,
                            message: "observers cannot send binary frames".to_owned(),
                            request_id: None,
                        };
                        if send_json_message(&mut ws, &err).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(text) => {
                        let parsed = match serde_json::from_str::<ClientMessage>(&text) {
                            Ok(m) => m,
                            Err(err) => {
                                let msg = ServerMessage::Error {
                                    code: ErrorCode::InvalidRequest,
                                    message: err.to_string(),
                                    request_id: None,
                                };
                                if send_json_message(&mut ws, &msg).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        };
                        let reply = match parsed {
                            ClientMessage::ListUdcs { request_id } => {
                                let backend = Arc::clone(&engine.backend);
                                match tokio::task::spawn_blocking(move || backend.list_udcs()).await {
                                    Ok(Ok(udcs)) => ServerMessage::Udcs { request_id, udcs },
                                    Ok(Err(err)) => ServerMessage::Error {
                                        code: err.to_error_code(),
                                        message: err.to_string(),
                                        request_id,
                                    },
                                    Err(err) => ServerMessage::Error {
                                        code: ErrorCode::BackendError,
                                        message: err.to_string(),
                                        request_id,
                                    },
                                }
                            }
                            ClientMessage::GetStatus { request_id } => ServerMessage::Status {
                                request_id,
                                status: engine.status_rx.borrow().clone(),
                            },
                            ClientMessage::Hello { .. } => ServerMessage::Error {
                                code: ErrorCode::InvalidRequest,
                                message: "already authenticated".to_owned(),
                                request_id: None,
                            },
                            _ => ServerMessage::Error {
                                code: ErrorCode::InvalidRequest,
                                message: "observers are read-only".to_owned(),
                                request_id: None,
                            },
                        };
                        if send_json_message(&mut ws, &reply).await.is_err() {
                            break;
                        }
                    }
                    Message::Frame(_) => {}
                }
            }
            record_opt = recv_opt_tap(tap_sub.as_mut()), if tap_sub.is_some() => {
                let Some(record) = record_opt else {
                    break;
                };
                if send_json_message(&mut ws, &ServerMessage::Tap { record }).await.is_err() {
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if last_activity.elapsed() >= WS_PONG_TIMEOUT {
                    break;
                }
                if send_ws_message(&mut ws, Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn run_controller(
    mut ws: WebSocketStream<TcpStream>,
    controller_id: u64,
    mut lane1_rx: mpsc::Receiver<Lane1Item>,
    mut out_rx: OutPacketReceiver,
    engine: &EngineHandles,
) {
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.tick().await;
    let mut last_activity = Instant::now();

    loop {
        let mut drained = 0usize;
        while drained < LANE1_BATCH_LIMIT {
            match lane1_rx.try_recv() {
                Ok(item) => {
                    if send_lane1_item(&mut ws, item).await.is_err() {
                        return;
                    }
                    drained += 1;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return,
            }
        }

        tokio::select! {
            // Non-biased select keeps ws.next() and keepalive responsive under sustained OUT traffic.
            msg_opt = ws.next() => {
                let Some(Ok(msg)) = msg_opt else {
                    return;
                };
                last_activity = Instant::now();
                match msg {
                    Message::Ping(_) => {
                        if tokio::time::timeout(WS_SEND_TIMEOUT, ws.flush()).await.is_err() {
                            return;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => return,
                    Message::Binary(bin) => {
                        if handle_controller_binary(&mut ws, controller_id, &bin, engine).await.is_err() {
                            return;
                        }
                    }
                    Message::Text(text) => {
                        if handle_controller_text(&mut ws, controller_id, &text, engine).await.is_err() {
                            return;
                        }
                    }
                    Message::Frame(_) => {}
                }
            }
            item = lane1_rx.recv() => {
                let Some(item) = item else {
                    return;
                };
                if send_lane1_item(&mut ws, item).await.is_err() {
                    return;
                }
            }
            (ep_addr, data) = out_rx.recv_one() => {
                let frame = BinaryFrame::EpOutData { ep_addr, data };
                if let Ok(encoded) = frame.encode()
                    && send_ws_message(&mut ws, Message::Binary(encoded.into())).await.is_err()
                {
                    return;
                }
            }
            _ = ping_interval.tick() => {
                if last_activity.elapsed() >= WS_PONG_TIMEOUT {
                    return;
                }
                if send_ws_message(&mut ws, Message::Ping(Default::default())).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn handle_controller_text(
    ws: &mut WebSocketStream<TcpStream>,
    controller_id: u64,
    text: &str,
    engine: &EngineHandles,
) -> Result<(), ()> {
    let parsed = match serde_json::from_str::<ClientMessage>(text) {
        Ok(m) => m,
        Err(err) => {
            return send_json_message(
                ws,
                &ServerMessage::Error {
                    code: ErrorCode::InvalidRequest,
                    message: err.to_string(),
                    request_id: None,
                },
            )
            .await;
        }
    };

    match parsed {
        ClientMessage::Hello { .. } => {
            send_json_message(
                ws,
                &ServerMessage::Error {
                    code: ErrorCode::InvalidRequest,
                    message: "already authenticated".to_owned(),
                    request_id: None,
                },
            )
            .await
        }
        ClientMessage::Ep0Response { request_id, action } => {
            engine
                .urgent_tx
                .send(UrgentCmd::Ep0Response {
                    controller_id,
                    request_id,
                    action,
                })
                .await
                .map_err(|_| ())
        }
        ClientMessage::ListUdcs { request_id } => {
            try_send_cmd(ws, engine, EngineCmd::ListUdcs { controller_id, request_id }, request_id).await
        }
        ClientMessage::GetStatus { request_id } => {
            try_send_cmd(ws, engine, EngineCmd::GetStatus { controller_id, request_id }, request_id).await
        }
        ClientMessage::Configure {
            request_id,
            profile,
            attach,
        } => {
            try_send_cmd(
                ws,
                engine,
                EngineCmd::Configure {
                    controller_id,
                    request_id,
                    profile: Box::new(profile),
                    attach,
                },
                request_id,
            )
            .await
        }
        ClientMessage::Attach { request_id } => {
            try_send_cmd(ws, engine, EngineCmd::Attach { controller_id, request_id }, request_id).await
        }
        ClientMessage::Detach { request_id } => {
            try_send_cmd(ws, engine, EngineCmd::Detach { controller_id, request_id }, request_id).await
        }
        ClientMessage::UpdateBuffer {
            request_id,
            buffer_id,
            data,
        } => {
            try_send_cmd(
                ws,
                engine,
                EngineCmd::UpdateBuffer {
                    controller_id,
                    request_id,
                    buffer_id,
                    data: data.0,
                },
                request_id,
            )
            .await
        }
        ClientMessage::EpSetHalt {
            request_id,
            ep_addr,
        } => {
            try_send_cmd(
                ws,
                engine,
                EngineCmd::EpSetHalt {
                    controller_id,
                    request_id,
                    ep_addr,
                },
                request_id,
            )
            .await
        }
        ClientMessage::EpClearHalt {
            request_id,
            ep_addr,
        } => {
            try_send_cmd(
                ws,
                engine,
                EngineCmd::EpClearHalt {
                    controller_id,
                    request_id,
                    ep_addr,
                },
                request_id,
            )
            .await
        }
        ClientMessage::EpSetWedge {
            request_id,
            ep_addr,
        } => {
            try_send_cmd(
                ws,
                engine,
                EngineCmd::EpSetWedge {
                    controller_id,
                    request_id,
                    ep_addr,
                },
                request_id,
            )
            .await
        }
    }
}

async fn handle_controller_binary(
    ws: &mut WebSocketStream<TcpStream>,
    controller_id: u64,
    bin: &[u8],
    engine: &EngineHandles,
) -> Result<(), ()> {
    let frame = match BinaryFrame::decode(bin) {
        Ok(f) => f,
        Err(err) => {
            return send_json_message(
                ws,
                &ServerMessage::Error {
                    code: ErrorCode::InvalidRequest,
                    message: err.to_string(),
                    request_id: None,
                },
            )
            .await;
        }
    };

    match frame {
        BinaryFrame::EpInData {
            ep_addr,
            request_id,
            zero,
            data,
        } => {
            match engine.cmd_tx.try_send(EngineCmd::EpInData {
                controller_id,
                ep_addr,
                request_id,
                zero,
                data,
            }) {
                Ok(()) => Ok(()),
                Err(mpsc::error::TrySendError::Full(cmd)) => {
                    if let EngineCmd::EpInData {
                        ep_addr,
                        request_id,
                        zero,
                        data,
                        ..
                    } = cmd
                    {
                        engine.tap.emit_ep_in_submit(ep_addr, request_id, zero, &data);
                        engine.tap.emit_ep_in_complete(
                            ep_addr,
                            request_id,
                            false,
                            0,
                            Some("daemon command queue full".to_owned()),
                        );
                    }
                    send_json_message(
                        ws,
                        &ServerMessage::EpWriteResult {
                            ep_addr,
                            request_id,
                            ok: false,
                            bytes_written: 0,
                            error: Some("daemon command queue full".to_owned()),
                        },
                    )
                    .await
                }
                Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
            }
        }
        BinaryFrame::Ep0InData {
            request_id,
            zero,
            data,
        } => engine
            .urgent_tx
            .send(UrgentCmd::Ep0InData {
                controller_id,
                request_id,
                zero,
                data,
            })
            .await
            .map_err(|_| ()),
        BinaryFrame::EpOutData { .. } | BinaryFrame::Ep0Request { .. } => {
            send_json_message(
                ws,
                &ServerMessage::Error {
                    code: ErrorCode::InvalidRequest,
                    message: "server-to-client binary frame rejected".to_owned(),
                    request_id: None,
                },
            )
            .await
        }
    }
}

async fn try_send_cmd(
    ws: &mut WebSocketStream<TcpStream>,
    engine: &EngineHandles,
    cmd: EngineCmd,
    request_id: Option<u32>,
) -> Result<(), ()> {
    match engine.cmd_tx.try_send(cmd) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(cmd)) => {
            crate::engine::emit_cmd_busy_tap(&engine.tap, &cmd);
            send_json_message(
                ws,
                &ServerMessage::Error {
                    code: ErrorCode::Busy,
                    message: "daemon command queue full".to_owned(),
                    request_id,
                },
            )
            .await
        }
        Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
    }
}

async fn send_lane1_item(ws: &mut WebSocketStream<TcpStream>, item: Lane1Item) -> Result<(), ()> {
    match item {
        Lane1Item::Json(msg) => send_json_message(ws, &msg).await,
        Lane1Item::Binary(bytes) => send_ws_message(ws, Message::Binary(bytes.into())).await,
    }
}

async fn send_json_message(
    ws: &mut WebSocketStream<TcpStream>,
    msg: &ServerMessage,
) -> Result<(), ()> {
    let json = serde_json::to_string(msg).map_err(|_| ())?;
    send_ws_message(ws, Message::Text(json.into())).await
}

async fn send_ws_message(ws: &mut WebSocketStream<TcpStream>, msg: Message) -> Result<(), ()> {
    tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(msg))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn send_error_and_close(
    ws: &mut WebSocketStream<TcpStream>,
    code: ErrorCode,
    message: &str,
) {
    let err = ServerMessage::Error {
        code,
        message: message.to_owned(),
        request_id: None,
    };
    let _ = send_json_message(ws, &err).await;
    let _ = tokio::time::timeout(WS_SEND_TIMEOUT, ws.close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_token_accepts_match_and_rejects_mismatch() {
        let digest = digest_token("s3cr3t-token");
        assert!(verify_token(&digest, "s3cr3t-token"));
        assert!(!verify_token(&digest, "s3cr3t-tokeN"));
        assert!(!verify_token(&digest, "s3cr3t-token "));
        assert!(!verify_token(&digest, ""));
    }
}
