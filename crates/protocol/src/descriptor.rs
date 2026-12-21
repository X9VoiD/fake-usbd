use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::hex_bytes::HexBytes;
use crate::usb::{
    EpDir, EpTransfer, USB_DT_CONFIGURATION, USB_DT_DEVICE, USB_DT_ENDPOINT, USB_DT_HID,
    USB_DT_HID_PHYSICAL, USB_DT_HID_REPORT, USB_DT_INTERFACE, USB_DT_INTERFACE_ASSOCIATION,
    USB_DT_STRING, UsbSpeed,
};

pub const MAX_CONFIGS: usize = 255;
pub const MAX_HID_SUB_DESCRIPTORS: usize = 83;
pub const MAX_STRING_UTF16_UNITS: usize = 126;
pub const DEFAULT_LANG_ID: u16 = 0x0409;

fn default_lang_id() -> u16 {
    DEFAULT_LANG_ID
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescriptorSpec {
    pub device: DeviceDescriptorInput,
    pub configs: Vec<ConfigDescriptorInput>,
    #[serde(default)]
    pub strings: StringsSpec,
    #[serde(default)]
    pub extra_descriptors: Vec<ExtraDescriptorEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceDescriptorInput {
    Raw {
        bytes: HexBytes,
    },
    Structured {
        bcd_usb: u16,
        device_class: u8,
        device_subclass: u8,
        device_protocol: u8,
        max_packet_size0: u8,
        vendor_id: u16,
        product_id: u16,
        bcd_device: u16,
        #[serde(default)]
        manufacturer_index: u8,
        #[serde(default)]
        product_index: u8,
        #[serde(default)]
        serial_index: u8,
        #[serde(default)]
        num_configurations: Option<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigDescriptorInput {
    Raw {
        config_value: u8,
        max_power_ma: u16,
        bytes: HexBytes,
        #[serde(default)]
        interfaces: Vec<RawInterfaceMeta>,
        #[serde(default)]
        endpoints: Vec<RawConfigEndpointMeta>,
    },
    Structured {
        config_value: u8,
        attributes: u8,
        max_power_ma: u16,
        #[serde(default)]
        config_string_index: u8,
        #[serde(default)]
        iads: Vec<IadSpec>,
        interfaces: Vec<InterfaceSpec>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawInterfaceMeta {
    pub interface_number: u8,
    pub alt_setting: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfigEndpointMeta {
    pub ep_addr: u8,
    pub transfer: EpTransfer,
    pub max_packet_size: u16,
    pub interval: u8,
    pub interface: u8,
    pub alt_setting: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IadSpec {
    pub first_interface: u8,
    pub interface_count: u8,
    pub function_class: u8,
    pub function_subclass: u8,
    pub function_protocol: u8,
    #[serde(default)]
    pub function_string_index: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterfaceSpec {
    pub interface_number: u8,
    #[serde(default)]
    pub alt_setting: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    #[serde(default)]
    pub string_index: u8,
    #[serde(default)]
    pub class_descriptors: Vec<ClassDescriptorSpec>,
    #[serde(default)]
    pub endpoints: Vec<EndpointSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClassDescriptorSpec {
    Hid {
        bcd_hid: u16,
        #[serde(default)]
        country_code: u8,
        report_descriptors: Vec<HexBytes>,
        #[serde(default)]
        physical_descriptors: Vec<HexBytes>,
    },
    Raw {
        desc_type: u8,
        desc_index: u8,
        include_in_config: bool,
        bytes: HexBytes,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointAddressSpec {
    Fixed { ep_addr: u8 },
    Auto { dir: EpDir },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSpec {
    pub address: EndpointAddressSpec,
    pub transfer: EpTransfer,
    pub max_packet_size: u16,
    pub interval: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StringsSpec {
    #[serde(default = "default_lang_id")]
    pub lang_id: u16,
    #[serde(default, with = "crate::u8_map")]
    pub entries: BTreeMap<u8, String>,
}

impl Default for StringsSpec {
    fn default() -> Self {
        Self {
            lang_id: default_lang_id(),
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraDescriptorEntry {
    pub desc_type: u8,
    pub desc_index: u8,
    #[serde(default)]
    pub lang_id: u16,
    pub bytes: HexBytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledEndpoint {
    pub address: EndpointAddressSpec,
    pub transfer: EpTransfer,
    pub max_packet_size: u16,
    pub interval: u8,
    pub interface: u8,
    pub alt_setting: u8,
    pub desc_9b: [u8; 9],
    pub addr_patch_offset: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledConfig {
    pub config_value: u8,
    pub bytes: Vec<u8>,
    pub max_power_ma: u16,
    pub self_powered: bool,
    pub interfaces: Vec<(u8, u8)>,
    pub endpoints: Vec<CompiledEndpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledDescriptors {
    pub device: Vec<u8>,
    pub ep0_max_packet_size: usize,
    pub lang_id: u16,
    pub configs: Vec<CompiledConfig>,
    pub strings: BTreeMap<(u16, u8), Vec<u8>>,
    pub interface_descriptors: BTreeMap<(u8, u8, u8, u8, u8), Vec<u8>>,
    pub extra_descriptors: BTreeMap<(u8, u8, u16), Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledResult {
    pub descriptors: CompiledDescriptors,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DescriptorError {
    #[error("too many configurations: {count} exceeds maximum {MAX_CONFIGS}")]
    TooManyConfigs { count: usize },
    #[error("configuration value must be >= 1")]
    ZeroConfigValue,
    #[error("duplicate config_value {config_value}")]
    DuplicateConfigValue { config_value: u8 },
    #[error("config {config_value}: duplicate (interface {interface}, alt_setting {alt_setting})")]
    DuplicateInterfaceAlt {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
    },
    #[error("config {config_value}: distinct interface count {count} exceeds u8::MAX")]
    TooManyInterfaces { config_value: u8, count: usize },
    #[error("config {config_value} interface {interface} alt {alt_setting}: endpoint count {count} exceeds u8::MAX")]
    TooManyEndpoints {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        count: usize,
    },
    #[error("config {config_value}: total descriptor length {len} exceeds 65535")]
    ConfigDescriptorTooLong { config_value: u8, len: usize },
    #[error("config {config_value} interface {interface} alt {alt_setting}: HID bNumDescriptors {count} exceeds {MAX_HID_SUB_DESCRIPTORS}")]
    HidDescriptorCountOverflow {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        count: usize,
    },
    #[error("config {config_value} interface {interface} alt {alt_setting}: HID {kind} descriptor index {index} length {len} exceeds 65535")]
    HidDescriptorTooLong {
        config_value: u8,
        interface: u8,
        alt_setting: u8,
        kind: &'static str,
        index: usize,
        len: usize,
    },
    #[error("string index 0 is reserved for LANGID; use extra_descriptors to override")]
    ReservedStringIndexZero,
    #[error("strings.lang_id cannot be 0 when strings.entries is non-empty")]
    MissingLangId,
    #[error("string index {index} length {utf16_units} UTF-16 code units exceeds {MAX_STRING_UTF16_UNITS}")]
    StringTooLong { index: u8, utf16_units: usize },
    #[error("invalid non-EP0 endpoint address 0x{ep_addr:02x}")]
    InvalidEndpointAddress { ep_addr: u8 },
    #[error("endpoint wMaxPacketSize base (bits 10:0) must be non-zero, got 0x{max_packet_size:04x}")]
    ZeroBaseMaxPacketSize { max_packet_size: u16 },
    #[error("{0}")]
    StandardViolation(String),
}

impl DescriptorSpec {
    pub fn compile(
        &self,
        speed: UsbSpeed,
        allow_nonstandard: bool,
    ) -> Result<CompiledResult, DescriptorError> {
        let mut warnings = Vec::new();

        if self.configs.len() > MAX_CONFIGS {
            return Err(DescriptorError::TooManyConfigs {
                count: self.configs.len(),
            });
        }

        if self.configs.is_empty() {
            check_standard(
                allow_nonstandard,
                &mut warnings,
                "descriptor set has no configurations".to_owned(),
            )?;
        }

        let device = compile_device(
            &self.device,
            self.configs.len(),
            speed,
            allow_nonstandard,
            &mut warnings,
        )?;
        let ep0_max_packet_size = compute_ep0_max_packet_size(&device, speed);

        let mut seen_configs = BTreeSet::new();
        let mut compiled_configs = Vec::with_capacity(self.configs.len());
        let mut interface_descriptors = BTreeMap::new();

        for config in &self.configs {
            let compiled = compile_config(
                config,
                speed,
                allow_nonstandard,
                &mut seen_configs,
                &mut interface_descriptors,
                &mut warnings,
            )?;
            compiled_configs.push(compiled);
        }

        let strings = compile_strings(&self.strings)?;

        let mut extra_descriptors = BTreeMap::new();
        for entry in &self.extra_descriptors {
            extra_descriptors.insert(
                (entry.desc_type, entry.desc_index, entry.lang_id),
                entry.bytes.0.clone(),
            );
        }

        Ok(CompiledResult {
            descriptors: CompiledDescriptors {
                device,
                ep0_max_packet_size,
                lang_id: self.strings.lang_id,
                configs: compiled_configs,
                strings,
                interface_descriptors,
                extra_descriptors,
            },
            warnings,
        })
    }
}

fn check_standard(
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
    message: String,
) -> Result<(), DescriptorError> {
    if allow_nonstandard {
        warnings.push(message);
        Ok(())
    } else {
        Err(DescriptorError::StandardViolation(message))
    }
}

fn compute_ep0_max_packet_size(device: &[u8], speed: UsbSpeed) -> usize {
    if device.len() >= 8 {
        if speed == UsbSpeed::Super && device[7] == 9 {
            512
        } else {
            usize::from(device[7])
        }
    } else {
        64
    }
}

fn compile_device(
    input: &DeviceDescriptorInput,
    config_count: usize,
    speed: UsbSpeed,
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, DescriptorError> {
    match input {
        DeviceDescriptorInput::Raw { bytes } => {
            if bytes.len() != 18 || bytes.get(1) != Some(&USB_DT_DEVICE) {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!(
                        "raw device descriptor must be 18 bytes with bDescriptorType=0x01 (got len={}, type={:?})",
                        bytes.len(),
                        bytes.get(1)
                    ),
                )?;
            }
            Ok(bytes.0.clone())
        }
        DeviceDescriptorInput::Structured {
            bcd_usb,
            device_class,
            device_subclass,
            device_protocol,
            max_packet_size0,
            vendor_id,
            product_id,
            bcd_device,
            manufacturer_index,
            product_index,
            serial_index,
            num_configurations,
        } => {
            let valid_mps0 = match speed {
                UsbSpeed::Low => *max_packet_size0 == 8,
                UsbSpeed::Full => matches!(*max_packet_size0, 8 | 16 | 32 | 64),
                UsbSpeed::High => *max_packet_size0 == 64,
                UsbSpeed::Super => *max_packet_size0 == 9,
            };
            if !valid_mps0 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!(
                        "invalid max_packet_size0={max_packet_size0} for speed {speed:?}"
                    ),
                )?;
            }

            let num_configs = num_configurations.unwrap_or(config_count as u8);
            let bcd_usb = bcd_usb.to_le_bytes();
            let vid = vendor_id.to_le_bytes();
            let pid = product_id.to_le_bytes();
            let bcd_dev = bcd_device.to_le_bytes();

            Ok(vec![
                18,
                USB_DT_DEVICE,
                bcd_usb[0],
                bcd_usb[1],
                *device_class,
                *device_subclass,
                *device_protocol,
                *max_packet_size0,
                vid[0],
                vid[1],
                pid[0],
                pid[1],
                bcd_dev[0],
                bcd_dev[1],
                *manufacturer_index,
                *product_index,
                *serial_index,
                num_configs,
            ])
        }
    }
}

fn compile_config(
    input: &ConfigDescriptorInput,
    speed: UsbSpeed,
    allow_nonstandard: bool,
    seen_configs: &mut BTreeSet<u8>,
    interface_descriptors: &mut BTreeMap<(u8, u8, u8, u8, u8), Vec<u8>>,
    warnings: &mut Vec<String>,
) -> Result<CompiledConfig, DescriptorError> {
    match input {
        ConfigDescriptorInput::Raw {
            config_value,
            max_power_ma,
            bytes,
            interfaces,
            endpoints,
        } => {
            validate_config_identity(*config_value, seen_configs)?;
            if bytes.len() < 9 || bytes.get(1) != Some(&USB_DT_CONFIGURATION) {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!(
                        "config {config_value}: raw descriptor must be >= 9 bytes with bDescriptorType=0x02 (got len={}, type={:?})",
                        bytes.len(),
                        bytes.get(1)
                    ),
                )?;
            }
            validate_max_power(*config_value, *max_power_ma, allow_nonstandard, warnings)?;

            let mut iface_set = BTreeSet::new();
            for iface in interfaces {
                iface_set.insert((iface.interface_number, iface.alt_setting));
            }

            let mut compiled_endpoints = Vec::with_capacity(endpoints.len());
            for ep in endpoints {
                validate_endpoint_address(ep.ep_addr)?;
                validate_base_max_packet_size(ep.max_packet_size)?;
                validate_endpoint_standard(
                    *config_value,
                    ep.interface,
                    ep.alt_setting,
                    speed,
                    ep.transfer,
                    ep.max_packet_size,
                    ep.interval,
                    allow_nonstandard,
                    warnings,
                )?;
                iface_set.insert((ep.interface, ep.alt_setting));

                let mps = ep.max_packet_size.to_le_bytes();
                compiled_endpoints.push(CompiledEndpoint {
                    address: EndpointAddressSpec::Fixed {
                        ep_addr: ep.ep_addr,
                    },
                    transfer: ep.transfer,
                    max_packet_size: ep.max_packet_size,
                    interval: ep.interval,
                    interface: ep.interface,
                    alt_setting: ep.alt_setting,
                    desc_9b: [
                        7,
                        USB_DT_ENDPOINT,
                        ep.ep_addr,
                        ep.transfer.bm_attributes(),
                        mps[0],
                        mps[1],
                        ep.interval,
                        0,
                        0,
                    ],
                    addr_patch_offset: None,
                });
            }

            let self_powered = bytes.get(7).is_some_and(|b| (b & 0x40) != 0);

            Ok(CompiledConfig {
                config_value: *config_value,
                bytes: bytes.0.clone(),
                max_power_ma: *max_power_ma,
                self_powered,
                interfaces: iface_set.into_iter().collect(),
                endpoints: compiled_endpoints,
            })
        }
        ConfigDescriptorInput::Structured {
            config_value,
            attributes,
            max_power_ma,
            config_string_index,
            iads,
            interfaces,
        } => {
            validate_config_identity(*config_value, seen_configs)?;
            if (*attributes & 0x80) == 0 || (*attributes & 0x1F) != 0 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!(
                        "config {config_value}: bmAttributes 0x{attributes:02x} must have bit 7 set and bits 4:0 cleared"
                    ),
                )?;
            }
            validate_max_power(*config_value, *max_power_ma, allow_nonstandard, warnings)?;

            let mut sorted_interfaces: Vec<&InterfaceSpec> = interfaces.iter().collect();
            sorted_interfaces.sort_by_key(|i| (i.interface_number, i.alt_setting));

            let mut seen_ifaces = BTreeSet::new();
            let mut distinct_ifaces = BTreeSet::new();
            let mut has_alt_zero = BTreeSet::new();
            for iface in &sorted_interfaces {
                let key = (iface.interface_number, iface.alt_setting);
                if !seen_ifaces.insert(key) {
                    return Err(DescriptorError::DuplicateInterfaceAlt {
                        config_value: *config_value,
                        interface: iface.interface_number,
                        alt_setting: iface.alt_setting,
                    });
                }
                distinct_ifaces.insert(iface.interface_number);
                if iface.alt_setting == 0 {
                    has_alt_zero.insert(iface.interface_number);
                }
            }

            let num_interfaces = u8::try_from(distinct_ifaces.len()).map_err(|_| {
                DescriptorError::TooManyInterfaces {
                    config_value: *config_value,
                    count: distinct_ifaces.len(),
                }
            })?;

            for iface_num in &distinct_ifaces {
                if !has_alt_zero.contains(iface_num) {
                    check_standard(
                        allow_nonstandard,
                        warnings,
                        format!(
                            "config {config_value}: interface {iface_num} is missing alt_setting 0"
                        ),
                    )?;
                }
            }

            let partitioned_iads = partition_iads(
                *config_value,
                iads,
                &distinct_ifaces,
                &has_alt_zero,
                allow_nonstandard,
                warnings,
            )?;

            let b_max_power = (*max_power_ma / 2).min(255) as u8;
            let mut bytes = vec![
                9,
                USB_DT_CONFIGURATION,
                0,
                0,
                num_interfaces,
                *config_value,
                *config_string_index,
                *attributes,
                b_max_power,
            ];

            let mut compiled_endpoints = Vec::new();
            let mut emitted_iad_starts = BTreeSet::new();

            for iface in &sorted_interfaces {
                if iface.alt_setting == 0
                    && emitted_iad_starts.insert(iface.interface_number)
                    && let Some(group) = partitioned_iads.by_first.get(&iface.interface_number)
                {
                    for iad in group {
                        emit_iad(&mut bytes, iad);
                    }
                }

                let num_endpoints = u8::try_from(iface.endpoints.len()).map_err(|_| {
                    DescriptorError::TooManyEndpoints {
                        config_value: *config_value,
                        interface: iface.interface_number,
                        alt_setting: iface.alt_setting,
                        count: iface.endpoints.len(),
                    }
                })?;

                bytes.extend_from_slice(&[
                    9,
                    USB_DT_INTERFACE,
                    iface.interface_number,
                    iface.alt_setting,
                    num_endpoints,
                    iface.class,
                    iface.subclass,
                    iface.protocol,
                    iface.string_index,
                ]);

                for class_desc in &iface.class_descriptors {
                    compile_class_descriptor(
                        *config_value,
                        iface.interface_number,
                        iface.alt_setting,
                        class_desc,
                        allow_nonstandard,
                        &mut bytes,
                        interface_descriptors,
                        warnings,
                    )?;
                }

                for ep in &iface.endpoints {
                    let (ep_addr_byte, addr_patch_offset) = match ep.address {
                        EndpointAddressSpec::Fixed { ep_addr } => {
                            validate_endpoint_address(ep_addr)?;
                            (ep_addr, None)
                        }
                        EndpointAddressSpec::Auto { dir } => {
                            let placeholder = if dir.is_in() { 0x80 } else { 0x00 };
                            (placeholder, Some(bytes.len() + 2))
                        }
                    };

                    validate_base_max_packet_size(ep.max_packet_size)?;
                    validate_endpoint_standard(
                        *config_value,
                        iface.interface_number,
                        iface.alt_setting,
                        speed,
                        ep.transfer,
                        ep.max_packet_size,
                        ep.interval,
                        allow_nonstandard,
                        warnings,
                    )?;

                    let mps = ep.max_packet_size.to_le_bytes();
                    let desc_9b = [
                        7,
                        USB_DT_ENDPOINT,
                        ep_addr_byte,
                        ep.transfer.bm_attributes(),
                        mps[0],
                        mps[1],
                        ep.interval,
                        0,
                        0,
                    ];
                    bytes.extend_from_slice(&desc_9b[..7]);

                    compiled_endpoints.push(CompiledEndpoint {
                        address: ep.address,
                        transfer: ep.transfer,
                        max_packet_size: ep.max_packet_size,
                        interval: ep.interval,
                        interface: iface.interface_number,
                        alt_setting: iface.alt_setting,
                        desc_9b,
                        addr_patch_offset,
                    });
                }
            }

            for iad in partitioned_iads.trailing {
                emit_iad(&mut bytes, iad);
            }

            let total_len = u16::try_from(bytes.len()).map_err(|_| {
                DescriptorError::ConfigDescriptorTooLong {
                    config_value: *config_value,
                    len: bytes.len(),
                }
            })?;
            let total_le = total_len.to_le_bytes();
            bytes[2] = total_le[0];
            bytes[3] = total_le[1];

            Ok(CompiledConfig {
                config_value: *config_value,
                bytes,
                max_power_ma: *max_power_ma,
                self_powered: (*attributes & 0x40) != 0,
                interfaces: seen_ifaces.into_iter().collect(),
                endpoints: compiled_endpoints,
            })
        }
    }
}

fn validate_config_identity(
    config_value: u8,
    seen_configs: &mut BTreeSet<u8>,
) -> Result<(), DescriptorError> {
    if config_value == 0 {
        return Err(DescriptorError::ZeroConfigValue);
    }
    if !seen_configs.insert(config_value) {
        return Err(DescriptorError::DuplicateConfigValue { config_value });
    }
    Ok(())
}

fn validate_max_power(
    config_value: u8,
    max_power_ma: u16,
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
) -> Result<(), DescriptorError> {
    if max_power_ma > 500 || !max_power_ma.is_multiple_of(2) {
        check_standard(
            allow_nonstandard,
            warnings,
            format!("config {config_value}: max_power_ma {max_power_ma} must be even and <= 500"),
        )?;
    }
    Ok(())
}

struct PartitionedIads<'a> {
    by_first: BTreeMap<u8, Vec<&'a IadSpec>>,
    trailing: Vec<&'a IadSpec>,
}

fn partition_iads<'a>(
    config_value: u8,
    iads: &'a [IadSpec],
    distinct_ifaces: &BTreeSet<u8>,
    has_alt_zero: &BTreeSet<u8>,
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
) -> Result<PartitionedIads<'a>, DescriptorError> {
    let mut by_first: BTreeMap<u8, Vec<&'a IadSpec>> = BTreeMap::new();
    let mut trailing: Vec<&'a IadSpec> = Vec::new();
    let mut accepted_ranges: Vec<(u8, u8)> = Vec::new();

    for iad in iads {
        let Some(last_iface) = iad
            .interface_count
            .checked_sub(1)
            .and_then(|span| iad.first_interface.checked_add(span))
        else {
            check_standard(
                allow_nonstandard,
                warnings,
                format!(
                    "config {config_value}: IAD (first_interface={}, interface_count={}) is out of range",
                    iad.first_interface, iad.interface_count
                ),
            )?;
            trailing.push(iad);
            continue;
        };

        if !distinct_ifaces.contains(&iad.first_interface)
            || !has_alt_zero.contains(&iad.first_interface)
        {
            check_standard(
                allow_nonstandard,
                warnings,
                format!(
                    "config {config_value}: IAD first_interface={} (alt 0) is missing",
                    iad.first_interface
                ),
            )?;
            trailing.push(iad);
            continue;
        }

        let overlaps = accepted_ranges
            .iter()
            .any(|&(s, e)| iad.first_interface <= e && s <= last_iface);
        if overlaps {
            check_standard(
                allow_nonstandard,
                warnings,
                format!(
                    "config {config_value}: IAD ({}..={last_iface}) overlaps an earlier IAD",
                    iad.first_interface
                ),
            )?;
            trailing.push(iad);
            continue;
        }

        accepted_ranges.push((iad.first_interface, last_iface));
        by_first.entry(iad.first_interface).or_default().push(iad);
    }

    Ok(PartitionedIads { by_first, trailing })
}

fn emit_iad(out: &mut Vec<u8>, iad: &IadSpec) {
    out.extend_from_slice(&[
        8,
        USB_DT_INTERFACE_ASSOCIATION,
        iad.first_interface,
        iad.interface_count,
        iad.function_class,
        iad.function_subclass,
        iad.function_protocol,
        iad.function_string_index,
    ]);
}

#[allow(clippy::too_many_arguments)]
fn compile_class_descriptor(
    config_value: u8,
    interface: u8,
    alt_setting: u8,
    spec: &ClassDescriptorSpec,
    allow_nonstandard: bool,
    config_bytes: &mut Vec<u8>,
    interface_descriptors: &mut BTreeMap<(u8, u8, u8, u8, u8), Vec<u8>>,
    warnings: &mut Vec<String>,
) -> Result<(), DescriptorError> {
    match spec {
        ClassDescriptorSpec::Hid {
            bcd_hid,
            country_code,
            report_descriptors,
            physical_descriptors,
        } => {
            let sub_count = report_descriptors
                .len()
                .saturating_add(physical_descriptors.len());
            if sub_count > MAX_HID_SUB_DESCRIPTORS {
                return Err(DescriptorError::HidDescriptorCountOverflow {
                    config_value,
                    interface,
                    alt_setting,
                    count: sub_count,
                });
            }
            if report_descriptors.is_empty() {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!(
                        "config {config_value} interface {interface} alt {alt_setting}: HID descriptor has no report descriptors"
                    ),
                )?;
            }

            let mut hid_bytes = Vec::with_capacity(6 + 3 * sub_count);
            let bcd = bcd_hid.to_le_bytes();
            hid_bytes.extend_from_slice(&[
                (6 + 3 * sub_count) as u8,
                USB_DT_HID,
                bcd[0],
                bcd[1],
                *country_code,
                sub_count as u8,
            ]);

            for (index, report) in report_descriptors.iter().enumerate() {
                let len = u16::try_from(report.len()).map_err(|_| {
                    DescriptorError::HidDescriptorTooLong {
                        config_value,
                        interface,
                        alt_setting,
                        kind: "report",
                        index,
                        len: report.len(),
                    }
                })?;
                let len_le = len.to_le_bytes();
                hid_bytes.extend_from_slice(&[USB_DT_HID_REPORT, len_le[0], len_le[1]]);
            }

            for (index, physical) in physical_descriptors.iter().enumerate() {
                let len = u16::try_from(physical.len()).map_err(|_| {
                    DescriptorError::HidDescriptorTooLong {
                        config_value,
                        interface,
                        alt_setting,
                        kind: "physical",
                        index,
                        len: physical.len(),
                    }
                })?;
                let len_le = len.to_le_bytes();
                hid_bytes.extend_from_slice(&[USB_DT_HID_PHYSICAL, len_le[0], len_le[1]]);
            }

            config_bytes.extend_from_slice(&hid_bytes);

            insert_interface_descriptor(
                interface_descriptors,
                (config_value, interface, alt_setting, USB_DT_HID, 0),
                hid_bytes,
                allow_nonstandard,
                warnings,
            )?;

            for (index, report) in report_descriptors.iter().enumerate() {
                insert_interface_descriptor(
                    interface_descriptors,
                    (
                        config_value,
                        interface,
                        alt_setting,
                        USB_DT_HID_REPORT,
                        index as u8,
                    ),
                    report.0.clone(),
                    allow_nonstandard,
                    warnings,
                )?;
            }

            for (index, physical) in physical_descriptors.iter().enumerate() {
                insert_interface_descriptor(
                    interface_descriptors,
                    (
                        config_value,
                        interface,
                        alt_setting,
                        USB_DT_HID_PHYSICAL,
                        index as u8,
                    ),
                    physical.0.clone(),
                    allow_nonstandard,
                    warnings,
                )?;
            }
        }
        ClassDescriptorSpec::Raw {
            desc_type,
            desc_index,
            include_in_config,
            bytes,
        } => {
            if *include_in_config {
                config_bytes.extend_from_slice(&bytes.0);
            }
            insert_interface_descriptor(
                interface_descriptors,
                (config_value, interface, alt_setting, *desc_type, *desc_index),
                bytes.0.clone(),
                allow_nonstandard,
                warnings,
            )?;
        }
    }
    Ok(())
}

fn insert_interface_descriptor(
    map: &mut BTreeMap<(u8, u8, u8, u8, u8), Vec<u8>>,
    key: (u8, u8, u8, u8, u8),
    bytes: Vec<u8>,
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
) -> Result<(), DescriptorError> {
    if map.contains_key(&key) {
        let (cfg, iface, alt, desc_type, desc_index) = key;
        check_standard(
            allow_nonstandard,
            warnings,
            format!(
                "duplicate interface descriptor (config={cfg}, interface={iface}, alt={alt}, type=0x{desc_type:02x}, index={desc_index})"
            ),
        )?;
    }
    map.insert(key, bytes);
    Ok(())
}

fn validate_endpoint_address(ep_addr: u8) -> Result<(), DescriptorError> {
    let ep_num = ep_addr & 0x0F;
    let reserved = ep_addr & 0x70;
    if !(1..=15).contains(&ep_num) || reserved != 0 {
        return Err(DescriptorError::InvalidEndpointAddress { ep_addr });
    }
    Ok(())
}

fn validate_base_max_packet_size(max_packet_size: u16) -> Result<(), DescriptorError> {
    if (max_packet_size & 0x07FF) == 0 {
        return Err(DescriptorError::ZeroBaseMaxPacketSize { max_packet_size });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_endpoint_standard(
    config_value: u8,
    interface: u8,
    alt_setting: u8,
    speed: UsbSpeed,
    transfer: EpTransfer,
    max_packet_size: u16,
    interval: u8,
    allow_nonstandard: bool,
    warnings: &mut Vec<String>,
) -> Result<(), DescriptorError> {
    let ctx = format!("config {config_value} interface {interface} alt {alt_setting}");
    let base = max_packet_size & 0x07FF;
    let mult = (max_packet_size >> 11) & 0x03;
    let reserved_high = max_packet_size >> 13;

    if reserved_high != 0 {
        check_standard(
            allow_nonstandard,
            warnings,
            format!("{ctx}: wMaxPacketSize 0x{max_packet_size:04x} has reserved bits 15:13 set"),
        )?;
    }

    match (speed, transfer) {
        (UsbSpeed::Low, EpTransfer::Bulk) => {
            check_standard(
                allow_nonstandard,
                warnings,
                format!("{ctx}: bulk endpoints are not allowed at low speed"),
            )?;
        }
        (UsbSpeed::Low, EpTransfer::Interrupt) => {
            if mult != 0 || base > 8 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid low-speed interrupt wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::Full, EpTransfer::Bulk) => {
            if mult != 0 || !matches!(base, 8 | 16 | 32 | 64) {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid full-speed bulk wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::Full, EpTransfer::Interrupt) => {
            if mult != 0 || base > 64 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid full-speed interrupt wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::High, EpTransfer::Bulk) => {
            if mult != 0 || base != 512 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid high-speed bulk wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::High, EpTransfer::Interrupt) => {
            if mult > 2 || base > 1024 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid high-speed interrupt wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::Super, EpTransfer::Bulk) => {
            if mult != 0 || base != 1024 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid super-speed bulk wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
        (UsbSpeed::Super, EpTransfer::Interrupt) => {
            if mult != 0 || base > 1024 {
                check_standard(
                    allow_nonstandard,
                    warnings,
                    format!("{ctx}: invalid super-speed interrupt wMaxPacketSize 0x{max_packet_size:04x}"),
                )?;
            }
        }
    }

    if transfer == EpTransfer::Interrupt {
        let valid_interval = match speed {
            UsbSpeed::High | UsbSpeed::Super => (1..=16).contains(&interval),
            UsbSpeed::Low | UsbSpeed::Full => interval >= 1,
        };
        if !valid_interval {
            check_standard(
                allow_nonstandard,
                warnings,
                format!("{ctx}: invalid interrupt bInterval={interval} for speed {speed:?}"),
            )?;
        }
    }

    Ok(())
}

fn compile_strings(
    strings: &StringsSpec,
) -> Result<BTreeMap<(u16, u8), Vec<u8>>, DescriptorError> {
    if strings.lang_id == 0 && !strings.entries.is_empty() {
        return Err(DescriptorError::MissingLangId);
    }

    let mut out = BTreeMap::new();
    if strings.lang_id != 0 {
        let lang_le = strings.lang_id.to_le_bytes();
        out.insert((0, 0), vec![4, USB_DT_STRING, lang_le[0], lang_le[1]]);
    }

    for (&index, text) in &strings.entries {
        if index == 0 {
            return Err(DescriptorError::ReservedStringIndexZero);
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.len() > MAX_STRING_UTF16_UNITS {
            return Err(DescriptorError::StringTooLong {
                index,
                utf16_units: units.len(),
            });
        }
        let mut desc = Vec::with_capacity(2 + units.len() * 2);
        desc.push((2 + units.len() * 2) as u8);
        desc.push(USB_DT_STRING);
        for unit in units {
            desc.extend_from_slice(&unit.to_le_bytes());
        }
        out.insert((strings.lang_id, index), desc);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_device(mps0: u8) -> DeviceDescriptorInput {
        DeviceDescriptorInput::Structured {
            bcd_usb: 0x0200,
            device_class: 0,
            device_subclass: 0,
            device_protocol: 0,
            max_packet_size0: mps0,
            vendor_id: 0x1209,
            product_id: 0x0001,
            bcd_device: 0x0100,
            manufacturer_index: 0,
            product_index: 0,
            serial_index: 0,
            num_configurations: None,
        }
    }

    fn minimal_iface(num: u8, alt: u8, endpoints: Vec<EndpointSpec>) -> InterfaceSpec {
        InterfaceSpec {
            interface_number: num,
            alt_setting: alt,
            class: 0xFF,
            subclass: 0,
            protocol: 0,
            string_index: 0,
            class_descriptors: vec![],
            endpoints,
        }
    }

    fn minimal_spec(device: DeviceDescriptorInput, configs: Vec<ConfigDescriptorInput>) -> DescriptorSpec {
        DescriptorSpec {
            device,
            configs,
            strings: StringsSpec::default(),
            extra_descriptors: vec![],
        }
    }

    #[test]
    fn compiles_structured_config_lengths_strings_and_hid_entries() {
        let mut entries = BTreeMap::new();
        entries.insert(1, "ACME".to_owned());
        entries.insert(2, "😀".to_owned()); // 2 UTF-16 code units

        let report = HexBytes(vec![0x05, 0x01, 0x09, 0x06]);
        let physical = HexBytes(vec![0x01, 0x02]);

        let spec = DescriptorSpec {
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
                max_power_ma: 500,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![InterfaceSpec {
                    interface_number: 0,
                    alt_setting: 0,
                    class: 0x03,
                    subclass: 0x01,
                    protocol: 0x01,
                    string_index: 0,
                    class_descriptors: vec![ClassDescriptorSpec::Hid {
                        bcd_hid: 0x0111,
                        country_code: 0,
                        report_descriptors: vec![report.clone()],
                        physical_descriptors: vec![physical.clone()],
                    }],
                    endpoints: vec![EndpointSpec {
                        address: EndpointAddressSpec::Auto { dir: EpDir::In },
                        transfer: EpTransfer::Interrupt,
                        max_packet_size: 8,
                        interval: 7,
                    }],
                }],
            }],
            strings: StringsSpec {
                lang_id: 0x0409,
                entries,
            },
            extra_descriptors: vec![],
        };

        let result = spec.compile(UsbSpeed::High, false).unwrap();
        assert!(result.warnings.is_empty());

        let cfg = &result.descriptors.configs[0];
        // 9 (cfg) + 9 (iface) + 12 (HID w/ 2 sub-descs) + 7 (ep) = 37
        assert_eq!(cfg.bytes.len(), 37);
        assert_eq!(u16::from_le_bytes([cfg.bytes[2], cfg.bytes[3]]), 37);
        assert_eq!(cfg.bytes[8], 250);
        assert_eq!(cfg.endpoints[0].addr_patch_offset, Some(9 + 9 + 12 + 2));
        assert_eq!(cfg.endpoints[0].desc_9b[2], 0x80);

        assert!(
            result
                .descriptors
                .interface_descriptors
                .contains_key(&(1, 0, 0, USB_DT_HID, 0))
        );
        assert_eq!(
            result
                .descriptors
                .interface_descriptors
                .get(&(1, 0, 0, USB_DT_HID_REPORT, 0))
                .unwrap(),
            &report.0
        );
        assert_eq!(
            result
                .descriptors
                .interface_descriptors
                .get(&(1, 0, 0, USB_DT_HID_PHYSICAL, 0))
                .unwrap(),
            &physical.0
        );

        assert_eq!(
            result.descriptors.strings.get(&(0, 0)).unwrap(),
            &vec![4, USB_DT_STRING, 0x09, 0x04]
        );
        assert_eq!(
            result.descriptors.strings.get(&(0x0409, 1)).unwrap(),
            &vec![10, USB_DT_STRING, b'A', 0, b'C', 0, b'M', 0, b'E', 0]
        );
        assert_eq!(
            result.descriptors.strings.get(&(0x0409, 2)).unwrap(),
            &vec![6, USB_DT_STRING, 0x3D, 0xD8, 0x00, 0xDE]
        );
    }

    #[test]
    fn super_speed_ep0_mps_maps_9_to_512() {
        let spec = minimal_spec(
            minimal_device(9),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(
                    0,
                    0,
                    vec![EndpointSpec {
                        address: EndpointAddressSpec::Fixed { ep_addr: 0x81 },
                        transfer: EpTransfer::Bulk,
                        max_packet_size: 1024,
                        interval: 0,
                    }],
                )],
            }],
        );
        let result = spec.compile(UsbSpeed::Super, false).unwrap();
        assert_eq!(result.descriptors.ep0_max_packet_size, 512);
    }

    #[test]
    fn sorts_interfaces_and_places_iad_before_first_interface_alt_zero() {
        let spec = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![IadSpec {
                    first_interface: 1,
                    interface_count: 2,
                    function_class: 0x02,
                    function_subclass: 0x02,
                    function_protocol: 0x01,
                    function_string_index: 0,
                }],
                interfaces: vec![
                    minimal_iface(2, 0, vec![]),
                    minimal_iface(1, 1, vec![]),
                    minimal_iface(0, 0, vec![]),
                    minimal_iface(1, 0, vec![]),
                ],
            }],
        );

        let result = spec.compile(UsbSpeed::High, false).unwrap();
        let bytes = &result.descriptors.configs[0].bytes;
        // Walk descriptors and record types/identities
        let mut cursor = 9;
        let mut order = Vec::new();
        while cursor < bytes.len() {
            let len = bytes[cursor] as usize;
            let dtype = bytes[cursor + 1];
            match dtype {
                USB_DT_INTERFACE => order.push(("if", bytes[cursor + 2], bytes[cursor + 3])),
                USB_DT_INTERFACE_ASSOCIATION => {
                    order.push(("iad", bytes[cursor + 2], bytes[cursor + 3]))
                }
                _ => panic!("unexpected descriptor type {dtype}"),
            }
            cursor += len;
        }
        assert_eq!(
            order,
            vec![
                ("if", 0, 0),
                ("iad", 1, 2),
                ("if", 1, 0),
                ("if", 1, 1),
                ("if", 2, 0),
            ]
        );
    }

    #[test]
    fn iad_overflow_and_overlap_error_or_warn_and_append() {
        let spec = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![
                    IadSpec {
                        first_interface: 250,
                        interface_count: 10,
                        function_class: 0xFF,
                        function_subclass: 0,
                        function_protocol: 0,
                        function_string_index: 0,
                    },
                    IadSpec {
                        first_interface: 0,
                        interface_count: 2,
                        function_class: 0xFF,
                        function_subclass: 0,
                        function_protocol: 0,
                        function_string_index: 0,
                    },
                    IadSpec {
                        first_interface: 1,
                        interface_count: 1,
                        function_class: 0xFF,
                        function_subclass: 0,
                        function_protocol: 0,
                        function_string_index: 0,
                    },
                ],
                interfaces: vec![minimal_iface(0, 0, vec![]), minimal_iface(1, 0, vec![])],
            }],
        );

        assert!(spec.compile(UsbSpeed::High, false).is_err());
        let relaxed = spec.compile(UsbSpeed::High, true).unwrap();
        assert_eq!(relaxed.warnings.len(), 2);
        let bytes = &relaxed.descriptors.configs[0].bytes;
        // Two invalid IADs (8 bytes each) appended at the end.
        assert_eq!(bytes[bytes.len() - 16 + 1], USB_DT_INTERFACE_ASSOCIATION);
        assert_eq!(bytes[bytes.len() - 16 + 2], 250);
        assert_eq!(bytes[bytes.len() - 8 + 1], USB_DT_INTERFACE_ASSOCIATION);
        assert_eq!(bytes[bytes.len() - 8 + 2], 1);
    }

    #[test]
    fn hid_rejects_unconditionally_over_83_sub_descriptors_and_over_u16_max() {
        let too_many_reports: Vec<HexBytes> = (0..84).map(|_| HexBytes(vec![0x05])).collect();
        let make_spec = |reports: Vec<HexBytes>| {
            minimal_spec(
                minimal_device(64),
                vec![ConfigDescriptorInput::Structured {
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
                        class_descriptors: vec![ClassDescriptorSpec::Hid {
                            bcd_hid: 0x0111,
                            country_code: 0,
                            report_descriptors: reports,
                            physical_descriptors: vec![],
                        }],
                        endpoints: vec![],
                    }],
                }],
            )
        };

        assert!(matches!(
            make_spec(too_many_reports).compile(UsbSpeed::High, true),
            Err(DescriptorError::HidDescriptorCountOverflow { .. })
        ));
        assert!(matches!(
            make_spec(vec![HexBytes(vec![0; 65_536])]).compile(UsbSpeed::High, true),
            Err(DescriptorError::HidDescriptorTooLong { .. })
        ));
        assert!(make_spec(vec![]).compile(UsbSpeed::High, false).is_err());
        assert_eq!(
            make_spec(vec![]).compile(UsbSpeed::High, true).unwrap().warnings.len(),
            1
        );
    }

    #[test]
    fn enforces_unconditional_config_endpoint_and_string_bounds() {
        // config_value == 0
        let zero_cfg = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 0,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(0, 0, vec![])],
            }],
        );
        assert!(matches!(
            zero_cfg.compile(UsbSpeed::High, true),
            Err(DescriptorError::ZeroConfigValue)
        ));

        // duplicate config_value
        let dup_cfg = minimal_spec(
            minimal_device(64),
            vec![
                ConfigDescriptorInput::Raw {
                    config_value: 1,
                    max_power_ma: 100,
                    bytes: HexBytes(vec![9, 2, 9, 0, 0, 1, 0, 0x80, 50]),
                    interfaces: vec![],
                    endpoints: vec![],
                },
                ConfigDescriptorInput::Raw {
                    config_value: 1,
                    max_power_ma: 100,
                    bytes: HexBytes(vec![9, 2, 9, 0, 0, 1, 0, 0x80, 50]),
                    interfaces: vec![],
                    endpoints: vec![],
                },
            ],
        );
        assert!(matches!(
            dup_cfg.compile(UsbSpeed::High, true),
            Err(DescriptorError::DuplicateConfigValue { config_value: 1 })
        ));

        // invalid endpoint address (EP0 and reserved bits)
        for bad_addr in [0x00, 0x80, 0x11, 0x42] {
            let spec = minimal_spec(
                minimal_device(64),
                vec![ConfigDescriptorInput::Structured {
                    config_value: 1,
                    attributes: 0x80,
                    max_power_ma: 100,
                    config_string_index: 0,
                    iads: vec![],
                    interfaces: vec![minimal_iface(
                        0,
                        0,
                        vec![EndpointSpec {
                            address: EndpointAddressSpec::Fixed { ep_addr: bad_addr },
                            transfer: EpTransfer::Bulk,
                            max_packet_size: 512,
                            interval: 0,
                        }],
                    )],
                }],
            );
            assert!(matches!(
                spec.compile(UsbSpeed::High, true),
                Err(DescriptorError::InvalidEndpointAddress { .. })
            ));
        }

        // base max packet size == 0
        let zero_mps = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(
                    0,
                    0,
                    vec![EndpointSpec {
                        address: EndpointAddressSpec::Auto { dir: EpDir::In },
                        transfer: EpTransfer::Interrupt,
                        max_packet_size: 0x0800,
                        interval: 7,
                    }],
                )],
            }],
        );
        assert!(matches!(
            zero_mps.compile(UsbSpeed::High, true),
            Err(DescriptorError::ZeroBaseMaxPacketSize { .. })
        ));

        // string index 0, lang_id 0 with entries, and UTF-16LE > 126 code units
        let mut s_zero = BTreeMap::new();
        s_zero.insert(0, "bad".to_owned());
        let spec_zero_idx = DescriptorSpec {
            device: minimal_device(64),
            configs: vec![],
            strings: StringsSpec {
                lang_id: 0x0409,
                entries: s_zero,
            },
            extra_descriptors: vec![],
        };
        assert!(matches!(
            spec_zero_idx.compile(UsbSpeed::High, true),
            Err(DescriptorError::ReservedStringIndexZero)
        ));

        let mut s_one = BTreeMap::new();
        s_one.insert(1, "ok".to_owned());
        let spec_no_lang = DescriptorSpec {
            device: minimal_device(64),
            configs: vec![],
            strings: StringsSpec {
                lang_id: 0,
                entries: s_one,
            },
            extra_descriptors: vec![],
        };
        assert!(matches!(
            spec_no_lang.compile(UsbSpeed::High, true),
            Err(DescriptorError::MissingLangId)
        ));

        let mut s_long = BTreeMap::new();
        // 64 emoji = 128 UTF-16 code units (> 126) even though chars().count() == 64.
        s_long.insert(1, "😀".repeat(64));
        let spec_long = DescriptorSpec {
            device: minimal_device(64),
            configs: vec![],
            strings: StringsSpec {
                lang_id: 0x0409,
                entries: s_long,
            },
            extra_descriptors: vec![],
        };
        assert!(matches!(
            spec_long.compile(UsbSpeed::High, true),
            Err(DescriptorError::StringTooLong {
                index: 1,
                utf16_units: 128
            })
        ));
    }

    #[test]
    fn enforces_endpoint_wmaxpacketsize_mult_and_alt_zero_and_power_saturation() {
        // Bulk with bInterval=0 is allowed at High speed.
        let ok_bulk = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0xC0,
                max_power_ma: 500,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(
                    0,
                    0,
                    vec![EndpointSpec {
                        address: EndpointAddressSpec::Auto { dir: EpDir::Out },
                        transfer: EpTransfer::Bulk,
                        max_packet_size: 512,
                        interval: 0,
                    }],
                )],
            }],
        );
        let compiled = ok_bulk.compile(UsbSpeed::High, false).unwrap();
        assert!(compiled.descriptors.configs[0].self_powered);

        // Reserved bits 15:13 set
        let reserved_bits = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(
                    0,
                    0,
                    vec![EndpointSpec {
                        address: EndpointAddressSpec::Auto { dir: EpDir::In },
                        transfer: EpTransfer::Interrupt,
                        max_packet_size: 0x2008,
                        interval: 7,
                    }],
                )],
            }],
        );
        assert!(reserved_bits.compile(UsbSpeed::High, false).is_err());

        // mult == 3 invalid even for High Interrupt
        let bad_mult = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 100,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(
                    0,
                    0,
                    vec![EndpointSpec {
                        address: EndpointAddressSpec::Auto { dir: EpDir::In },
                        transfer: EpTransfer::Interrupt,
                        max_packet_size: (3 << 11) | 64,
                        interval: 7,
                    }],
                )],
            }],
        );
        assert!(bad_mult.compile(UsbSpeed::High, false).is_err());

        // missing alt_setting 0
        let no_alt0 = minimal_spec(
            minimal_device(64),
            vec![ConfigDescriptorInput::Structured {
                config_value: 1,
                attributes: 0x80,
                max_power_ma: 600,
                config_string_index: 0,
                iads: vec![],
                interfaces: vec![minimal_iface(0, 1, vec![])],
            }],
        );
        assert!(no_alt0.compile(UsbSpeed::High, false).is_err());
        let relaxed = no_alt0.compile(UsbSpeed::High, true).unwrap();
        assert_eq!(relaxed.warnings.len(), 2);
        // Saturating bMaxPower cast: (600 / 2).min(255) == 255
        assert_eq!(relaxed.descriptors.configs[0].bytes[8], 255);
    }

    #[test]
    fn raw_config_unions_interfaces_and_rejects_auto_endpoint_json() {
        let spec = minimal_spec(
            DeviceDescriptorInput::Raw {
                bytes: HexBytes(vec![18, 1, 0, 2, 0, 0, 0, 64, 9, 0x12, 1, 0, 0, 1, 0, 0, 0, 1]),
            },
            vec![ConfigDescriptorInput::Raw {
                config_value: 1,
                max_power_ma: 100,
                bytes: HexBytes(vec![9, 2, 9, 0, 2, 1, 0, 0xC0, 50]),
                interfaces: vec![
                    RawInterfaceMeta {
                        interface_number: 1,
                        alt_setting: 0,
                    },
                    RawInterfaceMeta {
                        interface_number: 0,
                        alt_setting: 0,
                    },
                ],
                endpoints: vec![RawConfigEndpointMeta {
                    ep_addr: 0x81,
                    transfer: EpTransfer::Interrupt,
                    max_packet_size: 8,
                    interval: 7,
                    interface: 0,
                    alt_setting: 0,
                }],
            }],
        );

        let compiled = spec.compile(UsbSpeed::High, false).unwrap();
        let cfg = &compiled.descriptors.configs[0];
        assert!(cfg.self_powered);
        assert_eq!(cfg.interfaces, vec![(0, 0), (1, 0)]);
        assert_eq!(cfg.endpoints[0].desc_9b, [7, 5, 0x81, 3, 8, 0, 7, 0, 0]);
        assert_eq!(cfg.endpoints[0].addr_patch_offset, None);

        let bad_json = r#"{
            "mode": "raw",
            "config_value": 1,
            "max_power_ma": 100,
            "bytes": "090209000101008032",
            "endpoints": [{
                "address": {"mode": "auto", "dir": "in"},
                "transfer": "interrupt",
                "max_packet_size": 8,
                "interval": 7,
                "interface": 0,
                "alt_setting": 0
            }]
        }"#;
        assert!(serde_json::from_str::<ConfigDescriptorInput>(bad_json).is_err());
    }

    #[test]
    fn raw_config_omitting_lang_id_zero_leaves_strings_empty() {
        let spec = DescriptorSpec {
            device: minimal_device(64),
            configs: vec![],
            strings: StringsSpec {
                lang_id: 0,
                entries: BTreeMap::new(),
            },
            extra_descriptors: vec![],
        };
        let compiled = spec.compile(UsbSpeed::High, true).unwrap();
        assert!(compiled.descriptors.strings.is_empty());
    }
}
