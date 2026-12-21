use serde::{Deserialize, Serialize};

pub const USB_DIR_OUT: u8 = 0x00;
pub const USB_DIR_IN: u8 = 0x80;

pub const USB_TYPE_MASK: u8 = 0x60;
pub const USB_TYPE_STANDARD: u8 = 0x00;
pub const USB_TYPE_CLASS: u8 = 0x20;
pub const USB_TYPE_VENDOR: u8 = 0x40;

pub const USB_RECIP_MASK: u8 = 0x1F;
pub const USB_RECIP_DEVICE: u8 = 0x00;
pub const USB_RECIP_INTERFACE: u8 = 0x01;
pub const USB_RECIP_ENDPOINT: u8 = 0x02;
pub const USB_RECIP_OTHER: u8 = 0x03;

pub const USB_REQ_GET_STATUS: u8 = 0x00;
pub const USB_REQ_CLEAR_FEATURE: u8 = 0x01;
pub const USB_REQ_SET_FEATURE: u8 = 0x03;
pub const USB_REQ_SET_ADDRESS: u8 = 0x05;
pub const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const USB_REQ_SET_DESCRIPTOR: u8 = 0x07;
pub const USB_REQ_GET_CONFIGURATION: u8 = 0x08;
pub const USB_REQ_SET_CONFIGURATION: u8 = 0x09;
pub const USB_REQ_GET_INTERFACE: u8 = 0x0A;
pub const USB_REQ_SET_INTERFACE: u8 = 0x0B;
pub const USB_REQ_SYNCH_FRAME: u8 = 0x0C;

pub const USB_DT_DEVICE: u8 = 0x01;
pub const USB_DT_CONFIGURATION: u8 = 0x02;
pub const USB_DT_STRING: u8 = 0x03;
pub const USB_DT_INTERFACE: u8 = 0x04;
pub const USB_DT_ENDPOINT: u8 = 0x05;
pub const USB_DT_DEVICE_QUALIFIER: u8 = 0x06;
pub const USB_DT_OTHER_SPEED_CONFIG: u8 = 0x07;
pub const USB_DT_INTERFACE_ASSOCIATION: u8 = 0x0B;
pub const USB_DT_BOS: u8 = 0x0F;
pub const USB_DT_HID: u8 = 0x21;
pub const USB_DT_HID_REPORT: u8 = 0x22;
pub const USB_DT_HID_PHYSICAL: u8 = 0x23;

pub const HID_REQ_GET_REPORT: u8 = 0x01;
pub const HID_REQ_GET_IDLE: u8 = 0x02;
pub const HID_REQ_GET_PROTOCOL: u8 = 0x03;
pub const HID_REQ_SET_REPORT: u8 = 0x09;
pub const HID_REQ_SET_IDLE: u8 = 0x0A;
pub const HID_REQ_SET_PROTOCOL: u8 = 0x0B;

pub const USB_FEATURE_ENDPOINT_HALT: u16 = 0x0000;

/// Numeric values match Linux `<uapi/linux/usb/ch9.h>` (`enum usb_device_speed`).
/// Value 4 (`USB_SPEED_WIRELESS`) is intentionally absent, so `Super` is 5.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u32)]
pub enum UsbSpeed {
    Low = 1,
    Full = 2,
    #[default]
    High = 3,
    Super = 5,
}

impl UsbSpeed {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Low),
            2 => Some(Self::Full),
            3 => Some(Self::High),
            5 => Some(Self::Super),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpDir {
    In,
    Out,
}

impl EpDir {
    pub const fn is_in(self) -> bool {
        matches!(self, Self::In)
    }

    pub const fn from_addr(ep_addr: u8) -> Self {
        if (ep_addr & USB_DIR_IN) != 0 {
            Self::In
        } else {
            Self::Out
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpTransfer {
    Interrupt,
    Bulk,
}

impl EpTransfer {
    pub const fn bm_attributes(self) -> u8 {
        match self {
            Self::Bulk => 0x02,
            Self::Interrupt => 0x03,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SetupPacket {
    pub bm_request_type: u8,
    pub b_request: u8,
    pub w_value: u16,
    pub w_index: u16,
    pub w_length: u16,
}

impl SetupPacket {
    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self {
            bm_request_type: bytes[0],
            b_request: bytes[1],
            w_value: u16::from_le_bytes([bytes[2], bytes[3]]),
            w_index: u16::from_le_bytes([bytes[4], bytes[5]]),
            w_length: u16::from_le_bytes([bytes[6], bytes[7]]),
        }
    }

    pub const fn to_bytes(self) -> [u8; 8] {
        let w_value = self.w_value.to_le_bytes();
        let w_index = self.w_index.to_le_bytes();
        let w_length = self.w_length.to_le_bytes();
        [
            self.bm_request_type,
            self.b_request,
            w_value[0],
            w_value[1],
            w_index[0],
            w_index[1],
            w_length[0],
            w_length[1],
        ]
    }

    pub const fn is_in(self) -> bool {
        (self.bm_request_type & USB_DIR_IN) != 0
    }

    pub const fn request_type(self) -> u8 {
        self.bm_request_type & USB_TYPE_MASK
    }

    pub const fn recipient(self) -> u8 {
        self.bm_request_type & USB_RECIP_MASK
    }

    pub const fn descriptor_type(self) -> u8 {
        (self.w_value >> 8) as u8
    }

    pub const fn descriptor_index(self) -> u8 {
        (self.w_value & 0x00FF) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_speed_matches_linux_ch9_values() {
        assert_eq!(UsbSpeed::default(), UsbSpeed::High);
        assert_eq!(UsbSpeed::Low.as_u32(), 1);
        assert_eq!(UsbSpeed::Full.as_u32(), 2);
        assert_eq!(UsbSpeed::High.as_u32(), 3);
        assert_eq!(UsbSpeed::Super.as_u32(), 5);
        assert_eq!(UsbSpeed::from_u32(4), None);
        assert_eq!(UsbSpeed::from_u32(0), None);
    }

    #[test]
    fn setup_packet_round_trips_and_decodes_fields() {
        let raw = [0x81, USB_REQ_GET_DESCRIPTOR, 0x02, 0x22, 0x01, 0x00, 0x3F, 0x00];
        let setup = SetupPacket::from_bytes(raw);
        assert_eq!(setup.bm_request_type, 0x81);
        assert_eq!(setup.b_request, USB_REQ_GET_DESCRIPTOR);
        assert_eq!(setup.w_value, 0x2202);
        assert_eq!(setup.w_index, 0x0001);
        assert_eq!(setup.w_length, 0x003F);
        assert!(setup.is_in());
        assert_eq!(setup.request_type(), USB_TYPE_STANDARD);
        assert_eq!(setup.recipient(), USB_RECIP_INTERFACE);
        assert_eq!(setup.descriptor_type(), USB_DT_HID_REPORT);
        assert_eq!(setup.descriptor_index(), 0x02);
        assert_eq!(setup.to_bytes(), raw);
    }

    #[test]
    fn setup_packet_identifies_out_class_and_endpoint_fields() {
        let setup = SetupPacket::from_bytes([0x22, HID_REQ_SET_REPORT, 0x01, 0x03, 0x02, 0x00, 8, 0]);
        assert!(!setup.is_in());
        assert_eq!(setup.request_type(), USB_TYPE_CLASS);
        assert_eq!(setup.recipient(), USB_RECIP_ENDPOINT);
        assert_eq!(EpDir::from_addr(0x81), EpDir::In);
        assert_eq!(EpDir::from_addr(0x02), EpDir::Out);
        assert_eq!(EpTransfer::Bulk.bm_attributes(), 0x02);
        assert_eq!(EpTransfer::Interrupt.bm_attributes(), 0x03);
    }
}
