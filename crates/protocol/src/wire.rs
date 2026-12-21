use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::hex_bytes::HexBytes;
use crate::profile::{DeviceProfile, DisconnectPolicy};
use crate::tap::{ObserveFilter, TapRecord};
use crate::usb::{EpTransfer, SetupPacket};

pub const PROTOCOL_VERSION: u16 = 1;
pub const BINARY_HEADER_LEN: usize = 8;
pub const MAX_WS_MESSAGE_BYTES: usize = 1_048_576;
pub const MAX_PRE_AUTH_MESSAGE_BYTES: usize = 4_096;
pub const MAX_EP0_OUT_LEN: usize = 4_096;
pub const MAX_EP_IN_PAYLOAD_BYTES: usize = 65_536;
pub const MAX_EP_IN_QUEUE_BYTES: usize = 524_288;
pub const MAX_EP_IN_QUEUE_ITEMS: usize = 64;
pub const MAX_TOTAL_IN_QUEUE_ITEMS: usize = 256;
pub const MAX_EP_OUT_QUEUE_BYTES: usize = 524_288;
pub const MAX_EP_OUT_QUEUE_ITEMS: usize = 256;
pub const MAX_BUFFER_BYTES: usize = 4_096;
pub const RECONNECT_SETTLE_MS: u64 = 150;

pub const BINARY_KIND_EP_IN_DATA: u8 = 0x01;
pub const BINARY_KIND_EP_OUT_DATA: u8 = 0x02;
pub const BINARY_KIND_EP0_REQUEST: u8 = 0x03;
pub const BINARY_KIND_EP0_IN_DATA: u8 = 0x04;

pub const BINARY_FLAG_ZERO: u8 = 0x01;
pub const BINARY_FLAG_EXPECT_REPLY: u8 = 0x02;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdcEntry {
    pub driver_name: String,
    pub device_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Controller,
    Observer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    #[default]
    Idle,
    Configured,
    Attaching,
    Attached,
    Suspended,
    Detaching,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    AuthRequired,
    AuthFailed,
    VersionMismatch,
    Busy,
    InvalidRequest,
    InvalidProfile,
    UnknownBuffer,
    UnknownRequest,
    NotConfigured,
    NotAttached,
    UdcNotFound,
    EndpointAllocationFailed,
    BackendError,
    PayloadTooLarge,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedEndpoint {
    pub ep_addr: u8,
    pub config_value: u8,
    pub interface: u8,
    pub alt_setting: u8,
    pub transfer: EpTransfer,
    pub max_packet_size: u16,
    pub hw_name: String,
    pub halted: bool,
    pub wedged: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub state: DeviceState,
    pub active_profile: Option<String>,
    pub active_config: Option<u8>,
    #[serde(with = "crate::u8_map")]
    pub active_alt_settings: BTreeMap<u8, u8>,
    pub disconnect_policy: DisconnectPolicy,
    pub resolved_endpoints: Vec<ResolvedEndpoint>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ep0ReplyAction {
    Ack,
    Stall,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BusEvent {
    Connect {
        resolved_endpoints: Vec<ResolvedEndpoint>,
    },
    Reset,
    Suspend,
    Resume,
    Disconnect,
    SetConfiguration {
        value: u8,
    },
    SetInterface {
        interface: u8,
        alt_setting: u8,
    },
    BufferWritten {
        buffer_id: String,
        setup: SetupPacket,
        data: HexBytes,
        total_len: u32,
        truncated: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum ClientMessage {
    Hello {
        protocol_version: u16,
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        read_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observe: Option<ObserveFilter>,
    },
    ListUdcs {
        #[serde(default)]
        request_id: Option<u32>,
    },
    GetStatus {
        #[serde(default)]
        request_id: Option<u32>,
    },
    Configure {
        #[serde(default)]
        request_id: Option<u32>,
        profile: DeviceProfile,
        attach: bool,
    },
    Attach {
        #[serde(default)]
        request_id: Option<u32>,
    },
    Detach {
        #[serde(default)]
        request_id: Option<u32>,
    },
    UpdateBuffer {
        #[serde(default)]
        request_id: Option<u32>,
        buffer_id: String,
        data: HexBytes,
    },
    Ep0Response {
        request_id: u32,
        action: Ep0ReplyAction,
    },
    EpSetHalt {
        #[serde(default)]
        request_id: Option<u32>,
        ep_addr: u8,
    },
    EpClearHalt {
        #[serde(default)]
        request_id: Option<u32>,
        ep_addr: u8,
    },
    EpSetWedge {
        #[serde(default)]
        request_id: Option<u32>,
        ep_addr: u8,
    },
}

impl ClientMessage {
    pub fn command_name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::ListUdcs { .. } => "list_udcs",
            Self::GetStatus { .. } => "get_status",
            Self::Configure { .. } => "configure",
            Self::Attach { .. } => "attach",
            Self::Detach { .. } => "detach",
            Self::UpdateBuffer { .. } => "update_buffer",
            Self::Ep0Response { .. } => "ep0_response",
            Self::EpSetHalt { .. } => "ep_set_halt",
            Self::EpClearHalt { .. } => "ep_clear_halt",
            Self::EpSetWedge { .. } => "ep_set_wedge",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome {
        protocol_version: u16,
        daemon_version: String,
        auth_required: bool,
        role: ClientRole,
        status: DaemonStatus,
    },
    CommandAck {
        request_id: Option<u32>,
        command: String,
    },
    Udcs {
        request_id: Option<u32>,
        udcs: Vec<UdcEntry>,
    },
    Status {
        request_id: Option<u32>,
        status: DaemonStatus,
    },
    Configured {
        request_id: Option<u32>,
        warnings: Vec<String>,
    },
    UsbEvent {
        event: BusEvent,
    },
    EpWriteResult {
        ep_addr: u8,
        request_id: u32,
        ok: bool,
        bytes_written: u32,
        error: Option<String>,
    },
    Error {
        code: ErrorCode,
        message: String,
        request_id: Option<u32>,
    },
    Tap {
        record: TapRecord,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinaryFrame {
    EpInData {
        ep_addr: u8,
        request_id: u32,
        zero: bool,
        data: Vec<u8>,
    },
    EpOutData {
        ep_addr: u8,
        data: Vec<u8>,
    },
    Ep0Request {
        request_id: u32,
        expect_reply: bool,
        timeout_ms: u32,
        setup: SetupPacket,
        out_data: Vec<u8>,
    },
    Ep0InData {
        request_id: u32,
        zero: bool,
        data: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum BinaryFrameError {
    #[error("binary frame too short: {len} bytes (expected at least {BINARY_HEADER_LEN})")]
    TooShort { len: usize },
    #[error("unsupported binary frame version {0}")]
    UnsupportedVersion(u8),
    #[error("unknown binary frame kind 0x{0:02x}")]
    UnknownKind(u8),
    #[error("invalid flags 0x{flags:02x} for binary frame kind 0x{kind:02x}")]
    InvalidFlags { kind: u8, flags: u8 },
    #[error("ep_addr must be 0 for binary frame kind 0x{kind:02x}, got 0x{ep_addr:02x}")]
    InvalidEpAddr { kind: u8, ep_addr: u8 },
    #[error("invalid request_id {request_id} for binary frame kind 0x{kind:02x}")]
    InvalidRequestId { kind: u8, request_id: u32 },
    #[error("invalid ep0_request payload: {0}")]
    InvalidEp0RequestPayload(&'static str),
}

impl BinaryFrame {
    pub fn encode(&self) -> Result<Vec<u8>, BinaryFrameError> {
        match self {
            Self::EpInData {
                ep_addr,
                request_id,
                zero,
                data,
            } => {
                let flags = if *zero { BINARY_FLAG_ZERO } else { 0 };
                Ok(encode_with_header(
                    BINARY_KIND_EP_IN_DATA,
                    flags,
                    *ep_addr,
                    *request_id,
                    data,
                ))
            }
            Self::EpOutData { ep_addr, data } => {
                Ok(encode_with_header(BINARY_KIND_EP_OUT_DATA, 0, *ep_addr, 0, data))
            }
            Self::Ep0Request {
                request_id,
                expect_reply,
                timeout_ms,
                setup,
                out_data,
            } => {
                if *request_id == 0 {
                    return Err(BinaryFrameError::InvalidRequestId {
                        kind: BINARY_KIND_EP0_REQUEST,
                        request_id: 0,
                    });
                }
                if *expect_reply {
                    if *timeout_ms == 0 {
                        return Err(BinaryFrameError::InvalidEp0RequestPayload(
                            "timeout_ms must be > 0 when EXPECT_REPLY is set",
                        ));
                    }
                    if !out_data.is_empty() {
                        return Err(BinaryFrameError::InvalidEp0RequestPayload(
                            "out_data must be empty when EXPECT_REPLY is set",
                        ));
                    }
                } else if *timeout_ms != 0 {
                    return Err(BinaryFrameError::InvalidEp0RequestPayload(
                        "timeout_ms must be 0 when EXPECT_REPLY is clear",
                    ));
                }

                let flags = if *expect_reply {
                    BINARY_FLAG_EXPECT_REPLY
                } else {
                    0
                };
                let mut payload = Vec::with_capacity(12 + out_data.len());
                payload.extend_from_slice(&timeout_ms.to_le_bytes());
                payload.extend_from_slice(&setup.to_bytes());
                payload.extend_from_slice(out_data);
                Ok(encode_with_header(
                    BINARY_KIND_EP0_REQUEST,
                    flags,
                    0,
                    *request_id,
                    &payload,
                ))
            }
            Self::Ep0InData {
                request_id,
                zero,
                data,
            } => {
                if *request_id == 0 {
                    return Err(BinaryFrameError::InvalidRequestId {
                        kind: BINARY_KIND_EP0_IN_DATA,
                        request_id: 0,
                    });
                }
                let flags = if *zero { BINARY_FLAG_ZERO } else { 0 };
                Ok(encode_with_header(
                    BINARY_KIND_EP0_IN_DATA,
                    flags,
                    0,
                    *request_id,
                    data,
                ))
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BinaryFrameError> {
        if bytes.len() < BINARY_HEADER_LEN {
            return Err(BinaryFrameError::TooShort { len: bytes.len() });
        }

        let version = bytes[0];
        if version != PROTOCOL_VERSION as u8 {
            return Err(BinaryFrameError::UnsupportedVersion(version));
        }

        let kind = bytes[1];
        let flags = bytes[2];
        let ep_addr = bytes[3];
        let request_id = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let payload = &bytes[BINARY_HEADER_LEN..];

        match kind {
            BINARY_KIND_EP_IN_DATA => {
                if (flags & !BINARY_FLAG_ZERO) != 0 {
                    return Err(BinaryFrameError::InvalidFlags { kind, flags });
                }
                Ok(Self::EpInData {
                    ep_addr,
                    request_id,
                    zero: (flags & BINARY_FLAG_ZERO) != 0,
                    data: payload.to_vec(),
                })
            }
            BINARY_KIND_EP_OUT_DATA => {
                if flags != 0 {
                    return Err(BinaryFrameError::InvalidFlags { kind, flags });
                }
                if request_id != 0 {
                    return Err(BinaryFrameError::InvalidRequestId { kind, request_id });
                }
                Ok(Self::EpOutData {
                    ep_addr,
                    data: payload.to_vec(),
                })
            }
            BINARY_KIND_EP0_REQUEST => {
                if (flags & !BINARY_FLAG_EXPECT_REPLY) != 0 {
                    return Err(BinaryFrameError::InvalidFlags { kind, flags });
                }
                if ep_addr != 0 {
                    return Err(BinaryFrameError::InvalidEpAddr { kind, ep_addr });
                }
                if request_id == 0 {
                    return Err(BinaryFrameError::InvalidRequestId { kind, request_id });
                }
                if payload.len() < 12 {
                    return Err(BinaryFrameError::InvalidEp0RequestPayload(
                        "payload must be at least 12 bytes",
                    ));
                }
                let expect_reply = (flags & BINARY_FLAG_EXPECT_REPLY) != 0;
                let timeout_ms =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let setup_bytes: [u8; 8] = payload[4..12].try_into().expect("slice length is 8");
                let out_data = &payload[12..];

                if expect_reply {
                    if timeout_ms == 0 {
                        return Err(BinaryFrameError::InvalidEp0RequestPayload(
                            "timeout_ms must be > 0 when EXPECT_REPLY is set",
                        ));
                    }
                    if !out_data.is_empty() {
                        return Err(BinaryFrameError::InvalidEp0RequestPayload(
                            "payload must be exactly 12 bytes when EXPECT_REPLY is set",
                        ));
                    }
                } else if timeout_ms != 0 {
                    return Err(BinaryFrameError::InvalidEp0RequestPayload(
                        "timeout_ms must be 0 when EXPECT_REPLY is clear",
                    ));
                }

                Ok(Self::Ep0Request {
                    request_id,
                    expect_reply,
                    timeout_ms,
                    setup: SetupPacket::from_bytes(setup_bytes),
                    out_data: out_data.to_vec(),
                })
            }
            BINARY_KIND_EP0_IN_DATA => {
                if (flags & !BINARY_FLAG_ZERO) != 0 {
                    return Err(BinaryFrameError::InvalidFlags { kind, flags });
                }
                if ep_addr != 0 {
                    return Err(BinaryFrameError::InvalidEpAddr { kind, ep_addr });
                }
                if request_id == 0 {
                    return Err(BinaryFrameError::InvalidRequestId { kind, request_id });
                }
                Ok(Self::Ep0InData {
                    request_id,
                    zero: (flags & BINARY_FLAG_ZERO) != 0,
                    data: payload.to_vec(),
                })
            }
            other => Err(BinaryFrameError::UnknownKind(other)),
        }
    }
}

fn encode_with_header(kind: u8, flags: u8, ep_addr: u8, request_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(BINARY_HEADER_LEN + payload.len());
    out.push(PROTOCOL_VERSION as u8);
    out.push(kind);
    out.push(flags);
    out.push(ep_addr);
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::{
        ConfigDescriptorInput, DescriptorSpec, DeviceDescriptorInput, InterfaceSpec, StringsSpec,
    };
    use crate::usb::UsbSpeed;

    #[test]
    fn wire_constants_match_spec() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(BINARY_HEADER_LEN, 8);
        assert_eq!(MAX_WS_MESSAGE_BYTES, 1_048_576);
        assert_eq!(MAX_PRE_AUTH_MESSAGE_BYTES, 4_096);
        assert_eq!(MAX_EP0_OUT_LEN, 4_096);
        assert_eq!(MAX_EP_IN_PAYLOAD_BYTES, 65_536);
        assert_eq!(MAX_EP_IN_QUEUE_BYTES, 524_288);
        assert_eq!(MAX_EP_IN_QUEUE_ITEMS, 64);
        assert_eq!(MAX_TOTAL_IN_QUEUE_ITEMS, 256);
        assert_eq!(MAX_EP_OUT_QUEUE_BYTES, 524_288);
        assert_eq!(MAX_EP_OUT_QUEUE_ITEMS, 256);
        assert_eq!(MAX_BUFFER_BYTES, 4_096);
        assert_eq!(RECONNECT_SETTLE_MS, 150);
    }

    #[test]
    fn configure_strings_entries_and_status_alt_settings_round_trip() {
        let mut string_entries = BTreeMap::new();
        string_entries.insert(1, "Acme".to_owned());
        string_entries.insert(2, "Keyboard".to_owned());

        let msg = ClientMessage::Configure {
            request_id: Some(7),
            attach: false,
            profile: DeviceProfile {
                name: "kbd".to_owned(),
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
                        manufacturer_index: 1,
                        product_index: 2,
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
                            subclass: 1,
                            protocol: 1,
                            string_index: 0,
                            class_descriptors: vec![],
                            endpoints: vec![],
                        }],
                    }],
                    strings: StringsSpec {
                        lang_id: 0x0409,
                        entries: string_entries,
                    },
                    extra_descriptors: vec![],
                },
                control_rules: vec![],
                default_unmatched: crate::profile::ControlAction::Stall,
                initial_buffers: BTreeMap::new(),
            },
        };

        let json = serde_json::to_string(&msg).unwrap();
        let decoded: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(decoded.command_name(), "configure");

        let mut active_alt_settings = BTreeMap::new();
        active_alt_settings.insert(0, 1);
        active_alt_settings.insert(2, 0);

        let status = DaemonStatus {
            state: DeviceState::Attached,
            active_profile: Some("kbd".to_owned()),
            active_config: Some(1),
            active_alt_settings,
            disconnect_policy: DisconnectPolicy::KeepAttached,
            resolved_endpoints: vec![],
            error: None,
        };

        let welcome = ServerMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: "0.1.0".to_owned(),
            auth_required: false,
            role: ClientRole::Controller,
            status: status.clone(),
        };
        let welcome_json = serde_json::to_string(&welcome).unwrap();
        let welcome_val: serde_json::Value = serde_json::from_str(&welcome_json).unwrap();
        assert!(welcome_val.get("status").is_some());
        assert!(welcome_val.get("state").is_none());
        assert_eq!(serde_json::from_str::<ServerMessage>(&welcome_json).unwrap(), welcome);

        let status_msg = ServerMessage::Status {
            request_id: Some(9),
            status,
        };
        let status_json = serde_json::to_string(&status_msg).unwrap();
        assert_eq!(serde_json::from_str::<ServerMessage>(&status_json).unwrap(), status_msg);

        // Reject duplicate parsed keys inside tagged ClientMessage::Configure
        let dup_json = json.replace(r#""1":"Acme""#, r#""01":"Dup","1":"Acme""#);
        assert!(serde_json::from_str::<ClientMessage>(&dup_json).is_err());

        // Reject duplicate parsed keys inside tagged ServerMessage::Status
        let dup_status = status_json.replace(r#""0":1"#, r#""00":2,"0":1"#);
        assert!(serde_json::from_str::<ServerMessage>(&dup_status).is_err());
    }

    #[test]
    fn binary_frames_round_trip_all_four_kinds() {
        let frames = vec![
            BinaryFrame::EpInData {
                ep_addr: 0x81,
                request_id: 0,
                zero: true,
                data: vec![1, 2, 3],
            },
            BinaryFrame::EpInData {
                ep_addr: 0x82,
                request_id: 42,
                zero: false,
                data: vec![],
            },
            BinaryFrame::EpOutData {
                ep_addr: 0x02,
                data: vec![0xDE, 0xAD],
            },
            BinaryFrame::EpOutData {
                ep_addr: 0x02,
                data: vec![],
            },
            BinaryFrame::Ep0Request {
                request_id: 1,
                expect_reply: true,
                timeout_ms: 200,
                setup: SetupPacket::from_bytes([0xA1, 0x01, 0x02, 0x03, 0x00, 0x00, 0x08, 0x00]),
                out_data: vec![],
            },
            BinaryFrame::Ep0Request {
                request_id: 2,
                expect_reply: false,
                timeout_ms: 0,
                setup: SetupPacket::from_bytes([0x21, 0x09, 0x02, 0x03, 0x00, 0x00, 0x08, 0x00]),
                out_data: vec![0x02, 0xAA, 0xBB],
            },
            BinaryFrame::Ep0InData {
                request_id: 1,
                zero: true,
                data: vec![0x02, 0x11],
            },
        ];

        for frame in frames {
            let encoded = frame.encode().unwrap();
            let decoded = BinaryFrame::decode(&encoded).unwrap();
            assert_eq!(decoded, frame);
        }
    }

    #[test]
    fn binary_frame_decode_rejects_invalid_headers_and_payloads() {
        // Too short
        assert!(matches!(
            BinaryFrame::decode(&[1, 1, 0]),
            Err(BinaryFrameError::TooShort { len: 3 })
        ));
        // Bad version
        assert!(matches!(
            BinaryFrame::decode(&[2, 1, 0, 0x81, 0, 0, 0, 0]),
            Err(BinaryFrameError::UnsupportedVersion(2))
        ));
        // Unknown kind
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x05, 0, 0, 0, 0, 0, 0]),
            Err(BinaryFrameError::UnknownKind(0x05))
        ));
        // Disallowed/reserved flags per kind
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x01, 0x02, 0x81, 0, 0, 0, 0]),
            Err(BinaryFrameError::InvalidFlags { kind: 0x01, flags: 0x02 })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x02, 0x01, 0x02, 0, 0, 0, 0]),
            Err(BinaryFrameError::InvalidFlags { kind: 0x02, flags: 0x01 })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x03, 0x01, 0x00, 1, 0, 0, 0]),
            Err(BinaryFrameError::InvalidFlags { kind: 0x03, flags: 0x01 })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x04, 0x04, 0x00, 1, 0, 0, 0]),
            Err(BinaryFrameError::InvalidFlags { kind: 0x04, flags: 0x04 })
        ));
        // Non-zero ep_addr on 0x03 / 0x04
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x03, 0x02, 0x81, 1, 0, 0, 0]),
            Err(BinaryFrameError::InvalidEpAddr {
                kind: 0x03,
                ep_addr: 0x81
            })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x04, 0x00, 0x01, 1, 0, 0, 0]),
            Err(BinaryFrameError::InvalidEpAddr {
                kind: 0x04,
                ep_addr: 0x01
            })
        ));
        // request_id constraints
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x02, 0x00, 0x02, 1, 0, 0, 0]),
            Err(BinaryFrameError::InvalidRequestId {
                kind: 0x02,
                request_id: 1
            })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x03, 0x02, 0x00, 0, 0, 0, 0]),
            Err(BinaryFrameError::InvalidRequestId {
                kind: 0x03,
                request_id: 0
            })
        ));
        assert!(matches!(
            BinaryFrame::decode(&[1, 0x04, 0x00, 0x00, 0, 0, 0, 0]),
            Err(BinaryFrameError::InvalidRequestId {
                kind: 0x04,
                request_id: 0
            })
        ));
        // 0x03 payload < 12 bytes
        let mut short_ep0 = vec![1, 0x03, 0x02, 0x00, 1, 0, 0, 0];
        short_ep0.extend_from_slice(&[0; 11]);
        assert!(matches!(
            BinaryFrame::decode(&short_ep0),
            Err(BinaryFrameError::InvalidEp0RequestPayload(_))
        ));
        // 0x03 EXPECT_REPLY=1 with timeout 0
        let mut zero_to = vec![1, 0x03, 0x02, 0x00, 1, 0, 0, 0];
        zero_to.extend_from_slice(&[0; 12]);
        assert!(matches!(
            BinaryFrame::decode(&zero_to),
            Err(BinaryFrameError::InvalidEp0RequestPayload(_))
        ));
        // 0x03 EXPECT_REPLY=1 with trailing bytes
        let mut extra = vec![1, 0x03, 0x02, 0x00, 1, 0, 0, 0];
        extra.extend_from_slice(&200u32.to_le_bytes());
        extra.extend_from_slice(&[0; 9]);
        assert!(matches!(
            BinaryFrame::decode(&extra),
            Err(BinaryFrameError::InvalidEp0RequestPayload(_))
        ));
        // 0x03 EXPECT_REPLY=0 with non-zero timeout
        let mut notify_to = vec![1, 0x03, 0x00, 0x00, 1, 0, 0, 0];
        notify_to.extend_from_slice(&50u32.to_le_bytes());
        notify_to.extend_from_slice(&[0; 8]);
        assert!(matches!(
            BinaryFrame::decode(&notify_to),
            Err(BinaryFrameError::InvalidEp0RequestPayload(_))
        ));
    }

    #[test]
    fn client_message_denies_unknown_fields() {
        let json = r#"{"type":"detach","unexpected":true}"#;
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
    }
}
