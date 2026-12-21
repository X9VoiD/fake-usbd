use std::fs;
use std::path::PathBuf;

use fake_usbd::allocator;
use fake_usbd::backend::mock::MockBackend;
use fake_usbd_protocol::{
    ControlAction, DeviceProfile, DisconnectPolicy, EpDir, EpTransfer, USB_DT_HID,
    USB_DT_HID_REPORT, UsbSpeed,
};

fn profile_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("profiles")
        .join(name)
}

fn load_profile(name: &str) -> DeviceProfile {
    let raw = fs::read_to_string(profile_path(name)).expect("read profile JSON");
    serde_json::from_str(&raw).expect("deserialize DeviceProfile")
}

#[test]
fn hid_keyboard_profile_compiles_with_exact_descriptors() {
    let profile = load_profile("hid-keyboard.json");
    assert_eq!(profile.name, "hid-keyboard");
    assert_eq!(profile.speed, UsbSpeed::High);
    assert_eq!(profile.disconnect_policy, DisconnectPolicy::Detach);
    assert!(!profile.allow_nonstandard);

    let compiled = profile.validate_and_compile().expect("compile hid-keyboard");
    assert!(compiled.warnings.is_empty());

    let d = &compiled.descriptors;
    assert_eq!(d.device.len(), 18);
    assert_eq!(d.ep0_max_packet_size, 64);
    assert_eq!(u16::from_le_bytes([d.device[8], d.device[9]]), 0x1209);
    assert_eq!(u16::from_le_bytes([d.device[10], d.device[11]]), 0x0001);
    assert_eq!(d.configs.len(), 1);
    assert_eq!(d.configs[0].config_value, 1);
    assert_eq!(d.configs[0].max_power_ma, 100);
    assert_eq!(d.configs[0].endpoints.len(), 1);
    let ep = &d.configs[0].endpoints[0];
    assert_eq!(ep.transfer, EpTransfer::Interrupt);
    assert_eq!(ep.max_packet_size, 8);
    assert_eq!(ep.interval, 7);
    assert!(matches!(
        ep.address,
        fake_usbd_protocol::EndpointAddressSpec::Auto { dir: EpDir::In }
    ));

    assert!(d.interface_descriptors.contains_key(&(1, 0, 0, USB_DT_HID, 0)));
    let report = d
        .interface_descriptors
        .get(&(1, 0, 0, USB_DT_HID_REPORT, 0))
        .expect("HID report descriptor registered");
    assert_eq!(report.len(), 63);
    assert_eq!(d.strings.get(&(0, 0)).unwrap().as_slice(), &[4, 3, 0x09, 0x04]);
    assert!(profile.initial_buffers.contains_key("last_key"));
    assert!(profile.initial_buffers.contains_key("leds"));

    let resolved = allocator::allocate(d, &MockBackend::musb_hdrc_eps())
        .expect("allocate hid-keyboard on musb_hdrc");
    assert_eq!(resolved.configs[0].endpoints[0].ep_addr & 0x80, 0x80);
}

#[test]
fn hid_feature_custom_profile_declares_hid_111_report_ids() {
    let profile = load_profile("hid-feature-custom.json");
    assert_eq!(profile.name, "hid-feature-custom");
    assert_eq!(profile.speed, UsbSpeed::High);
    assert!(!profile.allow_nonstandard);

    let compiled = profile
        .validate_and_compile()
        .expect("compile hid-feature-custom");
    assert!(compiled.warnings.is_empty());

    let d = &compiled.descriptors;
    assert_eq!(u16::from_le_bytes([d.device[8], d.device[9]]), 0x1209);
    assert_eq!(u16::from_le_bytes([d.device[10], d.device[11]]), 0x0002);
    assert_eq!(d.configs[0].endpoints.len(), 2);

    let report = d
        .interface_descriptors
        .get(&(1, 0, 0, USB_DT_HID_REPORT, 0))
        .expect("HID report descriptor registered");
    // Verify Report ID items (0x85, id) exist for both ID 1 and ID 2, and Input/Output/Feature items appear.
    assert!(report.windows(2).any(|w| w == [0x85, 0x01]));
    assert!(report.windows(2).any(|w| w == [0x85, 0x02]));
    assert!(report.windows(2).any(|w| w == [0x81, 0x02]));
    assert!(report.windows(2).any(|w| w == [0x91, 0x02]));
    assert!(report.windows(2).any(|w| w == [0xb1, 0x02]));

    assert_eq!(profile.initial_buffers.get("feature_1").unwrap().0[0], 0x01);
    assert!(profile.control_rules.iter().any(|r| {
        r.matcher.w_value == Some(0x0302) && matches!(r.action, ControlAction::Forward { .. })
    }));
    assert!(profile.control_rules.iter().any(|r| {
        r.matcher.w_value == Some(0x0301) && matches!(r.action, ControlAction::Buffer { .. })
    }));

    let resolved = allocator::allocate(d, &MockBackend::musb_hdrc_eps())
        .expect("allocate hid-feature-custom on musb_hdrc");
    assert_eq!(resolved.configs[0].endpoints.len(), 2);
}

#[test]
fn raw_minimal_profile_compiles_verbatim_with_nonstandard_flag() {
    let profile = load_profile("raw-minimal.json");
    assert_eq!(profile.name, "raw-minimal");
    assert_eq!(profile.speed, UsbSpeed::High);
    assert!(profile.allow_nonstandard);

    let compiled = profile.validate_and_compile().expect("compile raw-minimal");
    assert!(compiled.warnings.is_empty());

    let d = &compiled.descriptors;
    assert_eq!(d.device.len(), 18);
    assert_eq!(d.ep0_max_packet_size, 64);
    assert_eq!(d.configs.len(), 1);
    assert_eq!(d.configs[0].interfaces, vec![(0, 0)]);
    assert_eq!(d.configs[0].endpoints.len(), 1);
    let ep = &d.configs[0].endpoints[0];
    assert_eq!(ep.desc_9b[2], 0x81);
    assert_eq!(ep.transfer, EpTransfer::Interrupt);
    assert_eq!(ep.max_packet_size, 8);
    assert_eq!(ep.interval, 7);

    let resolved = allocator::allocate(d, &MockBackend::musb_hdrc_eps())
        .expect("allocate raw-minimal on musb_hdrc");
    assert_eq!(resolved.configs[0].endpoints[0].ep_addr, 0x81);
}
