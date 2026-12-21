use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use fake_usbd_protocol::{
    CompiledDescriptors, CompiledEndpoint, EndpointAddressSpec, EpDir, EpTransfer,
    ResolvedEndpoint, USB_DIR_IN, USB_DIR_OUT,
};
use thiserror::Error;

use crate::backend::{EpCaps, EpInfo};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedEndpointPlan {
    pub ep_addr: u8,
    pub config_value: u8,
    pub interface: u8,
    pub alt_setting: u8,
    pub transfer: EpTransfer,
    pub max_packet_size: u16,
    pub interval: u8,
    pub desc_9b: [u8; 9],
    pub assigned_slot: usize,
    pub hw_name: String,
}

impl ResolvedEndpointPlan {
    pub fn to_resolved_endpoint(&self, halted: bool, wedged: bool) -> ResolvedEndpoint {
        ResolvedEndpoint {
            ep_addr: self.ep_addr,
            config_value: self.config_value,
            interface: self.interface,
            alt_setting: self.alt_setting,
            transfer: self.transfer,
            max_packet_size: self.max_packet_size,
            hw_name: self.hw_name.clone(),
            halted,
            wedged,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub config_value: u8,
    pub bytes: Vec<u8>,
    pub max_power_ma: u16,
    pub self_powered: bool,
    pub interfaces: Vec<(u8, u8)>,
    pub endpoints: Vec<ResolvedEndpointPlan>,
}

impl ResolvedConfig {
    pub fn distinct_interfaces(&self) -> Vec<u8> {
        let set: BTreeSet<u8> = self.interfaces.iter().map(|(iface, _)| *iface).collect();
        set.into_iter().collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedDescriptors {
    pub device: Vec<u8>,
    pub ep0_max_packet_size: usize,
    pub lang_id: u16,
    pub configs: Vec<ResolvedConfig>,
    pub strings: BTreeMap<(u16, u8), Vec<u8>>,
    pub interface_descriptors: BTreeMap<(u8, u8, u8, u8, u8), Vec<u8>>,
    pub extra_descriptors: BTreeMap<(u8, u8, u16), Vec<u8>>,
}

impl ResolvedDescriptors {
    pub fn config(&self, config_value: u8) -> Option<&ResolvedConfig> {
        self.configs
            .iter()
            .find(|cfg| cfg.config_value == config_value)
    }

    pub fn has_interface(&self, config_value: u8, interface: u8) -> bool {
        self.config(config_value).is_some_and(|cfg| {
            cfg.interfaces.iter().any(|(iface, _)| *iface == interface)
        })
    }

    pub fn has_interface_alt(&self, config_value: u8, interface: u8, alt_setting: u8) -> bool {
        self.config(config_value).is_some_and(|cfg| {
            cfg.interfaces
                .iter()
                .any(|(iface, alt)| *iface == interface && *alt == alt_setting)
        })
    }

    pub fn all_endpoints(&self) -> impl Iterator<Item = &ResolvedEndpointPlan> {
        self.configs.iter().flat_map(|cfg| cfg.endpoints.iter())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AllocationError {
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: endpoint 0x{ep_addr:02x} has zero base wMaxPacketSize"
    )]
    ZeroBaseMaxPacket {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        ep_addr: u8,
    },
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: endpoint 0x{ep_addr:02x} conflicts with interface {owner_interface}"
    )]
    AddressOwnedByOtherInterface {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        ep_addr: u8,
        owner_interface: u8,
    },
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: duplicate endpoint 0x{ep_addr:02x} within same alt setting"
    )]
    DuplicateAddressInAlt {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        ep_addr: u8,
    },
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: no compatible hardware endpoint for {description}"
    )]
    NoMatchingSlot {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        description: String,
    },
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: no available endpoint number for auto {dir:?} endpoint"
    )]
    NoAvailableEndpointNumber {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        dir: EpDir,
    },
    #[error(
        "config {config_value} interface {interface} alt {alt_setting}: patch offset {offset} out of bounds for config bytes length {len}"
    )]
    PatchOffsetOutOfBounds {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        offset: usize,
        len: usize,
    },
    #[error(
        "config {config_value}: kernel first-fit simulation failed for {context} at endpoint 0x{ep_addr:02x}"
    )]
    FirstFitSimulationFailed {
        config_value: u8,
        context: String,
        ep_addr: u8,
    },
}

/// Allocates hardware endpoint slots and auto-assigned endpoint addresses for
/// every configuration in `compiled`, then verifies each configuration against
/// kernel linear first-fit matching order.
pub fn allocate(
    compiled: &CompiledDescriptors,
    eps_info: &[EpInfo],
) -> Result<ResolvedDescriptors, AllocationError> {
    let fixed_hw_nums: BTreeSet<u8> = eps_info.iter().filter_map(|ep| ep.ep_num).collect();
    let mut configs = Vec::with_capacity(compiled.configs.len());

    for cfg in &compiled.configs {
        let mut config_bytes = cfg.bytes.clone();
        let mut slot_owner: Vec<Option<u8>> = vec![None; eps_info.len()];
        let mut addr_owner: BTreeMap<u8, u8> = BTreeMap::new();
        let mut alt_used_slots: BTreeMap<(u8, u8), BTreeSet<usize>> = BTreeMap::new();
        let mut alt_used_addrs: BTreeMap<(u8, u8), BTreeSet<u8>> = BTreeMap::new();
        let mut resolved_by_idx: Vec<Option<ResolvedEndpointPlan>> = vec![None; cfg.endpoints.len()];

        // Step 1: Reserve and claim slots for all Fixed endpoints first.
        let mut fixed_indices: Vec<usize> = cfg
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(idx, ep)| match ep.address {
                EndpointAddressSpec::Fixed { .. } => Some(idx),
                EndpointAddressSpec::Auto { .. } => None,
            })
            .collect();
        sort_endpoint_indices(&mut fixed_indices, &cfg.endpoints);

        for idx in fixed_indices {
            let ep = &cfg.endpoints[idx];
            let EndpointAddressSpec::Fixed { ep_addr } = ep.address else {
                unreachable!("filtered to fixed endpoints");
            };
            let ep_num = ep_addr & 0x0F;
            let dir = EpDir::from_addr(ep_addr);
            let base = base_max_packet(ep.max_packet_size);
            if base == 0 {
                return Err(AllocationError::ZeroBaseMaxPacket {
                    config_value: cfg.config_value,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    ep_addr,
                });
            }

            let alt_key = (ep.interface, ep.alt_setting);
            if let Some(&owner) = addr_owner.get(&ep_addr)
                && owner != ep.interface
            {
                return Err(AllocationError::AddressOwnedByOtherInterface {
                    config_value: cfg.config_value,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    ep_addr,
                    owner_interface: owner,
                });
            }
            if alt_used_addrs
                .get(&alt_key)
                .is_some_and(|set| set.contains(&ep_addr))
            {
                return Err(AllocationError::DuplicateAddressInAlt {
                    config_value: cfg.config_value,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    ep_addr,
                });
            }

            let chosen_slot = select_fixed_slot(
                eps_info,
                &slot_owner,
                alt_used_slots.get(&alt_key),
                ep.interface,
                ep_num,
                dir,
                ep.transfer,
                base,
            )
            .ok_or_else(|| AllocationError::NoMatchingSlot {
                config_value: cfg.config_value,
                interface: ep.interface,
                alt_setting: ep.alt_setting,
                description: format!("fixed 0x{ep_addr:02x} {:?} base={base}", ep.transfer),
            })?;

            slot_owner[chosen_slot] = Some(ep.interface);
            addr_owner.insert(ep_addr, ep.interface);
            alt_used_slots.entry(alt_key).or_default().insert(chosen_slot);
            alt_used_addrs.entry(alt_key).or_default().insert(ep_addr);

            let mut desc_9b = ep.desc_9b;
            desc_9b[2] = ep_addr;
            resolved_by_idx[idx] = Some(ResolvedEndpointPlan {
                ep_addr,
                config_value: cfg.config_value,
                interface: ep.interface,
                alt_setting: ep.alt_setting,
                transfer: ep.transfer,
                max_packet_size: ep.max_packet_size,
                interval: ep.interval,
                desc_9b,
                assigned_slot: chosen_slot,
                hw_name: eps_info[chosen_slot].name.clone(),
            });
        }

        // Step 2: Allocate Auto endpoints in descending base size order (Bulk before Interrupt).
        let mut auto_indices: Vec<usize> = cfg
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(idx, ep)| match ep.address {
                EndpointAddressSpec::Auto { .. } => Some(idx),
                EndpointAddressSpec::Fixed { .. } => None,
            })
            .collect();
        sort_endpoint_indices(&mut auto_indices, &cfg.endpoints);

        for idx in auto_indices {
            let ep = &cfg.endpoints[idx];
            let EndpointAddressSpec::Auto { dir } = ep.address else {
                unreachable!("filtered to auto endpoints");
            };
            let base = base_max_packet(ep.max_packet_size);
            if base == 0 {
                return Err(AllocationError::ZeroBaseMaxPacket {
                    config_value: cfg.config_value,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    ep_addr: dir_bit(dir),
                });
            }

            let alt_key = (ep.interface, ep.alt_setting);
            let chosen_slot = select_auto_slot(
                eps_info,
                &slot_owner,
                &addr_owner,
                alt_used_slots.get(&alt_key),
                alt_used_addrs.get(&alt_key),
                ep.interface,
                dir,
                ep.transfer,
                base,
            )
            .ok_or_else(|| AllocationError::NoMatchingSlot {
                config_value: cfg.config_value,
                interface: ep.interface,
                alt_setting: ep.alt_setting,
                description: format!("auto {dir:?} {:?} base={base}", ep.transfer),
            })?;

            let ep_num = match eps_info[chosen_slot].ep_num {
                Some(num) => num,
                None => choose_ep_num_for_any_slot(
                    &fixed_hw_nums,
                    &addr_owner,
                    alt_used_addrs.get(&alt_key),
                    ep.interface,
                    dir,
                )
                .ok_or(AllocationError::NoAvailableEndpointNumber {
                    config_value: cfg.config_value,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    dir,
                })?,
            };
            let ep_addr = dir_bit(dir) | ep_num;

            if let Some(offset) = ep.addr_patch_offset {
                let Some(byte) = config_bytes.get_mut(offset) else {
                    return Err(AllocationError::PatchOffsetOutOfBounds {
                        config_value: cfg.config_value,
                        interface: ep.interface,
                        alt_setting: ep.alt_setting,
                        offset,
                        len: config_bytes.len(),
                    });
                };
                *byte = ep_addr;
            }

            slot_owner[chosen_slot] = Some(ep.interface);
            addr_owner.insert(ep_addr, ep.interface);
            alt_used_slots.entry(alt_key).or_default().insert(chosen_slot);
            alt_used_addrs.entry(alt_key).or_default().insert(ep_addr);

            let mut desc_9b = ep.desc_9b;
            desc_9b[2] = ep_addr;
            resolved_by_idx[idx] = Some(ResolvedEndpointPlan {
                ep_addr,
                config_value: cfg.config_value,
                interface: ep.interface,
                alt_setting: ep.alt_setting,
                transfer: ep.transfer,
                max_packet_size: ep.max_packet_size,
                interval: ep.interval,
                desc_9b,
                assigned_slot: chosen_slot,
                hw_name: eps_info[chosen_slot].name.clone(),
            });
        }

        let resolved_eps: Vec<ResolvedEndpointPlan> = resolved_by_idx
            .into_iter()
            .map(|entry| entry.expect("every endpoint was resolved"))
            .collect();

        // Step 3: Polynomial first-fit simulation pass in assigned_slot ascending order.
        verify_first_fit_config(cfg.config_value, &cfg.interfaces, &resolved_eps, eps_info)?;

        configs.push(ResolvedConfig {
            config_value: cfg.config_value,
            bytes: config_bytes,
            max_power_ma: cfg.max_power_ma,
            self_powered: cfg.self_powered,
            interfaces: cfg.interfaces.clone(),
            endpoints: resolved_eps,
        });
    }

    Ok(ResolvedDescriptors {
        device: compiled.device.clone(),
        ep0_max_packet_size: compiled.ep0_max_packet_size,
        lang_id: compiled.lang_id,
        configs,
        strings: compiled.strings.clone(),
        interface_descriptors: compiled.interface_descriptors.clone(),
        extra_descriptors: compiled.extra_descriptors.clone(),
    })
}

/// Returns endpoint references ordered by `assigned_slot` ascending to match
/// `raw_gadget.c`'s linear `ep_enable` scan order.
pub fn sort_endpoints_for_enable(eps: &[ResolvedEndpointPlan]) -> Vec<&ResolvedEndpointPlan> {
    let mut sorted: Vec<&ResolvedEndpointPlan> = eps.iter().collect();
    sorted.sort_by_key(|ep| ep.assigned_slot);
    sorted
}

fn base_max_packet(w_max_packet_size: u16) -> u16 {
    w_max_packet_size & 0x07FF
}

fn dir_bit(dir: EpDir) -> u8 {
    if dir.is_in() { USB_DIR_IN } else { USB_DIR_OUT }
}

fn transfer_priority(transfer: EpTransfer) -> u8 {
    match transfer {
        EpTransfer::Bulk => 0,
        EpTransfer::Interrupt => 1,
    }
}

fn sort_endpoint_indices(indices: &mut [usize], endpoints: &[CompiledEndpoint]) {
    indices.sort_by_key(|&idx| {
        let ep = &endpoints[idx];
        (
            Reverse(base_max_packet(ep.max_packet_size)),
            transfer_priority(ep.transfer),
            ep.interface,
            ep.alt_setting,
            idx,
        )
    });
}

fn ep_matches_caps(transfer: EpTransfer, dir: EpDir, caps: EpCaps) -> bool {
    let dir_ok = if dir.is_in() {
        caps.dir_in
    } else {
        caps.dir_out
    };
    if !dir_ok {
        return false;
    }
    match transfer {
        EpTransfer::Bulk => caps.type_bulk,
        EpTransfer::Interrupt => caps.type_int || caps.type_bulk,
    }
}

fn slot_matches_ep(
    slot: &EpInfo,
    req_ep_num: Option<u8>,
    dir: EpDir,
    transfer: EpTransfer,
    base_mps: u16,
) -> bool {
    if !ep_matches_caps(transfer, dir, slot.caps) {
        return false;
    }
    if slot.limits.maxpacket_limit < base_mps {
        return false;
    }
    match (slot.ep_num, req_ep_num) {
        (None, _) => true,
        (Some(slot_num), Some(req_num)) => slot_num == req_num,
        (Some(_), None) => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn select_fixed_slot(
    eps_info: &[EpInfo],
    slot_owner: &[Option<u8>],
    alt_used_slots: Option<&BTreeSet<usize>>,
    interface: u8,
    ep_num: u8,
    dir: EpDir,
    transfer: EpTransfer,
    base_mps: u16,
) -> Option<usize> {
    eps_info
        .iter()
        .enumerate()
        .filter(|(slot_idx, slot)| {
            let owner_ok = match slot_owner[*slot_idx] {
                None => true,
                Some(owner) => owner == interface,
            };
            let not_used_in_alt = alt_used_slots.is_none_or(|used| !used.contains(slot_idx));
            owner_ok
                && not_used_in_alt
                && slot_matches_ep(slot, Some(ep_num), dir, transfer, base_mps)
        })
        .min_by_key(|(slot_idx, slot)| {
            let exact_rank = u8::from(slot.ep_num.is_none());
            let reuse_rank = u8::from(slot_owner[*slot_idx].is_none());
            let bidir_rank = u8::from(slot.caps.dir_in && slot.caps.dir_out);
            let dual_type_rank = u8::from(slot.caps.type_int && slot.caps.type_bulk);
            (
                exact_rank,
                reuse_rank,
                bidir_rank,
                dual_type_rank,
                slot.limits.maxpacket_limit,
                *slot_idx,
            )
        })
        .map(|(slot_idx, _)| slot_idx)
}

#[allow(clippy::too_many_arguments)]
fn select_auto_slot(
    eps_info: &[EpInfo],
    slot_owner: &[Option<u8>],
    addr_owner: &BTreeMap<u8, u8>,
    alt_used_slots: Option<&BTreeSet<usize>>,
    alt_used_addrs: Option<&BTreeSet<u8>>,
    interface: u8,
    dir: EpDir,
    transfer: EpTransfer,
    base_mps: u16,
) -> Option<usize> {
    eps_info
        .iter()
        .enumerate()
        .filter(|(slot_idx, slot)| {
            let owner_ok = match slot_owner[*slot_idx] {
                None => true,
                Some(owner) => owner == interface,
            };
            let not_used_in_alt = alt_used_slots.is_none_or(|used| !used.contains(slot_idx));
            let addr_ok = match slot.ep_num {
                None => true,
                Some(num) => {
                    let ep_addr = dir_bit(dir) | num;
                    let owner_matches = addr_owner
                        .get(&ep_addr)
                        .is_none_or(|&owner| owner == interface);
                    let unused_in_alt =
                        alt_used_addrs.is_none_or(|used| !used.contains(&ep_addr));
                    owner_matches && unused_in_alt
                }
            };
            owner_ok
                && not_used_in_alt
                && addr_ok
                && slot_matches_ep(slot, None, dir, transfer, base_mps)
        })
        .min_by_key(|(slot_idx, slot)| {
            let reuse_rank = u8::from(slot_owner[*slot_idx].is_none());
            let bidir_rank = u8::from(slot.caps.dir_in && slot.caps.dir_out);
            let fixed_num_rank = u8::from(slot.ep_num.is_none());
            let dual_type_rank = u8::from(slot.caps.type_int && slot.caps.type_bulk);
            (
                reuse_rank,
                bidir_rank,
                fixed_num_rank,
                dual_type_rank,
                slot.limits.maxpacket_limit,
                *slot_idx,
            )
        })
        .map(|(slot_idx, _)| slot_idx)
}

fn choose_ep_num_for_any_slot(
    fixed_hw_nums: &BTreeSet<u8>,
    addr_owner: &BTreeMap<u8, u8>,
    alt_used_addrs: Option<&BTreeSet<u8>>,
    interface: u8,
    dir: EpDir,
) -> Option<u8> {
    let make_addr = |num: u8| dir_bit(dir) | num;
    let unused_in_alt = |num: u8| alt_used_addrs.is_none_or(|used| !used.contains(&make_addr(num)));

    // Reuse an address already owned by this interface in another alt setting first.
    if let Some(num) = (1u8..=15)
        .find(|&num| {
            addr_owner.get(&make_addr(num)) == Some(&interface)
                && unused_in_alt(num)
                && !fixed_hw_nums.contains(&num)
        })
        .or_else(|| {
            (1u8..=15).find(|&num| {
                addr_owner.get(&make_addr(num)) == Some(&interface) && unused_in_alt(num)
            })
        })
    {
        return Some(num);
    }

    // Prefer an unowned endpoint number that does not collide with fixed-number hardware slots.
    if let Some(num) = (1u8..=15)
        .find(|&num| !addr_owner.contains_key(&make_addr(num)) && !fixed_hw_nums.contains(&num))
    {
        return Some(num);
    }

    // Fall back to any unowned endpoint number in 1..=15.
    (1u8..=15).find(|&num| !addr_owner.contains_key(&make_addr(num)))
}

fn verify_first_fit_config(
    config_value: u8,
    interfaces: &[(u8, u8)],
    resolved_eps: &[ResolvedEndpointPlan],
    eps_info: &[EpInfo],
) -> Result<(), AllocationError> {
    let alt_zero_eps: Vec<&ResolvedEndpointPlan> = resolved_eps
        .iter()
        .filter(|ep| ep.alt_setting == 0)
        .collect();

    simulate_first_fit_set(config_value, "alt 0", &alt_zero_eps, eps_info)?;

    let mut alt_zero_by_iface: BTreeMap<u8, Vec<EpSignature>> = BTreeMap::new();
    for ep in &alt_zero_eps {
        alt_zero_by_iface
            .entry(ep.interface)
            .or_default()
            .push(EpSignature::from_plan(ep));
    }
    for sigs in alt_zero_by_iface.values_mut() {
        sigs.sort();
    }

    for &(iface, alt) in interfaces {
        if alt == 0 {
            continue;
        }
        let alt_eps: Vec<&ResolvedEndpointPlan> = resolved_eps
            .iter()
            .filter(|ep| ep.interface == iface && ep.alt_setting == alt)
            .collect();
        if alt_eps.is_empty() {
            continue;
        }

        let mut alt_sigs: Vec<EpSignature> = alt_eps.iter().map(|ep| EpSignature::from_plan(ep)).collect();
        alt_sigs.sort();
        if alt_zero_by_iface.get(&iface) == Some(&alt_sigs) {
            continue;
        }

        let mut active: Vec<&ResolvedEndpointPlan> = alt_zero_eps
            .iter()
            .copied()
            .filter(|ep| ep.interface != iface)
            .collect();
        active.extend(alt_eps);

        let context = format!("interface {iface} alt {alt}");
        simulate_first_fit_set(config_value, &context, &active, eps_info)?;
    }

    Ok(())
}

fn simulate_first_fit_set(
    config_value: u8,
    context: &str,
    active_eps: &[&ResolvedEndpointPlan],
    eps_info: &[EpInfo],
) -> Result<(), AllocationError> {
    let mut ordered: Vec<&ResolvedEndpointPlan> = active_eps.to_vec();
    ordered.sort_by_key(|ep| ep.assigned_slot);

    let mut used = vec![false; eps_info.len()];
    for ep in ordered {
        let ep_num = ep.ep_addr & 0x0F;
        let dir = EpDir::from_addr(ep.ep_addr);
        let base = base_max_packet(ep.max_packet_size);

        let Some((matched_idx, _)) = eps_info.iter().enumerate().find(|(idx, slot)| {
            !used[*idx] && slot_matches_ep(slot, Some(ep_num), dir, ep.transfer, base)
        }) else {
            return Err(AllocationError::FirstFitSimulationFailed {
                config_value,
                context: context.to_owned(),
                ep_addr: ep.ep_addr,
            });
        };
        used[matched_idx] = true;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EpSignature {
    ep_addr: u8,
    transfer_rank: u8,
    base_mps: u16,
    assigned_slot: usize,
}

impl EpSignature {
    fn from_plan(ep: &ResolvedEndpointPlan) -> Self {
        Self {
            ep_addr: ep.ep_addr,
            transfer_rank: transfer_priority(ep.transfer),
            base_mps: base_max_packet(ep.max_packet_size),
            assigned_slot: ep.assigned_slot,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use fake_usbd_protocol::{
        ConfigDescriptorInput, DescriptorSpec, DeviceDescriptorInput, EndpointSpec, InterfaceSpec,
        StringsSpec, UsbSpeed,
    };

    use super::*;
    use crate::backend::EpLimits;

    #[allow(clippy::too_many_arguments)]
    fn ep_info(
        kernel_index: u32,
        name: &str,
        ep_num: Option<u8>,
        type_bulk: bool,
        type_int: bool,
        dir_in: bool,
        dir_out: bool,
        maxpacket_limit: u16,
    ) -> EpInfo {
        EpInfo {
            kernel_index,
            name: name.to_owned(),
            ep_num,
            caps: EpCaps {
                type_control: false,
                type_iso: false,
                type_bulk,
                type_int,
                dir_in,
                dir_out,
            },
            limits: EpLimits {
                maxpacket_limit,
                max_streams: 0,
            },
        }
    }

    fn compile_cfg(interfaces: Vec<InterfaceSpec>) -> CompiledDescriptors {
        DescriptorSpec {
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
                interfaces,
            }],
            strings: StringsSpec::default(),
            extra_descriptors: vec![],
        }
        .compile(UsbSpeed::High, false)
        .unwrap()
        .descriptors
    }

    fn iface(number: u8, alt: u8, endpoints: Vec<EndpointSpec>) -> InterfaceSpec {
        InterfaceSpec {
            interface_number: number,
            alt_setting: alt,
            class: 0xFF,
            subclass: 0,
            protocol: 0,
            string_index: 0,
            class_descriptors: vec![],
            endpoints,
        }
    }

    fn auto_ep(dir: EpDir, transfer: EpTransfer, max_packet_size: u16, interval: u8) -> EndpointSpec {
        EndpointSpec {
            address: EndpointAddressSpec::Auto { dir },
            transfer,
            max_packet_size,
            interval,
        }
    }

    fn fixed_ep(ep_addr: u8, transfer: EpTransfer, max_packet_size: u16, interval: u8) -> EndpointSpec {
        EndpointSpec {
            address: EndpointAddressSpec::Fixed { ep_addr },
            transfer,
            max_packet_size,
            interval,
        }
    }

    fn musb_4pair_eps() -> Vec<EpInfo> {
        vec![
            ep_info(0, "ep1in", Some(1), true, true, true, false, 512),
            ep_info(1, "ep1out", Some(1), true, true, false, true, 512),
            ep_info(2, "ep2in", Some(2), true, true, true, false, 512),
            ep_info(3, "ep2out", Some(2), true, true, false, true, 512),
            ep_info(4, "ep3in", Some(3), true, true, true, false, 512),
            ep_info(5, "ep3out", Some(3), true, true, false, true, 512),
            ep_info(6, "ep4in", Some(4), true, true, true, false, 512),
            ep_info(7, "ep4out", Some(4), true, true, false, true, 512),
        ]
    }

    #[test]
    fn fixed_claims_slots_before_auto_and_enforces_bidir_exclusivity() {
        let eps_info = vec![
            ep_info(0, "ep1-bidir", Some(1), true, true, true, true, 512),
            ep_info(1, "ep-a", None, true, true, true, true, 512),
        ];
        // Same alt cannot double-book one bidirectional slot.
        let same_alt = compile_cfg(vec![iface(
            0,
            0,
            vec![
                fixed_ep(0x81, EpTransfer::Bulk, 512, 0),
                fixed_ep(0x01, EpTransfer::Bulk, 512, 0),
            ],
        )]);
        // 0x81 claims ep1-bidir, 0x01 claims ep-a: both succeed.
        let resolved = allocate(&same_alt, &eps_info).unwrap();
        assert_eq!(resolved.configs[0].endpoints[0].assigned_slot, 0);
        assert_eq!(resolved.configs[0].endpoints[1].assigned_slot, 1);

        // With only a single bidirectional slot, two endpoints in the same alt fail.
        let single_bidir = vec![ep_info(0, "ep1-bidir", Some(1), true, true, true, true, 512)];
        assert!(matches!(
            allocate(&same_alt, &single_bidir),
            Err(AllocationError::NoMatchingSlot { .. })
        ));

        // Cross-interface conflict on same (num, dir) fails cleanly.
        let cross_iface = compile_cfg(vec![
            iface(0, 0, vec![fixed_ep(0x81, EpTransfer::Bulk, 512, 0)]),
            iface(1, 0, vec![fixed_ep(0x81, EpTransfer::Bulk, 512, 0)]),
        ]);
        assert!(matches!(
            allocate(&cross_iface, &eps_info),
            Err(AllocationError::AddressOwnedByOtherInterface {
                interface: 1,
                owner_interface: 0,
                ep_addr: 0x81,
                ..
            })
        ));

        // Mutually exclusive alts of the same interface can reuse a bidirectional slot.
        let bidir_alt_reuse = compile_cfg(vec![
            iface(0, 0, vec![fixed_ep(0x81, EpTransfer::Bulk, 512, 0)]),
            iface(0, 1, vec![fixed_ep(0x01, EpTransfer::Bulk, 512, 0)]),
        ]);
        let reused = allocate(&bidir_alt_reuse, &single_bidir).unwrap();
        assert_eq!(reused.configs[0].endpoints[0].assigned_slot, 0);
        assert_eq!(reused.configs[0].endpoints[1].assigned_slot, 0);
    }

    #[test]
    fn dummy_udc_mixed_fixed_and_any_avoids_ep_num_collision() {
        let eps_info = vec![
            ep_info(0, "ep-a", None, true, true, true, true, 1024),
            ep_info(1, "ep1in-bulk", Some(1), true, false, true, false, 512),
        ];
        let compiled = compile_cfg(vec![iface(
            0,
            0,
            vec![
                auto_ep(EpDir::Out, EpTransfer::Bulk, 512, 0),
                auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
            ],
        )]);
        let resolved = allocate(&compiled, &eps_info).unwrap();
        let cfg = &resolved.configs[0];
        let out_ep = cfg.endpoints.iter().find(|e| (e.ep_addr & 0x80) == 0).unwrap();
        let in_ep = cfg.endpoints.iter().find(|e| (e.ep_addr & 0x80) != 0).unwrap();
        assert_eq!(in_ep.ep_addr, 0x81);
        assert_eq!(in_ep.assigned_slot, 1);
        assert_eq!(out_ep.ep_addr, 0x02);
        assert_eq!(out_ep.assigned_slot, 0);

        let ordered = sort_endpoints_for_enable(&cfg.endpoints);
        assert_eq!(ordered[0].assigned_slot, 0);
        assert_eq!(ordered[1].assigned_slot, 1);

        // Verify config descriptor bytes were patched at addr_patch_offset.
        for (orig, res) in compiled.configs[0].endpoints.iter().zip(&cfg.endpoints) {
            let offset = orig.addr_patch_offset.unwrap();
            assert_eq!(cfg.bytes[offset], res.ep_addr);
            assert_eq!(res.desc_9b[2], res.ep_addr);
        }
    }

    #[test]
    fn checks_base_maxpacket_limit_and_allows_interrupt_on_bulk() {
        // High-bandwidth HS interrupt: base = 1024, mult = 2 (0x1400).
        let compiled = compile_cfg(vec![iface(
            0,
            0,
            vec![auto_ep(EpDir::In, EpTransfer::Interrupt, 0x1400, 1)],
        )]);

        let bulk_512 = vec![ep_info(0, "ep1in-bulk", Some(1), true, false, true, false, 512)];
        assert!(matches!(
            allocate(&compiled, &bulk_512),
            Err(AllocationError::NoMatchingSlot { .. })
        ));

        let bulk_1024 = vec![ep_info(0, "ep1in-bulk", Some(1), true, false, true, false, 1024)];
        let resolved = allocate(&compiled, &bulk_1024).unwrap();
        assert_eq!(resolved.configs[0].endpoints[0].ep_addr, 0x81);
        assert_eq!(resolved.configs[0].endpoints[0].hw_name, "ep1in-bulk");
    }

    #[test]
    fn auto_allocates_descending_base_and_bulk_before_interrupt() {
        let eps_info = vec![
            ep_info(0, "ep-int-64", None, false, true, true, false, 64),
            ep_info(1, "ep-bulk-512", None, true, false, true, false, 512),
            ep_info(2, "ep-any-512", None, true, true, true, false, 512),
        ];
        let compiled = compile_cfg(vec![iface(
            0,
            0,
            vec![
                auto_ep(EpDir::In, EpTransfer::Interrupt, 64, 7),
                auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
                auto_ep(EpDir::In, EpTransfer::Interrupt, 512, 7),
            ],
        )]);
        let resolved = allocate(&compiled, &eps_info).unwrap();
        let eps = &resolved.configs[0].endpoints;
        assert_eq!(eps[0].assigned_slot, 0); // Int 64
        assert_eq!(eps[1].assigned_slot, 1); // Bulk 512
        assert_eq!(eps[2].assigned_slot, 2); // Int 512
    }

    #[test]
    fn musb_4pair_reuses_slots_per_interface_across_alts_only() {
        let eps_info = musb_4pair_eps();
        let compiled = compile_cfg(vec![
            iface(
                0,
                0,
                vec![
                    auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
                    auto_ep(EpDir::Out, EpTransfer::Bulk, 512, 0),
                ],
            ),
            iface(
                0,
                1,
                vec![
                    auto_ep(EpDir::In, EpTransfer::Interrupt, 64, 7),
                    auto_ep(EpDir::Out, EpTransfer::Interrupt, 64, 7),
                ],
            ),
            iface(
                1,
                0,
                vec![
                    auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
                    auto_ep(EpDir::Out, EpTransfer::Bulk, 512, 0),
                ],
            ),
            iface(
                2,
                0,
                vec![
                    auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
                    auto_ep(EpDir::Out, EpTransfer::Bulk, 512, 0),
                ],
            ),
            iface(
                3,
                0,
                vec![
                    auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0),
                    auto_ep(EpDir::Out, EpTransfer::Bulk, 512, 0),
                ],
            ),
        ]);
        let resolved = allocate(&compiled, &eps_info).unwrap();
        let cfg = &resolved.configs[0];
        let if0_alt0_in = cfg.endpoints.iter().find(|e| e.interface == 0 && e.alt_setting == 0 && (e.ep_addr & 0x80) != 0).unwrap();
        let if0_alt1_in = cfg.endpoints.iter().find(|e| e.interface == 0 && e.alt_setting == 1 && (e.ep_addr & 0x80) != 0).unwrap();
        assert_eq!(if0_alt0_in.assigned_slot, if0_alt1_in.assigned_slot);
        assert_eq!(if0_alt0_in.ep_addr, if0_alt1_in.ep_addr);

        // Adding a 5th distinct interface IN endpoint fails cleanly on 4-pair hardware.
        let fail_cfg = compile_cfg(vec![
            iface(0, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
            iface(1, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
            iface(2, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
            iface(3, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
            iface(4, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
        ]);
        assert!(matches!(
            allocate(&fail_cfg, &eps_info),
            Err(AllocationError::NoMatchingSlot { .. })
        ));
    }

    #[test]
    fn alt_zero_empty_interface_passes_first_fit_simulation() {
        let eps_info = vec![
            ep_info(0, "ep-a", None, true, true, true, false, 512),
            ep_info(1, "ep-b", None, true, true, true, false, 512),
        ];
        let compiled = compile_cfg(vec![
            iface(0, 0, vec![]),
            iface(0, 1, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
            iface(1, 0, vec![auto_ep(EpDir::In, EpTransfer::Bulk, 512, 0)]),
        ]);
        let resolved = allocate(&compiled, &eps_info).unwrap();
        assert_eq!(resolved.configs[0].endpoints.len(), 2);
    }

    #[test]
    fn thirty_interface_allocation_stays_polynomial_and_fast() {
        let eps_info: Vec<EpInfo> = (0u32..30)
            .map(|i| ep_info(i, &format!("ep-{i}"), None, true, true, true, true, 512))
            .collect();
        let interfaces: Vec<InterfaceSpec> = (0u8..30)
            .flat_map(|i| {
                let dir = if i < 15 { EpDir::In } else { EpDir::Out };
                vec![
                    iface(i, 0, vec![auto_ep(dir, EpTransfer::Bulk, 512, 0)]),
                    iface(i, 1, vec![auto_ep(dir, EpTransfer::Interrupt, 64, 7)]),
                ]
            })
            .collect();
        let compiled = compile_cfg(interfaces);
        let start = Instant::now();
        let resolved = allocate(&compiled, &eps_info).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(resolved.configs[0].endpoints.len(), 60);
        assert!(
            elapsed.as_millis() < 100,
            "30-interface allocation took too long: {elapsed:?}"
        );
    }
}
