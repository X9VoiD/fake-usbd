use std::collections::{BTreeSet, HashMap, VecDeque};
use std::str::FromStr;

use anyhow::{Result, bail};
use fake_usbd_protocol::{
    BusEvent, CommandTapDetail, DaemonStatus, DisconnectPolicy, Ep0Outcome, Ep0ReplyKind,
    Ep0SetupAction, Ep0Source, HexBytes, ObserveCategory, ServerMessage, TapPayload, TapRecord,
    USB_DIR_IN, UsbSpeed, encode_hex,
};

pub const TAP_HEX_PREVIEW_BYTES: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepPattern(pub Vec<u8>);

pub fn parse_grep_hex(value: &str) -> std::result::Result<GrepPattern, String> {
    let bytes = HexBytes::from_str(value)
        .map_err(|err| format!("invalid hex pattern '{value}': {err}"))?
        .into_vec();
    if bytes.is_empty() {
        return Err("grep-hex pattern must not be empty".to_owned());
    }
    Ok(GrepPattern(bytes))
}

pub fn parse_observe_category(value: &str) -> std::result::Result<ObserveCategory, String> {
    match value.trim() {
        "bus" => Ok(ObserveCategory::Bus),
        "ep0" => Ok(ObserveCategory::Ep0),
        "ep_in" => Ok(ObserveCategory::EpIn),
        "ep_out" => Ok(ObserveCategory::EpOut),
        "control" => Ok(ObserveCategory::Control),
        other => Err(format!(
            "invalid category '{other}' (expected one of: bus, ep0, ep_in, ep_out, control)"
        )),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientFilter {
    pub categories: Option<BTreeSet<ObserveCategory>>,
    pub endpoints: Option<BTreeSet<u8>>,
    pub min_len: Option<u32>,
    pub grep_hex: Option<Vec<u8>>,
    pub b_requests: Option<BTreeSet<u8>>,
    pub only_errors: bool,
}

impl ClientFilter {
    pub fn matches(&self, payload: &TapPayload) -> bool {
        self.matches_with_extra(payload, None)
    }

    pub fn matches_with_extra(&self, payload: &TapPayload, extra_data: Option<&[u8]>) -> bool {
        let Some(category) = payload.category() else {
            return true;
        };
        if let Some(categories) = &self.categories
            && !categories.contains(&category)
        {
            return false;
        }
        if let Some(endpoints) = &self.endpoints
            && !payload.ep_addr().is_some_and(|ep| endpoints.contains(&ep))
        {
            return false;
        }
        if let Some(min_len) = self.min_len
            && min_len > 0
            && !payload_original_len(payload).is_some_and(|len| len >= min_len)
        {
            return false;
        }
        if let Some(pattern) = &self.grep_hex
            && !matches_grep_hex(payload, pattern, extra_data)
        {
            return false;
        }
        if let Some(b_requests) = &self.b_requests
            && !payload_b_request(payload).is_some_and(|req| b_requests.contains(&req))
        {
            return false;
        }
        !self.only_errors || is_error_payload(payload)
    }
}

fn payload_original_len(payload: &TapPayload) -> Option<u32> {
    match payload {
        TapPayload::Bus {
            event: BusEvent::BufferWritten { total_len, .. },
        } => Some(*total_len),
        TapPayload::Ep0Forwarded { data_len, .. }
        | TapPayload::Ep0Reply { data_len, .. }
        | TapPayload::Ep0Complete { data_len, .. }
        | TapPayload::EpInSubmit { data_len, .. }
        | TapPayload::EpOutData { data_len, .. }
        | TapPayload::Command {
            detail: CommandTapDetail::UpdateBuffer { data_len, .. },
            ..
        } => Some(*data_len),
        TapPayload::EpInComplete { bytes_written, .. } => Some(*bytes_written),
        TapPayload::Bus { .. }
        | TapPayload::Ep0Setup { .. }
        | TapPayload::Command { .. }
        | TapPayload::CommandResult { .. }
        | TapPayload::Dropped { .. } => None,
    }
}

fn payload_b_request(payload: &TapPayload) -> Option<u8> {
    match payload {
        TapPayload::Ep0Setup { setup, .. }
        | TapPayload::Ep0Forwarded { setup, .. }
        | TapPayload::Ep0Complete { setup, .. }
        | TapPayload::Bus {
            event: BusEvent::BufferWritten { setup, .. },
        } => Some(setup.b_request),
        TapPayload::Bus { .. }
        | TapPayload::Ep0Reply { .. }
        | TapPayload::EpInSubmit { .. }
        | TapPayload::EpInComplete { .. }
        | TapPayload::EpOutData { .. }
        | TapPayload::Command { .. }
        | TapPayload::CommandResult { .. }
        | TapPayload::Dropped { .. } => None,
    }
}

fn is_error_payload(payload: &TapPayload) -> bool {
    match payload {
        TapPayload::Ep0Complete {
            outcome: Ep0Outcome::Stalled | Ep0Outcome::Error | Ep0Outcome::Stale,
            ..
        } => true,
        TapPayload::Ep0Reply {
            accepted: false, ..
        } => true,
        TapPayload::EpInComplete { ok: false, .. } => true,
        TapPayload::CommandResult { ok: false, .. } => true,
        TapPayload::Bus { .. }
        | TapPayload::Ep0Setup { .. }
        | TapPayload::Ep0Forwarded { .. }
        | TapPayload::Ep0Reply { accepted: true, .. }
        | TapPayload::Ep0Complete {
            outcome: Ep0Outcome::Written | Ep0Outcome::Read,
            ..
        }
        | TapPayload::EpInSubmit { .. }
        | TapPayload::EpInComplete { ok: true, .. }
        | TapPayload::EpOutData { .. }
        | TapPayload::Command { .. }
        | TapPayload::CommandResult { ok: true, .. }
        | TapPayload::Dropped { .. } => false,
    }
}

fn contains_subsequence(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn matches_grep_hex(payload: &TapPayload, needle: &[u8], extra_data: Option<&[u8]>) -> bool {
    if needle.is_empty() {
        return false;
    }
    match payload {
        TapPayload::Bus {
            event: BusEvent::BufferWritten { data, .. },
        }
        | TapPayload::Ep0Reply { data, .. }
        | TapPayload::EpInSubmit { data, .. }
        | TapPayload::EpOutData { data, .. }
        | TapPayload::Command {
            detail: CommandTapDetail::UpdateBuffer { data, .. },
            ..
        } => contains_subsequence(data.as_slice(), needle),
        TapPayload::Ep0Setup { setup, .. } => contains_subsequence(&setup.to_bytes(), needle),
        TapPayload::Ep0Forwarded { setup, data, .. }
        | TapPayload::Ep0Complete { setup, data, .. } => {
            contains_subsequence(data.as_slice(), needle)
                || contains_subsequence(&setup.to_bytes(), needle)
        }
        TapPayload::EpInComplete { .. } => {
            extra_data.is_some_and(|bytes| contains_subsequence(bytes, needle))
        }
        TapPayload::Bus { .. }
        | TapPayload::Command { .. }
        | TapPayload::CommandResult { .. }
        | TapPayload::Dropped { .. } => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParsedTapLine {
    Welcome(DaemonStatus),
    Status(DaemonStatus),
    Tap(TapRecord),
    Ignored,
}

pub fn parse_tap_line(line: &str, line_no: usize) -> Result<ParsedTapLine> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(ParsedTapLine::Ignored);
    }

    if let Ok(msg) = serde_json::from_str::<ServerMessage>(trimmed) {
        return Ok(match msg {
            ServerMessage::Welcome { status, .. } => ParsedTapLine::Welcome(status),
            ServerMessage::Status { status, .. } => ParsedTapLine::Status(status),
            ServerMessage::Tap { record } => ParsedTapLine::Tap(record),
            _ => ParsedTapLine::Ignored,
        });
    }

    match serde_json::from_str::<TapRecord>(trimmed) {
        Ok(record) => Ok(ParsedTapLine::Tap(record)),
        Err(tap_err) => {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
                && value.get("type").is_some()
                && let Err(msg_err) = serde_json::from_str::<ServerMessage>(trimmed)
            {
                bail!("line {line_no}: invalid server message: {msg_err}");
            }
            bail!("line {line_no}: invalid tap record: {tap_err}");
        }
    }
}

pub fn format_bus_event(event: &BusEvent) -> String {
    match event {
        BusEvent::Connect { resolved_endpoints } => {
            format!("event connect endpoints={}", resolved_endpoints.len())
        }
        BusEvent::Reset => "event reset".to_owned(),
        BusEvent::Suspend => "event suspend".to_owned(),
        BusEvent::Resume => "event resume".to_owned(),
        BusEvent::Disconnect => "event disconnect".to_owned(),
        BusEvent::SetConfiguration { value } => format!("event set_configuration value={value}"),
        BusEvent::SetInterface {
            interface,
            alt_setting,
        } => format!("event set_interface interface={interface} alt_setting={alt_setting}"),
        BusEvent::BufferWritten {
            buffer_id,
            setup,
            data,
            total_len,
            truncated,
        } => format!(
            "event buffer_written id={buffer_id} bmRequestType=0x{:02x} bRequest=0x{:02x} total_len={total_len} truncated={truncated} data={}",
            setup.bm_request_type,
            setup.b_request,
            encode_hex(data.as_slice())
        ),
    }
}

/// Tracks pending `EP IN` submission payloads so `observe` stdout filtering can evaluate
/// `--grep-hex` against `ep_in_complete` records identically to `PcapWriter`.
#[derive(Default)]
pub struct ObserveStdoutMatcher {
    pending_in: HashMap<(u8, u32), VecDeque<Vec<u8>>>,
}

impl ObserveStdoutMatcher {
    pub fn should_emit(&mut self, record: &TapRecord, filter: &ClientFilter) -> bool {
        if filter.grep_hex.is_none() {
            return filter.matches(&record.payload);
        }
        match &record.payload {
            TapPayload::Bus {
                event: BusEvent::Reset | BusEvent::Disconnect,
            } => {
                self.pending_in.clear();
                filter.matches(&record.payload)
            }
            TapPayload::EpInSubmit {
                ep_addr,
                request_id,
                data,
                ..
            } => {
                if (*ep_addr & USB_DIR_IN) != 0 && (*ep_addr & 0x0F) != 0 {
                    self.pending_in
                        .entry((*ep_addr, *request_id))
                        .or_default()
                        .push_back(data.as_slice().to_vec());
                }
                filter.matches(&record.payload)
            }
            TapPayload::EpInComplete {
                ep_addr,
                request_id,
                ..
            } => {
                let extra = if (*ep_addr & USB_DIR_IN) != 0 && (*ep_addr & 0x0F) != 0 {
                    let key = (*ep_addr, *request_id);
                    if let Some(queue) = self.pending_in.get_mut(&key) {
                        let item = queue.pop_front();
                        if queue.is_empty() {
                            self.pending_in.remove(&key);
                        }
                        item
                    } else {
                        None
                    }
                } else {
                    None
                };
                filter.matches_with_extra(&record.payload, extra.as_deref())
            }
            _ => filter.matches(&record.payload),
        }
    }
}

pub fn format_tap_text(record: &TapRecord, base_mono_us: u64) -> String {
    let rel_us = record.mono_us.saturating_sub(base_mono_us);
    let ms = rel_us / 1_000;
    let frac = rel_us % 1_000;
    let prefix = format!("[{}] +{ms}.{frac:03}ms", record.seq);

    match &record.payload {
        TapPayload::Bus {
            event:
                BusEvent::BufferWritten {
                    buffer_id,
                    setup,
                    data,
                    total_len,
                    truncated,
                },
        } => format!(
            "{prefix} bus event buffer_written id={buffer_id} bmRequestType=0x{:02x} bRequest=0x{:02x} total_len={total_len} truncated={truncated} data={}",
            setup.bm_request_type,
            setup.b_request,
            format_hex_preview(data.as_slice())
        ),
        TapPayload::Bus { event } => format!("{prefix} bus {}", format_bus_event(event)),
        TapPayload::Ep0Setup {
            tx_id,
            setup,
            source,
            action,
        } => format!(
            "{prefix} ep0_setup tx={tx_id} source={} action={} bmRequestType=0x{:02x} bRequest=0x{:02x} wValue=0x{:04x} wIndex=0x{:04x} wLength={}",
            ep0_source_name(*source),
            ep0_action_name(*action),
            setup.bm_request_type,
            setup.b_request,
            setup.w_value,
            setup.w_index,
            setup.w_length
        ),
        TapPayload::Ep0Forwarded {
            tx_id,
            request_id,
            expect_reply,
            timeout_ms,
            setup,
            data,
            data_len,
            truncated,
        } => {
            let mut line = format!(
                "{prefix} ep0_forwarded tx={tx_id} req={request_id} expect_reply={expect_reply} timeout_ms={timeout_ms} bmRequestType=0x{:02x} bRequest=0x{:02x} wValue=0x{:04x} wIndex=0x{:04x} wLength={} len={data_len}",
                setup.bm_request_type,
                setup.b_request,
                setup.w_value,
                setup.w_index,
                setup.w_length
            );
            if *truncated {
                line.push_str(" truncated");
            }
            line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
            line
        }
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
        } => {
            let mut line = format!("{prefix} ep0_reply");
            if let Some(tx) = tx_id {
                line.push_str(&format!(" tx={tx}"));
            }
            line.push_str(&format!(" req={request_id}"));
            if let Some(ep) = ep_addr {
                line.push_str(&format!(" ep=0x{ep:02x}"));
            }
            line.push_str(&format!(
                " action={} accepted={accepted}",
                ep0_reply_kind_name(*action)
            ));
            if *zero {
                line.push_str(" zero=true");
            }
            line.push_str(&format!(" len={data_len}"));
            if *truncated {
                line.push_str(" truncated");
            }
            line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
            if let Some(err) = error {
                line.push_str(&format!(" error={err}"));
            }
            line
        }
        TapPayload::Ep0Complete {
            tx_id,
            setup,
            outcome,
            zero,
            data,
            data_len,
            truncated,
            error,
        } => {
            let mut line = format!(
                "{prefix} ep0_complete tx={tx_id} outcome={} bmRequestType=0x{:02x} bRequest=0x{:02x} wValue=0x{:04x} wIndex=0x{:04x} wLength={}",
                ep0_outcome_name(*outcome),
                setup.bm_request_type,
                setup.b_request,
                setup.w_value,
                setup.w_index,
                setup.w_length
            );
            if *zero {
                line.push_str(" zero=true");
            }
            line.push_str(&format!(" len={data_len}"));
            if *truncated {
                line.push_str(" truncated");
            }
            line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
            if let Some(err) = error {
                line.push_str(&format!(" error={err}"));
            }
            line
        }
        TapPayload::EpInSubmit {
            ep_addr,
            request_id,
            zero,
            data,
            data_len,
            truncated,
        } => {
            let mut line = format!(
                "{prefix} ep_in_submit ep=0x{ep_addr:02x} req={request_id} zero={zero} len={data_len}"
            );
            if *truncated {
                line.push_str(" truncated");
            }
            line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
            line
        }
        TapPayload::EpInComplete {
            ep_addr,
            request_id,
            ok,
            bytes_written,
            error,
        } => {
            let mut line = format!(
                "{prefix} ep_in_complete ep=0x{ep_addr:02x} req={request_id} ok={ok} bytes={bytes_written}"
            );
            if let Some(err) = error {
                line.push_str(&format!(" error={err}"));
            }
            line
        }
        TapPayload::EpOutData {
            ep_addr,
            data,
            data_len,
            truncated,
        } => {
            let mut line = format!("{prefix} ep_out_data ep=0x{ep_addr:02x} len={data_len}");
            if *truncated {
                line.push_str(" truncated");
            }
            line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
            line
        }
        TapPayload::Command {
            command,
            request_id,
            detail,
        } => {
            let mut line = format!("{prefix} command cmd={command}");
            if let Some(id) = request_id {
                line.push_str(&format!(" req={id}"));
            }
            match detail {
                CommandTapDetail::Configure {
                    profile_name,
                    attach,
                    speed,
                    disconnect_policy,
                    num_configs,
                    num_rules,
                } => line.push_str(&format!(
                    " profile={profile_name} attach={attach} speed={} policy={} configs={num_configs} rules={num_rules}",
                    speed_name(*speed),
                    policy_name(*disconnect_policy)
                )),
                CommandTapDetail::UpdateBuffer {
                    buffer_id,
                    data,
                    data_len,
                    truncated,
                } => {
                    line.push_str(&format!(" id={buffer_id} len={data_len}"));
                    if *truncated {
                        line.push_str(" truncated");
                    }
                    line.push_str(&format!(" data={}", format_hex_preview(data.as_slice())));
                }
                CommandTapDetail::Endpoint { ep_addr } => {
                    line.push_str(&format!(" ep=0x{ep_addr:02x}"));
                }
                CommandTapDetail::None => {}
            }
            line
        }
        TapPayload::CommandResult {
            command,
            request_id,
            ep_addr,
            ok,
            error_code,
            message,
            warnings,
        } => {
            let mut line = format!("{prefix} command_result cmd={command}");
            if let Some(id) = request_id {
                line.push_str(&format!(" req={id}"));
            }
            if let Some(ep) = ep_addr {
                line.push_str(&format!(" ep=0x{ep:02x}"));
            }
            line.push_str(&format!(" ok={ok}"));
            if let Some(code) = error_code {
                line.push_str(&format!(" code={code:?}"));
            }
            if let Some(msg) = message {
                line.push_str(&format!(" message={msg}"));
            }
            if !warnings.is_empty() {
                line.push_str(&format!(" warnings={}", warnings.len()));
            }
            line
        }
        TapPayload::Dropped { count } => format!("{prefix} dropped count={count}"),
    }
}

fn format_hex_preview(bytes: &[u8]) -> String {
    if bytes.len() <= TAP_HEX_PREVIEW_BYTES {
        encode_hex(bytes)
    } else {
        format!("{}...", encode_hex(&bytes[..TAP_HEX_PREVIEW_BYTES]))
    }
}

const fn ep0_source_name(source: Ep0Source) -> &'static str {
    match source {
        Ep0Source::Rule => "rule",
        Ep0Source::Builtin => "builtin",
        Ep0Source::Default => "default",
        Ep0Source::Fallback => "fallback",
        Ep0Source::Unrouted => "unrouted",
    }
}

const fn ep0_action_name(action: Ep0SetupAction) -> &'static str {
    match action {
        Ep0SetupAction::WriteIn => "write_in",
        Ep0SetupAction::ReadOut => "read_out",
        Ep0SetupAction::ReadOutBuffer => "read_out_buffer",
        Ep0SetupAction::ReadOutNotify => "read_out_notify",
        Ep0SetupAction::Stall => "stall",
        Ep0SetupAction::Forward => "forward",
        Ep0SetupAction::SetConfiguration => "set_configuration",
        Ep0SetupAction::SetInterface => "set_interface",
        Ep0SetupAction::SetEndpointHalt => "set_endpoint_halt",
        Ep0SetupAction::ClearEndpointHalt => "clear_endpoint_halt",
        Ep0SetupAction::DeferredDropped => "deferred_dropped",
    }
}

const fn ep0_reply_kind_name(kind: Ep0ReplyKind) -> &'static str {
    match kind {
        Ep0ReplyKind::Ack => "ack",
        Ep0ReplyKind::Stall => "stall",
        Ep0ReplyKind::InData => "in_data",
    }
}

const fn ep0_outcome_name(outcome: Ep0Outcome) -> &'static str {
    match outcome {
        Ep0Outcome::Written => "written",
        Ep0Outcome::Read => "read",
        Ep0Outcome::Stalled => "stalled",
        Ep0Outcome::Error => "error",
        Ep0Outcome::Stale => "stale",
    }
}

const fn speed_name(speed: UsbSpeed) -> &'static str {
    match speed {
        UsbSpeed::Low => "low",
        UsbSpeed::Full => "full",
        UsbSpeed::High => "high",
        UsbSpeed::Super => "super",
    }
}

const fn policy_name(policy: DisconnectPolicy) -> &'static str {
    match policy {
        DisconnectPolicy::Detach => "detach",
        DisconnectPolicy::KeepAttached => "keep_attached",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake_usbd_protocol::{ClientRole, ErrorCode, PROTOCOL_VERSION, SetupPacket};

    fn sample_in_setup() -> SetupPacket {
        SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00])
    }

    fn sample_out_setup() -> SetupPacket {
        SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00])
    }

    #[test]
    fn parse_grep_hex_rejects_empty_and_invalid_hex() {
        assert!(parse_grep_hex("").is_err());
        assert!(parse_grep_hex("   ").is_err());
        assert!(parse_grep_hex("0x1").is_err());
        assert!(parse_grep_hex("zz").is_err());
        assert_eq!(
            parse_grep_hex("0xDE ad BE EF").unwrap(),
            GrepPattern(vec![0xDE, 0xAD, 0xBE, 0xEF])
        );
    }

    #[test]
    fn parse_observe_category_accepts_all_wire_names() {
        assert_eq!(parse_observe_category("bus"), Ok(ObserveCategory::Bus));
        assert_eq!(parse_observe_category("ep0"), Ok(ObserveCategory::Ep0));
        assert_eq!(parse_observe_category("ep_in"), Ok(ObserveCategory::EpIn));
        assert_eq!(parse_observe_category("ep_out"), Ok(ObserveCategory::EpOut));
        assert_eq!(
            parse_observe_category("control"),
            Ok(ObserveCategory::Control)
        );
        assert!(parse_observe_category("ep-in").is_err());
        assert!(parse_observe_category("").is_err());
    }

    #[test]
    fn client_filter_min_len_uses_original_length_and_excludes_lengthless_records() {
        let filter = ClientFilter {
            min_len: Some(4),
            ..ClientFilter::default()
        };
        let truncated_out = TapPayload::EpOutData {
            ep_addr: 0x02,
            data: HexBytes(vec![]),
            data_len: 8,
            truncated: true,
        };
        let short_in_done = TapPayload::EpInComplete {
            ep_addr: 0x81,
            request_id: 1,
            ok: true,
            bytes_written: 3,
            error: None,
        };
        let buf_written = TapPayload::Bus {
            event: BusEvent::BufferWritten {
                buffer_id: "r".to_owned(),
                setup: sample_out_setup(),
                data: HexBytes(vec![0x01]),
                total_len: 16,
                truncated: true,
            },
        };
        let setup_only = TapPayload::Ep0Setup {
            tx_id: 1,
            setup: sample_in_setup(),
            source: Ep0Source::Builtin,
            action: Ep0SetupAction::WriteIn,
        };
        let dropped = TapPayload::Dropped { count: 2 };

        assert!(filter.matches(&truncated_out));
        assert!(!filter.matches(&short_in_done));
        assert!(filter.matches(&buf_written));
        assert!(!filter.matches(&setup_only));
        assert!(filter.matches(&dropped));

        let zero_min = ClientFilter {
            min_len: Some(0),
            ..ClientFilter::default()
        };
        assert!(zero_min.matches(&setup_only));
    }

    #[test]
    fn client_filter_grep_hex_searches_data_setup_and_extra_in_data() {
        let setup_pattern = ClientFilter {
            grep_hex: Some(vec![0x80, 0x06, 0x00, 0x01]),
            ..ClientFilter::default()
        };
        let data_pattern = ClientFilter {
            grep_hex: Some(vec![0xDE, 0xAD]),
            ..ClientFilter::default()
        };

        let ep0_setup = TapPayload::Ep0Setup {
            tx_id: 1,
            setup: sample_in_setup(),
            source: Ep0Source::Builtin,
            action: Ep0SetupAction::WriteIn,
        };
        let ep0_complete = TapPayload::Ep0Complete {
            tx_id: 1,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Written,
            zero: false,
            data: HexBytes(vec![0x12, 0xDE, 0xAD, 0x01]),
            data_len: 4,
            truncated: false,
            error: None,
        };
        let ep0_forwarded = TapPayload::Ep0Forwarded {
            tx_id: 2,
            request_id: 3,
            expect_reply: false,
            timeout_ms: 0,
            setup: sample_out_setup(),
            data: HexBytes(vec![0x00, 0xDE, 0xAD, 0xFF]),
            data_len: 4,
            truncated: false,
        };
        let ep_in_complete = TapPayload::EpInComplete {
            ep_addr: 0x81,
            request_id: 7,
            ok: true,
            bytes_written: 4,
            error: None,
        };
        let update_buffer = TapPayload::Command {
            command: "update_buffer".to_owned(),
            request_id: Some(9),
            detail: CommandTapDetail::UpdateBuffer {
                buffer_id: "b".to_owned(),
                data: HexBytes(vec![0xDE, 0xAD]),
                data_len: 2,
                truncated: false,
            },
        };
        let dropped = TapPayload::Dropped { count: 1 };

        assert!(setup_pattern.matches(&ep0_setup));
        assert!(setup_pattern.matches(&ep0_complete));
        assert!(!setup_pattern.matches(&ep0_forwarded));
        assert!(data_pattern.matches(&ep0_complete));
        assert!(data_pattern.matches(&ep0_forwarded));
        assert!(!data_pattern.matches(&ep_in_complete));
        assert!(data_pattern.matches_with_extra(&ep_in_complete, Some(&[0x01, 0xDE, 0xAD, 0x02])));
        assert!(!data_pattern.matches_with_extra(&ep_in_complete, Some(&[0x01, 0x02])));
        assert!(data_pattern.matches(&update_buffer));
        assert!(data_pattern.matches(&dropped));
    }

    #[test]
    fn client_filter_b_requests_matches_ep0_and_buffer_written_only() {
        let filter = ClientFilter {
            b_requests: Some(BTreeSet::from([0x09])),
            ..ClientFilter::default()
        };

        let setup_match = TapPayload::Ep0Setup {
            tx_id: 1,
            setup: sample_out_setup(),
            source: Ep0Source::Rule,
            action: Ep0SetupAction::ReadOutBuffer,
        };
        let fwd_match = TapPayload::Ep0Forwarded {
            tx_id: 1,
            request_id: 2,
            expect_reply: false,
            timeout_ms: 0,
            setup: sample_out_setup(),
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
        };
        let complete_match = TapPayload::Ep0Complete {
            tx_id: 1,
            setup: sample_out_setup(),
            outcome: Ep0Outcome::Read,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            error: None,
        };
        let buf_match = TapPayload::Bus {
            event: BusEvent::BufferWritten {
                buffer_id: "hid".to_owned(),
                setup: sample_out_setup(),
                data: HexBytes(vec![]),
                total_len: 0,
                truncated: false,
            },
        };
        let reply = TapPayload::Ep0Reply {
            tx_id: Some(1),
            request_id: 2,
            ep_addr: Some(0x00),
            action: Ep0ReplyKind::Ack,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            accepted: true,
            error: None,
        };
        let reset = TapPayload::Bus {
            event: BusEvent::Reset,
        };
        let dropped = TapPayload::Dropped { count: 3 };

        assert!(filter.matches(&setup_match));
        assert!(filter.matches(&fwd_match));
        assert!(filter.matches(&complete_match));
        assert!(filter.matches(&buf_match));
        assert!(!filter.matches(&reply));
        assert!(!filter.matches(&reset));
        assert!(filter.matches(&dropped));
    }

    #[test]
    fn client_filter_only_errors_and_dropped_bypass() {
        let filter = ClientFilter {
            categories: Some(BTreeSet::from([ObserveCategory::EpOut])),
            endpoints: Some(BTreeSet::from([0x02])),
            only_errors: true,
            ..ClientFilter::default()
        };
        let err_filter = ClientFilter {
            only_errors: true,
            ..ClientFilter::default()
        };

        let stalled = TapPayload::Ep0Complete {
            tx_id: 1,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Stalled,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            error: None,
        };
        let error = TapPayload::Ep0Complete {
            tx_id: 2,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Error,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            error: Some("io error".to_owned()),
        };
        let stale = TapPayload::Ep0Complete {
            tx_id: 3,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Stale,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            error: None,
        };
        let ok_ep0 = TapPayload::Ep0Complete {
            tx_id: 4,
            setup: sample_in_setup(),
            outcome: Ep0Outcome::Written,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            error: None,
        };
        let rejected_reply = TapPayload::Ep0Reply {
            tx_id: None,
            request_id: 5,
            ep_addr: None,
            action: Ep0ReplyKind::Ack,
            zero: false,
            data: HexBytes(vec![]),
            data_len: 0,
            truncated: false,
            accepted: false,
            error: Some("unknown".to_owned()),
        };
        let failed_in = TapPayload::EpInComplete {
            ep_addr: 0x81,
            request_id: 1,
            ok: false,
            bytes_written: 0,
            error: Some("cancelled".to_owned()),
        };
        let failed_cmd = TapPayload::CommandResult {
            command: "attach".to_owned(),
            request_id: Some(1),
            ep_addr: None,
            ok: false,
            error_code: Some(ErrorCode::Busy),
            message: Some("busy".to_owned()),
            warnings: vec![],
        };
        let dropped = TapPayload::Dropped { count: 7 };

        assert!(err_filter.matches(&stalled));
        assert!(err_filter.matches(&error));
        assert!(err_filter.matches(&stale));
        assert!(!err_filter.matches(&ok_ep0));
        assert!(err_filter.matches(&rejected_reply));
        assert!(err_filter.matches(&failed_in));
        assert!(err_filter.matches(&failed_cmd));
        assert!(filter.matches(&dropped));
    }

    #[test]
    fn parse_tap_line_accepts_welcome_status_wrapped_tap_bare_tap_and_ignored() {
        let status = DaemonStatus::default();
        let welcome = ServerMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: "0.1.0".to_owned(),
            auth_required: false,
            role: ClientRole::Observer,
            status: status.clone(),
        };
        let status_msg = ServerMessage::Status {
            request_id: Some(1),
            status: status.clone(),
        };
        let record = TapRecord {
            seq: 42,
            ts_unix_ms: 1_700_000_000_000,
            mono_us: 12_345,
            payload: TapPayload::EpOutData {
                ep_addr: 0x02,
                data: HexBytes(vec![0xAA, 0xBB]),
                data_len: 2,
                truncated: false,
            },
        };
        let wrapped = ServerMessage::Tap {
            record: record.clone(),
        };
        let ack = ServerMessage::CommandAck {
            request_id: Some(2),
            command: "attach".to_owned(),
        };

        assert_eq!(
            parse_tap_line("   ", 1).unwrap(),
            ParsedTapLine::Ignored
        );
        assert_eq!(
            parse_tap_line(&serde_json::to_string(&welcome).unwrap(), 2).unwrap(),
            ParsedTapLine::Welcome(status.clone())
        );
        assert_eq!(
            parse_tap_line(&serde_json::to_string(&status_msg).unwrap(), 3).unwrap(),
            ParsedTapLine::Status(status)
        );
        assert_eq!(
            parse_tap_line(&serde_json::to_string(&wrapped).unwrap(), 4).unwrap(),
            ParsedTapLine::Tap(record.clone())
        );
        assert_eq!(
            parse_tap_line(&serde_json::to_string(&record).unwrap(), 5).unwrap(),
            ParsedTapLine::Tap(record)
        );
        assert_eq!(
            parse_tap_line(&serde_json::to_string(&ack).unwrap(), 6).unwrap(),
            ParsedTapLine::Ignored
        );
    }

    #[test]
    fn parse_tap_line_reports_one_based_line_number_on_malformed_json() {
        let err = parse_tap_line("{not-json", 7).unwrap_err().to_string();
        assert!(err.contains("line 7"), "unexpected error: {err}");

        let bad_server = parse_tap_line(r#"{"type":"tap","record":{}}"#, 12)
            .unwrap_err()
            .to_string();
        assert!(
            bad_server.contains("line 12"),
            "unexpected error: {bad_server}"
        );
        assert!(
            bad_server.contains("invalid server message"),
            "unexpected error: {bad_server}"
        );
    }

    #[test]
    fn format_tap_text_formats_relative_time_and_caps_hex_at_32_bytes() {
        let payload = vec![0xAB; 40];
        let record = TapRecord {
            seq: 9,
            ts_unix_ms: 1_700_000_000_000,
            mono_us: 112_345,
            payload: TapPayload::EpOutData {
                ep_addr: 0x02,
                data: HexBytes(payload),
                data_len: 40,
                truncated: false,
            },
        };

        let text = format_tap_text(&record, 100_000);
        assert!(text.starts_with("[9] +12.345ms ep_out_data ep=0x02 len=40 "));
        let expected_preview = format!("data={}...", "ab".repeat(32));
        assert!(text.ends_with(&expected_preview), "got: {text}");

        let bus_record = TapRecord {
            seq: 10,
            ts_unix_ms: 1_700_000_000_001,
            mono_us: 113_000,
            payload: TapPayload::Bus {
                event: BusEvent::SetConfiguration { value: 1 },
            },
        };
        assert_eq!(
            format_tap_text(&bus_record, 100_000),
            "[10] +13.000ms bus event set_configuration value=1"
        );

        let buf_record = TapRecord {
            seq: 11,
            ts_unix_ms: 1_700_000_000_002,
            mono_us: 114_000,
            payload: TapPayload::Bus {
                event: BusEvent::BufferWritten {
                    buffer_id: "rep".to_owned(),
                    setup: SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x40, 0x00]),
                    data: HexBytes(vec![0xCD; 48]),
                    total_len: 48,
                    truncated: false,
                },
            },
        };
        let buf_text = format_tap_text(&buf_record, 100_000);
        let expected_buf_preview = format!("data={}...", "cd".repeat(32));
        assert!(buf_text.ends_with(&expected_buf_preview), "got: {buf_text}");
    }

    #[test]
    fn observe_stdout_matcher_keeps_ep_in_complete_for_grep_hex_and_clears_on_reset() {
        let mut matcher = ObserveStdoutMatcher::default();
        let filter = ClientFilter {
            grep_hex: Some(vec![0xDE, 0xAD]),
            ..ClientFilter::default()
        };
        let make_submit = |seq: u64, data: Vec<u8>| TapRecord {
            seq,
            ts_unix_ms: 1_000,
            mono_us: seq * 100,
            payload: TapPayload::EpInSubmit {
                ep_addr: 0x81,
                request_id: 0,
                zero: false,
                data_len: data.len() as u32,
                data: HexBytes(data),
                truncated: false,
            },
        };
        let make_complete = |seq: u64| TapRecord {
            seq,
            ts_unix_ms: 1_001,
            mono_us: seq * 100,
            payload: TapPayload::EpInComplete {
                ep_addr: 0x81,
                request_id: 0,
                ok: true,
                bytes_written: 2,
                error: None,
            },
        };

        assert!(!matcher.should_emit(&make_submit(1, vec![0x01, 0x02]), &filter));
        assert!(matcher.should_emit(&make_submit(2, vec![0xDE, 0xAD]), &filter));
        // FIFO: first completion pairs with [0x01, 0x02] -> filtered out; second pairs with [0xDE, 0xAD] -> kept.
        assert!(!matcher.should_emit(&make_complete(3), &filter));
        assert!(matcher.should_emit(&make_complete(4), &filter));

        // Reset clears queued pending IN payloads.
        assert!(matcher.should_emit(&make_submit(5, vec![0xDE, 0xAD]), &filter));
        let reset = TapRecord {
            seq: 6,
            ts_unix_ms: 1_002,
            mono_us: 600,
            payload: TapPayload::Bus {
                event: BusEvent::Reset,
            },
        };
        assert!(!matcher.should_emit(&reset, &filter));
        assert!(!matcher.should_emit(&make_complete(7), &filter));
    }
}
