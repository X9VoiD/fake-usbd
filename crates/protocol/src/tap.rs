use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::hex_bytes::HexBytes;
use crate::profile::DisconnectPolicy;
use crate::usb::{SetupPacket, USB_DIR_IN, UsbSpeed};
use crate::wire::{BusEvent, ErrorCode};

pub const MAX_TAP_PAYLOAD_BYTES: usize = 65_536;
pub const MAX_TAP_STRING_BYTES: usize = 1_024;

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveCategory {
    Bus,
    Ep0,
    EpIn,
    EpOut,
    Control,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveFilter {
    /// `None` matches all categories. `Some(empty)` matches only `dropped` notices.
    #[serde(default)]
    pub categories: Option<BTreeSet<ObserveCategory>>,
    /// `None` matches all events. `Some(set)` matches only events whose `ep_addr` is in `set`.
    /// `EP0` uses `0x00` (OUT) and `0x80` (IN). Any `u8` is accepted; unknown addresses match nothing.
    #[serde(default)]
    pub endpoints: Option<BTreeSet<u8>>,
    /// Defaults to `true`. When `false`, `data` is cleared to `""` while lengths remain intact.
    #[serde(default = "default_true")]
    pub include_payload: bool,
    /// Optional byte cap for `data`. Truncation sets `truncated = true`.
    #[serde(default)]
    pub max_payload_bytes: Option<u32>,
}

// Manual Default so Rust callers match serde default (`include_payload: true`).
impl Default for ObserveFilter {
    fn default() -> Self {
        Self {
            categories: None,
            endpoints: None,
            include_payload: true,
            max_payload_bytes: None,
        }
    }
}

impl ObserveFilter {
    pub fn matches(&self, payload: &TapPayload) -> bool {
        let Some(category) = payload.category() else {
            return true;
        };
        if let Some(categories) = &self.categories
            && !categories.contains(&category)
        {
            return false;
        }
        if let Some(endpoints) = &self.endpoints {
            return payload.ep_addr().is_some_and(|ep| endpoints.contains(&ep));
        }
        true
    }

    pub fn apply_payload_limits(&self, payload: &mut TapPayload) {
        let effective_cap = self
            .max_payload_bytes
            .map(|n| (n as usize).min(MAX_TAP_PAYLOAD_BYTES))
            .unwrap_or(MAX_TAP_PAYLOAD_BYTES);

        match payload {
            TapPayload::Bus {
                event: BusEvent::BufferWritten { data, truncated, .. },
            }
            | TapPayload::Ep0Forwarded { data, truncated, .. }
            | TapPayload::Ep0Reply { data, truncated, .. }
            | TapPayload::Ep0Complete { data, truncated, .. }
            | TapPayload::EpInSubmit { data, truncated, .. }
            | TapPayload::EpOutData { data, truncated, .. }
            | TapPayload::Command {
                detail: CommandTapDetail::UpdateBuffer { data, truncated, .. },
                ..
            } => apply_hex_limit(data, truncated, self.include_payload, effective_cap),
            TapPayload::Bus { .. }
            | TapPayload::Ep0Setup { .. }
            | TapPayload::EpInComplete { .. }
            | TapPayload::Command { .. }
            | TapPayload::CommandResult { .. }
            | TapPayload::Dropped { .. } => {}
        }
    }
}

fn apply_hex_limit(
    data: &mut HexBytes,
    truncated: &mut bool,
    include_payload: bool,
    effective_cap: usize,
) {
    let original_len = data.len();
    if !include_payload {
        data.0.clear();
        *truncated = *truncated || original_len > 0;
    } else if original_len > effective_cap {
        data.0.truncate(effective_cap);
        *truncated = *truncated || original_len > effective_cap;
    }
}

/// Truncates `s` to at most `max_bytes` bytes without splitting a UTF-8 codepoint.
pub fn truncate_tap_string(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapRecord {
    /// Monotonic daemon-wide sequence number (>= 1). `0` for per-subscriber `dropped` notices.
    pub seq: u64,
    pub ts_unix_ms: u64,
    pub mono_us: u64,
    #[serde(flatten)]
    pub payload: TapPayload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ep0Source {
    Rule,
    Builtin,
    Default,
    Fallback,
    Unrouted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ep0SetupAction {
    WriteIn,
    ReadOut,
    ReadOutBuffer,
    ReadOutNotify,
    Stall,
    Forward,
    SetConfiguration,
    SetInterface,
    SetEndpointHalt,
    ClearEndpointHalt,
    DeferredDropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ep0ReplyKind {
    Ack,
    Stall,
    InData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ep0Outcome {
    Written,
    Read,
    Stalled,
    Error,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandTapDetail {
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
        data: HexBytes,
        data_len: u32,
        truncated: bool,
    },
    Endpoint {
        ep_addr: u8,
    },
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TapPayload {
    Bus {
        event: BusEvent,
    },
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
        data: HexBytes,
        data_len: u32,
        truncated: bool,
    },
    Ep0Reply {
        tx_id: Option<u64>,
        request_id: u32,
        ep_addr: Option<u8>,
        action: Ep0ReplyKind,
        zero: bool,
        data: HexBytes,
        data_len: u32,
        truncated: bool,
        accepted: bool,
        error: Option<String>,
    },
    Ep0Complete {
        tx_id: u64,
        setup: SetupPacket,
        outcome: Ep0Outcome,
        zero: bool,
        data: HexBytes,
        data_len: u32,
        truncated: bool,
        error: Option<String>,
    },
    EpInSubmit {
        ep_addr: u8,
        request_id: u32,
        zero: bool,
        data: HexBytes,
        data_len: u32,
        truncated: bool,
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
        data: HexBytes,
        data_len: u32,
        truncated: bool,
    },
    Command {
        command: String,
        request_id: Option<u32>,
        detail: CommandTapDetail,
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
    Dropped {
        count: u64,
    },
}

impl TapPayload {
    pub fn category(&self) -> Option<ObserveCategory> {
        match self {
            Self::Bus { .. } => Some(ObserveCategory::Bus),
            Self::Ep0Setup { .. }
            | Self::Ep0Forwarded { .. }
            | Self::Ep0Reply { .. }
            | Self::Ep0Complete { .. } => Some(ObserveCategory::Ep0),
            Self::EpInSubmit { .. } | Self::EpInComplete { .. } => Some(ObserveCategory::EpIn),
            Self::EpOutData { .. } => Some(ObserveCategory::EpOut),
            Self::Command { .. } | Self::CommandResult { .. } => Some(ObserveCategory::Control),
            Self::Dropped { .. } => None,
        }
    }

    pub fn ep_addr(&self) -> Option<u8> {
        match self {
            Self::Ep0Setup { setup, .. }
            | Self::Ep0Forwarded { setup, .. }
            | Self::Ep0Complete { setup, .. } => Some(setup.bm_request_type & USB_DIR_IN),
            Self::Ep0Reply { ep_addr, .. } | Self::CommandResult { ep_addr, .. } => *ep_addr,
            Self::EpInSubmit { ep_addr, .. }
            | Self::EpInComplete { ep_addr, .. }
            | Self::EpOutData { ep_addr, .. } => Some(*ep_addr),
            Self::Command {
                detail: CommandTapDetail::Endpoint { ep_addr },
                ..
            } => Some(*ep_addr),
            Self::Bus { .. } | Self::Command { .. } | Self::Dropped { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{ClientMessage, PROTOCOL_VERSION, ServerMessage};

    fn sample_in_setup() -> SetupPacket {
        SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00])
    }

    fn sample_out_setup() -> SetupPacket {
        SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00])
    }

    #[test]
    fn tap_constants_match_spec() {
        assert_eq!(MAX_TAP_PAYLOAD_BYTES, 65_536);
        assert_eq!(MAX_TAP_STRING_BYTES, 1_024);
        assert_eq!(PROTOCOL_VERSION, 1);
    }

    #[test]
    fn observe_filter_default_matches_empty_json() {
        let from_default = ObserveFilter::default();
        let from_json: ObserveFilter = serde_json::from_str("{}").unwrap();

        assert_eq!(from_default, from_json);
        assert!(from_default.include_payload);
        assert_eq!(from_default.categories, None);
        assert_eq!(from_default.endpoints, None);
        assert_eq!(from_default.max_payload_bytes, None);
    }

    #[test]
    fn observe_filter_denies_unknown_fields() {
        let err = serde_json::from_str::<ObserveFilter>(r#"{"unknown":true}"#);
        assert!(err.is_err());
    }

    #[test]
    fn hello_observe_omits_none_and_handles_omitted_null_valid_and_unknown() {
        // Arrange
        let plain = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: true,
            observe: None,
        };

        // Act
        let json = serde_json::to_string(&plain).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        // Assert
        assert!(value.get("observe").is_none());

        let omitted: ClientMessage =
            serde_json::from_str(r#"{"type":"hello","protocol_version":1,"read_only":true}"#)
                .unwrap();
        assert_eq!(omitted, plain);

        let null_field: ClientMessage = serde_json::from_str(
            r#"{"type":"hello","protocol_version":1,"read_only":true,"observe":null}"#,
        )
        .unwrap();
        assert_eq!(null_field, plain);

        let valid: ClientMessage = serde_json::from_str(
            r#"{"type":"hello","protocol_version":1,"read_only":true,"observe":{"categories":["ep0","ep_out"],"endpoints":[0,128],"include_payload":false,"max_payload_bytes":64}}"#,
        )
        .unwrap();
        match valid {
            ClientMessage::Hello { observe, .. } => {
                let filter = observe.expect("observe should be Some");
                assert_eq!(
                    filter.categories,
                    Some(BTreeSet::from([
                        ObserveCategory::Ep0,
                        ObserveCategory::EpOut
                    ]))
                );
                assert_eq!(filter.endpoints, Some(BTreeSet::from([0x00, 0x80])));
                assert!(!filter.include_payload);
                assert_eq!(filter.max_payload_bytes, Some(64));
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        let unknown_nested = serde_json::from_str::<ClientMessage>(
            r#"{"type":"hello","protocol_version":1,"read_only":true,"observe":{"bogus":1}}"#,
        );
        assert!(unknown_nested.is_err());
    }

    #[test]
    fn matches_filters_categories_and_empty_category_set() {
        // Arrange
        let bus = TapPayload::Bus {
            event: BusEvent::Reset,
        };
        let ep0 = TapPayload::Ep0Setup {
            tx_id: 1,
            setup: sample_in_setup(),
            source: Ep0Source::Builtin,
            action: Ep0SetupAction::WriteIn,
        };
        let ep_in = TapPayload::EpInComplete {
            ep_addr: 0x81,
            request_id: 3,
            ok: true,
            bytes_written: 8,
            error: None,
        };
        let ep_out = TapPayload::EpOutData {
            ep_addr: 0x02,
            data: HexBytes(vec![1, 2]),
            data_len: 2,
            truncated: false,
        };
        let control = TapPayload::Command {
            command: "attach".to_owned(),
            request_id: Some(4),
            detail: CommandTapDetail::None,
        };
        let dropped = TapPayload::Dropped { count: 5 };

        let only_ep0 = ObserveFilter {
            categories: Some(BTreeSet::from([ObserveCategory::Ep0])),
            ..ObserveFilter::default()
        };
        let empty_categories = ObserveFilter {
            categories: Some(BTreeSet::new()),
            ..ObserveFilter::default()
        };

        // Assert
        assert!(only_ep0.matches(&ep0));
        assert!(!only_ep0.matches(&bus));
        assert!(!only_ep0.matches(&ep_in));
        assert!(!only_ep0.matches(&ep_out));
        assert!(!only_ep0.matches(&control));
        assert!(only_ep0.matches(&dropped));

        assert!(!empty_categories.matches(&bus));
        assert!(!empty_categories.matches(&ep0));
        assert!(!empty_categories.matches(&ep_in));
        assert!(!empty_categories.matches(&ep_out));
        assert!(!empty_categories.matches(&control));
        assert!(empty_categories.matches(&dropped));
    }

    #[test]
    fn matches_filters_endpoints_strictly_while_always_passing_dropped() {
        // Arrange
        let filter = ObserveFilter {
            endpoints: Some(BTreeSet::from([0x00, 0x80, 0x81])),
            ..ObserveFilter::default()
        };

        let ep0_out = TapPayload::Ep0Setup {
            tx_id: 1,
            setup: sample_out_setup(),
            source: Ep0Source::Rule,
            action: Ep0SetupAction::ReadOutBuffer,
        };
        let ep0_in = TapPayload::Ep0Complete {
            tx_id: 2,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Written,
            zero: false,
            data: HexBytes(vec![0x12, 0x01]),
            data_len: 2,
            truncated: false,
            error: None,
        };
        let ep0_reply_uncorrelated = TapPayload::Ep0Reply {
            tx_id: None,
            request_id: 9,
            ep_addr: None,
            action: Ep0ReplyKind::Ack,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            accepted: false,
            error: Some("unknown request_id".to_owned()),
        };
        let ep0_reply_in = TapPayload::Ep0Reply {
            tx_id: Some(3),
            request_id: 10,
            ep_addr: Some(0x80),
            action: Ep0ReplyKind::InData,
            zero: false,
            data: HexBytes(vec![0xAA]),
            data_len: 1,
            truncated: false,
            accepted: true,
            error: None,
        };
        let bus = TapPayload::Bus {
            event: BusEvent::Suspend,
        };
        let cmd_none = TapPayload::Command {
            command: "detach".to_owned(),
            request_id: None,
            detail: CommandTapDetail::None,
        };
        let cmd_ep_match = TapPayload::Command {
            command: "ep_set_halt".to_owned(),
            request_id: Some(5),
            detail: CommandTapDetail::Endpoint { ep_addr: 0x81 },
        };
        let cmd_ep_miss = TapPayload::Command {
            command: "ep_clear_halt".to_owned(),
            request_id: Some(6),
            detail: CommandTapDetail::Endpoint { ep_addr: 0x02 },
        };
        let ep_out_miss = TapPayload::EpOutData {
            ep_addr: 0x02,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
        };
        let dropped = TapPayload::Dropped { count: 1 };

        // Assert
        assert!(filter.matches(&ep0_out));
        assert!(filter.matches(&ep0_in));
        assert!(filter.matches(&ep0_reply_in));
        assert!(filter.matches(&cmd_ep_match));
        assert!(filter.matches(&dropped));

        assert!(!filter.matches(&ep0_reply_uncorrelated));
        assert!(!filter.matches(&bus));
        assert!(!filter.matches(&cmd_none));
        assert!(!filter.matches(&cmd_ep_miss));
        assert!(!filter.matches(&ep_out_miss));
    }

    #[test]
    fn apply_payload_limits_clears_data_when_include_payload_false_and_preserves_lengths() {
        // Arrange
        let filter = ObserveFilter {
            include_payload: false,
            ..ObserveFilter::default()
        };
        let mut non_empty = TapPayload::EpOutData {
            ep_addr: 0x02,
            data: HexBytes(vec![1, 2, 3, 4]),
            data_len: 4,
            truncated: false,
        };
        let mut zlp = TapPayload::EpInSubmit {
            ep_addr: 0x81,
            request_id: 1,
            zero: true,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
        };
        let mut update_buf = TapPayload::Command {
            command: "update_buffer".to_owned(),
            request_id: Some(2),
            detail: CommandTapDetail::UpdateBuffer {
                buffer_id: "cfg".to_owned(),
                data: HexBytes(vec![0xDE, 0xAD]),
                data_len: 2,
                truncated: false,
            },
        };

        // Act
        filter.apply_payload_limits(&mut non_empty);
        filter.apply_payload_limits(&mut zlp);
        filter.apply_payload_limits(&mut update_buf);

        // Assert
        assert_eq!(
            non_empty,
            TapPayload::EpOutData {
                ep_addr: 0x02,
                data: HexBytes(vec![]),
                data_len: 4,
                truncated: true,
            }
        );
        assert_eq!(
            zlp,
            TapPayload::EpInSubmit {
                ep_addr: 0x81,
                request_id: 1,
                zero: true,
                data: HexBytes(vec![]),
                data_len: 0,
                truncated: false,
            }
        );
        assert_eq!(
            update_buf,
            TapPayload::Command {
                command: "update_buffer".to_owned(),
                request_id: Some(2),
                detail: CommandTapDetail::UpdateBuffer {
                    buffer_id: "cfg".to_owned(),
                    data: HexBytes(vec![]),
                    data_len: 2,
                    truncated: true,
                },
            }
        );
    }

    #[test]
    fn apply_payload_limits_handles_zero_cap_and_daemon_ceiling() {
        // Arrange
        let zero_cap = ObserveFilter {
            max_payload_bytes: Some(0),
            ..ObserveFilter::default()
        };
        let over_ceiling = ObserveFilter {
            max_payload_bytes: Some((MAX_TAP_PAYLOAD_BYTES as u32) + 5_000),
            ..ObserveFilter::default()
        };
        let mut ep0_fwd = TapPayload::Ep0Forwarded {
            tx_id: 1,
            request_id: 2,
            expect_reply: false,
            timeout_ms: 0,
            setup: sample_out_setup(),
            data: HexBytes(vec![1, 2, 3]),
            data_len: 3,
            truncated: false,
        };
        let mut zlp_reply = TapPayload::Ep0Reply {
            tx_id: Some(1),
            request_id: 2,
            ep_addr: Some(0x80),
            action: Ep0ReplyKind::InData,
            zero: true,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            accepted: true,
            error: None,
        };
        let mut oversized = TapPayload::EpInSubmit {
            ep_addr: 0x81,
            request_id: 4,
            zero: false,
            data: HexBytes(vec![0xAB; MAX_TAP_PAYLOAD_BYTES + 10]),
            data_len: (MAX_TAP_PAYLOAD_BYTES + 10) as u32,
            truncated: false,
        };

        // Act
        zero_cap.apply_payload_limits(&mut ep0_fwd);
        zero_cap.apply_payload_limits(&mut zlp_reply);
        over_ceiling.apply_payload_limits(&mut oversized);

        // Assert
        match ep0_fwd {
            TapPayload::Ep0Forwarded {
                data,
                data_len,
                truncated,
                ..
            } => {
                assert!(data.is_empty());
                assert_eq!(data_len, 3);
                assert!(truncated);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        match zlp_reply {
            TapPayload::Ep0Reply {
                data,
                data_len,
                truncated,
                ..
            } => {
                assert!(data.is_empty());
                assert_eq!(data_len, 0);
                assert!(!truncated);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        match oversized {
            TapPayload::EpInSubmit {
                data,
                data_len,
                truncated,
                ..
            } => {
                assert_eq!(data.len(), MAX_TAP_PAYLOAD_BYTES);
                assert_eq!(data_len, (MAX_TAP_PAYLOAD_BYTES + 10) as u32);
                assert!(truncated);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn apply_payload_limits_preserves_existing_buffer_written_truncated_flag() {
        // Arrange
        let filter = ObserveFilter {
            max_payload_bytes: Some(512),
            ..ObserveFilter::default()
        };
        let mut payload = TapPayload::Bus {
            event: BusEvent::BufferWritten {
                buffer_id: "report".to_owned(),
                setup: sample_out_setup(),
                data: HexBytes(vec![0x42; 256]),
                total_len: 1024,
                truncated: true,
            },
        };

        // Act
        filter.apply_payload_limits(&mut payload);

        // Assert
        match payload {
            TapPayload::Bus {
                event:
                    BusEvent::BufferWritten {
                        data,
                        total_len,
                        truncated,
                        ..
                    },
            } => {
                assert_eq!(data.len(), 256);
                assert_eq!(total_len, 1024);
                assert!(truncated);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn truncate_tap_string_respects_utf8_boundaries() {
        assert_eq!(truncate_tap_string("hello", 10), "hello");
        assert_eq!(truncate_tap_string("hello", 5), "hello");
        assert_eq!(truncate_tap_string("hello", 3), "hel");
        assert_eq!(truncate_tap_string("hello", 0), "");

        // 2-byte char: 'é' = [0xC3, 0xA9]
        assert_eq!(truncate_tap_string("aéb", 2), "a");
        assert_eq!(truncate_tap_string("aéb", 3), "aé");

        // 3-byte char: '中'
        assert_eq!(truncate_tap_string("a中b", 3), "a");
        assert_eq!(truncate_tap_string("a中b", 4), "a中");

        // 4-byte char: U+1F600
        let s = "x\u{1F600}y";
        assert_eq!(truncate_tap_string(s, 4), "x");
        assert_eq!(truncate_tap_string(s, 5), "x\u{1F600}");
    }

    #[test]
    fn all_tap_payload_and_command_detail_variants_round_trip_serde() {
        // Arrange
        let records = vec![
            TapPayload::Bus {
                event: BusEvent::BufferWritten {
                    buffer_id: "b0".to_owned(),
                    setup: sample_out_setup(),
                    data: HexBytes(vec![0x01, 0x02]),
                    total_len: 2,
                    truncated: false,
                },
            },
            TapPayload::Ep0Setup {
                tx_id: 1,
                setup: sample_in_setup(),
                source: Ep0Source::Unrouted,
                action: Ep0SetupAction::DeferredDropped,
            },
            TapPayload::Ep0Forwarded {
                tx_id: 2,
                request_id: 7,
                expect_reply: true,
                timeout_ms: 250,
                setup: sample_in_setup(),
                data: HexBytes(vec![]),
                data_len: 0,
                truncated: false,
            },
            TapPayload::Ep0Reply {
                tx_id: Some(2),
                request_id: 7,
                ep_addr: Some(0x80),
                action: Ep0ReplyKind::InData,
                zero: false,
                data: HexBytes(vec![0xDE, 0xAD]),
                data_len: 2,
                truncated: false,
                accepted: true,
                error: None,
            },
            TapPayload::Ep0Complete {
                tx_id: 2,
                setup: sample_in_setup(),
                outcome: Ep0Outcome::Stale,
                zero: false,
                data: HexBytes(vec![]),
                data_len: 0,
                truncated: false,
                error: Some("reset".to_owned()),
            },
            TapPayload::EpInSubmit {
                ep_addr: 0x81,
                request_id: 11,
                zero: true,
                data: HexBytes(vec![0x00, 0x01]),
                data_len: 2,
                truncated: false,
            },
            TapPayload::EpInComplete {
                ep_addr: 0x81,
                request_id: 11,
                ok: false,
                bytes_written: 0,
                error: Some("cancelled by detach".to_owned()),
            },
            TapPayload::EpOutData {
                ep_addr: 0x02,
                data: HexBytes(vec![0xBE, 0xEF]),
                data_len: 2,
                truncated: false,
            },
            TapPayload::Command {
                command: "configure".to_owned(),
                request_id: Some(1),
                detail: CommandTapDetail::Configure {
                    profile_name: "hid-kbd".to_owned(),
                    attach: true,
                    speed: UsbSpeed::High,
                    disconnect_policy: DisconnectPolicy::KeepAttached,
                    num_configs: 1,
                    num_rules: 3,
                },
            },
            TapPayload::Command {
                command: "update_buffer".to_owned(),
                request_id: Some(2),
                detail: CommandTapDetail::UpdateBuffer {
                    buffer_id: "feat".to_owned(),
                    data: HexBytes(vec![0x11, 0x22]),
                    data_len: 2,
                    truncated: false,
                },
            },
            TapPayload::Command {
                command: "ep_set_wedge".to_owned(),
                request_id: Some(3),
                detail: CommandTapDetail::Endpoint { ep_addr: 0x81 },
            },
            TapPayload::Command {
                command: "detach".to_owned(),
                request_id: None,
                detail: CommandTapDetail::None,
            },
            TapPayload::CommandResult {
                command: "configure".to_owned(),
                request_id: Some(1),
                ep_addr: None,
                ok: true,
                error_code: None,
                message: None,
                warnings: vec!["w1".to_owned()],
            },
            TapPayload::Dropped { count: 42 },
        ];

        let expected_kinds = [
            "bus",
            "ep0_setup",
            "ep0_forwarded",
            "ep0_reply",
            "ep0_complete",
            "ep_in_submit",
            "ep_in_complete",
            "ep_out_data",
            "command",
            "command",
            "command",
            "command",
            "command_result",
            "dropped",
        ];

        // Act & Assert
        for (i, payload) in records.into_iter().enumerate() {
            let record = TapRecord {
                seq: if matches!(payload, TapPayload::Dropped { .. }) {
                    0
                } else {
                    (i + 1) as u64
                },
                ts_unix_ms: 1_700_000_000_000 + i as u64,
                mono_us: 500 + i as u64,
                payload,
            };
            let msg = ServerMessage::Tap {
                record: record.clone(),
            };
            let json = serde_json::to_string(&msg).unwrap();
            let val: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(val["type"], "tap");
            assert_eq!(val["record"]["kind"], expected_kinds[i]);
            let decoded: ServerMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn matches_combined_filters_and_empty_endpoints_and_limits_ep0_complete() {
        let combined = ObserveFilter {
            categories: Some(BTreeSet::from([ObserveCategory::EpIn])),
            endpoints: Some(BTreeSet::from([0x81])),
            ..ObserveFilter::default()
        };
        let ep_in_81 = TapPayload::EpInComplete {
            ep_addr: 0x81,
            request_id: 1,
            ok: true,
            bytes_written: 4,
            error: None,
        };
        let ep_in_82 = TapPayload::EpInComplete {
            ep_addr: 0x82,
            request_id: 2,
            ok: true,
            bytes_written: 4,
            error: None,
        };
        let ep_out_01 = TapPayload::EpOutData {
            ep_addr: 0x01,
            data: HexBytes(vec![1]),
            data_len: 1,
            truncated: false,
        };
        assert!(combined.matches(&ep_in_81));
        assert!(!combined.matches(&ep_in_82));
        assert!(!combined.matches(&ep_out_01));

        let empty_eps = ObserveFilter {
            endpoints: Some(BTreeSet::new()),
            ..ObserveFilter::default()
        };
        assert!(!empty_eps.matches(&ep_in_81));
        assert!(empty_eps.matches(&TapPayload::Dropped { count: 1 }));

        let metadata_only = ObserveFilter {
            include_payload: false,
            ..ObserveFilter::default()
        };
        let mut buf = TapPayload::Bus {
            event: BusEvent::BufferWritten {
                buffer_id: "b".to_owned(),
                setup: sample_out_setup(),
                data: HexBytes(Vec::new()),
                total_len: 512,
                truncated: true,
            },
        };
        metadata_only.apply_payload_limits(&mut buf);
        assert!(matches!(
            buf,
            TapPayload::Bus {
                event: BusEvent::BufferWritten {
                    truncated: true,
                    total_len: 512,
                    ..
                }
            }
        ));

        let capped = ObserveFilter {
            max_payload_bytes: Some(2),
            ..ObserveFilter::default()
        };
        let mut complete = TapPayload::Ep0Complete {
            tx_id: 1,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Written,
            zero: false,
            data: HexBytes(vec![1, 2, 3, 4]),
            data_len: 4,
            truncated: false,
            error: None,
        };
        capped.apply_payload_limits(&mut complete);
        match complete {
            TapPayload::Ep0Complete {
                data,
                data_len,
                truncated,
                ..
            } => {
                assert_eq!(data.0, vec![1, 2]);
                assert_eq!(data_len, 4);
                assert!(truncated);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
