use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use fake_usbd_protocol::{
    BinaryFrame, ClientMessage, DaemonStatus, DeviceProfile, Ep0ReplyAction, HexBytes,
    MAX_WS_MESSAGE_BYTES, ObserveFilter, PROTOCOL_VERSION, ServerMessage, SetupPacket, encode_hex,
};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:8080";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutoEp0Mode {
    #[default]
    None,
    AutoAck,
    AutoStall,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AutoReply {
    Ep0Response {
        request_id: u32,
        action: Ep0ReplyAction,
    },
    Ep0InData(BinaryFrame),
}

#[derive(Debug, PartialEq, Eq)]
pub enum WsEvent {
    Text(ServerMessage),
    Binary(BinaryFrame),
}

#[derive(Debug)]
pub enum ConnectError {
    Rejected(Box<ServerMessage>),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for ConnectError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BinaryFrameNdjson {
    EpOutData {
        ep_addr: u8,
        data: String,
    },
    Ep0Request {
        request_id: u32,
        expect_reply: bool,
        timeout_ms: u32,
        setup: SetupPacket,
        data: String,
    },
}

/// Formats a server-sent binary frame (`0x02` or `0x03`) as a single-line NDJSON object.
/// Returns `None` for client-to-server frame kinds (`0x01`, `0x04`).
pub fn format_binary_frame_ndjson(frame: &BinaryFrame) -> Option<String> {
    let event = match frame {
        BinaryFrame::EpOutData { ep_addr, data } => BinaryFrameNdjson::EpOutData {
            ep_addr: *ep_addr,
            data: encode_hex(data),
        },
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply,
            timeout_ms,
            setup,
            out_data,
        } => BinaryFrameNdjson::Ep0Request {
            request_id: *request_id,
            expect_reply: *expect_reply,
            timeout_ms: *timeout_ms,
            setup: *setup,
            data: encode_hex(out_data),
        },
        BinaryFrame::EpInData { .. } | BinaryFrame::Ep0InData { .. } => return None,
    };
    Some(serde_json::to_string(&event).expect("binary NDJSON event is always serializable"))
}

/// Computes the automatic reply for an incoming `EP0` request under `--auto-ack` or `--auto-stall`.
pub fn auto_ep0_reply(
    mode: AutoEp0Mode,
    request_id: u32,
    expect_reply: bool,
    setup: SetupPacket,
) -> Option<AutoReply> {
    if !expect_reply {
        return None;
    }

    match mode {
        AutoEp0Mode::None => None,
        AutoEp0Mode::AutoAck => {
            if setup.is_in() && setup.w_length > 0 {
                Some(AutoReply::Ep0InData(BinaryFrame::Ep0InData {
                    request_id,
                    zero: false,
                    data: Vec::new(),
                }))
            } else if setup.w_length == 0 {
                Some(AutoReply::Ep0Response {
                    request_id,
                    action: Ep0ReplyAction::Ack,
                })
            } else {
                None
            }
        }
        AutoEp0Mode::AutoStall => Some(AutoReply::Ep0Response {
            request_id,
            action: Ep0ReplyAction::Stall,
        }),
    }
}

/// Reads and parses a JSON device profile using a bounded read (`MAX_WS_MESSAGE_BYTES + 1`).
pub fn read_profile_file(path: &Path) -> Result<DeviceProfile> {
    let file = File::open(path)
        .with_context(|| format!("failed to open profile '{}'", path.display()))?;
    let max_read = MAX_WS_MESSAGE_BYTES as u64 + 1;
    let mut buf = Vec::new();
    file.take(max_read)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read profile '{}'", path.display()))?;
    if buf.len() > MAX_WS_MESSAGE_BYTES {
        bail!(
            "profile '{}' exceeds maximum size of {} bytes",
            path.display(),
            MAX_WS_MESSAGE_BYTES
        );
    }
    serde_json::from_slice::<DeviceProfile>(&buf)
        .with_context(|| format!("failed to parse profile '{}'", path.display()))
}

pub struct Client {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    welcome: ServerMessage,
    initial_status: DaemonStatus,
    next_request_id: u32,
}

impl Client {
    pub async fn connect(
        url: &str,
        token: Option<&str>,
        read_only: bool,
    ) -> std::result::Result<Self, ConnectError> {
        Self::connect_with_hello(url, token, read_only, None).await
    }

    pub async fn connect_observe(
        url: &str,
        token: Option<&str>,
        filter: ObserveFilter,
    ) -> std::result::Result<Self, ConnectError> {
        Self::connect_with_hello(url, token, true, Some(filter)).await
    }

    async fn connect_with_hello(
        url: &str,
        token: Option<&str>,
        read_only: bool,
        observe: Option<ObserveFilter>,
    ) -> std::result::Result<Self, ConnectError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));

        let (ws, _) = connect_async_with_config(url, Some(config), false)
            .await
            .with_context(|| format!("failed to connect to {url}"))?;

        let mut client = Self {
            ws,
            welcome: ServerMessage::Error {
                code: fake_usbd_protocol::ErrorCode::BackendError,
                message: "uninitialized".to_owned(),
                request_id: None,
            },
            initial_status: DaemonStatus::default(),
            next_request_id: 1,
        };

        let hello = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: token.map(str::to_owned),
            read_only,
            observe,
        };
        client.send_json(&hello).await?;

        match client.next_event().await? {
            Some(WsEvent::Text(msg)) => match &msg {
                ServerMessage::Welcome { status, .. } => {
                    client.initial_status = status.clone();
                    client.welcome = msg;
                    Ok(client)
                }
                ServerMessage::Error { .. } => Err(ConnectError::Rejected(Box::new(msg))),
                other => Err(ConnectError::Other(anyhow!(
                    "expected welcome message, received {other:?}"
                ))),
            },
            Some(WsEvent::Binary(frame)) => Err(ConnectError::Other(anyhow!(
                "expected welcome message, received binary frame {frame:?}"
            ))),
            None => Err(ConnectError::Other(anyhow!(
                "server closed connection before sending welcome"
            ))),
        }
    }

    pub fn welcome(&self) -> &ServerMessage {
        &self.welcome
    }

    pub fn initial_status(&self) -> &DaemonStatus {
        &self.initial_status
    }

    pub fn alloc_request_id(&mut self) -> u32 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == 0 {
            self.next_request_id = 1;
        }
        id
    }

    pub async fn send_json(&mut self, msg: &ClientMessage) -> Result<()> {
        let text = serde_json::to_string(msg).context("failed to serialize client message")?;
        self.ws
            .send(Message::Text(text.into()))
            .await
            .context("failed to send websocket text frame")
    }

    pub async fn send_binary(&mut self, frame: &BinaryFrame) -> Result<()> {
        let bytes = frame.encode().context("failed to encode binary frame")?;
        self.send_encoded_binary(bytes).await
    }

    pub async fn send_encoded_binary(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.ws
            .send(Message::Binary(bytes.into()))
            .await
            .context("failed to send websocket binary frame")
    }

    /// Reads the next protocol event from the WebSocket stream.
    ///
    /// Flushes queued Pong frames immediately on `Message::Ping` without sending a
    /// duplicate manual `Message::Pong`.
    pub async fn next_event(&mut self) -> Result<Option<WsEvent>> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Ping(_))) => {
                    self.ws
                        .flush()
                        .await
                        .context("failed to flush websocket pong")?;
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                Some(Ok(Message::Text(text))) => {
                    let msg: ServerMessage = serde_json::from_str(text.as_str())
                        .with_context(|| format!("failed to parse server message: {text}"))?;
                    return Ok(Some(WsEvent::Text(msg)));
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let frame = BinaryFrame::decode(bytes.as_ref())
                        .context("failed to decode server binary frame")?;
                    return Ok(Some(WsEvent::Binary(frame)));
                }
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Err(err)) => return Err(err).context("websocket receive failed"),
            }
        }
    }

    pub async fn close(&mut self) -> Result<()> {
        let _ = self.ws.close(None).await;
        Ok(())
    }

    pub async fn send_auto_reply(
        &mut self,
        mode: AutoEp0Mode,
        request_id: u32,
        expect_reply: bool,
        setup: SetupPacket,
    ) -> Result<()> {
        match auto_ep0_reply(mode, request_id, expect_reply, setup) {
            Some(AutoReply::Ep0Response { request_id, action }) => {
                self.send_json(&ClientMessage::Ep0Response { request_id, action })
                    .await
            }
            Some(AutoReply::Ep0InData(frame)) => self.send_binary(&frame).await,
            None => Ok(()),
        }
    }

    pub async fn list_udcs(&mut self, on_interleaved: impl FnMut(WsEvent)) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::ListUdcs {
            request_id: Some(request_id),
        };
        self.send_json(&msg).await?;
        self.wait_for_reply(
            request_id,
            |reply| matches!(reply, ServerMessage::Udcs { request_id: Some(id), .. } if *id == request_id),
            on_interleaved,
        )
        .await
    }

    pub async fn get_status(
        &mut self,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::GetStatus {
            request_id: Some(request_id),
        };
        self.send_json(&msg).await?;
        self.wait_for_reply(
            request_id,
            |reply| matches!(reply, ServerMessage::Status { request_id: Some(id), .. } if *id == request_id),
            on_interleaved,
        )
        .await
    }

    pub async fn configure(
        &mut self,
        profile: DeviceProfile,
        attach: bool,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::Configure {
            request_id: Some(request_id),
            profile,
            attach,
        };
        self.send_json(&msg).await?;
        self.wait_for_reply(
            request_id,
            |reply| matches!(reply, ServerMessage::Configured { request_id: Some(id), .. } if *id == request_id),
            on_interleaved,
        )
        .await
    }

    pub async fn detach(&mut self, on_interleaved: impl FnMut(WsEvent)) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::Detach {
            request_id: Some(request_id),
        };
        self.send_command_ack(request_id, &msg, on_interleaved).await
    }

    pub async fn send_ep_in(
        &mut self,
        ep_addr: u8,
        data: Vec<u8>,
        zero: bool,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let frame = BinaryFrame::EpInData {
            ep_addr,
            request_id,
            zero,
            data,
        };
        self.send_binary(&frame).await?;
        self.wait_for_reply(
            request_id,
            |reply| matches!(reply, ServerMessage::EpWriteResult { request_id: id, .. } if *id == request_id),
            on_interleaved,
        )
        .await
    }

    pub async fn update_buffer(
        &mut self,
        buffer_id: String,
        data: HexBytes,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::UpdateBuffer {
            request_id: Some(request_id),
            buffer_id,
            data,
        };
        self.send_command_ack(request_id, &msg, on_interleaved).await
    }

    pub async fn ep_set_halt(
        &mut self,
        ep_addr: u8,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::EpSetHalt {
            request_id: Some(request_id),
            ep_addr,
        };
        self.send_command_ack(request_id, &msg, on_interleaved).await
    }

    pub async fn ep_clear_halt(
        &mut self,
        ep_addr: u8,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::EpClearHalt {
            request_id: Some(request_id),
            ep_addr,
        };
        self.send_command_ack(request_id, &msg, on_interleaved).await
    }

    pub async fn ep_set_wedge(
        &mut self,
        ep_addr: u8,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let request_id = self.alloc_request_id();
        let msg = ClientMessage::EpSetWedge {
            request_id: Some(request_id),
            ep_addr,
        };
        self.send_command_ack(request_id, &msg, on_interleaved).await
    }

    async fn send_command_ack(
        &mut self,
        request_id: u32,
        msg: &ClientMessage,
        on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        let expected_command = msg.command_name();
        self.send_json(msg).await?;
        self.wait_for_reply(
            request_id,
            |reply| matches!(
                reply,
                ServerMessage::CommandAck { request_id: Some(id), command }
                if *id == request_id && command == expected_command
            ),
            on_interleaved,
        )
        .await
    }

    async fn wait_for_reply(
        &mut self,
        request_id: u32,
        is_match: impl Fn(&ServerMessage) -> bool,
        mut on_interleaved: impl FnMut(WsEvent),
    ) -> Result<ServerMessage> {
        loop {
            match self.next_event().await? {
                Some(WsEvent::Text(msg)) => {
                    let is_matching_error = matches!(
                        &msg,
                        ServerMessage::Error { request_id: Some(id), .. } if *id == request_id
                    );
                    if is_match(&msg) || is_matching_error {
                        return Ok(msg);
                    }
                    on_interleaved(WsEvent::Text(msg));
                }
                Some(event @ WsEvent::Binary(_)) => {
                    on_interleaved(event);
                }
                None => bail!("server closed connection while waiting for reply to request {request_id}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake_usbd_protocol::{
        ConfigDescriptorInput, DescriptorSpec, DeviceDescriptorInput, DisconnectPolicy,
        InterfaceSpec, StringsSpec, UsbSpeed,
    };
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn formats_ep_out_data_as_ndjson() {
        let frame = BinaryFrame::EpOutData {
            ep_addr: 0x02,
            data: vec![0xDE, 0xAD, 0x00, 0xFF],
        };
        let json = format_binary_frame_ndjson(&frame).unwrap();
        assert_eq!(
            json,
            r#"{"type":"ep_out_data","ep_addr":2,"data":"dead00ff"}"#
        );

        let zlp = BinaryFrame::EpOutData {
            ep_addr: 0x01,
            data: vec![],
        };
        let zlp_json = format_binary_frame_ndjson(&zlp).unwrap();
        assert_eq!(zlp_json, r#"{"type":"ep_out_data","ep_addr":1,"data":""}"#);
    }

    #[test]
    fn formats_ep0_request_as_ndjson() {
        let setup = SetupPacket::from_bytes([0xA1, 0x01, 0x02, 0x03, 0x00, 0x00, 0x08, 0x00]);
        let reply_req = BinaryFrame::Ep0Request {
            request_id: 42,
            expect_reply: true,
            timeout_ms: 200,
            setup,
            out_data: vec![],
        };
        let value: serde_json::Value =
            serde_json::from_str(&format_binary_frame_ndjson(&reply_req).unwrap()).unwrap();
        assert_eq!(value["type"], "ep0_request");
        assert_eq!(value["request_id"], 42);
        assert_eq!(value["expect_reply"], true);
        assert_eq!(value["timeout_ms"], 200);
        assert_eq!(value["data"], "");
        assert_eq!(value["setup"]["bm_request_type"], 0xA1);
        assert_eq!(value["setup"]["b_request"], 0x01);
        assert_eq!(value["setup"]["w_value"], 0x0302);
        assert_eq!(value["setup"]["w_index"], 0x0000);
        assert_eq!(value["setup"]["w_length"], 0x0008);

        let notify_setup = SetupPacket::from_bytes([0x21, 0x09, 0x02, 0x03, 0x00, 0x00, 0x03, 0x00]);
        let notify_req = BinaryFrame::Ep0Request {
            request_id: 43,
            expect_reply: false,
            timeout_ms: 0,
            setup: notify_setup,
            out_data: vec![0x02, 0xAA, 0xBB],
        };
        let notify_value: serde_json::Value =
            serde_json::from_str(&format_binary_frame_ndjson(&notify_req).unwrap()).unwrap();
        assert_eq!(notify_value["type"], "ep0_request");
        assert_eq!(notify_value["request_id"], 43);
        assert_eq!(notify_value["expect_reply"], false);
        assert_eq!(notify_value["timeout_ms"], 0);
        assert_eq!(notify_value["data"], "02aabb");
        assert_eq!(notify_value["setup"]["bm_request_type"], 0x21);
    }

    #[test]
    fn format_binary_frame_ndjson_ignores_client_to_server_kinds() {
        let ep_in = BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 1,
            zero: false,
            data: vec![1, 2],
        };
        let ep0_in = BinaryFrame::Ep0InData {
            request_id: 1,
            zero: false,
            data: vec![3, 4],
        };
        assert_eq!(format_binary_frame_ndjson(&ep_in), None);
        assert_eq!(format_binary_frame_ndjson(&ep0_in), None);
    }

    #[test]
    fn auto_ep0_reply_covers_ack_stall_and_notification_only() {
        let in_setup = SetupPacket::from_bytes([0xA1, 0x01, 0x01, 0x03, 0x00, 0x00, 0x08, 0x00]);
        let zero_setup = SetupPacket::from_bytes([0x21, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let out_setup = SetupPacket::from_bytes([0x21, 0x09, 0x02, 0x03, 0x00, 0x00, 0x08, 0x00]);

        assert_eq!(auto_ep0_reply(AutoEp0Mode::None, 1, true, in_setup), None);
        assert_eq!(
            auto_ep0_reply(AutoEp0Mode::AutoAck, 1, false, out_setup),
            None
        );
        assert_eq!(
            auto_ep0_reply(AutoEp0Mode::AutoStall, 1, false, out_setup),
            None
        );
        assert_eq!(
            auto_ep0_reply(AutoEp0Mode::AutoAck, 7, true, in_setup),
            Some(AutoReply::Ep0InData(BinaryFrame::Ep0InData {
                request_id: 7,
                zero: false,
                data: Vec::new(),
            }))
        );
        assert_eq!(
            auto_ep0_reply(AutoEp0Mode::AutoAck, 8, true, zero_setup),
            Some(AutoReply::Ep0Response {
                request_id: 8,
                action: Ep0ReplyAction::Ack,
            })
        );
        assert_eq!(
            auto_ep0_reply(AutoEp0Mode::AutoStall, 9, true, in_setup),
            Some(AutoReply::Ep0Response {
                request_id: 9,
                action: Ep0ReplyAction::Stall,
            })
        );
    }

    fn temp_test_path(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "fake-usbd-cli-{label}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn read_profile_file_loads_valid_profile_and_rejects_oversized_file() {
        let profile = DeviceProfile {
            name: "test".to_owned(),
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
                    vendor_id: 0x1209,
                    product_id: 0x0001,
                    bcd_device: 0x0100,
                    manufacturer_index: 0,
                    product_index: 0,
                    serial_index: 0,
                    num_configurations: None,
                },
                configs: vec![ConfigDescriptorInput::Structured {
                    config_value: 1,
                    attributes: 0x80,
                    max_power_ma: 100,
                    config_string_index: 0,
                    iads: vec![],
                    interfaces: vec![InterfaceSpec {
                        interface_number: 0,
                        alt_setting: 0,
                        class: 3,
                        subclass: 0,
                        protocol: 0,
                        string_index: 0,
                        class_descriptors: vec![],
                        endpoints: vec![],
                    }],
                }],
                strings: StringsSpec::default(),
                extra_descriptors: vec![],
            },
            control_rules: vec![],
            default_unmatched: fake_usbd_protocol::ControlAction::Stall,
            initial_buffers: std::collections::BTreeMap::new(),
        };

        let valid_path = temp_test_path("valid");
        let valid_json = serde_json::to_vec(&profile).unwrap();
        std::fs::write(&valid_path, valid_json).unwrap();
        let loaded = read_profile_file(&valid_path).unwrap();
        let _ = std::fs::remove_file(&valid_path);
        assert_eq!(loaded, profile);

        let big_path = temp_test_path("oversized");
        let mut big_file = File::create(&big_path).unwrap();
        let chunk = vec![b' '; 64 * 1024];
        let mut remaining = MAX_WS_MESSAGE_BYTES + 1;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            big_file.write_all(&chunk[..n]).unwrap();
            remaining -= n;
        }
        drop(big_file);
        let err = read_profile_file(&big_path).unwrap_err();
        let _ = std::fs::remove_file(&big_path);
        assert!(err.to_string().contains("exceeds maximum size"));
    }
}
