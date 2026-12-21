use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::descriptor::{CompiledResult, DescriptorError, DescriptorSpec};
use crate::hex_bytes::HexBytes;
use crate::usb::{SetupPacket, UsbSpeed};
use crate::wire::MAX_BUFFER_BYTES;

pub const DEFAULT_FORWARD_TIMEOUT_MS: u32 = 200;
pub const MIN_FORWARD_TIMEOUT_MS: u32 = 1;
pub const MAX_FORWARD_TIMEOUT_MS: u32 = 5_000;
pub const MAX_CONTROL_RULES: usize = 256;
pub const MAX_BUFFERS: usize = 64;
pub const MAX_STATIC_BYTES_LEN: usize = u16::MAX as usize;

fn default_true() -> bool {
    true
}

fn default_forward_timeout_ms() -> u32 {
    DEFAULT_FORWARD_TIMEOUT_MS
}

fn default_high_speed() -> UsbSpeed {
    UsbSpeed::High
}

fn default_unmatched_action() -> ControlAction {
    ControlAction::Forward {
        timeout_ms: DEFAULT_FORWARD_TIMEOUT_MS,
        fallback: FallbackAction::Stall,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectPolicy {
    #[default]
    Detach,
    KeepAttached,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticBytes {
    pub bytes: HexBytes,
    #[serde(default = "default_true")]
    pub truncate: bool,
    #[serde(default = "default_true")]
    pub auto_zlp: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum FallbackAction {
    Stall,
    Ack,
    StaticBytes(StaticBytes),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAction {
    StaticBytes(StaticBytes),
    Buffer {
        buffer_id: String,
        #[serde(default)]
        notify_on_write: bool,
    },
    Stall,
    Ack,
    Forward {
        #[serde(default = "default_forward_timeout_ms")]
        timeout_ms: u32,
        fallback: FallbackAction,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupMatcher {
    #[serde(default)]
    pub bm_request_type: Option<u8>,
    #[serde(default)]
    pub bm_request_type_mask: Option<u8>,
    #[serde(default)]
    pub b_request: Option<u8>,
    #[serde(default)]
    pub w_value: Option<u16>,
    #[serde(default)]
    pub w_value_mask: Option<u16>,
    #[serde(default)]
    pub w_index: Option<u16>,
    #[serde(default)]
    pub w_index_mask: Option<u16>,
    #[serde(default)]
    pub w_length_min: Option<u16>,
    #[serde(default)]
    pub w_length_max: Option<u16>,
}

impl SetupMatcher {
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.bm_request_type_mask.is_some() && self.bm_request_type.is_none() {
            return Err(ProfileError::MaskWithoutValue {
                field: "bm_request_type",
            });
        }
        if self.w_value_mask.is_some() && self.w_value.is_none() {
            return Err(ProfileError::MaskWithoutValue { field: "w_value" });
        }
        if self.w_index_mask.is_some() && self.w_index.is_none() {
            return Err(ProfileError::MaskWithoutValue { field: "w_index" });
        }
        if let (Some(min), Some(max)) = (self.w_length_min, self.w_length_max)
            && min > max
        {
            return Err(ProfileError::InvalidLengthRange { min, max });
        }
        Ok(())
    }

    pub fn matches(&self, setup: &SetupPacket) -> bool {
        if let Some(expected) = self.bm_request_type {
            let mask = self.bm_request_type_mask.unwrap_or(0xFF);
            if (setup.bm_request_type & mask) != (expected & mask) {
                return false;
            }
        }
        if let Some(expected) = self.b_request
            && setup.b_request != expected
        {
            return false;
        }
        if let Some(expected) = self.w_value {
            let mask = self.w_value_mask.unwrap_or(0xFFFF);
            if (setup.w_value & mask) != (expected & mask) {
                return false;
            }
        }
        if let Some(expected) = self.w_index {
            let mask = self.w_index_mask.unwrap_or(0xFFFF);
            if (setup.w_index & mask) != (expected & mask) {
                return false;
            }
        }
        if let Some(min) = self.w_length_min
            && setup.w_length < min
        {
            return false;
        }
        if let Some(max) = self.w_length_max
            && setup.w_length > max
        {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRule {
    #[serde(default)]
    pub name: Option<String>,
    pub matcher: SetupMatcher,
    pub action: ControlAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProfile {
    pub name: String,
    #[serde(default = "default_high_speed")]
    pub speed: UsbSpeed,
    #[serde(default)]
    pub udc_driver: Option<String>,
    #[serde(default)]
    pub udc_device: Option<String>,
    #[serde(default)]
    pub disconnect_policy: DisconnectPolicy,
    #[serde(default)]
    pub allow_nonstandard: bool,
    pub descriptors: DescriptorSpec,
    #[serde(default)]
    pub control_rules: Vec<ControlRule>,
    #[serde(default = "default_unmatched_action")]
    pub default_unmatched: ControlAction,
    #[serde(default)]
    pub initial_buffers: BTreeMap<String, HexBytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProfileError {
    #[error("too many control_rules: {count} exceeds maximum {MAX_CONTROL_RULES}")]
    TooManyControlRules { count: usize },
    #[error("too many unique buffer IDs: {count} exceeds maximum {MAX_BUFFERS}")]
    TooManyBuffers { count: usize },
    #[error("initial buffer '{buffer_id}' length {len} exceeds maximum {MAX_BUFFER_BYTES}")]
    InitialBufferTooLarge { buffer_id: String, len: usize },
    #[error("static_bytes length {len} exceeds maximum {MAX_STATIC_BYTES_LEN}")]
    StaticBytesTooLarge { len: usize },
    #[error("forward timeout_ms {timeout_ms} must be within {MIN_FORWARD_TIMEOUT_MS}..={MAX_FORWARD_TIMEOUT_MS}")]
    InvalidForwardTimeout { timeout_ms: u32 },
    #[error("matcher specifies {field}_mask without {field}")]
    MaskWithoutValue { field: &'static str },
    #[error("matcher w_length_min ({min}) exceeds w_length_max ({max})")]
    InvalidLengthRange { min: u16, max: u16 },
    #[error(transparent)]
    Descriptor(#[from] DescriptorError),
}

impl DeviceProfile {
    pub fn validate_and_compile(&self) -> Result<CompiledResult, ProfileError> {
        if self.control_rules.len() > MAX_CONTROL_RULES {
            return Err(ProfileError::TooManyControlRules {
                count: self.control_rules.len(),
            });
        }

        let mut buffer_ids: BTreeSet<&str> = BTreeSet::new();
        for (buffer_id, data) in &self.initial_buffers {
            if data.len() > MAX_BUFFER_BYTES {
                return Err(ProfileError::InitialBufferTooLarge {
                    buffer_id: buffer_id.clone(),
                    len: data.len(),
                });
            }
            buffer_ids.insert(buffer_id.as_str());
        }

        for rule in &self.control_rules {
            rule.matcher.validate()?;
            validate_control_action(&rule.action, &mut buffer_ids)?;
        }
        validate_control_action(&self.default_unmatched, &mut buffer_ids)?;

        if buffer_ids.len() > MAX_BUFFERS {
            return Err(ProfileError::TooManyBuffers {
                count: buffer_ids.len(),
            });
        }

        let compiled = self
            .descriptors
            .compile(self.speed, self.allow_nonstandard)?;
        Ok(compiled)
    }
}

fn validate_static_bytes(static_bytes: &StaticBytes) -> Result<(), ProfileError> {
    if static_bytes.bytes.len() > MAX_STATIC_BYTES_LEN {
        return Err(ProfileError::StaticBytesTooLarge {
            len: static_bytes.bytes.len(),
        });
    }
    Ok(())
}

fn validate_control_action<'a>(
    action: &'a ControlAction,
    buffer_ids: &mut BTreeSet<&'a str>,
) -> Result<(), ProfileError> {
    match action {
        ControlAction::StaticBytes(static_bytes) => validate_static_bytes(static_bytes),
        ControlAction::Buffer { buffer_id, .. } => {
            buffer_ids.insert(buffer_id.as_str());
            Ok(())
        }
        ControlAction::Stall | ControlAction::Ack => Ok(()),
        ControlAction::Forward {
            timeout_ms,
            fallback,
        } => {
            if !(MIN_FORWARD_TIMEOUT_MS..=MAX_FORWARD_TIMEOUT_MS).contains(timeout_ms) {
                return Err(ProfileError::InvalidForwardTimeout {
                    timeout_ms: *timeout_ms,
                });
            }
            if let FallbackAction::StaticBytes(static_bytes) = fallback {
                validate_static_bytes(static_bytes)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::{
        ConfigDescriptorInput, DeviceDescriptorInput, InterfaceSpec, StringsSpec,
    };

    fn minimal_profile() -> DeviceProfile {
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
                        class: 0xFF,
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
            default_unmatched: default_unmatched_action(),
            initial_buffers: BTreeMap::new(),
        }
    }

    #[test]
    fn setup_matcher_masked_equality_and_validation() {
        let matcher = SetupMatcher {
            bm_request_type: Some(0x21),
            bm_request_type_mask: Some(0x60),
            b_request: Some(0x09),
            w_value: Some(0x0301),
            w_value_mask: Some(0xFF00),
            w_index: Some(0x0002),
            w_index_mask: Some(0x00FF),
            w_length_min: Some(1),
            w_length_max: Some(8),
        };
        matcher.validate().unwrap();

        let hit = SetupPacket {
            bm_request_type: 0xA1,
            b_request: 0x09,
            w_value: 0x03FF,
            w_index: 0x0502,
            w_length: 8,
        };
        assert!(matcher.matches(&hit));

        let miss = SetupPacket { w_length: 9, ..hit };
        assert!(!matcher.matches(&miss));

        let bad_mask = SetupMatcher {
            bm_request_type_mask: Some(0xFF),
            ..Default::default()
        };
        assert!(matches!(
            bad_mask.validate(),
            Err(ProfileError::MaskWithoutValue {
                field: "bm_request_type"
            })
        ));

        let bad_range = SetupMatcher {
            w_length_min: Some(10),
            w_length_max: Some(5),
            ..Default::default()
        };
        assert!(matches!(
            bad_range.validate(),
            Err(ProfileError::InvalidLengthRange { min: 10, max: 5 })
        ));
    }

    #[test]
    fn rejects_invalid_timeout_too_many_rules_and_too_many_buffers() {
        let mut bad_timeout = minimal_profile();
        bad_timeout.default_unmatched = ControlAction::Forward {
            timeout_ms: 0,
            fallback: FallbackAction::Stall,
        };
        assert!(matches!(
            bad_timeout.validate_and_compile(),
            Err(ProfileError::InvalidForwardTimeout { timeout_ms: 0 })
        ));

        bad_timeout.default_unmatched = ControlAction::Forward {
            timeout_ms: 5_001,
            fallback: FallbackAction::Stall,
        };
        assert!(matches!(
            bad_timeout.validate_and_compile(),
            Err(ProfileError::InvalidForwardTimeout { timeout_ms: 5_001 })
        ));

        let mut too_many_rules = minimal_profile();
        too_many_rules.control_rules = (0..=MAX_CONTROL_RULES)
            .map(|_| ControlRule {
                name: None,
                matcher: SetupMatcher::default(),
                action: ControlAction::Stall,
            })
            .collect();
        assert!(matches!(
            too_many_rules.validate_and_compile(),
            Err(ProfileError::TooManyControlRules { count: 257 })
        ));

        let mut too_many_bufs = minimal_profile();
        for i in 0..MAX_BUFFERS {
            too_many_bufs
                .initial_buffers
                .insert(format!("b{i}"), HexBytes(vec![0]));
        }
        too_many_bufs.default_unmatched = ControlAction::Buffer {
            buffer_id: "overflow".to_owned(),
            notify_on_write: false,
        };
        assert!(matches!(
            too_many_bufs.validate_and_compile(),
            Err(ProfileError::TooManyBuffers { count: 65 })
        ));

        let mut huge_buf = minimal_profile();
        huge_buf
            .initial_buffers
            .insert("big".to_owned(), HexBytes(vec![0; MAX_BUFFER_BYTES + 1]));
        assert!(matches!(
            huge_buf.validate_and_compile(),
            Err(ProfileError::InitialBufferTooLarge { .. })
        ));
    }

    #[test]
    fn control_action_static_bytes_serde_round_trips_and_denies_unknown_fields() {
        let action = ControlAction::Forward {
            timeout_ms: 250,
            fallback: FallbackAction::StaticBytes(StaticBytes {
                bytes: HexBytes(vec![0xAA, 0xBB]),
                truncate: true,
                auto_zlp: false,
            }),
        };
        let json = serde_json::to_string(&action).unwrap();
        let decoded: ControlAction = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, action);

        let unknown = r#"{"action":"static_bytes","bytes":"00","extra":1}"#;
        assert!(serde_json::from_str::<ControlAction>(unknown).is_err());
    }
}
