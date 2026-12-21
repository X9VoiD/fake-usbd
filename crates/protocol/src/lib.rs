pub mod descriptor;
pub mod hex_bytes;
pub mod profile;
pub mod tap;
pub mod u8_map;
pub mod usb;
pub mod wire;

pub use descriptor::{
    ClassDescriptorSpec, CompiledConfig, CompiledDescriptors, CompiledEndpoint, CompiledResult,
    ConfigDescriptorInput, DEFAULT_LANG_ID, DescriptorError, DescriptorSpec, DeviceDescriptorInput,
    EndpointAddressSpec, EndpointSpec, ExtraDescriptorEntry, IadSpec, InterfaceSpec,
    MAX_CONFIGS, MAX_HID_SUB_DESCRIPTORS, MAX_STRING_UTF16_UNITS, RawConfigEndpointMeta,
    RawInterfaceMeta, StringsSpec,
};
pub use hex_bytes::{HexBytes, HexDecodeError, decode_hex, encode_hex};
pub use profile::{
    ControlAction, ControlRule, DEFAULT_FORWARD_TIMEOUT_MS, DeviceProfile, DisconnectPolicy,
    FallbackAction, MAX_BUFFERS, MAX_CONTROL_RULES, MAX_FORWARD_TIMEOUT_MS, MAX_STATIC_BYTES_LEN,
    MIN_FORWARD_TIMEOUT_MS, ProfileError, SetupMatcher, StaticBytes,
};
pub use tap::{
    CommandTapDetail, Ep0Outcome, Ep0ReplyKind, Ep0SetupAction, Ep0Source, MAX_TAP_PAYLOAD_BYTES,
    MAX_TAP_STRING_BYTES, ObserveCategory, ObserveFilter, TapPayload, TapRecord,
    truncate_tap_string,
};
pub use usb::{
    EpDir, EpTransfer, HID_REQ_GET_IDLE, HID_REQ_GET_PROTOCOL, HID_REQ_GET_REPORT,
    HID_REQ_SET_IDLE, HID_REQ_SET_PROTOCOL, HID_REQ_SET_REPORT, SetupPacket, USB_DIR_IN,
    USB_DIR_OUT, USB_DT_BOS, USB_DT_CONFIGURATION, USB_DT_DEVICE, USB_DT_DEVICE_QUALIFIER,
    USB_DT_ENDPOINT, USB_DT_HID, USB_DT_HID_PHYSICAL, USB_DT_HID_REPORT, USB_DT_INTERFACE,
    USB_DT_INTERFACE_ASSOCIATION, USB_DT_OTHER_SPEED_CONFIG, USB_DT_STRING,
    USB_FEATURE_ENDPOINT_HALT, USB_RECIP_DEVICE, USB_RECIP_ENDPOINT, USB_RECIP_INTERFACE,
    USB_RECIP_MASK, USB_RECIP_OTHER, USB_REQ_CLEAR_FEATURE, USB_REQ_GET_CONFIGURATION,
    USB_REQ_GET_DESCRIPTOR, USB_REQ_GET_INTERFACE, USB_REQ_GET_STATUS, USB_REQ_SET_ADDRESS,
    USB_REQ_SET_CONFIGURATION, USB_REQ_SET_DESCRIPTOR, USB_REQ_SET_FEATURE, USB_REQ_SET_INTERFACE,
    USB_REQ_SYNCH_FRAME, USB_TYPE_CLASS, USB_TYPE_MASK, USB_TYPE_STANDARD, USB_TYPE_VENDOR,
    UsbSpeed,
};
pub use wire::{
    BINARY_FLAG_EXPECT_REPLY, BINARY_FLAG_ZERO, BINARY_HEADER_LEN, BINARY_KIND_EP0_IN_DATA,
    BINARY_KIND_EP0_REQUEST, BINARY_KIND_EP_IN_DATA, BINARY_KIND_EP_OUT_DATA, BinaryFrame,
    BinaryFrameError, BusEvent, ClientMessage, ClientRole, DaemonStatus, DeviceState,
    Ep0ReplyAction, ErrorCode, MAX_BUFFER_BYTES, MAX_EP0_OUT_LEN, MAX_EP_IN_PAYLOAD_BYTES,
    MAX_EP_IN_QUEUE_BYTES, MAX_EP_IN_QUEUE_ITEMS, MAX_EP_OUT_QUEUE_BYTES, MAX_EP_OUT_QUEUE_ITEMS,
    MAX_PRE_AUTH_MESSAGE_BYTES, MAX_TOTAL_IN_QUEUE_ITEMS, MAX_WS_MESSAGE_BYTES, PROTOCOL_VERSION,
    RECONNECT_SETTLE_MS, ResolvedEndpoint, ServerMessage, UdcEntry,
};
