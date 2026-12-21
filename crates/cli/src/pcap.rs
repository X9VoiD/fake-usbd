use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;

use anyhow::{Result, anyhow};
use fake_usbd_protocol::{
    BusEvent, DaemonStatus, Ep0Outcome, Ep0Source, EpTransfer, ResolvedEndpoint, SetupPacket,
    TapPayload, TapRecord, USB_DIR_IN, USB_REQ_SET_ADDRESS,
};

use crate::observe::ClientFilter;

pub const PCAP_MAGIC_MICROSEC_LE: u32 = 0xa1b2_c3d4;
pub const PCAP_VERSION_MAJOR: u16 = 2;
pub const PCAP_VERSION_MINOR: u16 = 4;
pub const PCAP_SNAPLEN: usize = 262_144;
pub const LINKTYPE_USBPCAP: u32 = 249;

pub const USBPCAP_HEADER_LEN: usize = 27;
pub const USBPCAP_CONTROL_HEADER_LEN: usize = 28;
pub const USBPCAP_BUS_ID: u16 = 1;

pub const URB_FUNCTION_CONTROL_TRANSFER: u16 = 0x0008;
pub const URB_FUNCTION_BULK_OR_INTERRUPT_TRANSFER: u16 = 0x0009;

pub const USBPCAP_TRANSFER_INTERRUPT: u8 = 1;
pub const USBPCAP_TRANSFER_CONTROL: u8 = 2;
pub const USBPCAP_TRANSFER_BULK: u8 = 3;

pub const USBPCAP_CONTROL_STAGE_SETUP: u8 = 0;
pub const USBPCAP_CONTROL_STAGE_COMPLETE: u8 = 3;

pub const USBPCAP_INFO_FDO_TO_PDO: u8 = 0x00;
pub const USBPCAP_INFO_PDO_TO_FDO: u8 = 0x01;

pub const USBD_STATUS_SUCCESS: u32 = 0x0000_0000;
pub const USBD_STATUS_STALL_PID: u32 = 0xC000_0004;
pub const USBD_STATUS_CANCELED: u32 = 0xC001_0000;
pub const USBD_STATUS_ENDPOINT_HALTED: u32 = 0xC000_0030;
pub const USBD_STATUS_XACT_ERROR: u32 = 0xC000_0011;

const EP0_IRP_NAMESPACE_BIT: u64 = 1u64 << 62;

struct PendingEp0Out {
    tx_id: u64,
    setup: SetupPacket,
    ts_unix_ms: u64,
    mono_us: u64,
    matched_filter: bool,
}

struct PendingIn {
    data: Vec<u8>,
    ts_unix_ms: u64,
    mono_us: u64,
}

struct PacketHeader {
    irp_id: u64,
    status: u32,
    function: u16,
    info: u8,
    endpoint: u8,
    transfer: u8,
    control_stage: Option<u8>,
}

enum StateUpdate {
    PoppedEp0Out(Option<PendingEp0Out>),
    PoppedIn(Option<PendingIn>),
    None,
}

pub struct PcapWriter<W: Write> {
    writer: W,
    flush_each_packet: bool,
    anchor: Option<(u64, u64)>,
    last_ts_us: u64,
    next_irp_id: u64,
    packets_written: u64,
    resolved_endpoints: Vec<ResolvedEndpoint>,
    active_config: Option<u8>,
    active_alt_settings: BTreeMap<u8, u8>,
    device_addr: u16,
    pending_ep0_out: Option<PendingEp0Out>,
    pending_in: HashMap<(u8, u32), VecDeque<PendingIn>>,
}

impl<W: Write> PcapWriter<W> {
    pub fn new(mut writer: W, flush_each_packet: bool) -> Result<Self> {
        let mut header = [0u8; 24];
        header[0..4].copy_from_slice(&PCAP_MAGIC_MICROSEC_LE.to_le_bytes());
        header[4..6].copy_from_slice(&PCAP_VERSION_MAJOR.to_le_bytes());
        header[6..8].copy_from_slice(&PCAP_VERSION_MINOR.to_le_bytes());
        header[8..12].copy_from_slice(&0i32.to_le_bytes());
        header[12..16].copy_from_slice(&0u32.to_le_bytes());
        header[16..20].copy_from_slice(&(PCAP_SNAPLEN as u32).to_le_bytes());
        header[20..24].copy_from_slice(&LINKTYPE_USBPCAP.to_le_bytes());
        writer.write_all(&header)?;
        if flush_each_packet {
            writer.flush()?;
        }

        Ok(Self {
            writer,
            flush_each_packet,
            anchor: None,
            last_ts_us: 0,
            next_irp_id: 1,
            packets_written: 0,
            resolved_endpoints: Vec::new(),
            active_config: None,
            active_alt_settings: BTreeMap::new(),
            device_addr: 0,
            pending_ep0_out: None,
            pending_in: HashMap::new(),
        })
    }

    pub fn packets_written(&self) -> u64 {
        self.packets_written
    }

    pub fn seed_from_status(&mut self, status: &DaemonStatus) {
        self.resolved_endpoints = status.resolved_endpoints.clone();
        self.active_config = status.active_config;
        self.active_alt_settings = status.active_alt_settings.clone();
    }

    /// Updates USB state from `record` before applying `filter`, then emits matching PCAP packets.
    ///
    /// Returns `true` if `record` emitted packets or was retained as matching state for a transfer.
    pub fn process_record(&mut self, record: &TapRecord, filter: &ClientFilter) -> Result<bool> {
        let state_update = self.observe_state(record)?;

        match &record.payload {
            TapPayload::Ep0Setup {
                tx_id,
                setup,
                source,
                ..
            } => {
                if *source == Ep0Source::Fallback {
                    return Ok(false);
                }
                let matched = filter.matches(&record.payload);
                if !setup.is_in() && setup.w_length > 0 {
                    self.pending_ep0_out = Some(PendingEp0Out {
                        tx_id: *tx_id,
                        setup: *setup,
                        ts_unix_ms: record.ts_unix_ms,
                        mono_us: record.mono_us,
                        matched_filter: matched,
                    });
                    return Ok(matched);
                }
                if !matched {
                    return Ok(false);
                }
                let setup_bytes = setup.to_bytes();
                self.write_packet(
                    record.ts_unix_ms,
                    record.mono_us,
                    PacketHeader {
                        irp_id: ep0_irp_id(*tx_id),
                        status: USBD_STATUS_SUCCESS,
                        function: URB_FUNCTION_CONTROL_TRANSFER,
                        info: USBPCAP_INFO_FDO_TO_PDO,
                        endpoint: setup.bm_request_type & USB_DIR_IN,
                        transfer: USBPCAP_TRANSFER_CONTROL,
                        control_stage: Some(USBPCAP_CONTROL_STAGE_SETUP),
                    },
                    &setup_bytes,
                    setup_bytes.len(),
                )?;
                Ok(true)
            }
            TapPayload::Ep0Complete {
                tx_id,
                setup,
                outcome,
                data,
                data_len,
                error,
                ..
            } => {
                let popped = match state_update {
                    StateUpdate::PoppedEp0Out(p) => p,
                    _ => None,
                };
                let complete_matches = filter.matches(&record.payload);
                let pending_matched = popped.as_ref().is_some_and(|p| p.matched_filter);
                let status = ep0_outcome_status(*outcome, error.as_deref());
                let endpoint = setup.bm_request_type & USB_DIR_IN;
                let irp_id = ep0_irp_id(*tx_id);

                let emitted = if setup.is_in() && setup.w_length > 0 {
                    if complete_matches {
                        let full_len = (*data_len as usize).max(data.len());
                        self.write_packet(
                            record.ts_unix_ms,
                            record.mono_us,
                            PacketHeader {
                                irp_id,
                                status,
                                function: URB_FUNCTION_CONTROL_TRANSFER,
                                info: USBPCAP_INFO_PDO_TO_FDO,
                                endpoint,
                                transfer: USBPCAP_TRANSFER_CONTROL,
                                control_stage: Some(USBPCAP_CONTROL_STAGE_COMPLETE),
                            },
                            data.as_slice(),
                            full_len,
                        )?;
                        true
                    } else {
                        false
                    }
                } else if !setup.is_in() && setup.w_length > 0 {
                    if complete_matches || pending_matched {
                        let (setup_ts_ms, setup_mono_us) = popped
                            .as_ref()
                            .map(|p| (p.ts_unix_ms, p.mono_us))
                            .unwrap_or((record.ts_unix_ms, record.mono_us));
                        let setup_bytes = setup.to_bytes();
                        let mut combined = Vec::with_capacity(setup_bytes.len() + data.len());
                        combined.extend_from_slice(&setup_bytes);
                        combined.extend_from_slice(data.as_slice());
                        let payload_full_len = (*data_len as usize).max(data.len());
                        let full_len = setup_bytes
                            .len()
                            .checked_add(payload_full_len)
                            .ok_or_else(|| anyhow!("pcap control OUT length exceeds usize"))?;
                        self.write_packet(
                            setup_ts_ms,
                            setup_mono_us,
                            PacketHeader {
                                irp_id,
                                status: USBD_STATUS_SUCCESS,
                                function: URB_FUNCTION_CONTROL_TRANSFER,
                                info: USBPCAP_INFO_FDO_TO_PDO,
                                endpoint: 0x00,
                                transfer: USBPCAP_TRANSFER_CONTROL,
                                control_stage: Some(USBPCAP_CONTROL_STAGE_SETUP),
                            },
                            &combined,
                            full_len,
                        )?;
                        self.write_packet(
                            record.ts_unix_ms,
                            record.mono_us,
                            PacketHeader {
                                irp_id,
                                status,
                                function: URB_FUNCTION_CONTROL_TRANSFER,
                                info: USBPCAP_INFO_PDO_TO_FDO,
                                endpoint: 0x00,
                                transfer: USBPCAP_TRANSFER_CONTROL,
                                control_stage: Some(USBPCAP_CONTROL_STAGE_COMPLETE),
                            },
                            &[],
                            0,
                        )?;
                        true
                    } else {
                        false
                    }
                } else if complete_matches {
                    self.write_packet(
                        record.ts_unix_ms,
                        record.mono_us,
                        PacketHeader {
                            irp_id,
                            status,
                            function: URB_FUNCTION_CONTROL_TRANSFER,
                            info: USBPCAP_INFO_PDO_TO_FDO,
                            endpoint,
                            transfer: USBPCAP_TRANSFER_CONTROL,
                            control_stage: Some(USBPCAP_CONTROL_STAGE_COMPLETE),
                        },
                        &[],
                        0,
                    )?;
                    true
                } else {
                    false
                };

                if is_successful_set_address(*setup, *outcome) {
                    self.device_addr = setup.w_value & 0x007F;
                }
                Ok(emitted)
            }
            TapPayload::EpInSubmit { ep_addr, .. } => {
                if !is_valid_in_ep_addr(*ep_addr) {
                    return Ok(false);
                }
                let category_ok = filter
                    .categories
                    .as_ref()
                    .is_none_or(|c| c.contains(&fake_usbd_protocol::ObserveCategory::EpIn));
                let endpoint_ok = filter
                    .endpoints
                    .as_ref()
                    .is_none_or(|eps| eps.contains(ep_addr));
                Ok(category_ok && endpoint_ok)
            }
            TapPayload::EpInComplete {
                ep_addr,
                ok,
                bytes_written,
                error,
                ..
            } => {
                if !is_valid_in_ep_addr(*ep_addr) {
                    return Ok(false);
                }
                let pending = match state_update {
                    StateUpdate::PoppedIn(p) => p,
                    _ => None,
                };
                let extra = pending.as_ref().map(|p| p.data.as_slice());
                if !filter.matches_with_extra(&record.payload, extra) {
                    return Ok(false);
                }

                let irp_id = self.alloc_transfer_irp_id();
                let transfer = self.endpoint_transfer(*ep_addr);
                let (submit_ts_ms, submit_mono_us) = pending
                    .as_ref()
                    .map(|p| (p.ts_unix_ms, p.mono_us))
                    .unwrap_or((record.ts_unix_ms, record.mono_us));
                self.write_packet(
                    submit_ts_ms,
                    submit_mono_us,
                    PacketHeader {
                        irp_id,
                        status: USBD_STATUS_SUCCESS,
                        function: URB_FUNCTION_BULK_OR_INTERRUPT_TRANSFER,
                        info: USBPCAP_INFO_FDO_TO_PDO,
                        endpoint: *ep_addr,
                        transfer,
                        control_stage: None,
                    },
                    &[],
                    0,
                )?;

                let raw_data = extra.unwrap_or(&[]);
                let written_len = *bytes_written as usize;
                let complete_payload = &raw_data[..written_len.min(raw_data.len())];
                self.write_packet(
                    record.ts_unix_ms,
                    record.mono_us,
                    PacketHeader {
                        irp_id,
                        status: ep_in_status(*ok, error.as_deref()),
                        function: URB_FUNCTION_BULK_OR_INTERRUPT_TRANSFER,
                        info: USBPCAP_INFO_PDO_TO_FDO,
                        endpoint: *ep_addr,
                        transfer,
                        control_stage: None,
                    },
                    complete_payload,
                    written_len,
                )?;
                Ok(true)
            }
            TapPayload::EpOutData {
                ep_addr,
                data,
                data_len,
                ..
            } => {
                if !filter.matches(&record.payload) {
                    return Ok(false);
                }
                let irp_id = self.alloc_transfer_irp_id();
                let transfer = self.endpoint_transfer(*ep_addr);
                let full_len = (*data_len as usize).max(data.len());
                self.write_packet(
                    record.ts_unix_ms,
                    record.mono_us,
                    PacketHeader {
                        irp_id,
                        status: USBD_STATUS_SUCCESS,
                        function: URB_FUNCTION_BULK_OR_INTERRUPT_TRANSFER,
                        info: USBPCAP_INFO_FDO_TO_PDO,
                        endpoint: *ep_addr,
                        transfer,
                        control_stage: None,
                    },
                    data.as_slice(),
                    full_len,
                )?;
                self.write_packet(
                    record.ts_unix_ms,
                    record.mono_us,
                    PacketHeader {
                        irp_id,
                        status: USBD_STATUS_SUCCESS,
                        function: URB_FUNCTION_BULK_OR_INTERRUPT_TRANSFER,
                        info: USBPCAP_INFO_PDO_TO_FDO,
                        endpoint: *ep_addr,
                        transfer,
                        control_stage: None,
                    },
                    &[],
                    0,
                )?;
                Ok(true)
            }
            TapPayload::Bus { .. }
            | TapPayload::Ep0Forwarded { .. }
            | TapPayload::Ep0Reply { .. }
            | TapPayload::Command { .. }
            | TapPayload::CommandResult { .. }
            | TapPayload::Dropped { .. } => Ok(false),
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        self.flush_pending_ep0_out()?;
        self.writer.flush()?;
        Ok(())
    }

    fn observe_state(&mut self, record: &TapRecord) -> Result<StateUpdate> {
        match &record.payload {
            TapPayload::Bus { event } => {
                match event {
                    BusEvent::Connect { resolved_endpoints } => {
                        self.resolved_endpoints = resolved_endpoints.clone();
                    }
                    BusEvent::SetConfiguration { value } => {
                        self.active_config = if *value == 0 { None } else { Some(*value) };
                        self.active_alt_settings.clear();
                    }
                    BusEvent::SetInterface {
                        interface,
                        alt_setting,
                    } => {
                        self.active_alt_settings.insert(*interface, *alt_setting);
                    }
                    BusEvent::Reset | BusEvent::Disconnect => {
                        self.flush_pending_ep0_out()?;
                        self.device_addr = 0;
                        self.active_config = None;
                        self.active_alt_settings.clear();
                        self.pending_in.clear();
                    }
                    BusEvent::Suspend | BusEvent::Resume | BusEvent::BufferWritten { .. } => {}
                }
                Ok(StateUpdate::None)
            }
            TapPayload::Ep0Setup { tx_id, source, .. } => {
                if *source != Ep0Source::Fallback
                    && self
                        .pending_ep0_out
                        .as_ref()
                        .is_some_and(|pending| pending.tx_id != *tx_id)
                {
                    self.flush_pending_ep0_out()?;
                }
                Ok(StateUpdate::None)
            }
            TapPayload::Ep0Complete { tx_id, .. } => {
                if self
                    .pending_ep0_out
                    .as_ref()
                    .is_some_and(|pending| pending.tx_id == *tx_id)
                {
                    return Ok(StateUpdate::PoppedEp0Out(self.pending_ep0_out.take()));
                }
                if self.pending_ep0_out.is_some() {
                    self.flush_pending_ep0_out()?;
                }
                Ok(StateUpdate::PoppedEp0Out(None))
            }
            TapPayload::EpInSubmit {
                ep_addr,
                request_id,
                data,
                ..
            } => {
                if is_valid_in_ep_addr(*ep_addr) {
                    self.pending_in
                        .entry((*ep_addr, *request_id))
                        .or_default()
                        .push_back(PendingIn {
                            data: data.as_slice().to_vec(),
                            ts_unix_ms: record.ts_unix_ms,
                            mono_us: record.mono_us,
                        });
                }
                Ok(StateUpdate::None)
            }
            TapPayload::EpInComplete {
                ep_addr,
                request_id,
                ..
            } => {
                if !is_valid_in_ep_addr(*ep_addr) {
                    return Ok(StateUpdate::PoppedIn(None));
                }
                let key = (*ep_addr, *request_id);
                let popped = if let Some(queue) = self.pending_in.get_mut(&key) {
                    let item = queue.pop_front();
                    if queue.is_empty() {
                        self.pending_in.remove(&key);
                    }
                    item
                } else {
                    None
                };
                Ok(StateUpdate::PoppedIn(popped))
            }
            TapPayload::Ep0Forwarded { .. }
            | TapPayload::Ep0Reply { .. }
            | TapPayload::EpOutData { .. }
            | TapPayload::Command { .. }
            | TapPayload::CommandResult { .. }
            | TapPayload::Dropped { .. } => Ok(StateUpdate::None),
        }
    }

    fn flush_pending_ep0_out(&mut self) -> Result<()> {
        let Some(pending) = self.pending_ep0_out.take() else {
            return Ok(());
        };
        if !pending.matched_filter {
            return Ok(());
        }
        let setup_bytes = pending.setup.to_bytes();
        self.write_packet(
            pending.ts_unix_ms,
            pending.mono_us,
            PacketHeader {
                irp_id: ep0_irp_id(pending.tx_id),
                status: USBD_STATUS_SUCCESS,
                function: URB_FUNCTION_CONTROL_TRANSFER,
                info: USBPCAP_INFO_FDO_TO_PDO,
                endpoint: 0x00,
                transfer: USBPCAP_TRANSFER_CONTROL,
                control_stage: Some(USBPCAP_CONTROL_STAGE_SETUP),
            },
            &setup_bytes,
            setup_bytes.len(),
        )
    }

    fn endpoint_transfer(&self, ep_addr: u8) -> u8 {
        if let Some(cfg) = self.active_config
            && let Some(ep) = self.resolved_endpoints.iter().find(|ep| {
                ep.config_value == cfg
                    && ep.ep_addr == ep_addr
                    && self
                        .active_alt_settings
                        .get(&ep.interface)
                        .copied()
                        .unwrap_or(0)
                        == ep.alt_setting
            })
        {
            return transfer_to_usbpcap(ep.transfer);
        }
        if let Some(ep) = self
            .resolved_endpoints
            .iter()
            .find(|ep| ep.ep_addr == ep_addr)
        {
            return transfer_to_usbpcap(ep.transfer);
        }
        USBPCAP_TRANSFER_BULK
    }

    fn alloc_transfer_irp_id(&mut self) -> u64 {
        let id = self.next_irp_id;
        self.next_irp_id += 1;
        if self.next_irp_id >= EP0_IRP_NAMESPACE_BIT {
            self.next_irp_id = 1;
        }
        id
    }

    fn resolve_timestamp(&mut self, ts_unix_ms: u64, mono_us: u64) -> (u32, u32) {
        let (base_unix_us, base_mono_us) = *self
            .anchor
            .get_or_insert_with(|| (ts_unix_ms.saturating_mul(1_000), mono_us));
        let raw_us = base_unix_us.saturating_add(mono_us.saturating_sub(base_mono_us));
        let us = raw_us.max(self.last_ts_us);
        self.last_ts_us = us;
        ((us / 1_000_000) as u32, (us % 1_000_000) as u32)
    }

    fn write_packet(
        &mut self,
        ts_unix_ms: u64,
        mono_us: u64,
        header: PacketHeader,
        payload: &[u8],
        full_len: usize,
    ) -> Result<()> {
        let header_len = if header.control_stage.is_some() {
            USBPCAP_CONTROL_HEADER_LEN
        } else {
            USBPCAP_HEADER_LEN
        };
        let max_payload = PCAP_SNAPLEN - header_len;
        let written_payload = &payload[..payload.len().min(max_payload)];
        let data_len = u32::try_from(written_payload.len())
            .map_err(|_| anyhow!("pcap payload length exceeds u32"))?;
        let incl_len = u32::try_from(header_len)
            .ok()
            .and_then(|h| h.checked_add(data_len))
            .ok_or_else(|| anyhow!("pcap included packet length exceeds u32"))?;
        let full_len_u32 =
            u32::try_from(full_len).map_err(|_| anyhow!("pcap original payload length exceeds u32"))?;
        let orig_len = u32::try_from(header_len)
            .ok()
            .and_then(|h| h.checked_add(full_len_u32))
            .ok_or_else(|| anyhow!("pcap original packet length exceeds u32"))?
            .max(incl_len);

        let (ts_sec, ts_usec) = self.resolve_timestamp(ts_unix_ms, mono_us);

        let mut rec_hdr = [0u8; 16];
        rec_hdr[0..4].copy_from_slice(&ts_sec.to_le_bytes());
        rec_hdr[4..8].copy_from_slice(&ts_usec.to_le_bytes());
        rec_hdr[8..12].copy_from_slice(&incl_len.to_le_bytes());
        rec_hdr[12..16].copy_from_slice(&orig_len.to_le_bytes());

        let mut usb_hdr = [0u8; USBPCAP_CONTROL_HEADER_LEN];
        usb_hdr[0..2].copy_from_slice(&(header_len as u16).to_le_bytes());
        usb_hdr[2..10].copy_from_slice(&header.irp_id.to_le_bytes());
        usb_hdr[10..14].copy_from_slice(&header.status.to_le_bytes());
        usb_hdr[14..16].copy_from_slice(&header.function.to_le_bytes());
        usb_hdr[16] = header.info;
        usb_hdr[17..19].copy_from_slice(&USBPCAP_BUS_ID.to_le_bytes());
        usb_hdr[19..21].copy_from_slice(&self.device_addr.to_le_bytes());
        usb_hdr[21] = header.endpoint;
        usb_hdr[22] = header.transfer;
        usb_hdr[23..27].copy_from_slice(&data_len.to_le_bytes());
        if let Some(stage) = header.control_stage {
            usb_hdr[27] = stage;
        }

        self.writer.write_all(&rec_hdr)?;
        self.writer.write_all(&usb_hdr[..header_len])?;
        if !written_payload.is_empty() {
            self.writer.write_all(written_payload)?;
        }
        if self.flush_each_packet {
            self.writer.flush()?;
        }
        self.packets_written += 1;
        Ok(())
    }
}

const fn ep0_irp_id(tx_id: u64) -> u64 {
    tx_id | EP0_IRP_NAMESPACE_BIT
}

const fn is_valid_in_ep_addr(ep_addr: u8) -> bool {
    (ep_addr & USB_DIR_IN) != 0 && (ep_addr & 0x0F) != 0
}

const fn transfer_to_usbpcap(transfer: EpTransfer) -> u8 {
    match transfer {
        EpTransfer::Interrupt => USBPCAP_TRANSFER_INTERRUPT,
        EpTransfer::Bulk => USBPCAP_TRANSFER_BULK,
    }
}

const fn is_successful_set_address(setup: SetupPacket, outcome: Ep0Outcome) -> bool {
    setup.bm_request_type == 0x00
        && setup.b_request == USB_REQ_SET_ADDRESS
        && setup.w_index == 0
        && setup.w_value <= 127
        && setup.w_length == 0
        && matches!(outcome, Ep0Outcome::Written | Ep0Outcome::Read)
}

fn ep0_outcome_status(outcome: Ep0Outcome, error: Option<&str>) -> u32 {
    match outcome {
        Ep0Outcome::Written | Ep0Outcome::Read => USBD_STATUS_SUCCESS,
        Ep0Outcome::Stalled => USBD_STATUS_STALL_PID,
        Ep0Outcome::Stale => USBD_STATUS_CANCELED,
        Ep0Outcome::Error => classify_error_status(error),
    }
}

fn ep_in_status(ok: bool, error: Option<&str>) -> u32 {
    if ok {
        USBD_STATUS_SUCCESS
    } else {
        classify_error_status(error)
    }
}

fn classify_error_status(error: Option<&str>) -> u32 {
    let Some(msg) = error else {
        return USBD_STATUS_XACT_ERROR;
    };
    let lower = msg.to_ascii_lowercase();
    if lower.contains("cancel") || lower.contains("interrupt") || lower.contains("stale") {
        USBD_STATUS_CANCELED
    } else if lower.contains("halt") || lower.contains("wedg") {
        USBD_STATUS_ENDPOINT_HALTED
    } else if lower.contains("stall") {
        USBD_STATUS_STALL_PID
    } else {
        USBD_STATUS_XACT_ERROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake_usbd_protocol::{Ep0SetupAction, HexBytes};

    struct ParsedPacket {
        ts_sec: u32,
        ts_usec: u32,
        incl_len: u32,
        orig_len: u32,
        header_len: u16,
        irp_id: u64,
        status: u32,
        function: u16,
        info: u8,
        bus: u16,
        device: u16,
        endpoint: u8,
        transfer: u8,
        data_len: u32,
        stage: Option<u8>,
        payload: Vec<u8>,
    }

    fn parse_pcap(bytes: &[u8]) -> (&[u8], Vec<ParsedPacket>) {
        assert!(bytes.len() >= 24);
        let global = &bytes[..24];
        let mut offset = 24;
        let mut packets = Vec::new();
        while offset < bytes.len() {
            let rec = &bytes[offset..offset + 16];
            let ts_sec = u32::from_le_bytes(rec[0..4].try_into().unwrap());
            let ts_usec = u32::from_le_bytes(rec[4..8].try_into().unwrap());
            let incl_len = u32::from_le_bytes(rec[8..12].try_into().unwrap());
            let orig_len = u32::from_le_bytes(rec[12..16].try_into().unwrap());
            offset += 16;

            let body = &bytes[offset..offset + incl_len as usize];
            offset += incl_len as usize;

            let header_len = u16::from_le_bytes(body[0..2].try_into().unwrap());
            let irp_id = u64::from_le_bytes(body[2..10].try_into().unwrap());
            let status = u32::from_le_bytes(body[10..14].try_into().unwrap());
            let function = u16::from_le_bytes(body[14..16].try_into().unwrap());
            let info = body[16];
            let bus = u16::from_le_bytes(body[17..19].try_into().unwrap());
            let device = u16::from_le_bytes(body[19..21].try_into().unwrap());
            let endpoint = body[21];
            let transfer = body[22];
            let data_len = u32::from_le_bytes(body[23..27].try_into().unwrap());
            let stage = if header_len == 28 {
                Some(body[27])
            } else {
                None
            };
            let payload = body[header_len as usize..].to_vec();
            assert_eq!(data_len as usize, payload.len());
            assert_eq!(data_len, incl_len - u32::from(header_len));
            assert!(incl_len <= orig_len);

            packets.push(ParsedPacket {
                ts_sec,
                ts_usec,
                incl_len,
                orig_len,
                header_len,
                irp_id,
                status,
                function,
                info,
                bus,
                device,
                endpoint,
                transfer,
                data_len,
                stage,
                payload,
            });
        }
        (global, packets)
    }

    fn rec(seq: u64, ts_unix_ms: u64, mono_us: u64, payload: TapPayload) -> TapRecord {
        TapRecord {
            seq,
            ts_unix_ms,
            mono_us,
            payload,
        }
    }

    fn make_ep(
        ep_addr: u8,
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        transfer: EpTransfer,
    ) -> ResolvedEndpoint {
        ResolvedEndpoint {
            ep_addr,
            config_value,
            interface,
            alt_setting,
            transfer,
            max_packet_size: 64,
            hw_name: "ep1".to_owned(),
            halted: false,
            wedged: false,
        }
    }

    #[test]
    fn writes_exact_little_endian_global_header() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        writer.finish().unwrap();

        let expected: [u8; 24] = [
            0xd4, 0xc3, 0xb2, 0xa1, // magic 0xa1b2c3d4 LE
            0x02, 0x00, // version major 2
            0x04, 0x00, // version minor 4
            0x00, 0x00, 0x00, 0x00, // thiszone
            0x00, 0x00, 0x00, 0x00, // sigfigs
            0x00, 0x00, 0x04, 0x00, // snaplen 262144
            0xf9, 0x00, 0x00, 0x00, // network 249 (LINKTYPE_USBPCAP)
        ];
        assert_eq!(out.as_slice(), &expected);
    }

    #[test]
    fn encodes_control_in_control_out_and_control_zlp_byte_exact() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();

        let get_desc = SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x04, 0x00]);
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00]);
        let set_cfg = SetupPacket::from_bytes([0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let records = vec![
            rec(
                1,
                1_700_000_000_000,
                10_000,
                TapPayload::Ep0Setup {
                    tx_id: 1,
                    setup: get_desc,
                    source: Ep0Source::Builtin,
                    action: Ep0SetupAction::WriteIn,
                },
            ),
            rec(
                2,
                1_700_000_000_001,
                10_500,
                TapPayload::Ep0Complete {
                    tx_id: 1,
                    setup: get_desc,
                    outcome: Ep0Outcome::Written,
                    zero: false,
                    data: HexBytes(vec![0x12, 0x01, 0x00, 0x02]),
                    data_len: 4,
                    truncated: false,
                    error: None,
                },
            ),
            rec(
                3,
                1_700_000_000_002,
                12_000,
                TapPayload::Ep0Setup {
                    tx_id: 2,
                    setup: set_report,
                    source: Ep0Source::Rule,
                    action: Ep0SetupAction::ReadOutBuffer,
                },
            ),
            rec(
                4,
                1_700_000_000_003,
                12_400,
                TapPayload::Ep0Complete {
                    tx_id: 2,
                    setup: set_report,
                    outcome: Ep0Outcome::Read,
                    zero: false,
                    data: HexBytes(vec![0xAA, 0xBB, 0xCC]),
                    data_len: 3,
                    truncated: false,
                    error: None,
                },
            ),
            rec(
                5,
                1_700_000_000_004,
                14_000,
                TapPayload::Ep0Setup {
                    tx_id: 3,
                    setup: set_cfg,
                    source: Ep0Source::Builtin,
                    action: Ep0SetupAction::SetConfiguration,
                },
            ),
            rec(
                6,
                1_700_000_000_005,
                14_250,
                TapPayload::Ep0Complete {
                    tx_id: 3,
                    setup: set_cfg,
                    outcome: Ep0Outcome::Written,
                    zero: false,
                    data: HexBytes(vec![]),
                    data_len: 0,
                    truncated: false,
                    error: None,
                },
            ),
        ];

        for r in &records {
            writer.process_record(r, &filter).unwrap();
        }
        writer.finish().unwrap();
        let written_count = writer.packets_written();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 6);
        assert_eq!(written_count, 6);

        // Control IN stage 0
        assert_eq!(packets[0].header_len, 28);
        assert_eq!(packets[0].irp_id, 1 | (1u64 << 62));
        assert_eq!(packets[0].function, 0x0008);
        assert_eq!(packets[0].info, 0x00);
        assert_eq!(packets[0].endpoint, 0x80);
        assert_eq!(packets[0].transfer, 2);
        assert_eq!(packets[0].stage, Some(0));
        assert_eq!(packets[0].status, 0);
        assert_eq!(packets[0].bus, 1);
        assert_eq!(packets[0].payload, get_desc.to_bytes());
        assert_eq!((packets[0].ts_sec, packets[0].ts_usec), (1_700_000_000, 0));

        // Control IN stage 3
        assert_eq!(packets[1].header_len, 28);
        assert_eq!(packets[1].irp_id, 1 | (1u64 << 62));
        assert_eq!(packets[1].info, 0x01);
        assert_eq!(packets[1].endpoint, 0x80);
        assert_eq!(packets[1].stage, Some(3));
        assert_eq!(packets[1].payload, vec![0x12, 0x01, 0x00, 0x02]);
        assert_eq!((packets[1].ts_sec, packets[1].ts_usec), (1_700_000_000, 500));

        // Control OUT stage 0 carries setup || out_data at setup timestamp
        let mut expected_out = set_report.to_bytes().to_vec();
        expected_out.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        assert_eq!(packets[2].irp_id, 2 | (1u64 << 62));
        assert_eq!(packets[2].info, 0x00);
        assert_eq!(packets[2].endpoint, 0x00);
        assert_eq!(packets[2].stage, Some(0));
        assert_eq!(packets[2].payload, expected_out);
        assert_eq!(
            (packets[2].ts_sec, packets[2].ts_usec),
            (1_700_000_000, 2_000)
        );

        // Control OUT stage 3 has empty payload
        assert_eq!(packets[3].irp_id, 2 | (1u64 << 62));
        assert_eq!(packets[3].info, 0x01);
        assert_eq!(packets[3].endpoint, 0x00);
        assert_eq!(packets[3].stage, Some(3));
        assert!(packets[3].payload.is_empty());
        assert_eq!(
            (packets[3].ts_sec, packets[3].ts_usec),
            (1_700_000_000, 2_400)
        );

        // Control ZLP stage 0 and stage 3
        assert_eq!(packets[4].irp_id, 3 | (1u64 << 62));
        assert_eq!(packets[4].endpoint, 0x00);
        assert_eq!(packets[4].stage, Some(0));
        assert_eq!(packets[4].payload, set_cfg.to_bytes());
        assert_eq!(packets[5].irp_id, 3 | (1u64 << 62));
        assert_eq!(packets[5].endpoint, 0x00);
        assert_eq!(packets[5].stage, Some(3));
        assert!(packets[5].payload.is_empty());
    }

    #[test]
    fn set_address_updates_device_addr_after_complete_and_reset_clears_to_zero() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();

        let set_addr = SetupPacket::from_bytes([0x00, 0x05, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let records = vec![
            rec(
                1,
                1000,
                100,
                TapPayload::Ep0Setup {
                    tx_id: 1,
                    setup: set_addr,
                    source: Ep0Source::Builtin,
                    action: Ep0SetupAction::WriteIn,
                },
            ),
            rec(
                2,
                1001,
                200,
                TapPayload::Ep0Complete {
                    tx_id: 1,
                    setup: set_addr,
                    outcome: Ep0Outcome::Written,
                    zero: false,
                    data: HexBytes(vec![]),
                    data_len: 0,
                    truncated: false,
                    error: None,
                },
            ),
            rec(
                3,
                1002,
                300,
                TapPayload::EpOutData {
                    ep_addr: 0x02,
                    data: HexBytes(vec![0x01]),
                    data_len: 1,
                    truncated: false,
                },
            ),
            rec(4, 1003, 400, TapPayload::Bus { event: BusEvent::Reset }),
            rec(
                5,
                1004,
                500,
                TapPayload::EpOutData {
                    ep_addr: 0x02,
                    data: HexBytes(vec![0x02]),
                    data_len: 1,
                    truncated: false,
                },
            ),
        ];

        for r in &records {
            writer.process_record(r, &filter).unwrap();
        }
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets[0].device, 0);
        assert_eq!(packets[1].device, 0);
        assert_eq!(packets[2].device, 7);
        assert_eq!(packets[3].device, 7);
        assert_eq!(packets[4].device, 0);
        assert_eq!(packets[5].device, 0);
    }

    #[test]
    fn fallback_ep0_setup_is_deduplicated_and_unmatched_pending_out_is_not_flushed() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let only_errors = ClientFilter {
            only_errors: true,
            ..ClientFilter::default()
        };

        let get_desc = SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x08, 0x00]);
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x02, 0x00]);

        let records = vec![
            rec(
                1,
                1000,
                100,
                TapPayload::Ep0Setup {
                    tx_id: 1,
                    setup: get_desc,
                    source: Ep0Source::Rule,
                    action: Ep0SetupAction::Forward,
                },
            ),
            rec(
                2,
                1000,
                110,
                TapPayload::Ep0Setup {
                    tx_id: 1,
                    setup: get_desc,
                    source: Ep0Source::Fallback,
                    action: Ep0SetupAction::Stall,
                },
            ),
            rec(
                3,
                1001,
                200,
                TapPayload::Ep0Complete {
                    tx_id: 1,
                    setup: get_desc,
                    outcome: Ep0Outcome::Stalled,
                    zero: false,
                    data: HexBytes(vec![]),
                    data_len: 0,
                    truncated: false,
                    error: None,
                },
            ),
            // Pending OUT that never matched `only_errors` should not flush on finish.
            rec(
                4,
                1002,
                300,
                TapPayload::Ep0Setup {
                    tx_id: 2,
                    setup: set_report,
                    source: Ep0Source::Rule,
                    action: Ep0SetupAction::ReadOutBuffer,
                },
            ),
        ];

        // Use unfiltered pass to check fallback deduplication first.
        let mut dedup_out = Vec::new();
        let mut dedup_writer = PcapWriter::new(&mut dedup_out, false).unwrap();
        let all = ClientFilter::default();
        for r in &records[..3] {
            dedup_writer.process_record(r, &all).unwrap();
        }
        dedup_writer.finish().unwrap();
        let (_, dedup_packets) = parse_pcap(&dedup_out);
        assert_eq!(dedup_packets.len(), 2);
        assert_eq!(dedup_packets[0].stage, Some(0));
        assert_eq!(dedup_packets[1].stage, Some(3));
        assert_eq!(dedup_packets[1].status, USBD_STATUS_STALL_PID);

        // Now verify `only_errors` does not bare-flush the unmatched pending OUT.
        for r in &records {
            writer.process_record(r, &only_errors).unwrap();
        }
        writer.finish().unwrap();
        let (_, err_packets) = parse_pcap(&out);
        assert_eq!(err_packets.len(), 1);
        assert_eq!(err_packets[0].stage, Some(3));
    }

    #[test]
    fn matched_pending_out_flushes_bare_setup_on_reset_or_new_tx_or_finish() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00]);
        let other = SetupPacket::from_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x08, 0x00]);

        writer
            .process_record(
                &rec(
                    1,
                    1000,
                    100,
                    TapPayload::Ep0Setup {
                        tx_id: 1,
                        setup: set_report,
                        source: Ep0Source::Rule,
                        action: Ep0SetupAction::ReadOutBuffer,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer
            .process_record(
                &rec(
                    2,
                    1001,
                    200,
                    TapPayload::Ep0Setup {
                        tx_id: 2,
                        setup: other,
                        source: Ep0Source::Builtin,
                        action: Ep0SetupAction::WriteIn,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer
            .process_record(
                &rec(
                    3,
                    1002,
                    300,
                    TapPayload::Ep0Setup {
                        tx_id: 3,
                        setup: set_report,
                        source: Ep0Source::Rule,
                        action: Ep0SetupAction::ReadOutBuffer,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].irp_id, 1 | (1u64 << 62));
        assert_eq!(packets[0].payload, set_report.to_bytes());
        assert_eq!(packets[1].irp_id, 2 | (1u64 << 62));
        assert_eq!(packets[1].payload, other.to_bytes());
        assert_eq!(packets[2].irp_id, 3 | (1u64 << 62));
        assert_eq!(packets[2].payload, set_report.to_bytes());
    }

    #[test]
    fn concurrent_request_id_zero_in_transfers_match_fifo_and_grep_hex() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter {
            grep_hex: Some(vec![0xDE, 0xAD]),
            ..ClientFilter::default()
        };

        let records = vec![
            rec(
                1,
                1000,
                100,
                TapPayload::EpInSubmit {
                    ep_addr: 0x81,
                    request_id: 0,
                    zero: false,
                    data: HexBytes(vec![0x01, 0x02]),
                    data_len: 2,
                    truncated: false,
                },
            ),
            rec(
                2,
                1001,
                200,
                TapPayload::EpInSubmit {
                    ep_addr: 0x81,
                    request_id: 0,
                    zero: false,
                    data: HexBytes(vec![0xDE, 0xAD, 0xBE]),
                    data_len: 3,
                    truncated: false,
                },
            ),
            rec(
                3,
                1002,
                300,
                TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 0,
                    ok: true,
                    bytes_written: 2,
                    error: None,
                },
            ),
            rec(
                4,
                1003,
                400,
                TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 0,
                    ok: true,
                    bytes_written: 2,
                    error: None,
                },
            ),
            // Invalid IN endpoint addresses are ignored.
            rec(
                5,
                1004,
                500,
                TapPayload::EpInComplete {
                    ep_addr: 0x80,
                    request_id: 1,
                    ok: true,
                    bytes_written: 0,
                    error: None,
                },
            ),
            rec(
                6,
                1005,
                600,
                TapPayload::EpInComplete {
                    ep_addr: 0x01,
                    request_id: 1,
                    ok: true,
                    bytes_written: 0,
                    error: None,
                },
            ),
        ];

        for r in &records {
            writer.process_record(r, &filter).unwrap();
        }
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].header_len, 27);
        assert_eq!(packets[0].irp_id, 1);
        assert_eq!(packets[0].info, 0x00);
        assert!(packets[0].payload.is_empty());
        assert_eq!(packets[1].irp_id, 1);
        assert_eq!(packets[1].info, 0x01);
        assert_eq!(packets[1].payload, vec![0xDE, 0xAD]);
    }

    #[test]
    fn handles_zlp_in_and_out_and_alt_setting_transfer_lookup() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();

        writer.seed_from_status(&DaemonStatus {
            active_config: Some(1),
            resolved_endpoints: vec![
                make_ep(0x81, 1, 0, 0, EpTransfer::Interrupt),
                make_ep(0x81, 1, 0, 1, EpTransfer::Bulk),
                make_ep(0x02, 1, 0, 0, EpTransfer::Bulk),
            ],
            ..DaemonStatus::default()
        });

        let records = vec![
            // Alt 0 -> Interrupt (1), ZLP IN
            rec(
                1,
                1000,
                100,
                TapPayload::EpInSubmit {
                    ep_addr: 0x81,
                    request_id: 1,
                    zero: true,
                    data: HexBytes(vec![]),
                    data_len: 0,
                    truncated: false,
                },
            ),
            rec(
                2,
                1001,
                200,
                TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 1,
                    ok: true,
                    bytes_written: 0,
                    error: None,
                },
            ),
            // Switch to alt 1 -> Bulk (3)
            rec(
                3,
                1002,
                300,
                TapPayload::Bus {
                    event: BusEvent::SetInterface {
                        interface: 0,
                        alt_setting: 1,
                    },
                },
            ),
            rec(
                4,
                1003,
                400,
                TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 2,
                    ok: true,
                    bytes_written: 0,
                    error: None,
                },
            ),
            // ZLP OUT
            rec(
                5,
                1004,
                500,
                TapPayload::EpOutData {
                    ep_addr: 0x02,
                    data: HexBytes(vec![]),
                    data_len: 0,
                    truncated: false,
                },
            ),
        ];

        for r in &records {
            writer.process_record(r, &filter).unwrap();
        }
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 6);
        assert_eq!(packets[0].transfer, USBPCAP_TRANSFER_INTERRUPT);
        assert_eq!(packets[1].transfer, USBPCAP_TRANSFER_INTERRUPT);
        assert!(packets[1].payload.is_empty());
        assert_eq!(packets[2].transfer, USBPCAP_TRANSFER_BULK);
        assert_eq!(packets[3].transfer, USBPCAP_TRANSFER_BULK);
        assert_eq!(packets[4].transfer, USBPCAP_TRANSFER_BULK);
        assert!(packets[4].payload.is_empty());
        assert_eq!(packets[5].info, USBPCAP_INFO_PDO_TO_FDO);
        assert_eq!(packets[4].irp_id, packets[5].irp_id);
        assert_ne!(packets[0].irp_id, packets[2].irp_id);
    }

    #[test]
    fn maps_usbd_status_codes_without_using_crc() {
        assert_eq!(ep0_outcome_status(Ep0Outcome::Written, None), 0x0000_0000);
        assert_eq!(ep0_outcome_status(Ep0Outcome::Read, None), 0x0000_0000);
        assert_eq!(ep0_outcome_status(Ep0Outcome::Stalled, None), 0xC000_0004);
        assert_eq!(ep0_outcome_status(Ep0Outcome::Stale, None), 0xC001_0000);
        assert_eq!(
            ep0_outcome_status(Ep0Outcome::Error, Some("endpoint halted")),
            0xC000_0030
        );
        assert_eq!(
            ep0_outcome_status(Ep0Outcome::Error, Some("endpoint wedged")),
            0xC000_0030
        );
        assert_eq!(
            ep0_outcome_status(Ep0Outcome::Error, Some("cancelled by detach")),
            0xC001_0000
        );
        assert_eq!(
            ep0_outcome_status(Ep0Outcome::Error, Some("interrupted")),
            0xC001_0000
        );
        assert_eq!(
            ep0_outcome_status(Ep0Outcome::Error, Some("backend failed")),
            0xC000_0011
        );
        assert_eq!(ep_in_status(false, Some("stalled")), 0xC000_0004);
        assert_eq!(ep_in_status(false, None), 0xC000_0011);
    }

    #[test]
    fn truncated_records_and_deferred_timestamps_preserve_invariants() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x10, 0x00]);

        // Emit OUT packet first to anchor at mono_us = 10_000.
        writer
            .process_record(
                &rec(
                    1,
                    1_700_000_005_000,
                    10_000,
                    TapPayload::EpOutData {
                        ep_addr: 0x02,
                        data: HexBytes(vec![0xAA; 10]),
                        data_len: 100,
                        truncated: true,
                    },
                ),
                &filter,
            )
            .unwrap();
        // Deferred Control OUT setup timestamp is earlier than last_ts_us.
        writer
            .process_record(
                &rec(
                    2,
                    1_700_000_004_000,
                    9_000,
                    TapPayload::Ep0Setup {
                        tx_id: 9,
                        setup: set_report,
                        source: Ep0Source::Rule,
                        action: Ep0SetupAction::ReadOutBuffer,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer
            .process_record(
                &rec(
                    3,
                    1_700_000_005_002,
                    12_000,
                    TapPayload::Ep0Complete {
                        tx_id: 9,
                        setup: set_report,
                        outcome: Ep0Outcome::Read,
                        zero: false,
                        data: HexBytes(vec![0xBB; 4]),
                        data_len: 16,
                        truncated: true,
                        error: None,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0].data_len, 10);
        assert_eq!(packets[0].incl_len, 27 + 10);
        assert_eq!(packets[0].orig_len, 27 + 100);
        assert_eq!((packets[0].ts_sec, packets[0].ts_usec), (1_700_000_005, 0));

        // Clamped so deferred setup never moves backwards.
        assert_eq!((packets[2].ts_sec, packets[2].ts_usec), (1_700_000_005, 0));
        assert_eq!(packets[2].data_len, 8 + 4);
        assert_eq!(packets[2].incl_len, 28 + 12);
        assert_eq!(packets[2].orig_len, 28 + 24);
        assert_eq!(
            (packets[3].ts_sec, packets[3].ts_usec),
            (1_700_000_005, 2_000)
        );
    }

    #[test]
    fn live_and_offline_pcap_outputs_are_byte_identical_with_welcome_seed() {
        let status = DaemonStatus {
            active_config: Some(1),
            resolved_endpoints: vec![make_ep(0x81, 1, 0, 0, EpTransfer::Interrupt)],
            ..DaemonStatus::default()
        };
        let records = vec![
            rec(
                10,
                1_700_000_000_100,
                50_000,
                TapPayload::EpInSubmit {
                    ep_addr: 0x81,
                    request_id: 1,
                    zero: false,
                    data: HexBytes(vec![0x01, 0x02, 0x03]),
                    data_len: 3,
                    truncated: false,
                },
            ),
            rec(
                11,
                1_700_000_000_105,
                55_000,
                TapPayload::EpInComplete {
                    ep_addr: 0x81,
                    request_id: 1,
                    ok: true,
                    bytes_written: 3,
                    error: None,
                },
            ),
        ];

        let filter = ClientFilter::default();
        let mut live_bytes = Vec::new();
        let mut live = PcapWriter::new(&mut live_bytes, true).unwrap();
        live.seed_from_status(&status);
        for r in &records {
            live.process_record(r, &filter).unwrap();
        }
        live.finish().unwrap();

        let mut ndjson = Vec::new();
        let welcome = fake_usbd_protocol::ServerMessage::Welcome {
            protocol_version: fake_usbd_protocol::PROTOCOL_VERSION,
            daemon_version: "0.1.0".to_owned(),
            auth_required: false,
            role: fake_usbd_protocol::ClientRole::Observer,
            status,
        };
        ndjson.push(serde_json::to_string(&welcome).unwrap());
        for r in &records {
            ndjson.push(
                serde_json::to_string(&fake_usbd_protocol::ServerMessage::Tap {
                    record: r.clone(),
                })
                .unwrap(),
            );
        }

        let mut offline_bytes = Vec::new();
        let mut offline = PcapWriter::new(&mut offline_bytes, false).unwrap();
        for (idx, line) in ndjson.iter().enumerate() {
            match crate::observe::parse_tap_line(line, idx + 1).unwrap() {
                crate::observe::ParsedTapLine::Welcome(st)
                | crate::observe::ParsedTapLine::Status(st) => offline.seed_from_status(&st),
                crate::observe::ParsedTapLine::Tap(r) => {
                    offline.process_record(&r, &filter).unwrap();
                }
                crate::observe::ParsedTapLine::Ignored => {}
            }
        }
        offline.finish().unwrap();

        assert_eq!(live_bytes, offline_bytes);
        let (_, packets) = parse_pcap(&live_bytes);
        assert_eq!(packets[0].transfer, USBPCAP_TRANSFER_INTERRUPT);
        assert_eq!(packets[1].payload, vec![0x01, 0x02, 0x03]);
    }

    #[test]
    fn clamps_oversized_payload_to_snaplen_before_lengths() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();
        let oversized_len = PCAP_SNAPLEN + 1_000;

        writer
            .process_record(
                &rec(
                    1,
                    1_700_000_000_000,
                    1_000,
                    TapPayload::EpOutData {
                        ep_addr: 0x02,
                        data: HexBytes(vec![0x55; oversized_len]),
                        data_len: oversized_len as u32,
                        truncated: false,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].header_len, USBPCAP_HEADER_LEN as u16);
        assert_eq!(packets[0].data_len as usize, PCAP_SNAPLEN - USBPCAP_HEADER_LEN);
        assert_eq!(packets[0].incl_len as usize, PCAP_SNAPLEN);
        assert_eq!(
            packets[0].orig_len as usize,
            USBPCAP_HEADER_LEN + oversized_len
        );
        assert!(packets[1].payload.is_empty());
    }

    #[test]
    fn reset_and_disconnect_flush_pending_out_before_clearing_device_addr() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let filter = ClientFilter::default();
        let set_addr = SetupPacket::from_bytes([0x00, 0x05, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00]);

        writer
            .process_record(
                &rec(
                    1,
                    1_000,
                    100,
                    TapPayload::Ep0Complete {
                        tx_id: 1,
                        setup: set_addr,
                        outcome: Ep0Outcome::Read,
                        zero: false,
                        data: HexBytes::default(),
                        data_len: 0,
                        truncated: false,
                        error: None,
                    },
                ),
                &filter,
            )
            .unwrap();
        // Invalid SET_ADDRESS (w_index != 0 and w_value > 127) must not change device_addr from 7.
        let bad_index = SetupPacket::from_bytes([0x00, 0x05, 0x09, 0x00, 0x01, 0x00, 0x00, 0x00]);
        let bad_val = SetupPacket::from_bytes([0x00, 0x05, 0x81, 0x00, 0x00, 0x00, 0x00, 0x00]);
        for (seq, setup) in [(2u64, bad_index), (3u64, bad_val)] {
            writer
                .process_record(
                    &rec(
                        seq,
                        1_001,
                        seq * 100,
                        TapPayload::Ep0Complete {
                            tx_id: seq,
                            setup,
                            outcome: Ep0Outcome::Read,
                            zero: false,
                            data: HexBytes::default(),
                            data_len: 0,
                            truncated: false,
                            error: None,
                        },
                    ),
                    &filter,
                )
                .unwrap();
        }
        writer
            .process_record(
                &rec(
                    4,
                    1_002,
                    400,
                    TapPayload::Ep0Setup {
                        tx_id: 4,
                        setup: set_report,
                        source: Ep0Source::Rule,
                        action: Ep0SetupAction::ReadOutBuffer,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer
            .process_record(
                &rec(
                    5,
                    1_003,
                    500,
                    TapPayload::Bus {
                        event: BusEvent::Reset,
                    },
                ),
                &filter,
            )
            .unwrap();
        // After Reset, device_addr is 0.
        let in_zlp = SetupPacket::from_bytes([0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        writer
            .process_record(
                &rec(
                    6,
                    1_004,
                    600,
                    TapPayload::Ep0Setup {
                        tx_id: 6,
                        setup: in_zlp,
                        source: Ep0Source::Builtin,
                        action: Ep0SetupAction::WriteIn,
                    },
                ),
                &filter,
            )
            .unwrap();
        writer.finish().unwrap();

        let (_, packets) = parse_pcap(&out);
        assert_eq!(packets.len(), 5);
        assert_eq!(packets[0].device, 0);
        assert_eq!(packets[1].device, 7);
        assert_eq!(packets[2].device, 7);
        assert_eq!(packets[3].device, 7);
        assert_eq!(packets[3].payload, set_report.to_bytes());
        assert_eq!(packets[4].device, 0);
        assert_eq!(packets[4].endpoint, 0x80);
    }

    #[test]
    fn control_out_max_u32_data_len_returns_error_without_wrapping() {
        let mut out = Vec::new();
        let mut writer = PcapWriter::new(&mut out, false).unwrap();
        let set_report = SetupPacket::from_bytes([0x21, 0x09, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00]);
        let err = writer
            .process_record(
                &rec(
                    1,
                    1_000,
                    100,
                    TapPayload::Ep0Complete {
                        tx_id: 1,
                        setup: set_report,
                        outcome: Ep0Outcome::Read,
                        zero: false,
                        data: HexBytes::default(),
                        data_len: u32::MAX,
                        truncated: true,
                        error: None,
                    },
                ),
                &ClientFilter::default(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }
}
