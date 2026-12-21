use std::collections::{BTreeMap, BTreeSet};

use fake_usbd_protocol::{
    ControlAction, ControlRule, DeviceProfile, Ep0Source, ErrorCode, FallbackAction,
    MAX_BUFFER_BYTES, MAX_EP0_OUT_LEN, ResolvedEndpoint, SetupPacket, USB_DT_CONFIGURATION,
    USB_DT_DEVICE, USB_DT_STRING, USB_FEATURE_ENDPOINT_HALT, USB_REQ_CLEAR_FEATURE,
    USB_REQ_GET_CONFIGURATION, USB_REQ_GET_DESCRIPTOR, USB_REQ_GET_INTERFACE, USB_REQ_GET_STATUS,
    USB_REQ_SET_ADDRESS, USB_REQ_SET_CONFIGURATION, USB_REQ_SET_FEATURE, USB_REQ_SET_INTERFACE,
    USB_TYPE_STANDARD,
};

use crate::allocator::ResolvedDescriptors;

const DEFAULT_EP0_MAX_PACKET_SIZE: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ep0Action {
    WriteIn {
        data: Vec<u8>,
        zero: bool,
    },
    ReadOut(u16),
    ReadOutAndStoreBuffer {
        len: u16,
        buffer_id: String,
        notify_on_write: bool,
    },
    ReadOutAndNotify {
        len: u16,
        setup: SetupPacket,
    },
    Stall,
    Forward {
        setup: SetupPacket,
        timeout_ms: u32,
        fallback: FallbackAction,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteDecision {
    Ep0(Ep0Action),
    SetConfiguration { value: u8 },
    SetInterface { interface: u8, alt_setting: u8 },
    SetEndpointHalt { ep_addr: u8 },
    ClearEndpointHalt { ep_addr: u8 },
}

#[derive(Clone, Debug)]
pub struct RouterState {
    resolved: Option<ResolvedDescriptors>,
    active_config: u8,
    alt_settings: BTreeMap<u8, u8>,
    halted_eps: BTreeSet<u8>,
    wedged_eps: BTreeSet<u8>,
    buffers: BTreeMap<String, Vec<u8>>,
    control_rules: Vec<ControlRule>,
    default_unmatched: ControlAction,
}

impl RouterState {
    /// Creates router state for `profile`, pre-seeding every referenced buffer ID
    /// with an empty byte vector before applying `profile.initial_buffers`.
    pub fn new(profile: &DeviceProfile) -> Self {
        let mut buffers = BTreeMap::new();
        for rule in &profile.control_rules {
            if let ControlAction::Buffer { buffer_id, .. } = &rule.action {
                buffers.entry(buffer_id.clone()).or_insert_with(Vec::new);
            }
        }
        if let ControlAction::Buffer { buffer_id, .. } = &profile.default_unmatched {
            buffers.entry(buffer_id.clone()).or_insert_with(Vec::new);
        }
        for (buffer_id, data) in &profile.initial_buffers {
            buffers.insert(buffer_id.clone(), data.0.clone());
        }

        Self {
            resolved: None,
            active_config: 0,
            alt_settings: BTreeMap::new(),
            halted_eps: BTreeSet::new(),
            wedged_eps: BTreeSet::new(),
            buffers,
            control_rules: profile.control_rules.clone(),
            default_unmatched: profile.default_unmatched.clone(),
        }
    }

    pub fn set_resolved(&mut self, resolved: Option<ResolvedDescriptors>) {
        self.resolved = resolved;
    }

    pub fn resolved(&self) -> Option<&ResolvedDescriptors> {
        self.resolved.as_ref()
    }

    pub fn resolved_mut(&mut self) -> Option<&mut ResolvedDescriptors> {
        self.resolved.as_mut()
    }

    pub fn active_config(&self) -> u8 {
        self.active_config
    }

    pub fn alt_settings(&self) -> &BTreeMap<u8, u8> {
        &self.alt_settings
    }

    pub fn halted_eps(&self) -> &BTreeSet<u8> {
        &self.halted_eps
    }

    pub fn wedged_eps(&self) -> &BTreeSet<u8> {
        &self.wedged_eps
    }

    pub fn buffers(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.buffers
    }

    pub fn ep0_max_packet_size(&self) -> usize {
        self.resolved
            .as_ref()
            .map_or(DEFAULT_EP0_MAX_PACKET_SIZE, |r| r.ep0_max_packet_size)
    }

    /// Commits `SET_CONFIGURATION`. For `value > 0`, initializes every distinct
    /// interface of that configuration to alt setting `0` and clears halts/wedges.
    pub fn apply_set_configuration(&mut self, value: u8) {
        self.active_config = value;
        self.alt_settings.clear();
        self.halted_eps.clear();
        self.wedged_eps.clear();

        if value > 0
            && let Some(resolved) = &self.resolved
            && let Some(config) = resolved.config(value)
        {
            for iface in config.distinct_interfaces() {
                self.alt_settings.insert(iface, 0);
            }
        }
    }

    /// Commits `SET_INTERFACE`, clearing halt and wedge state for all endpoints
    /// belonging to `(active_config, interface)`.
    pub fn apply_set_interface(&mut self, interface: u8, alt_setting: u8) {
        if let Some(resolved) = &self.resolved
            && let Some(config) = resolved.config(self.active_config)
        {
            for ep in &config.endpoints {
                if ep.interface == interface {
                    self.halted_eps.remove(&ep.ep_addr);
                    self.wedged_eps.remove(&ep.ep_addr);
                }
            }
        }
        self.alt_settings.insert(interface, alt_setting);
    }

    pub fn apply_set_halt(&mut self, ep_addr: u8, halted: bool) {
        if halted {
            self.halted_eps.insert(ep_addr);
        } else {
            self.halted_eps.remove(&ep_addr);
        }
    }

    pub fn apply_set_wedge(&mut self, ep_addr: u8) {
        self.halted_eps.insert(ep_addr);
        self.wedged_eps.insert(ep_addr);
    }

    pub fn apply_clear_halt_and_wedge(&mut self, ep_addr: u8) {
        self.halted_eps.remove(&ep_addr);
        self.wedged_eps.remove(&ep_addr);
    }

    /// Resets active bus state while keeping resolved descriptors intact so
    /// subsequent re-enumeration after reset or cable replug preserves addresses.
    pub fn apply_reset_or_disconnect(&mut self) {
        self.active_config = 0;
        self.alt_settings.clear();
        self.halted_eps.clear();
        self.wedged_eps.clear();
    }

    pub fn update_buffer(&mut self, buffer_id: &str, data: Vec<u8>) -> Result<(), ErrorCode> {
        let Some(slot) = self.buffers.get_mut(buffer_id) else {
            return Err(ErrorCode::UnknownBuffer);
        };
        if data.len() > MAX_BUFFER_BYTES {
            return Err(ErrorCode::PayloadTooLarge);
        }
        *slot = data;
        Ok(())
    }

    /// Commits a host `OUT` control transfer payload to an existing buffer after
    /// the transfer completes without becoming stale.
    pub fn commit_buffer_write(&mut self, buffer_id: &str, data: Vec<u8>) {
        if let Some(slot) = self.buffers.get_mut(buffer_id) {
            *slot = data;
        }
    }

    pub fn is_active_endpoint(&self, ep_addr: u8) -> bool {
        if self.active_config == 0 || (ep_addr & 0x0F) == 0 {
            return false;
        }
        let Some(resolved) = &self.resolved else {
            return false;
        };
        let Some(config) = resolved.config(self.active_config) else {
            return false;
        };
        config.endpoints.iter().any(|ep| {
            ep.ep_addr == ep_addr && self.alt_settings.get(&ep.interface) == Some(&ep.alt_setting)
        })
    }

    pub fn snapshot_endpoints(&self) -> Vec<ResolvedEndpoint> {
        let Some(resolved) = &self.resolved else {
            return Vec::new();
        };
        resolved
            .all_endpoints()
            .map(|ep| {
                let is_active = ep.config_value == self.active_config
                    && self.alt_settings.get(&ep.interface) == Some(&ep.alt_setting);
                let halted = is_active && self.halted_eps.contains(&ep.ep_addr);
                let wedged = is_active && self.wedged_eps.contains(&ep.ep_addr);
                ep.to_resolved_endpoint(halted, wedged)
            })
            .collect()
    }
}

/// Evaluates how to respond to an `EP0` setup packet without mutating state.
///
/// Precedence:
/// 1. `control_rules` in profile order.
/// 2. Built-in standard USB handlers (stalling immediately if `resolved` is
///    absent, if the request is malformed, or if a descriptor is missing).
/// 3. `default_unmatched`.
pub fn decide(setup: SetupPacket, state: &RouterState) -> RouteDecision {
    decide_with_source(setup, state).0
}

/// Evaluates an `EP0` setup packet and reports which routing tier matched.
pub fn decide_with_source(setup: SetupPacket, state: &RouterState) -> (RouteDecision, Ep0Source) {
    let ep0_mps = state.ep0_max_packet_size();

    for rule in &state.control_rules {
        if rule.matcher.matches(&setup) {
            return (
                RouteDecision::Ep0(resolve_control_action(setup, &rule.action, state, ep0_mps)),
                Ep0Source::Rule,
            );
        }
    }

    if let Some(decision) = handle_standard_request(setup, state, ep0_mps) {
        return (decision, Ep0Source::Builtin);
    }

    (
        RouteDecision::Ep0(resolve_control_action(
            setup,
            &state.default_unmatched,
            state,
            ep0_mps,
        )),
        Ep0Source::Default,
    )
}

/// Applies the `EP0` completion rules for a static byte response.
///
/// `auto_zlp` is evaluated after optional truncation and guarded against a zero
/// `ep0_max_packet_size`.
pub fn complete_static_bytes(
    setup: SetupPacket,
    bytes: &[u8],
    truncate: bool,
    auto_zlp: bool,
    ep0_max_packet_size: usize,
) -> Ep0Action {
    if setup.w_length == 0 {
        return if bytes.is_empty() {
            Ep0Action::ReadOut(0)
        } else {
            Ep0Action::Stall
        };
    }

    if !setup.is_in() {
        return Ep0Action::Stall;
    }

    let w_len = usize::from(setup.w_length);
    let data = if truncate && bytes.len() > w_len {
        bytes[..w_len].to_vec()
    } else {
        bytes.to_vec()
    };

    let zero = auto_zlp
        && ep0_max_packet_size > 0
        && !data.is_empty()
        && data.len() < w_len
        && data.len().is_multiple_of(ep0_max_packet_size);

    Ep0Action::WriteIn { data, zero }
}

/// Resolves a `Forward` fallback action using the same `EP0` completion matrix
/// as rule evaluation.
pub fn resolve_fallback(
    setup: SetupPacket,
    fallback: &FallbackAction,
    ep0_max_packet_size: usize,
) -> Ep0Action {
    match fallback {
        FallbackAction::Stall => Ep0Action::Stall,
        FallbackAction::Ack => complete_ack(setup),
        FallbackAction::StaticBytes(sb) => {
            complete_static_bytes(setup, &sb.bytes.0, sb.truncate, sb.auto_zlp, ep0_max_packet_size)
        }
    }
}

fn complete_ack(setup: SetupPacket) -> Ep0Action {
    if setup.w_length == 0 {
        Ep0Action::ReadOut(0)
    } else if setup.is_in() {
        Ep0Action::WriteIn {
            data: Vec::new(),
            zero: false,
        }
    } else if usize::from(setup.w_length) <= MAX_EP0_OUT_LEN {
        Ep0Action::ReadOut(setup.w_length)
    } else {
        Ep0Action::Stall
    }
}

fn resolve_control_action(
    setup: SetupPacket,
    action: &ControlAction,
    state: &RouterState,
    ep0_mps: usize,
) -> Ep0Action {
    match action {
        ControlAction::StaticBytes(sb) => {
            complete_static_bytes(setup, &sb.bytes.0, sb.truncate, sb.auto_zlp, ep0_mps)
        }
        ControlAction::Ack => complete_ack(setup),
        ControlAction::Stall => Ep0Action::Stall,
        ControlAction::Buffer {
            buffer_id,
            notify_on_write,
        } => {
            if setup.is_in() {
                let bytes = state.buffers.get(buffer_id).map_or(&[][..], Vec::as_slice);
                complete_static_bytes(setup, bytes, true, true, ep0_mps)
            } else if setup.w_length == 0 {
                Ep0Action::ReadOut(0)
            } else if usize::from(setup.w_length) <= MAX_EP0_OUT_LEN {
                Ep0Action::ReadOutAndStoreBuffer {
                    len: setup.w_length,
                    buffer_id: buffer_id.clone(),
                    notify_on_write: *notify_on_write,
                }
            } else {
                Ep0Action::Stall
            }
        }
        ControlAction::Forward {
            timeout_ms,
            fallback,
        } => {
            if !setup.is_in() && setup.w_length > 0 {
                if usize::from(setup.w_length) <= MAX_EP0_OUT_LEN {
                    Ep0Action::ReadOutAndNotify {
                        len: setup.w_length,
                        setup,
                    }
                } else {
                    Ep0Action::Stall
                }
            } else {
                Ep0Action::Forward {
                    setup,
                    timeout_ms: *timeout_ms,
                    fallback: fallback.clone(),
                }
            }
        }
    }
}

fn handle_standard_request(
    setup: SetupPacket,
    state: &RouterState,
    ep0_mps: usize,
) -> Option<RouteDecision> {
    if setup.request_type() != USB_TYPE_STANDARD {
        return None;
    }

    let Some(resolved) = state.resolved.as_ref() else {
        return Some(RouteDecision::Ep0(Ep0Action::Stall));
    };

    match (setup.bm_request_type, setup.b_request) {
        (0x00, USB_REQ_SET_ADDRESS) => {
            if setup.w_length == 0 && setup.w_index == 0 && setup.w_value <= 127 {
                Some(RouteDecision::Ep0(Ep0Action::ReadOut(0)))
            } else {
                Some(RouteDecision::Ep0(Ep0Action::Stall))
            }
        }
        (0x80, USB_REQ_GET_DESCRIPTOR) => {
            let action = match lookup_device_descriptor(resolved, setup) {
                Some(bytes) => complete_static_bytes(setup, bytes, true, true, ep0_mps),
                None => Ep0Action::Stall,
            };
            Some(RouteDecision::Ep0(action))
        }
        (0x81, USB_REQ_GET_DESCRIPTOR) => {
            let action = match lookup_interface_descriptor(resolved, state, setup) {
                Some(bytes) => complete_static_bytes(setup, bytes, true, true, ep0_mps),
                None => Ep0Action::Stall,
            };
            Some(RouteDecision::Ep0(action))
        }
        (0x80, USB_REQ_GET_CONFIGURATION) => {
            if setup.w_length != 1 || setup.w_value != 0 || setup.w_index != 0 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            Some(RouteDecision::Ep0(complete_static_bytes(
                setup,
                &[state.active_config],
                true,
                true,
                ep0_mps,
            )))
        }
        (0x00, USB_REQ_SET_CONFIGURATION) => {
            if setup.w_length != 0 || setup.w_index != 0 || setup.w_value > 255 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let value = setup.w_value as u8;
            if value == 0 || resolved.config(value).is_some() {
                Some(RouteDecision::SetConfiguration { value })
            } else {
                Some(RouteDecision::Ep0(Ep0Action::Stall))
            }
        }
        (0x81, USB_REQ_GET_INTERFACE) => {
            if state.active_config == 0
                || setup.w_length != 1
                || setup.w_value != 0
                || setup.w_index > 255
            {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let iface = setup.w_index as u8;
            if !resolved.has_interface(state.active_config, iface) {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let alt = state.alt_settings.get(&iface).copied().unwrap_or(0);
            Some(RouteDecision::Ep0(complete_static_bytes(
                setup,
                &[alt],
                true,
                true,
                ep0_mps,
            )))
        }
        (0x01, USB_REQ_SET_INTERFACE) => {
            if state.active_config == 0 || setup.w_length != 0 || setup.w_index > 255 || setup.w_value > 255 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let iface = setup.w_index as u8;
            let alt = setup.w_value as u8;
            if resolved.has_interface_alt(state.active_config, iface, alt) {
                Some(RouteDecision::SetInterface {
                    interface: iface,
                    alt_setting: alt,
                })
            } else {
                Some(RouteDecision::Ep0(Ep0Action::Stall))
            }
        }
        (0x80, USB_REQ_GET_STATUS) => {
            if setup.w_length != 2 || setup.w_value != 0 || setup.w_index != 0 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let self_powered = if state.active_config != 0 {
                resolved
                    .config(state.active_config)
                    .is_some_and(|c| c.self_powered)
            } else {
                resolved.configs.first().is_some_and(|c| c.self_powered)
            };
            Some(RouteDecision::Ep0(complete_static_bytes(
                setup,
                &[u8::from(self_powered), 0],
                true,
                true,
                ep0_mps,
            )))
        }
        (0x81, USB_REQ_GET_STATUS) => {
            if state.active_config == 0
                || setup.w_length != 2
                || setup.w_value != 0
                || setup.w_index > 255
            {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            if !resolved.has_interface(state.active_config, setup.w_index as u8) {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            Some(RouteDecision::Ep0(complete_static_bytes(
                setup,
                &[0, 0],
                true,
                true,
                ep0_mps,
            )))
        }
        (0x82, USB_REQ_GET_STATUS) => {
            if setup.w_length != 2 || setup.w_value != 0 || setup.w_index > 255 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let ep_addr = setup.w_index as u8;
            if ep_addr == 0x00 || ep_addr == 0x80 {
                return Some(RouteDecision::Ep0(complete_static_bytes(
                    setup,
                    &[0, 0],
                    true,
                    true,
                    ep0_mps,
                )));
            }
            if !state.is_active_endpoint(ep_addr) {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let halted = u8::from(state.halted_eps.contains(&ep_addr));
            Some(RouteDecision::Ep0(complete_static_bytes(
                setup,
                &[halted, 0],
                true,
                true,
                ep0_mps,
            )))
        }
        (0x02, USB_REQ_CLEAR_FEATURE) => {
            if setup.w_value != USB_FEATURE_ENDPOINT_HALT || setup.w_length != 0 || setup.w_index > 255 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let ep_addr = setup.w_index as u8;
            if !state.is_active_endpoint(ep_addr) {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            if state.wedged_eps.contains(&ep_addr) {
                Some(RouteDecision::Ep0(Ep0Action::ReadOut(0)))
            } else {
                Some(RouteDecision::ClearEndpointHalt { ep_addr })
            }
        }
        (0x02, USB_REQ_SET_FEATURE) => {
            if setup.w_value != USB_FEATURE_ENDPOINT_HALT || setup.w_length != 0 || setup.w_index > 255 {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            let ep_addr = setup.w_index as u8;
            if !state.is_active_endpoint(ep_addr) {
                return Some(RouteDecision::Ep0(Ep0Action::Stall));
            }
            if state.halted_eps.contains(&ep_addr) {
                Some(RouteDecision::Ep0(Ep0Action::ReadOut(0)))
            } else {
                Some(RouteDecision::SetEndpointHalt { ep_addr })
            }
        }
        (0x00 | 0x01, USB_REQ_CLEAR_FEATURE | USB_REQ_SET_FEATURE) => {
            Some(RouteDecision::Ep0(Ep0Action::Stall))
        }
        _ => None,
    }
}

fn lookup_device_descriptor(resolved: &ResolvedDescriptors, setup: SetupPacket) -> Option<&[u8]> {
    let desc_type = setup.descriptor_type();
    let desc_index = setup.descriptor_index();
    let lang_id = setup.w_index;

    if let Some(bytes) = resolved
        .extra_descriptors
        .get(&(desc_type, desc_index, lang_id))
    {
        return Some(bytes.as_slice());
    }
    if lang_id != 0
        && let Some(bytes) = resolved.extra_descriptors.get(&(desc_type, desc_index, 0))
    {
        return Some(bytes.as_slice());
    }

    match desc_type {
        USB_DT_DEVICE if desc_index == 0 => Some(resolved.device.as_slice()),
        USB_DT_CONFIGURATION => resolved
            .configs
            .get(usize::from(desc_index))
            .map(|c| c.bytes.as_slice()),
        USB_DT_STRING => {
            if desc_index == 0 {
                resolved.strings.get(&(0, 0)).map(Vec::as_slice)
            } else {
                resolved
                    .strings
                    .get(&(lang_id, desc_index))
                    .or_else(|| {
                        (resolved.lang_id != 0)
                            .then(|| resolved.strings.get(&(resolved.lang_id, desc_index)))
                            .flatten()
                    })
                    .map(Vec::as_slice)
            }
        }
        _ => None,
    }
}

fn lookup_interface_descriptor<'a>(
    resolved: &'a ResolvedDescriptors,
    state: &RouterState,
    setup: SetupPacket,
) -> Option<&'a [u8]> {
    if state.active_config == 0 || setup.w_index > 255 {
        return None;
    }
    let iface = setup.w_index as u8;
    let alt = state.alt_settings.get(&iface).copied().unwrap_or(0);
    let desc_type = setup.descriptor_type();
    let desc_index = setup.descriptor_index();

    if let Some(bytes) = resolved
        .interface_descriptors
        .get(&(state.active_config, iface, alt, desc_type, desc_index))
    {
        return Some(bytes.as_slice());
    }
    if alt != 0 {
        return resolved
            .interface_descriptors
            .get(&(state.active_config, iface, 0, desc_type, desc_index))
            .map(Vec::as_slice);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::{ResolvedConfig, ResolvedEndpointPlan};
    use fake_usbd_protocol::{
        DescriptorSpec, DeviceDescriptorInput, DisconnectPolicy, EpTransfer, HexBytes,
        SetupMatcher, StaticBytes, StringsSpec, UsbSpeed, USB_DT_HID_REPORT,
    };

    fn make_resolved(
        ep0_max_packet_size: usize,
        self_powered: bool,
    ) -> ResolvedDescriptors {
        let mut strings = BTreeMap::new();
        strings.insert((0, 0), vec![4, 3, 0x09, 0x04]);
        strings.insert((0x0409, 1), vec![6, 3, b'H', 0, b'i', 0]);

        let mut interface_descriptors = BTreeMap::new();
        // Exact 64-byte report descriptor to exercise ZLP on HS EP0.
        interface_descriptors.insert((1, 0, 0, USB_DT_HID_REPORT, 0), vec![0xAA; 64]);
        interface_descriptors.insert((1, 0, 0, USB_DT_HID_REPORT, 1), vec![0xCC; 4]);
        interface_descriptors.insert((1, 0, 1, USB_DT_HID_REPORT, 0), vec![0xBB; 10]);

        let mut extra_descriptors = BTreeMap::new();
        extra_descriptors.insert((USB_DT_STRING, 1, 0x040C), vec![4, 3, b'F', 0]);
        extra_descriptors.insert((0x0F, 0, 0), vec![5, 0x0F, 5, 0, 0]);

        let ep1_alt0 = ResolvedEndpointPlan {
            ep_addr: 0x81,
            config_value: 1,
            interface: 0,
            alt_setting: 0,
            transfer: EpTransfer::Interrupt,
            max_packet_size: 8,
            interval: 7,
            desc_9b: [7, 5, 0x81, 3, 8, 0, 7, 0, 0],
            assigned_slot: 0,
            hw_name: "ep1in".to_owned(),
        };
        let ep2_alt1 = ResolvedEndpointPlan {
            ep_addr: 0x02,
            config_value: 1,
            interface: 0,
            alt_setting: 1,
            transfer: EpTransfer::Bulk,
            max_packet_size: 512,
            interval: 0,
            desc_9b: [7, 5, 0x02, 2, 0, 2, 0, 0, 0],
            assigned_slot: 1,
            hw_name: "ep2out".to_owned(),
        };

        ResolvedDescriptors {
            device: vec![18, 1, 0, 2, 0, 0, 0, 64, 0x09, 0x12, 1, 0, 0, 1, 1, 0, 0, 1],
            ep0_max_packet_size,
            lang_id: 0x0409,
            configs: vec![ResolvedConfig {
                config_value: 1,
                bytes: vec![9, 2, 9, 0, 1, 1, 0, if self_powered { 0xC0 } else { 0x80 }, 50],
                max_power_ma: 100,
                self_powered,
                interfaces: vec![(0, 0), (0, 1)],
                endpoints: vec![ep1_alt0, ep2_alt1],
            }],
            strings,
            interface_descriptors,
            extra_descriptors,
        }
    }

    fn base_profile(rules: Vec<ControlRule>, default_unmatched: ControlAction) -> DeviceProfile {
        let mut initial_buffers = BTreeMap::new();
        initial_buffers.insert("seeded".to_owned(), HexBytes(vec![0x11, 0x22]));
        DeviceProfile {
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
                    manufacturer_index: 1,
                    product_index: 0,
                    serial_index: 0,
                    num_configurations: None,
                },
                configs: vec![],
                strings: StringsSpec::default(),
                extra_descriptors: vec![],
            },
            control_rules: rules,
            default_unmatched,
            initial_buffers,
        }
    }

    fn setup(bm: u8, req: u8, w_value: u16, w_index: u16, w_length: u16) -> SetupPacket {
        SetupPacket {
            bm_request_type: bm,
            b_request: req,
            w_value,
            w_index,
            w_length,
        }
    }

    #[test]
    fn static_bytes_matrix_covers_truncation_zlp_and_zero_mps() {
        let in_pkt = setup(0xC0, 0x01, 0, 0, 128);
        let payload64 = vec![0x5A; 64];

        // Exact multiple shorter than wLength emits ZLP.
        assert_eq!(
            complete_static_bytes(in_pkt, &payload64, true, true, 64),
            Ep0Action::WriteIn {
                data: payload64.clone(),
                zero: true
            }
        );

        // Post-truncation length equal to wLength does not emit ZLP.
        let in_64 = setup(0xC0, 0x01, 0, 0, 64);
        assert_eq!(
            complete_static_bytes(in_64, &[0x5A; 100], true, true, 64),
            Ep0Action::WriteIn {
                data: payload64.clone(),
                zero: false
            }
        );

        // auto_zlp=false suppresses ZLP.
        assert_eq!(
            complete_static_bytes(in_pkt, &payload64, true, false, 64),
            Ep0Action::WriteIn {
                data: payload64.clone(),
                zero: false
            }
        );

        // SuperSpeed 512-byte ZLP.
        let in_1024 = setup(0xC0, 0x01, 0, 0, 1024);
        let payload512 = vec![0x01; 512];
        assert_eq!(
            complete_static_bytes(in_1024, &payload512, true, true, 512),
            Ep0Action::WriteIn {
                data: payload512,
                zero: true
            }
        );

        // Zero ep0_max_packet_size guard avoids divide-by-zero and disables ZLP.
        assert_eq!(
            complete_static_bytes(in_pkt, &payload64, true, true, 0),
            Ep0Action::WriteIn {
                data: payload64,
                zero: false
            }
        );

        // truncate=false preserves full payload.
        let in_4 = setup(0xC0, 0x01, 0, 0, 4);
        assert_eq!(
            complete_static_bytes(in_4, &[1, 2, 3, 4, 5], false, true, 64),
            Ep0Action::WriteIn {
                data: vec![1, 2, 3, 4, 5],
                zero: false
            }
        );

        // wLength == 0: empty acks, non-empty stalls.
        assert_eq!(
            complete_static_bytes(setup(0x40, 0x01, 0, 0, 0), &[], true, true, 64),
            Ep0Action::ReadOut(0)
        );
        assert_eq!(
            complete_static_bytes(setup(0xC0, 0x01, 0, 0, 0), &[1], true, true, 64),
            Ep0Action::Stall
        );

        // OUT wLength > 0 stalls.
        assert_eq!(
            complete_static_bytes(setup(0x40, 0x01, 0, 0, 4), &[], true, true, 64),
            Ep0Action::Stall
        );
    }

    #[test]
    fn action_and_fallback_3x4_matrix_matches_spec() {
        let rules = vec![
            ControlRule {
                name: Some("ack".to_owned()),
                matcher: SetupMatcher {
                    b_request: Some(0x10),
                    ..Default::default()
                },
                action: ControlAction::Ack,
            },
            ControlRule {
                name: Some("buf".to_owned()),
                matcher: SetupMatcher {
                    b_request: Some(0x11),
                    ..Default::default()
                },
                action: ControlAction::Buffer {
                    buffer_id: "seeded".to_owned(),
                    notify_on_write: true,
                },
            },
            ControlRule {
                name: Some("empty_buf".to_owned()),
                matcher: SetupMatcher {
                    b_request: Some(0x12),
                    ..Default::default()
                },
                action: ControlAction::Buffer {
                    buffer_id: "empty".to_owned(),
                    notify_on_write: false,
                },
            },
            ControlRule {
                name: Some("fwd".to_owned()),
                matcher: SetupMatcher {
                    b_request: Some(0x13),
                    ..Default::default()
                },
                action: ControlAction::Forward {
                    timeout_ms: 250,
                    fallback: FallbackAction::StaticBytes(StaticBytes {
                        bytes: HexBytes(vec![0xDE, 0xAD]),
                        truncate: true,
                        auto_zlp: false,
                    }),
                },
            },
        ];
        let state = RouterState::new(&base_profile(rules, ControlAction::Stall));

        // Ack 3x4
        assert_eq!(
            decide(setup(0xC0, 0x10, 0, 0, 8), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![],
                zero: false
            })
        );
        assert_eq!(
            decide(setup(0x40, 0x10, 0, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );
        assert_eq!(
            decide(setup(0x40, 0x10, 0, 0, 4096), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(4096))
        );
        assert_eq!(
            decide(setup(0x40, 0x10, 0, 0, 4097), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // Buffer 3x4
        assert_eq!(
            decide(setup(0xC0, 0x11, 0, 0, 8), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![0x11, 0x22],
                zero: false
            })
        );
        assert_eq!(
            decide(setup(0xC0, 0x11, 0, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
        assert_eq!(
            decide(setup(0xC0, 0x12, 0, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );
        assert_eq!(
            decide(setup(0x40, 0x11, 0, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );
        assert_eq!(
            decide(setup(0x40, 0x11, 0, 0, 16), &state),
            RouteDecision::Ep0(Ep0Action::ReadOutAndStoreBuffer {
                len: 16,
                buffer_id: "seeded".to_owned(),
                notify_on_write: true,
            })
        );
        assert_eq!(
            decide(setup(0x40, 0x11, 0, 0, 4097), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // Forward 3x4
        let fwd_out = setup(0x40, 0x13, 0, 0, 32);
        assert_eq!(
            decide(fwd_out, &state),
            RouteDecision::Ep0(Ep0Action::ReadOutAndNotify {
                len: 32,
                setup: fwd_out,
            })
        );
        assert_eq!(
            decide(setup(0x40, 0x13, 0, 0, 4097), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
        let fwd_in = setup(0xC0, 0x13, 0, 0, 4);
        assert_eq!(
            decide(fwd_in, &state),
            RouteDecision::Ep0(Ep0Action::Forward {
                setup: fwd_in,
                timeout_ms: 250,
                fallback: FallbackAction::StaticBytes(StaticBytes {
                    bytes: HexBytes(vec![0xDE, 0xAD]),
                    truncate: true,
                    auto_zlp: false,
                }),
            })
        );
        let fwd_zero = setup(0x40, 0x13, 0, 0, 0);
        assert!(matches!(
            decide(fwd_zero, &state),
            RouteDecision::Ep0(Ep0Action::Forward { timeout_ms: 250, .. })
        ));

        // resolve_fallback reuses the same matrix.
        assert_eq!(
            resolve_fallback(setup(0xC0, 0x13, 0, 0, 8), &FallbackAction::Ack, 64),
            Ep0Action::WriteIn {
                data: vec![],
                zero: false
            }
        );
        assert_eq!(
            resolve_fallback(setup(0x40, 0x13, 0, 0, 4097), &FallbackAction::Ack, 64),
            Ep0Action::Stall
        );
        assert_eq!(
            resolve_fallback(
                setup(0xC0, 0x13, 0, 0, 1),
                &FallbackAction::StaticBytes(StaticBytes {
                    bytes: HexBytes(vec![0xAB, 0xCD]),
                    truncate: true,
                    auto_zlp: true,
                }),
                64
            ),
            Ep0Action::WriteIn {
                data: vec![0xAB],
                zero: false
            }
        );
        assert_eq!(
            resolve_fallback(setup(0xC0, 0x13, 0, 0, 8), &FallbackAction::Stall, 64),
            Ep0Action::Stall
        );
    }

    #[test]
    fn standard_handlers_respect_resolved_none_descriptors_and_precedence() {
        let mut state = RouterState::new(&base_profile(vec![], ControlAction::Ack));

        // With resolved == None, standard requests stall instead of falling through to Ack.
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_DESCRIPTOR, 0x0100, 0, 18), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        state.set_resolved(Some(make_resolved(64, true)));

        // SET_ADDRESS
        assert_eq!(
            decide(setup(0x00, USB_REQ_SET_ADDRESS, 5, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );
        assert_eq!(
            decide(setup(0x00, USB_REQ_SET_ADDRESS, 128, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // extra_descriptors overrides string 1 for lang 0x040C and serves BOS (0x0F) via lang fallback 0.
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_DESCRIPTOR, 0x0301, 0x040C, 16), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![4, 3, b'F', 0],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_DESCRIPTOR, 0x0F00, 0x0409, 16), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![5, 0x0F, 5, 0, 0],
                zero: false,
            })
        );

        // String index 0 ignores wIndex; non-zero falls back to resolved.lang_id.
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_DESCRIPTOR, 0x0300, 0x1234, 4), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![4, 3, 0x09, 0x04],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_DESCRIPTOR, 0x0301, 0x0407, 16), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![6, 3, b'H', 0, b'i', 0],
                zero: false,
            })
        );

        // GET_STATUS at active_config == 0: Device uses configs.first(), EP0 returns 0x0000, non-EP0 stalls.
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_STATUS, 0, 0, 2), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![1, 0],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x82, USB_REQ_GET_STATUS, 0, 0x80, 2), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![0, 0],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x82, USB_REQ_GET_STATUS, 0, 0x81, 2), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // Missing 0x81 descriptor and malformed standard request stall without hitting default Ack.
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_DESCRIPTOR, 0x2200, 0, 64), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
        assert_eq!(
            decide(setup(0x80, USB_REQ_GET_CONFIGURATION, 1, 0, 1), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
        assert_eq!(
            decide(setup(0x00, USB_REQ_SET_CONFIGURATION, 99, 0, 0), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
        assert_eq!(
            decide(setup(0x02, USB_REQ_SET_FEATURE, 1, 0x81, 0), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // Control rule overrides standard handler (skipping SetConfiguration side effect).
        let override_rule = ControlRule {
            name: Some("intercept_set_cfg".to_owned()),
            matcher: SetupMatcher {
                bm_request_type: Some(0x00),
                b_request: Some(USB_REQ_SET_CONFIGURATION),
                ..Default::default()
            },
            action: ControlAction::Stall,
        };
        let mut overridden = RouterState::new(&base_profile(vec![override_rule], ControlAction::Ack));
        overridden.set_resolved(Some(make_resolved(64, false)));
        assert_eq!(
            decide(setup(0x00, USB_REQ_SET_CONFIGURATION, 1, 0, 0), &overridden),
            RouteDecision::Ep0(Ep0Action::Stall)
        );
    }

    #[test]
    fn config_interface_halt_wedge_and_reset_commits_work_without_mutating_in_decide() {
        let mut state = RouterState::new(&base_profile(vec![], ControlAction::Stall));
        state.set_resolved(Some(make_resolved(64, false)));

        // decide() returns SetConfiguration without mutating state.
        assert_eq!(
            decide(setup(0x00, USB_REQ_SET_CONFIGURATION, 1, 0, 0), &state),
            RouteDecision::SetConfiguration { value: 1 }
        );
        assert_eq!(state.active_config(), 0);

        state.apply_set_configuration(1);
        assert_eq!(state.active_config(), 1);
        assert_eq!(state.alt_settings().get(&0), Some(&0));

        // 0x81 HID Report descriptor (64 B) with wLength 128 gets auto_zlp = true.
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_DESCRIPTOR, 0x2200, 0, 128), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![0xAA; 64],
                zero: true,
            })
        );
        // Missing 0x81 index stalls immediately.
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_DESCRIPTOR, 0x2205, 0, 64), &state),
            RouteDecision::Ep0(Ep0Action::Stall)
        );

        // CLEAR_FEATURE on active non-halted EP still returns ClearEndpointHalt.
        assert_eq!(
            decide(setup(0x02, USB_REQ_CLEAR_FEATURE, 0, 0x81, 0), &state),
            RouteDecision::ClearEndpointHalt { ep_addr: 0x81 }
        );
        // SET_FEATURE returns SetEndpointHalt, then ACKs once halted.
        assert_eq!(
            decide(setup(0x02, USB_REQ_SET_FEATURE, 0, 0x81, 0), &state),
            RouteDecision::SetEndpointHalt { ep_addr: 0x81 }
        );
        state.apply_set_halt(0x81, true);
        assert_eq!(
            decide(setup(0x82, USB_REQ_GET_STATUS, 0, 0x81, 2), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![1, 0],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x02, USB_REQ_SET_FEATURE, 0, 0x81, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );

        // Wedged EP ACKs CLEAR_FEATURE without clearing halt.
        state.apply_set_wedge(0x81);
        assert_eq!(
            decide(setup(0x02, USB_REQ_CLEAR_FEATURE, 0, 0x81, 0), &state),
            RouteDecision::Ep0(Ep0Action::ReadOut(0))
        );
        let snap = state.snapshot_endpoints();
        let ep1 = snap.iter().find(|e| e.ep_addr == 0x81).unwrap();
        let ep2 = snap.iter().find(|e| e.ep_addr == 0x02).unwrap();
        assert!(ep1.halted && ep1.wedged);
        assert!(!ep2.halted && !ep2.wedged);

        // SET_INTERFACE swaps active alt, clears halt/wedge for interface endpoints.
        assert_eq!(
            decide(setup(0x01, USB_REQ_SET_INTERFACE, 1, 0, 0), &state),
            RouteDecision::SetInterface {
                interface: 0,
                alt_setting: 1,
            }
        );
        state.apply_set_interface(0, 1);
        assert!(state.halted_eps().is_empty());
        assert!(state.wedged_eps().is_empty());
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_INTERFACE, 0, 0, 1), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![1],
                zero: false,
            })
        );
        // Alt 1 descriptor hit; missing descriptor index 1 on alt 1 falls back to alt 0.
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_DESCRIPTOR, 0x2200, 0, 16), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![0xBB; 10],
                zero: false,
            })
        );
        assert_eq!(
            decide(setup(0x81, USB_REQ_GET_DESCRIPTOR, 0x2201, 0, 16), &state),
            RouteDecision::Ep0(Ep0Action::WriteIn {
                data: vec![0xCC; 4],
                zero: false,
            })
        );
        // Ep 0x81 (alt 0) is no longer active; ep 0x02 (alt 1) is active.
        assert!(!state.is_active_endpoint(0x81));
        assert!(state.is_active_endpoint(0x02));

        // Reset preserves resolved descriptors while clearing config/alt/halts/wedges.
        state.apply_reset_or_disconnect();
        assert!(state.resolved().is_some());
        assert_eq!(state.active_config(), 0);
        assert!(state.alt_settings().is_empty());
        assert_eq!(state.snapshot_endpoints().len(), 2);
    }

    #[test]
    fn buffer_updates_and_commits_validate_existence_and_size() {
        let mut state = RouterState::new(&base_profile(
            vec![ControlRule {
                name: None,
                matcher: SetupMatcher::default(),
                action: ControlAction::Buffer {
                    buffer_id: "rule_buf".to_owned(),
                    notify_on_write: false,
                },
            }],
            ControlAction::Buffer {
                buffer_id: "default_buf".to_owned(),
                notify_on_write: false,
            },
        ));

        assert_eq!(state.buffers().get("rule_buf"), Some(&Vec::new()));
        assert_eq!(state.buffers().get("default_buf"), Some(&Vec::new()));
        assert_eq!(state.buffers().get("seeded"), Some(&vec![0x11, 0x22]));

        assert_eq!(
            state.update_buffer("missing", vec![1]),
            Err(ErrorCode::UnknownBuffer)
        );
        assert_eq!(
            state.update_buffer("rule_buf", vec![0; MAX_BUFFER_BYTES + 1]),
            Err(ErrorCode::PayloadTooLarge)
        );
        assert_eq!(state.update_buffer("rule_buf", vec![9, 8]), Ok(()));
        assert_eq!(state.buffers().get("rule_buf"), Some(&vec![9, 8]));

        state.commit_buffer_write("default_buf", vec![3, 4]);
        assert_eq!(state.buffers().get("default_buf"), Some(&vec![3, 4]));
        // Unknown buffer ID is ignored on commit.
        state.commit_buffer_write("unknown", vec![5]);
        assert!(!state.buffers().contains_key("unknown"));
    }
}
