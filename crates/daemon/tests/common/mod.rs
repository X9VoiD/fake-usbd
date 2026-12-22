#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use fake_usbd::backend::mock::{MockBackend, MockController};
use fake_usbd::backend::{EpInfo, UdcEntry, UsbBackend};
use fake_usbd::clock::Clock;
use fake_usbd::engine::{self, EngineConfig, EngineHandles};
use fake_usbd::server::{self, ServerConfig};
use fake_usbd_protocol::{
    BinaryFrame, ClientMessage, ConfigDescriptorInput, ControlAction, ControlRule, DescriptorSpec,
    DeviceDescriptorInput, DeviceProfile, DisconnectPolicy, EndpointAddressSpec, EpTransfer,
    FallbackAction, HexBytes, InterfaceSpec, MAX_WS_MESSAGE_BYTES, ObserveFilter, PROTOCOL_VERSION,
    ServerMessage, SetupMatcher, StringsSpec, TapRecord, UsbSpeed,
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

pub type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct TestHarness {
    pub addr: SocketAddr,
    pub mock: MockController,
    pub handles: EngineHandles,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: tokio::task::JoinHandle<()>,
    engine_task: tokio::task::JoinHandle<()>,
}

impl TestHarness {
    pub async fn start_musb() -> Self {
        let (backend, mock) = MockBackend::with_musb_hdrc();
        Self::start_with_backend(Arc::new(backend), mock, None).await
    }

    pub async fn start_dummy() -> Self {
        let (backend, mock) = MockBackend::with_dummy_udc();
        Self::start_with_backend(Arc::new(backend), mock, None).await
    }

    pub async fn start_custom(
        udcs: Vec<UdcEntry>,
        eps: Vec<EpInfo>,
        startup: Option<DeviceProfile>,
    ) -> Self {
        let (backend, mock) = MockBackend::new(udcs, eps);
        Self::start_with_backend(Arc::new(backend), mock, startup).await
    }

    pub async fn start_with_backend(
        backend: Arc<dyn UsbBackend>,
        mock: MockController,
        startup: Option<DeviceProfile>,
    ) -> Self {
        let startup_profile = startup.map(|p| {
            let compiled = p.validate_and_compile().expect("valid startup profile");
            (p, compiled.descriptors, compiled.warnings)
        });
        let (handles, engine_task) = engine::spawn(EngineConfig {
            backend,
            default_udc_driver: None,
            default_udc_device: None,
            startup_profile,
            clock: Clock::real(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let config = ServerConfig {
            auth_token: None,
            engine: handles.clone(),
            clock: Clock::real(),
            pre_auth_active: None,
        };
        let server_task = tokio::spawn(async move {
            let _ = server::serve(listener, config, async {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            addr,
            mock,
            handles,
            shutdown_tx: Some(shutdown_tx),
            server_task,
            engine_task,
        }
    }

    pub async fn start_with_startup_attach(profile: DeviceProfile) -> Self {
        let (backend, mock) = MockBackend::with_musb_hdrc();
        let compiled = profile.validate_and_compile().expect("valid startup profile");
        let (handles, engine_task) = engine::spawn(EngineConfig {
            backend: Arc::new(backend),
            default_udc_driver: None,
            default_udc_device: None,
            startup_profile: Some((profile, compiled.descriptors, compiled.warnings)),
            clock: Clock::real(),
        });
        handles.attach_startup().await.expect("attach startup");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let config = ServerConfig {
            auth_token: None,
            engine: handles.clone(),
            clock: Clock::real(),
            pre_auth_active: None,
        };
        let server_task = tokio::spawn(async move {
            let _ = server::serve(listener, config, async {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            addr,
            mock,
            handles,
            shutdown_tx: Some(shutdown_tx),
            server_task,
            engine_task,
        }
    }

    pub async fn connect_controller(&self) -> (WsClient, ServerMessage) {
        let (mut ws, _) = connect_async(format!("ws://{}", self.addr))
            .await
            .expect("connect");
        send_json(
            &mut ws,
            &ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: None,
                read_only: false,
                observe: None,
            },
        )
        .await;
        let welcome = recv_json(&mut ws).await;
        (ws, welcome)
    }

    pub async fn connect_observer(&self) -> (WsClient, ServerMessage) {
        let (mut ws, _) = connect_async(format!("ws://{}", self.addr))
            .await
            .expect("connect");
        send_json(
            &mut ws,
            &ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: None,
                read_only: true,
                observe: None,
            },
        )
        .await;
        let welcome = recv_json(&mut ws).await;
        (ws, welcome)
    }

    pub async fn connect_observer_with_filter(
        &self,
        filter: ObserveFilter,
    ) -> (WsClient, ServerMessage) {
        let (mut ws, _) = connect_async(format!("ws://{}", self.addr))
            .await
            .expect("connect");
        send_json(
            &mut ws,
            &ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: None,
                read_only: true,
                observe: Some(filter),
            },
        )
        .await;
        let welcome = recv_json(&mut ws).await;
        (ws, welcome)
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.server_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.engine_task).await;
    }
}

#[derive(Debug)]
pub enum WireItem {
    Json(ServerMessage),
    Binary(BinaryFrame),
}

pub async fn send_json(ws: &mut WsClient, msg: &ClientMessage) {
    let text = serde_json::to_string(msg).expect("serialize");
    ws.send(Message::Text(text.into())).await.expect("send");
}

pub async fn send_binary(ws: &mut WsClient, frame: &BinaryFrame) {
    let bytes = frame.encode().expect("encode");
    ws.send(Message::Binary(bytes.into())).await.expect("send");
}

pub async fn recv_item_timeout(ws: &mut WsClient, dur: Duration) -> WireItem {
    loop {
        let msg = tokio::time::timeout(dur, ws.next())
            .await
            .expect("timed out waiting for WS frame")
            .expect("stream ended")
            .expect("WS error");
        match msg {
            Message::Text(text) => {
                let parsed: ServerMessage = serde_json::from_str(&text).expect("parse JSON");
                return WireItem::Json(parsed);
            }
            Message::Binary(bin) => {
                let parsed = BinaryFrame::decode(&bin).expect("decode binary");
                return WireItem::Binary(parsed);
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

pub async fn recv_item(ws: &mut WsClient) -> WireItem {
    recv_item_timeout(ws, Duration::from_secs(4)).await
}

pub async fn recv_json(ws: &mut WsClient) -> ServerMessage {
    match recv_item(ws).await {
        WireItem::Json(m) => m,
        WireItem::Binary(b) => panic!("expected JSON, got binary {b:?}"),
    }
}

pub async fn recv_binary(ws: &mut WsClient) -> BinaryFrame {
    match recv_item(ws).await {
        WireItem::Binary(b) => b,
        WireItem::Json(m) => panic!("expected binary, got JSON {m:?}"),
    }
}

pub fn bulk_and_int_profile(policy: DisconnectPolicy) -> DeviceProfile {
    let mut initial_buffers = BTreeMap::new();
    initial_buffers.insert("ctrl_buf".to_owned(), HexBytes(vec![0xAA, 0xBB]));

    DeviceProfile {
        name: "bulk-int-test".to_owned(),
        speed: UsbSpeed::High,
        udc_driver: None,
        udc_device: None,
        disconnect_policy: policy,
        allow_nonstandard: false,
        descriptors: DescriptorSpec {
            device: DeviceDescriptorInput::Structured {
                bcd_usb: 0x0200,
                device_class: 0,
                device_subclass: 0,
                device_protocol: 0,
                max_packet_size0: 64,
                vendor_id: 0x1209,
                product_id: 0x0100,
                bcd_device: 0x0100,
                manufacturer_index: 1,
                product_index: 2,
                serial_index: 0,
                num_configurations: Some(1),
            },
            configs: vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 200,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![
                    InterfaceSpec {
                        interface_number: 0,
                        alt_setting: 0,
                        class: 0xFF,
                        subclass: 0,
                        protocol: 0,
                        string_index: 0,
                        class_descriptors: vec![],
                        endpoints: vec![
                            fake_usbd_protocol::EndpointSpec {
                                address: EndpointAddressSpec::Fixed { ep_addr: 0x81 },
                                transfer: EpTransfer::Interrupt,
                                max_packet_size: 8,
                                interval: 7,
                            },
                            fake_usbd_protocol::EndpointSpec {
                                address: EndpointAddressSpec::Fixed { ep_addr: 0x01 },
                                transfer: EpTransfer::Interrupt,
                                max_packet_size: 8,
                                interval: 7,
                            },
                            fake_usbd_protocol::EndpointSpec {
                                address: EndpointAddressSpec::Fixed { ep_addr: 0x82 },
                                transfer: EpTransfer::Bulk,
                                max_packet_size: 512,
                                interval: 0,
                            },
                            fake_usbd_protocol::EndpointSpec {
                                address: EndpointAddressSpec::Fixed { ep_addr: 0x02 },
                                transfer: EpTransfer::Bulk,
                                max_packet_size: 512,
                                interval: 0,
                            },
                        ],
                    },
                    InterfaceSpec {
                        interface_number: 0,
                        alt_setting: 1,
                        class: 0xFF,
                        subclass: 0,
                        protocol: 0,
                        string_index: 0,
                        class_descriptors: vec![],
                        endpoints: vec![fake_usbd_protocol::EndpointSpec {
                            address: EndpointAddressSpec::Fixed { ep_addr: 0x83 },
                            transfer: EpTransfer::Bulk,
                            max_packet_size: 512,
                            interval: 0,
                        }],
                    },
                    InterfaceSpec {
                        interface_number: 1,
                        alt_setting: 0,
                        class: 0xFF,
                        subclass: 0,
                        protocol: 0,
                        string_index: 0,
                        class_descriptors: vec![],
                        endpoints: vec![fake_usbd_protocol::EndpointSpec {
                            address: EndpointAddressSpec::Fixed { ep_addr: 0x84 },
                            transfer: EpTransfer::Bulk,
                            max_packet_size: 512,
                            interval: 0,
                        }],
                    },
                ],
            }],
            strings: StringsSpec {
                lang_id: 0x0409,
                entries: BTreeMap::from([
                    (1, "fake-usbd".to_owned()),
                    (2, "Test Device".to_owned()),
                ]),
            },
            extra_descriptors: vec![],
        },
        control_rules: vec![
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
        ],
        default_unmatched: ControlAction::Forward {
            timeout_ms: 200,
            fallback: FallbackAction::Stall,
        },
        initial_buffers,
    }
}

pub async fn recv_tap_until<F>(ws: &mut WsClient, pred: F) -> TapRecord
where
    F: Fn(&TapRecord) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for matching tap record");
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for WS frame")
            .expect("WS stream ended")
            .expect("WS error");
        match msg {
            Message::Text(text) => {
                assert!(
                    text.len() < MAX_WS_MESSAGE_BYTES,
                    "observer frame length {} exceeded MAX_WS_MESSAGE_BYTES",
                    text.len()
                );
                let parsed: ServerMessage = serde_json::from_str(&text).expect("parse JSON");
                if let ServerMessage::Tap { record } = parsed
                    && pred(&record)
                {
                    return record;
                }
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame on observer socket: {other:?}"),
        }
    }
}

pub async fn recv_tap_raw(ws: &mut WsClient) -> (String, TapRecord) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for tap");
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for tap")
            .expect("stream ended")
            .expect("WS error");
        match msg {
            Message::Text(text) => {
                let text_str = text.to_string();
                let parsed: ServerMessage = serde_json::from_str(&text_str).expect("parse JSON");
                match parsed {
                    ServerMessage::Tap { record } => return (text_str, record),
                    other => panic!("expected Tap message, got {other:?}"),
                }
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("expected text frame on observer socket, got {other:?}"),
        }
    }
}

pub async fn wait_until<F: Fn() -> bool>(desc: &str, cond: F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {desc}");
}
