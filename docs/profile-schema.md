# `fake-usbd` Device Profile and Descriptor Schema

This document specifies the JSON format, binary descriptor layouts, bitfields, limits, and validation rules for `DeviceProfile` files consumed by `fake-usbd` (`--profile` or the `configure` WebSocket command) and `fake-usbd-cli`.

Related documents:
- [protocol.md](protocol.md): WebSocket framing, `HexBytes`, `u8_map`, `EP0` Action Matrix, and control routing precedence.
- [hardware-notes.md](hardware-notes.md): Linux `< 6.18` `4096`-byte transfer limits and Allwinner H3 `musb_hdrc` constraints (speed, `mult`, and in-kernel `EP0` handling).

Example profiles included in the repository:
- [hid-keyboard.json](../profiles/hid-keyboard.json): structured boot HID keyboard with buffered LEDs and `last_key` reports.
- [hid-feature-custom.json](../profiles/hid-feature-custom.json): structured vendor HID device combining buffered Feature Report ID 1 and forwarded Feature Report ID 2.
- [raw-minimal.json](../profiles/raw-minimal.json): raw device and configuration descriptors for a vendor-class interrupt endpoint. It sets `allow_nonstandard: true`, although its descriptor bytes also pass standard validation.

## 1. JSON Encoding Conventions

Every profile struct and tagged enum enables `deny_unknown_fields`, so unrecognized keys fail JSON deserialization before validation runs.

- Integer fields (`u8`, `u16`, `u32`) are decimal JSON integers (for example, `4617` for `0x1209`, `1033` for `0x0409`).
- Byte strings use `HexBytes`: serialization emits compact lowercase hex; deserialization accepts empty/whitespace strings, whitespace-separated tokens, and one optional `0x` or `0X` prefix per token, while rejecting bare prefixes, odd digit counts per token, non-whitespace separators, and non-hex characters. See [protocol.md](protocol.md) for details.
- Integer-keyed maps (`descriptors.strings.entries`) use `u8_map`: keys are decimal `u8` strings (for example, `"1"`, `"2"`). Out-of-range keys, non-numeric keys, and duplicate parsed keys (such as `"01"` and `"1"`) are rejected.
- Optional fields typed as `Option<T>` accept omission or `null`. Non-`Option` fields with a default value accept omission and reject `null`.

## 2. Top-Level `DeviceProfile`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `name` | `string` | Yes | None | Reported in `DaemonStatus.active_profile` |
| `speed` | `UsbSpeed` | No | `"high"` | `"low"`, `"full"`, `"high"`, or `"super"` (rejects `null`) |
| `udc_driver` | `string \| null` | No | `null` | Overrides daemon `--udc-driver` when set |
| `udc_device` | `string \| null` | No | `null` | Overrides daemon `--udc-device` when set |
| `disconnect_policy` | `DisconnectPolicy` | No | `"detach"` | `"detach"` or `"keep_attached"` (rejects `null`) |
| `allow_nonstandard` | `bool` | No | `false` | Converts standard violations into warnings (rejects `null`) |
| `descriptors` | `DescriptorSpec` | Yes | None | Device, configs, strings, and extra descriptors |
| `control_rules` | `ControlRule[]` | No | `[]` | Evaluated in order before built-in handlers (max `256`, rejects `null`) |
| `default_unmatched` | `ControlAction` | No | `forward` (`200` ms, fallback `stall`) | Used when no rule and no built-in handler matches (rejects `null`) |
| `initial_buffers` | `map<string, HexBytes>` | No | `{}` | Initial contents for named control buffers (max `4096` bytes each, rejects `null`) |

`DeviceProfile` is validated and compiled during startup (`--profile`) and on every `configure` command, before any active session is detached.

## 3. USB Speed Matrix

Numeric `ch9` values match Linux `<uapi/linux/usb/ch9.h>` (`enum usb_device_speed`). Value `4` (`USB_SPEED_WIRELESS`) is unused.

| `speed` | `ch9` Value | Valid `max_packet_size0` | Bulk `wMaxPacketSize` | Interrupt `wMaxPacketSize` | Interrupt `bInterval` | Bulk `bInterval` |
| --- | --- | --- | --- | --- | --- | --- |
| `"low"` | `1` | `8` | Disallowed (standard violation) | `mult == 0`, `base` in `1..=8` | `1..=255` | `0..=255` (unchecked) |
| `"full"` | `2` | `8`, `16`, `32`, or `64` | `mult == 0`, `base` in `{8, 16, 32, 64}` | `mult == 0`, `base` in `1..=64` | `1..=255` | `0..=255` (unchecked) |
| `"high"` | `3` (default) | `64` | `mult == 0`, `base == 512` | `mult` in `0..=2`, `base` in `1..=1024` | `1..=16` | `0..=255` (unchecked) |
| `"super"` | `5` | `9` (encodes `512` bytes) | `mult == 0`, `base == 1024` | `mult == 0`, `base` in `1..=1024` | `1..=16` | `0..=255` (unchecked) |

Notes:
- Effective `EP0` max packet size is computed as `512` when `speed == "super"` and device descriptor byte `7` is `9`. Otherwise it equals device descriptor byte `7`, or `64` if a raw device descriptor has fewer than `8` bytes.
- Regardless of speed, `base` (`wMaxPacketSize & 0x07FF`) must always be nonzero (hard error).
- On Allwinner H3 `musb_hdrc`, use `"speed": "high"` and `mult == 0`. See [hardware-notes.md](hardware-notes.md).

## 4. Descriptor Binary Layouts and Bitfields

All multi-byte descriptor fields are encoded little-endian. For `bmRequestType`, `wValue`, and binary frame `flags` bitfields, see [protocol.md](protocol.md).

### 4.1 Device Descriptor (`18` bytes, `bDescriptorType = 0x01`)

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `18` |
| `1` | `1` | `bDescriptorType` | `0x01` |
| `2` | `2` | `bcdUSB` | `bcd_usb` (LE) |
| `4` | `1` | `bDeviceClass` | `device_class` |
| `5` | `1` | `bDeviceSubClass` | `device_subclass` |
| `6` | `1` | `bDeviceProtocol` | `device_protocol` |
| `7` | `1` | `bMaxPacketSize0` | `max_packet_size0` |
| `8` | `2` | `idVendor` | `vendor_id` (LE) |
| `10` | `2` | `idProduct` | `product_id` (LE) |
| `12` | `2` | `bcdDevice` | `bcd_device` (LE) |
| `14` | `1` | `iManufacturer` | `manufacturer_index` |
| `15` | `1` | `iProduct` | `product_index` |
| `16` | `1` | `iSerialNumber` | `serial_index` |
| `17` | `1` | `bNumConfigurations` | `num_configurations`, or `configs.len()` |

### 4.2 Configuration Descriptor (`9` bytes, `bDescriptorType = 0x02`)

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `9` |
| `1` | `1` | `bDescriptorType` | `0x02` |
| `2` | `2` | `wTotalLength` | Computed total byte length of the config block (LE, max `65535`) |
| `4` | `1` | `bNumInterfaces` | Count of distinct `interface_number` values (max `255`) |
| `5` | `1` | `bConfigurationValue` | `config_value` |
| `6` | `1` | `iConfiguration` | `config_string_index` |
| `7` | `1` | `bmAttributes` | `attributes` |
| `8` | `1` | `bMaxPower` | `(max_power_ma / 2).min(255) as u8` |

`bMaxPower` uses integer division (odd mA values truncate down) and saturates at `255` when `max_power_ma > 510`.

#### Configuration `bmAttributes` Bitfield

| Bits | Mask | Meaning | Rule / Effect |
| --- | --- | --- | --- |
| `7` | `0x80` | Bus-powered (reserved, always `1` in USB 2.0) | Must be `1` (standard violation if `0` in structured config) |
| `6` | `0x40` | Self-powered | Sets `self_powered` returned by `GET_STATUS(Device)` |
| `5` | `0x20` | Remote wakeup | Preserved on wire (standard handlers do not emulate remote wakeup) |
| `4:0` | `0x1F` | Reserved | Must be `0` (standard violation if nonzero in structured config) |

For raw configs, `self_powered` is read from `bytes[7] & 0x40` (or `false` if `bytes.len() < 8`).

### 4.3 Interface Association Descriptor / IAD (`8` bytes, `bDescriptorType = 0x0B`)

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `8` |
| `1` | `1` | `bDescriptorType` | `0x0B` |
| `2` | `1` | `bFirstInterface` | `first_interface` |
| `3` | `1` | `bInterfaceCount` | `interface_count` |
| `4` | `1` | `bFunctionClass` | `function_class` |
| `5` | `1` | `bFunctionSubClass` | `function_subclass` |
| `6` | `1` | `bFunctionProtocol` | `function_protocol` |
| `7` | `1` | `iFunction` | `function_string_index` |

### 4.4 Interface Descriptor (`9` bytes, `bDescriptorType = 0x04`)

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `9` |
| `1` | `1` | `bDescriptorType` | `0x04` |
| `2` | `1` | `bInterfaceNumber` | `interface_number` |
| `3` | `1` | `bAlternateSetting` | `alt_setting` |
| `4` | `1` | `bNumEndpoints` | `endpoints.len()` (max `255`) |
| `5` | `1` | `bInterfaceClass` | `class` |
| `6` | `1` | `bInterfaceSubClass` | `subclass` |
| `7` | `1` | `bInterfaceProtocol` | `protocol` |
| `8` | `1` | `iInterface` | `string_index` |

### 4.5 HID Descriptor (`6 + 3 * N` bytes, `bDescriptorType = 0x21`)

Let `N = report_descriptors.len() + physical_descriptors.len()` (hard limit `83`, because `6 + 3 * 83 = 255` fits in `u8`).

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `6 + 3 * N` |
| `1` | `1` | `bDescriptorType` | `0x21` |
| `2` | `2` | `bcdHID` | `bcd_hid` (LE) |
| `4` | `1` | `bCountryCode` | `country_code` |
| `5` | `1` | `bNumDescriptors` | `N` |
| `6 + 3*i` | `1` | `bDescriptorType[i]` | `0x22` (report) for all report entries, then `0x23` (physical) |
| `7 + 3*i` | `2` | `wDescriptorLength[i]` | Byte length of sub-descriptor `i` (LE, max `65535`) |

### 4.6 Endpoint Descriptor (`7` bytes on wire, `bDescriptorType = 0x05`)

| Offset | Size | Field | Structured Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `7` |
| `1` | `1` | `bDescriptorType` | `0x05` |
| `2` | `1` | `bEndpointAddress` | `ep_addr` (or placeholder `0x80` IN / `0x00` OUT until patched on `connect`) |
| `3` | `1` | `bmAttributes` | `0x02` (`"bulk"`) or `0x03` (`"interrupt"`) |
| `4` | `2` | `wMaxPacketSize` | `max_packet_size` (LE) |
| `6` | `1` | `bInterval` | `interval` |

When passing an endpoint descriptor to Linux `USB_RAW_IOCTL_EP_ENABLE`, the daemon stores it in a 9-byte `struct usb_endpoint_descriptor` with bytes `7` (`bRefresh`) and `8` (`bSynchAddress`) set to `0`. Only bytes `0..7` are emitted into structured configuration descriptors. The compiler does not synthesize SuperSpeed Endpoint Companion descriptors (`0x30`); profiles that require `0x30` inside a configuration descriptor must use `mode: "raw"` for that configuration.

#### Endpoint Bitfields

`bEndpointAddress`:

| Bits | Mask | Field | Meaning |
| --- | --- | --- | --- |
| `7` | `0x80` | Direction | `0` = OUT, `1` = IN |
| `6:4` | `0x70` | Reserved | Must be `0` (hard error if nonzero) |
| `3:0` | `0x0F` | Endpoint number | Must be in `1..=15` (hard error if `0` for non-EP0 endpoints) |

`bmAttributes`:

| Bits | Mask | Value | Transfer Type |
| --- | --- | --- | --- |
| `7:2` | `0xFC` | `0` | Unused for Bulk and Interrupt |
| `1:0` | `0x03` | `0x02` | `"bulk"` |
| `1:0` | `0x03` | `0x03` | `"interrupt"` |

`wMaxPacketSize`:

| Bits | Mask | Field | Meaning |
| --- | --- | --- | --- |
| `15:13` | `0xE000` | Reserved | Must be `0` (standard violation if nonzero) |
| `12:11` | `0x1800` | `mult` | Additional transactions per microframe (`0..=2` valid only for High Speed Interrupt; `0` otherwise) |
| `10:0` | `0x07FF` | `base` | Base max packet size in bytes (must be nonzero; hard error if `0`) |

The effective per-microframe packet size is `base * (1 + mult)`.

### 4.7 String Descriptor (`2 + 2 * U` bytes, `bDescriptorType = 0x03`)

Let `U` be the number of UTF-16LE code units in the string (hard limit `126`, so `bLength <= 254`; characters outside the Basic Multilingual Plane count as `2` code units).

| Offset | Size | Field | Source / Constant |
| --- | --- | --- | --- |
| `0` | `1` | `bLength` | `2 + 2 * U` (`4` for index `0` LANGID) |
| `1` | `1` | `bDescriptorType` | `0x03` |
| `2` | `2 * U` | `bString` | UTF-16LE code units (for index `0`: single `u16` `lang_id` LE) |

## 5. `descriptors` Schema

### 5.1 `DescriptorSpec`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `device` | `DeviceDescriptorInput` | Yes | None | Tagged by `"mode"` |
| `configs` | `ConfigDescriptorInput[]` | Yes | None | Tagged by `"mode"`; empty array is a standard violation (max `255`) |
| `strings` | `StringsSpec` | No | `{"lang_id": 1033, "entries": {}}` | Single-locale generated string descriptors (rejects `null`) |
| `extra_descriptors` | `ExtraDescriptorEntry[]` | No | `[]` | Arbitrary `0x80 GET_DESCRIPTOR` entries (rejects `null`) |

### 5.2 `descriptors.device` (`DeviceDescriptorInput`)

Tagged by `"mode"`.

Mode `"structured"`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `bcd_usb` | `u16` | Yes | None | USB release number in BCD (for example, `512` for `0x0200`) |
| `device_class` | `u8` | Yes | None | `bDeviceClass` |
| `device_subclass` | `u8` | Yes | None | `bDeviceSubClass` |
| `device_protocol` | `u8` | Yes | None | `bDeviceProtocol` |
| `max_packet_size0` | `u8` | Yes | None | Checked against speed matrix (standard violation) |
| `vendor_id` | `u16` | Yes | None | `idVendor` |
| `product_id` | `u16` | Yes | None | `idProduct` |
| `bcd_device` | `u16` | Yes | None | Device release number in BCD |
| `manufacturer_index` | `u8` | No | `0` | String descriptor index (rejects `null`) |
| `product_index` | `u8` | No | `0` | String descriptor index (rejects `null`) |
| `serial_index` | `u8` | No | `0` | String descriptor index (rejects `null`) |
| `num_configurations` | `u8 \| null` | No | `configs.len()` | Accepts omitted or `null` |

Mode `"raw"`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `bytes` | `HexBytes` | Yes | Standard check expects length `18` and `bytes[1] == 0x01` |

### 5.3 `descriptors.configs[]` (`ConfigDescriptorInput`)

Tagged by `"mode"`.

#### Mode `"structured"`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `config_value` | `u8` | Yes | None | Must be `>= 1` and unique across `configs` |
| `attributes` | `u8` | Yes | None | `bmAttributes`; bit `6` (`0x40`) sets `self_powered` |
| `max_power_ma` | `u16` | Yes | None | Encoded into `bMaxPower` as `(max_power_ma / 2).min(255)` |
| `config_string_index` | `u8` | No | `0` | `iConfiguration` (rejects `null`) |
| `iads` | `IadSpec[]` | No | `[]` | Interface Association Descriptors (rejects `null`) |
| `interfaces` | `InterfaceSpec[]` | Yes | None | Sorted by `(interface_number, alt_setting)` before emission |

Compilation order for structured configs:
1. Interfaces are sorted by `(interface_number, alt_setting)` ascending.
2. Each valid IAD is checked in declaration order (must have `interface_count >= 1`, `first_interface + interface_count - 1 <= 255`, an existing `(first_interface, 0)` interface, and no overlap with any earlier accepted IAD). Accepted IADs are emitted immediately before `(first_interface, 0)` (at most one accepted IAD can target a given `first_interface`, because every accepted IAD spans at least one interface and overlaps are rejected).
3. Invalid IADs (when `allow_nonstandard: true`) do not enter the accepted overlap list and are appended at the end of the configuration descriptor bytes.
4. For each interface, the compiler emits the 9-byte interface descriptor, each `class_descriptors[]` entry configured for inclusion in the config, and each 7-byte endpoint descriptor.
5. `auto` endpoints emit placeholder address bytes (`0x80` for IN, `0x00` for OUT) and record their patch offsets so the allocator can patch the resolved `bEndpointAddress` on host `connect`.

`IadSpec`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `first_interface` | `u8` | Yes | None | `bFirstInterface` |
| `interface_count` | `u8` | Yes | None | `bInterfaceCount` |
| `function_class` | `u8` | Yes | None | `bFunctionClass` |
| `function_subclass` | `u8` | Yes | None | `bFunctionSubClass` |
| `function_protocol` | `u8` | Yes | None | `bFunctionProtocol` |
| `function_string_index` | `u8` | No | `0` | `iFunction` (rejects `null`) |

`InterfaceSpec`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `interface_number` | `u8` | Yes | None | `bInterfaceNumber` |
| `alt_setting` | `u8` | No | `0` | `bAlternateSetting` (rejects `null`) |
| `class` | `u8` | Yes | None | `bInterfaceClass` |
| `subclass` | `u8` | Yes | None | `bInterfaceSubClass` |
| `protocol` | `u8` | Yes | None | `bInterfaceProtocol` |
| `string_index` | `u8` | No | `0` | `iInterface` (rejects `null`) |
| `class_descriptors` | `ClassDescriptorSpec[]` | No | `[]` | Tagged by `"mode"` (rejects `null`) |
| `endpoints` | `EndpointSpec[]` | No | `[]` | Max `255` per interface alt setting (rejects `null`) |

`ClassDescriptorSpec` (tagged by `"mode"`):

| Mode | Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- | --- |
| `"hid"` | `bcd_hid` | `u16` | Yes | None | Emits `0x21` into config and registers `(cfg, iface, alt, 0x21, 0)` |
| `"hid"` | `country_code` | `u8` | No | `0` | `bCountryCode` (rejects `null`) |
| `"hid"` | `report_descriptors` | `HexBytes[]` | Yes | None | Registers 0-based `(cfg, iface, alt, 0x22, index)` |
| `"hid"` | `physical_descriptors` | `HexBytes[]` | No | `[]` | Registers 0-based `(cfg, iface, alt, 0x23, index)` (rejects `null`) |
| `"raw"` | `desc_type` | `u8` | Yes | None | Descriptor type for `0x81 GET_DESCRIPTOR` |
| `"raw"` | `desc_index` | `u8` | Yes | None | Descriptor index for `0x81 GET_DESCRIPTOR` |
| `"raw"` | `include_in_config` | `bool` | Yes | None | Appends `bytes` into the configuration descriptor when `true` |
| `"raw"` | `bytes` | `HexBytes` | Yes | None | Registered under `(cfg, iface, alt, desc_type, desc_index)` even when `include_in_config` is `false` |

`EndpointSpec`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `address` | `EndpointAddressSpec` | Yes | `{"mode": "fixed", "ep_addr": <u8>}` or `{"mode": "auto", "dir": "in" \| "out"}` |
| `transfer` | `EpTransfer` | Yes | `"interrupt"` or `"bulk"` |
| `max_packet_size` | `u16` | Yes | Raw `wMaxPacketSize` (base bits `10:0` plus optional `mult` bits `12:11`) |
| `interval` | `u8` | Yes | `bInterval` |

#### Mode `"raw"`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `config_value` | `u8` | Yes | None | Routing metadata kept separate from `bytes[5]` so malformed wire values remain testable |
| `max_power_ma` | `u16` | Yes | None | Used for `vbus_draw` units `(max_power_ma / 2).min(255)`; must be `<= 500` and even (standard violation otherwise) |
| `bytes` | `HexBytes` | Yes | None | Sent verbatim; compiler does not patch `wTotalLength` or `bMaxPower` |
| `interfaces` | `RawInterfaceMeta[]` | No | `[]` | `{ "interface_number": u8, "alt_setting": u8 }` (rejects `null`) |
| `endpoints` | `RawConfigEndpointMeta[]` | No | `[]` | Flat struct; `auto` addressing is forbidden (rejects `null`) |

`RawConfigEndpointMeta`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `ep_addr` | `u8` | Yes | Fixed non-EP0 address (`ep_num` in `1..=15`, bits `6:4 == 0`) |
| `transfer` | `EpTransfer` | Yes | `"interrupt"` or `"bulk"` |
| `max_packet_size` | `u16` | Yes | Raw `wMaxPacketSize` |
| `interval` | `u8` | Yes | `bInterval` |
| `interface` | `u8` | Yes | Owning interface number |
| `alt_setting` | `u8` | Yes | Owning alternate setting |

In raw configs, `interfaces` is unioned with every `(ep.interface, ep.alt_setting)` from `endpoints` and deduplicated/sorted in a `BTreeSet`. Raw configs skip the `alt_setting == 0`, duplicate `(interface_number, alt_setting)`, `bmAttributes`, and `u8` interface/endpoint count checks.

### 5.4 `descriptors.strings` (`StringsSpec`)

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `lang_id` | `u16` | No | `1033` (`0x0409`) | Must be nonzero when `entries` is non-empty (rejects `null`) |
| `entries` | `u8_map<string>` | No | `{}` | Keys are decimal strings in `"1"` to `"255"`; `"0"` is forbidden (rejects `null`) |

When `lang_id != 0`, the compiler always emits string index `0` (key `(0, 0)`, bytes `[4, 0x03, lang_lo, lang_hi]`), even if `entries` is empty. When `lang_id == 0` and `entries` is empty, no generated string descriptors are stored.

### 5.5 `descriptors.extra_descriptors` (`ExtraDescriptorEntry[]`)

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `desc_type` | `u8` | Yes | None | Descriptor type matched against `wValue >> 8` |
| `desc_index` | `u8` | Yes | None | Descriptor index matched against `wValue & 0x00FF` |
| `lang_id` | `u16` | No | `0` | Matched against `wIndex` (rejects `null`) |
| `bytes` | `HexBytes` | Yes | None | Raw descriptor bytes returned verbatim |

Entries are inserted into a map keyed by `(desc_type, desc_index, lang_id)`, so duplicate keys silently overwrite earlier entries. During `0x80 GET_DESCRIPTOR`, `extra_descriptors` is checked before generated device, configuration, and string descriptors (including custom LANGID index `0` or extra locales). See [protocol.md](protocol.md) for the full lookup fallback order.

## 6. `control_rules`, Actions, and `initial_buffers`

### 6.1 `ControlRule`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `name` | `string \| null` | No | `null` | Optional human-readable label |
| `matcher` | `SetupMatcher` | Yes | None | All present predicates are AND-ed together |
| `action` | `ControlAction` | Yes | None | Tagged by `"action"` |

### 6.2 `SetupMatcher`

All fields are optional and accept omission or `null`. An empty `{}` matcher matches every `SETUP` packet.

| Field | Type | Default Mask | Match Rule |
| --- | --- | --- | --- |
| `bm_request_type` | `u8 \| null` | `0xFF` | `(pkt.bm_request_type & mask) == (expected & mask)` |
| `bm_request_type_mask` | `u8 \| null` | None | Requires `bm_request_type` |
| `b_request` | `u8 \| null` | Exact | `pkt.b_request == expected` (no mask field) |
| `w_value` | `u16 \| null` | `0xFFFF` | `(pkt.w_value & mask) == (expected & mask)` |
| `w_value_mask` | `u16 \| null` | None | Requires `w_value` |
| `w_index` | `u16 \| null` | `0xFFFF` | `(pkt.w_index & mask) == (expected & mask)` |
| `w_index_mask` | `u16 \| null` | None | Requires `w_index` |
| `w_length_min` | `u16 \| null` | None | Inclusive: `pkt.w_length >= min` |
| `w_length_max` | `u16 \| null` | None | Inclusive: `pkt.w_length <= max` |

### 6.3 `ControlAction` and `FallbackAction`

Tagged by `"action"`. See [protocol.md](protocol.md) for the `EP0` Action Matrix defining exact behavior for each request direction and `wLength`.

| `"action"` | Fields | Defaults | Valid in `fallback` |
| --- | --- | --- | --- |
| `"static_bytes"` | `bytes: HexBytes`, `truncate?: bool`, `auto_zlp?: bool` | `truncate: true`, `auto_zlp: true` | Yes |
| `"buffer"` | `buffer_id: string`, `notify_on_write?: bool` | `notify_on_write: false` | No |
| `"ack"` | None | None | Yes |
| `"stall"` | None | None | Yes |
| `"forward"` | `timeout_ms?: u32`, `fallback: FallbackAction` | `timeout_ms: 200` (`fallback` required) | No |

`static_bytes.bytes` has a hard limit of `65535` bytes in both direct rules and `forward.fallback`. `forward.timeout_ms` must be in `1..=5000`.

### 6.4 `initial_buffers`

`initial_buffers` maps buffer ID strings to `HexBytes` values (max `4096` bytes each). Every `buffer_id` referenced in `control_rules` or `default_unmatched` is pre-seeded with an empty byte vector if absent from `initial_buffers`. The union of buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` must not exceed `64`.

### 6.5 Profile and Descriptor Limits

| Constant | Value | Applies To |
| --- | --- | --- |
| `MAX_CONTROL_RULES` | `256` | `control_rules.len()` |
| `MAX_BUFFERS` | `64` | Unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` |
| `MAX_BUFFER_BYTES` | `4096` | Each value in `initial_buffers` (and `update_buffer`) |
| `MAX_STATIC_BYTES_LEN` | `65535` | `static_bytes.bytes.len()` (direct and `fallback`) |
| `MIN_FORWARD_TIMEOUT_MS` | `1` | Minimum `forward.timeout_ms` |
| `DEFAULT_FORWARD_TIMEOUT_MS` | `200` | Default `forward.timeout_ms` |
| `MAX_FORWARD_TIMEOUT_MS` | `5000` | Maximum `forward.timeout_ms` |
| `MAX_CONFIGS` | `255` | `descriptors.configs.len()` |
| `MAX_HID_SUB_DESCRIPTORS` | `83` | `report_descriptors.len() + physical_descriptors.len()` per HID descriptor |
| `MAX_STRING_UTF16_UNITS` | `126` | UTF-16LE code units per string entry |
| `DEFAULT_LANG_ID` | `1033` (`0x0409`) | Default `descriptors.strings.lang_id` |

## 7. Validation Rules

`DeviceProfile::validate_and_compile` runs profile checks first, then descriptor compilation and checks.

### 7.1 Hard Errors (Always Rejected)

These errors fail even when `allow_nonstandard` is `true`.

`ProfileError`:

| Error Variant | Scope | Condition |
| --- | --- | --- |
| `TooManyControlRules` | Profile | `control_rules.len() > 256` |
| `InitialBufferTooLarge` | Profile | Any `initial_buffers` value exceeds `4096` bytes |
| `MaskWithoutValue` | Matcher | `bm_request_type_mask`, `w_value_mask`, or `w_index_mask` set without its matching value field |
| `InvalidLengthRange` | Matcher | `w_length_min > w_length_max` |
| `StaticBytesTooLarge` | Action / Fallback | `static_bytes.bytes.len() > 65535` |
| `InvalidForwardTimeout` | Action | `forward.timeout_ms` outside `1..=5000` |
| `TooManyBuffers` | Profile | Total unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` exceeds `64` |

`DescriptorError`:

| Error Variant | Scope | Condition |
| --- | --- | --- |
| `TooManyConfigs` | Shared | `descriptors.configs.len() > 255` |
| `ZeroConfigValue` | Shared | `config_value == 0` |
| `DuplicateConfigValue` | Shared | Duplicate `config_value` across `descriptors.configs` |
| `DuplicateInterfaceAlt` | Structured config | Duplicate `(interface_number, alt_setting)` within one config |
| `TooManyInterfaces` | Structured config | Distinct `interface_number` count exceeds `255` |
| `TooManyEndpoints` | Structured config | `endpoints.len()` on an interface alt setting exceeds `255` |
| `ConfigDescriptorTooLong` | Structured config | Computed `wTotalLength > 65535` |
| `HidDescriptorCountOverflow` | Structured config (HID) | `report_descriptors.len() + physical_descriptors.len() > 83` |
| `HidDescriptorTooLong` | Structured config (HID) | Any report or physical descriptor exceeds `65535` bytes |
| `InvalidEndpointAddress` | Shared | Fixed endpoint or `RawConfigEndpointMeta` fails `(ep_addr & 0x0F)` in `1..=15 && (ep_addr & 0x70) == 0` |
| `ZeroBaseMaxPacketSize` | Shared | `(max_packet_size & 0x07FF) == 0` |
| `MissingLangId` | Strings | `strings.lang_id == 0` while `strings.entries` is non-empty |
| `ReservedStringIndexZero` | Strings | Key `"0"` present in `strings.entries` (use `extra_descriptors` to override index `0`) |
| `StringTooLong` | Strings | String exceeds `126` UTF-16LE code units |

### 7.2 Standard Violations (Error or Warning)

When `allow_nonstandard` is `false`, the first violation returns `DescriptorError::StandardViolation`. When `true`, each violation is appended to `warnings` (returned in `configured.warnings` or logged at daemon startup).

| Scope | Condition | Behavior When `allow_nonstandard: true` |
| --- | --- | --- |
| Shared | `descriptors.configs` is empty | Warning emitted; compiles with 0 configs |
| Raw device | `bytes.len() != 18` or `bytes.get(1) != Some(0x01)` | Warning emitted; bytes kept verbatim |
| Structured device | `max_packet_size0` invalid for `speed` (see Section 3) | Warning emitted; value written verbatim |
| Raw config | `bytes.len() < 9` or `bytes.get(1) != Some(0x02)` | Warning emitted; bytes kept verbatim |
| Shared (configs) | `max_power_ma > 500` or `max_power_ma` is odd | Warning emitted; structured `bMaxPower` uses `(max_power_ma / 2).min(255)` |
| Structured config | `(attributes & 0x80) == 0` or `(attributes & 0x1F) != 0` | Warning emitted; byte written verbatim |
| Structured config | Interface is missing `alt_setting == 0` | Warning emitted; sorted interfaces emitted as given |
| Structured config (IAD) | `interface_count == 0` or `first_interface + interface_count - 1 > 255` | Warning emitted; IAD appended at end of config bytes |
| Structured config (IAD) | `first_interface` (with `alt_setting == 0`) is missing from the config | Warning emitted; IAD appended at end of config bytes |
| Structured config (IAD) | IAD range overlaps an earlier accepted IAD (invalid IADs do not enter the accepted range list) | Warning emitted; IAD appended at end of config bytes |
| Structured config (HID) | `report_descriptors` is empty | Warning emitted; emits `0x21` with `bNumDescriptors = physical_descriptors.len()` |
| Structured config (class descriptors) | Duplicate `(config_value, interface, alt_setting, desc_type, desc_index)` | Warning emitted; later entry overwrites earlier entry in `interface_descriptors` |
| Shared (endpoints) | `wMaxPacketSize` reserved bits `15:13` nonzero | Warning emitted; value written verbatim |
| Shared (endpoints) | Low Speed Bulk endpoint, invalid `mult`, or invalid `base` for `(speed, transfer)` (see Section 3) | Warning emitted; value written verbatim |
| Shared (endpoints) | Interrupt `bInterval` outside `1..=16` (High/Super) or equal to `0` (Low/Full) | Warning emitted; value written verbatim |
