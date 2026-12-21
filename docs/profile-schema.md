# Device Profile and Descriptor Schema

Reference for the JSON format, binary descriptor layouts, limits, and validation rules of `DeviceProfile` files accepted by `fake-usbd` (`--profile` or the `configure` command) and `fake-usbd-cli`.

Related documents: [protocol.md](protocol.md) for wire framing, `HexBytes`, `u8_map`, `bEndpointAddress`, and the `EP0` Action Matrix. See [hardware-notes.md](hardware-notes.md) for transfer limits and `musb_hdrc` constraints. See [internals.md](internals.md) for Rust validation error variants.

Example profiles:

- [hid-keyboard.json](../profiles/hid-keyboard.json): structured boot HID keyboard with buffered LEDs and `last_key`.
- [hid-feature-custom.json](../profiles/hid-feature-custom.json): structured vendor HID device with buffered Feature Report ID 1 and forwarded Feature Report ID 2.
- [raw-minimal.json](../profiles/raw-minimal.json): raw device and configuration descriptors for a vendor-class interrupt endpoint. Sets `allow_nonstandard: true`, though its bytes also pass standard validation.

## 1. JSON Encoding Conventions

Every profile struct and tagged enum rejects unknown fields during JSON deserialization, before validation runs.

- Integer fields (`u8`, `u16`, `u32`) are decimal JSON integers, such as 4617 for `0x1209` or 1033 for `0x0409`.
- Byte strings use `HexBytes` and integer-keyed maps (`descriptors.strings.entries`) use `u8_map`. See [protocol.md](protocol.md#5-shared-data-types-and-bitfields) for exact syntax and rejection rules.
- Fields typed as `T | null` accept omission or `null`. Non-nullable fields with a default value accept omission and reject `null`.

## 2. Top-Level `DeviceProfile`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `name` | `string` | Yes | None | Reported in `DaemonStatus.active_profile` |
| `speed` | `UsbSpeed` | No | `"high"` | `"low"`, `"full"`, `"high"`, or `"super"` |
| `udc_driver` | `string \| null` | No | `null` | Overrides daemon `--udc-driver` |
| `udc_device` | `string \| null` | No | `null` | Overrides daemon `--udc-device` |
| `disconnect_policy` | `DisconnectPolicy` | No | `"detach"` | `"detach"` or `"keep_attached"` |
| `allow_nonstandard` | `bool` | No | `false` | Reports standard violations as warnings instead of errors |
| `descriptors` | `DescriptorSpec` | Yes | None | Device, configuration, string, and extra descriptors |
| `control_rules` | `ControlRule[]` | No | `[]` | Evaluated in order before built-in handlers. Max 256. |
| `default_unmatched` | `ControlAction` | No | `forward` (200 ms, fallback `stall`) | Used when no rule and no built-in handler matches |
| `initial_buffers` | `map<string, HexBytes>` | No | `{}` | Initial named buffer contents. Max 4096 bytes each. |

Profiles are validated and compiled on startup and on every `configure` command, before any live session is detached.

## 3. USB Speed Matrix

Numeric `ch9` values match Linux `<uapi/linux/usb/ch9.h>`. Value 4 (`USB_SPEED_WIRELESS`) is unused.

| `speed` | `ch9` | Valid `max_packet_size0` | Bulk `wMaxPacketSize` | Interrupt `wMaxPacketSize` | Interrupt `bInterval` | Bulk `bInterval` |
| --- | --- | --- | --- | --- | --- | --- |
| `"low"` | 1 | 8 | Disallowed (standard violation) | `mult == 0`, `base` in 1..=8 | 1..=255 | 0..=255 (unchecked) |
| `"full"` | 2 | 8, 16, 32, or 64 | `mult == 0`, `base` in {8, 16, 32, 64} | `mult == 0`, `base` in 1..=64 | 1..=255 | 0..=255 (unchecked) |
| `"high"` | 3 (default) | 64 | `mult == 0`, `base == 512` | `mult` in 0..=2, `base` in 1..=1024 | 1..=16 | 0..=255 (unchecked) |
| `"super"` | 5 | 9 (512 bytes) | `mult == 0`, `base == 1024` | `mult == 0`, `base` in 1..=1024 | 1..=16 | 0..=255 (unchecked) |

- Effective `EP0` max packet size is 512 when `speed == "super"` and device descriptor byte 7 is 9. Otherwise it is device descriptor byte 7, or 64 if a raw device descriptor has fewer than 8 bytes.
- Regardless of speed, `base` (`wMaxPacketSize & 0x07FF`) must be nonzero.
- On Allwinner H3 `musb_hdrc`, use `"speed": "high"` and `mult == 0`. See [hardware-notes.md](hardware-notes.md).

## 4. Descriptor Binary Layouts and Bitfields

All multi-byte fields are little-endian. For `bmRequestType`, `wValue`, `bEndpointAddress`, and binary frame `flags`, see [protocol.md](protocol.md#bitfields).

### 4.1 Device Descriptor (18 bytes, `bDescriptorType = 0x01`)

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | 18 |
| 1 | 1 | `bDescriptorType` | `0x01` |
| 2 | 2 | `bcdUSB` | `bcd_usb` (LE) |
| 4 | 1 | `bDeviceClass` | `device_class` |
| 5 | 1 | `bDeviceSubClass` | `device_subclass` |
| 6 | 1 | `bDeviceProtocol` | `device_protocol` |
| 7 | 1 | `bMaxPacketSize0` | `max_packet_size0` |
| 8 | 2 | `idVendor` | `vendor_id` (LE) |
| 10 | 2 | `idProduct` | `product_id` (LE) |
| 12 | 2 | `bcdDevice` | `bcd_device` (LE) |
| 14 | 1 | `iManufacturer` | `manufacturer_index` |
| 15 | 1 | `iProduct` | `product_index` |
| 16 | 1 | `iSerialNumber` | `serial_index` |
| 17 | 1 | `bNumConfigurations` | `num_configurations`, or `configs.len()` |

### 4.2 Configuration Descriptor (9 bytes, `bDescriptorType = 0x02`)

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | 9 |
| 1 | 1 | `bDescriptorType` | `0x02` |
| 2 | 2 | `wTotalLength` | Computed total block length (LE, max 65535) |
| 4 | 1 | `bNumInterfaces` | Distinct `interface_number` count (max 255) |
| 5 | 1 | `bConfigurationValue` | `config_value` |
| 6 | 1 | `iConfiguration` | `config_string_index` |
| 7 | 1 | `bmAttributes` | `attributes` |
| 8 | 1 | `bMaxPower` | `(max_power_ma / 2).min(255) as u8` |

`bMaxPower` truncates odd mA values downward and saturates at 255 above 510 mA.

Configuration `bmAttributes`:

| Bits | Mask | Meaning | Rule or Effect |
| --- | --- | --- | --- |
| 7 | `0x80` | Bus-powered, always 1 in USB 2.0 | Standard check requires 1 in structured configs |
| 6 | `0x40` | Self-powered | Sets `self_powered` returned by `GET_STATUS` (Device) |
| 5 | `0x20` | Remote wakeup | Preserved on the wire; not emulated by built-in handlers |
| 4:0 | `0x1F` | Reserved | Standard check requires 0 in structured configs |

For raw configs, `self_powered` comes from `bytes[7] & 0x40`, or `false` when `bytes.len() < 8`.

### 4.3 Interface Association Descriptor (8 bytes, `bDescriptorType = 0x0B`)

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | 8 |
| 1 | 1 | `bDescriptorType` | `0x0B` |
| 2 | 1 | `bFirstInterface` | `first_interface` |
| 3 | 1 | `bInterfaceCount` | `interface_count` |
| 4 | 1 | `bFunctionClass` | `function_class` |
| 5 | 1 | `bFunctionSubClass` | `function_subclass` |
| 6 | 1 | `bFunctionProtocol` | `function_protocol` |
| 7 | 1 | `iFunction` | `function_string_index` |

### 4.4 Interface Descriptor (9 bytes, `bDescriptorType = 0x04`)

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | 9 |
| 1 | 1 | `bDescriptorType` | `0x04` |
| 2 | 1 | `bInterfaceNumber` | `interface_number` |
| 3 | 1 | `bAlternateSetting` | `alt_setting` |
| 4 | 1 | `bNumEndpoints` | `endpoints.len()` (max 255) |
| 5 | 1 | `bInterfaceClass` | `class` |
| 6 | 1 | `bInterfaceSubClass` | `subclass` |
| 7 | 1 | `bInterfaceProtocol` | `protocol` |
| 8 | 1 | `iInterface` | `string_index` |

### 4.5 HID Descriptor (`6 + 3 * N` bytes, `bDescriptorType = 0x21`)

`N` is `report_descriptors.len() + physical_descriptors.len()`. The hard limit is 83 so `bLength` fits in a `u8`.

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | `6 + 3 * N` |
| 1 | 1 | `bDescriptorType` | `0x21` |
| 2 | 2 | `bcdHID` | `bcd_hid` (LE) |
| 4 | 1 | `bCountryCode` | `country_code` |
| 5 | 1 | `bNumDescriptors` | `N` |
| `6 + 3*i` | 1 | `bDescriptorType[i]` | `0x22` for report entries, then `0x23` for physical entries |
| `7 + 3*i` | 2 | `wDescriptorLength[i]` | Sub-descriptor byte length (LE, max 65535) |

### 4.6 Endpoint Descriptor (7 bytes on wire, `bDescriptorType = 0x05`)

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | 7 |
| 1 | 1 | `bDescriptorType` | `0x05` |
| 2 | 1 | `bEndpointAddress` | `ep_addr`, or `0x80` / `0x00` placeholder until patched on `connect` |
| 3 | 1 | `bmAttributes` | `0x02` (`"bulk"`) or `0x03` (`"interrupt"`) |
| 4 | 2 | `wMaxPacketSize` | `max_packet_size` (LE) |
| 6 | 1 | `bInterval` | `interval` |

For `USB_RAW_IOCTL_EP_ENABLE`, the daemon pads the descriptor to 9 bytes with `bRefresh` and `bSynchAddress` set to 0. Only bytes 0..7 are emitted into structured configuration descriptors. SuperSpeed Endpoint Companion descriptors (`0x30`) are not synthesized. Use `mode: "raw"` when a configuration needs them.

`bmAttributes`:

| Bits | Mask | Value | Transfer Type |
| --- | --- | --- | --- |
| 7:2 | `0xFC` | 0 | Unused for Bulk and Interrupt |
| 1:0 | `0x03` | `0x02` | `"bulk"` |
| 1:0 | `0x03` | `0x03` | `"interrupt"` |

`wMaxPacketSize`:

| Bits | Mask | Field | Meaning |
| --- | --- | --- | --- |
| 15:13 | `0xE000` | Reserved | Standard check requires 0 |
| 12:11 | `0x1800` | `mult` | Extra transactions per microframe: 0..=2 for High Speed Interrupt, 0 otherwise |
| 10:0 | `0x07FF` | `base` | Base max packet size in bytes; must be nonzero |

Effective per-microframe packet size is `base * (1 + mult)`.

### 4.7 String Descriptor (`2 + 2 * U` bytes, `bDescriptorType = 0x03`)

`U` is the UTF-16LE code unit count. The hard limit is 126 units so `bLength <= 254`; characters outside the Basic Multilingual Plane count as 2 units.

| Offset | Size | Field | Source or Constant |
| --- | --- | --- | --- |
| 0 | 1 | `bLength` | `2 + 2 * U`, or 4 for index 0 LANGID |
| 1 | 1 | `bDescriptorType` | `0x03` |
| 2 | `2 * U` | `bString` | UTF-16LE units, or single `u16` `lang_id` LE for index 0 |

## 5. `descriptors` Schema

### 5.1 `DescriptorSpec`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `device` | `DeviceDescriptorInput` | Yes | None | Tagged by `"mode"` |
| `configs` | `ConfigDescriptorInput[]` | Yes | None | Tagged by `"mode"`. Max 255. |
| `strings` | `StringsSpec` | No | `{"lang_id": 1033, "entries": {}}` | Single-locale generated strings |
| `extra_descriptors` | `ExtraDescriptorEntry[]` | No | `[]` | Arbitrary `0x80 GET_DESCRIPTOR` entries |

### 5.2 `descriptors.device`

Tagged by `"mode"`.

Mode `"structured"`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `bcd_usb` | `u16` | Yes | None | USB release in BCD, such as 512 for `0x0200` |
| `device_class` | `u8` | Yes | None | `bDeviceClass` |
| `device_subclass` | `u8` | Yes | None | `bDeviceSubClass` |
| `device_protocol` | `u8` | Yes | None | `bDeviceProtocol` |
| `max_packet_size0` | `u8` | Yes | None | Checked against speed matrix |
| `vendor_id` | `u16` | Yes | None | `idVendor` |
| `product_id` | `u16` | Yes | None | `idProduct` |
| `bcd_device` | `u16` | Yes | None | Device release in BCD |
| `manufacturer_index` | `u8` | No | 0 | String index |
| `product_index` | `u8` | No | 0 | String index |
| `serial_index` | `u8` | No | 0 | String index |
| `num_configurations` | `u8 \| null` | No | `configs.len()` | Overrides `bNumConfigurations` when set |

Mode `"raw"`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `bytes` | `HexBytes` | Yes | Standard check expects length 18 and `bytes[1] == 0x01` |

### 5.3 `descriptors.configs[]`

Tagged by `"mode"`.

#### Mode `"structured"`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `config_value` | `u8` | Yes | None | Must be at least 1 and unique across `configs` |
| `attributes` | `u8` | Yes | None | `bmAttributes`; bit 6 sets `self_powered` |
| `max_power_ma` | `u16` | Yes | None | Encoded as `(max_power_ma / 2).min(255)` |
| `config_string_index` | `u8` | No | 0 | `iConfiguration` |
| `iads` | `IadSpec[]` | No | `[]` | Interface Association Descriptors |
| `interfaces` | `InterfaceSpec[]` | Yes | None | Sorted by `(interface_number, alt_setting)` before emission |

Compilation order for structured configs:

1. Sort interfaces ascending by `(interface_number, alt_setting)`.
2. Check each IAD in declaration order. A valid IAD has `interface_count >= 1`, `first_interface + interface_count - 1 <= 255`, an existing `(first_interface, 0)` interface, and no overlap with an earlier accepted IAD.
3. Emit each accepted IAD immediately before `(first_interface, 0)`. Under `allow_nonstandard: true`, invalid IADs are skipped during overlap tracking and appended at the end of the config bytes.
4. For each interface, emit the 9-byte interface descriptor, included `class_descriptors[]`, and 7-byte endpoint descriptors.
5. For `auto` endpoints, emit placeholder bytes (`0x80` for IN, `0x00` for OUT) and record patch offsets so allocation fills in the resolved `bEndpointAddress` on host `connect`.

`IadSpec`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `first_interface` | `u8` | Yes | None | `bFirstInterface` |
| `interface_count` | `u8` | Yes | None | `bInterfaceCount` |
| `function_class` | `u8` | Yes | None | `bFunctionClass` |
| `function_subclass` | `u8` | Yes | None | `bFunctionSubClass` |
| `function_protocol` | `u8` | Yes | None | `bFunctionProtocol` |
| `function_string_index` | `u8` | No | 0 | `iFunction` |

`InterfaceSpec`:

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `interface_number` | `u8` | Yes | None | `bInterfaceNumber` |
| `alt_setting` | `u8` | No | 0 | `bAlternateSetting` |
| `class` | `u8` | Yes | None | `bInterfaceClass` |
| `subclass` | `u8` | Yes | None | `bInterfaceSubClass` |
| `protocol` | `u8` | Yes | None | `bInterfaceProtocol` |
| `string_index` | `u8` | No | 0 | `iInterface` |
| `class_descriptors` | `ClassDescriptorSpec[]` | No | `[]` | Tagged by `"mode"` |
| `endpoints` | `EndpointSpec[]` | No | `[]` | Max 255 per interface alt setting |

`ClassDescriptorSpec` (tagged by `"mode"`):

| Mode | Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- | --- |
| `"hid"` | `bcd_hid` | `u16` | Yes | None | Emits `0x21` into config and registers `(cfg, iface, alt, 0x21, 0)` |
| `"hid"` | `country_code` | `u8` | No | 0 | `bCountryCode` |
| `"hid"` | `report_descriptors` | `HexBytes[]` | Yes | None | Registers `(cfg, iface, alt, 0x22, index)` |
| `"hid"` | `physical_descriptors` | `HexBytes[]` | No | `[]` | Registers `(cfg, iface, alt, 0x23, index)` |
| `"raw"` | `desc_type` | `u8` | Yes | None | Descriptor type for `0x81 GET_DESCRIPTOR` |
| `"raw"` | `desc_index` | `u8` | Yes | None | Descriptor index for `0x81 GET_DESCRIPTOR` |
| `"raw"` | `include_in_config` | `bool` | Yes | None | Appends `bytes` into config descriptor when `true` |
| `"raw"` | `bytes` | `HexBytes` | Yes | None | Registered under `(cfg, iface, alt, desc_type, desc_index)` regardless of `include_in_config` |

`EndpointSpec`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `address` | `EndpointAddressSpec` | Yes | `{"mode": "fixed", "ep_addr": <u8>}` or `{"mode": "auto", "dir": "in" \| "out"}` |
| `transfer` | `EpTransfer` | Yes | `"interrupt"` or `"bulk"` |
| `max_packet_size` | `u16` | Yes | Raw `wMaxPacketSize` |
| `interval` | `u8` | Yes | `bInterval` |

#### Mode `"raw"`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `config_value` | `u8` | Yes | None | Routing metadata kept separate from `bytes[5]` so malformed wire values remain testable |
| `max_power_ma` | `u16` | Yes | None | Used for `vbus_draw` as `(max_power_ma / 2).min(255)`. Standard check requires even values up to 500. |
| `bytes` | `HexBytes` | Yes | None | Sent verbatim without patching `wTotalLength` or `bMaxPower` |
| `interfaces` | `RawInterfaceMeta[]` | No | `[]` | `{ "interface_number": u8, "alt_setting": u8 }` |
| `endpoints` | `RawConfigEndpointMeta[]` | No | `[]` | Fixed addresses only; `auto` is forbidden |

`RawConfigEndpointMeta`:

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `ep_addr` | `u8` | Yes | Non-EP0 address with endpoint number 1..=15 and bits 6:4 equal to 0 |
| `transfer` | `EpTransfer` | Yes | `"interrupt"` or `"bulk"` |
| `max_packet_size` | `u16` | Yes | Raw `wMaxPacketSize` |
| `interval` | `u8` | Yes | `bInterval` |
| `interface` | `u8` | Yes | Owning interface number |
| `alt_setting` | `u8` | Yes | Owning alternate setting |

In raw configs, `interfaces` is merged with every `(interface, alt_setting)` referenced by `endpoints`, deduplicated, and sorted. Raw configs skip checks for `alt_setting == 0`, duplicate `(interface_number, alt_setting)`, `bmAttributes`, and interface or endpoint counts.

### 5.4 `descriptors.strings`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `lang_id` | `u16` | No | 1033 (`0x0409`) | Must be nonzero when `entries` is non-empty |
| `entries` | `u8_map<string>` | No | `{}` | Decimal keys `"1"` through `"255"`; `"0"` is forbidden |

When `lang_id != 0`, string index 0 is always generated as `[4, 0x03, lang_lo, lang_hi]`, even if `entries` is empty. When `lang_id == 0` and `entries` is empty, no string descriptors are stored.

### 5.5 `descriptors.extra_descriptors`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `desc_type` | `u8` | Yes | None | Matched against `wValue >> 8` |
| `desc_index` | `u8` | Yes | None | Matched against `wValue & 0x00FF` |
| `lang_id` | `u16` | No | 0 | Matched against `wIndex` |
| `bytes` | `HexBytes` | Yes | None | Returned verbatim |

Entries are keyed by `(desc_type, desc_index, lang_id)`. Duplicate keys overwrite earlier entries. During `0x80 GET_DESCRIPTOR`, `extra_descriptors` takes priority over generated device, configuration, and string descriptors, including LANGID index 0 and extra locales. See [protocol.md](protocol.md#built-in-standard-request-handlers) for the lookup order.

## 6. `control_rules`, Actions, and `initial_buffers`

### 6.1 `ControlRule`

| Field | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `name` | `string \| null` | No | `null` | Optional label |
| `matcher` | `SetupMatcher` | Yes | None | Present predicates are AND-ed together |
| `action` | `ControlAction` | Yes | None | Tagged by `"action"` |

### 6.2 `SetupMatcher`

All fields are optional and accept omission or `null`. An empty `{}` matcher matches every `SETUP` packet.

| Field | Type | Default Mask | Match Rule |
| --- | --- | --- | --- |
| `bm_request_type` | `u8 \| null` | `0xFF` | `(pkt.bm_request_type & mask) == (expected & mask)` |
| `bm_request_type_mask` | `u8 \| null` | None | Requires `bm_request_type` |
| `b_request` | `u8 \| null` | Exact | `pkt.b_request == expected` |
| `w_value` | `u16 \| null` | `0xFFFF` | `(pkt.w_value & mask) == (expected & mask)` |
| `w_value_mask` | `u16 \| null` | None | Requires `w_value` |
| `w_index` | `u16 \| null` | `0xFFFF` | `(pkt.w_index & mask) == (expected & mask)` |
| `w_index_mask` | `u16 \| null` | None | Requires `w_index` |
| `w_length_min` | `u16 \| null` | None | Inclusive: `pkt.w_length >= min` |
| `w_length_max` | `u16 \| null` | None | Inclusive: `pkt.w_length <= max` |

### 6.3 `ControlAction` and `FallbackAction`

Tagged by `"action"`. See [protocol.md](protocol.md#ep0-action-matrix) for exact behavior by direction and `wLength`.

| `"action"` | Fields | Defaults | Valid in `fallback` |
| --- | --- | --- | --- |
| `"static_bytes"` | `bytes: HexBytes`, `truncate?: bool`, `auto_zlp?: bool` | `truncate: true`, `auto_zlp: true` | Yes |
| `"buffer"` | `buffer_id: string`, `notify_on_write?: bool` | `notify_on_write: false` | No |
| `"ack"` | None | None | Yes |
| `"stall"` | None | None | Yes |
| `"forward"` | `timeout_ms?: u32`, `fallback: FallbackAction` | `timeout_ms: 200` (`fallback` required) | No |

`static_bytes.bytes` is capped at 65535 bytes in both direct rules and `forward.fallback`. `forward.timeout_ms` must be in 1..=5000.

### 6.4 `initial_buffers`

Maps buffer ID strings to `HexBytes` values up to 4096 bytes each. Every `buffer_id` referenced by `control_rules` or `default_unmatched` is initialized empty if absent from `initial_buffers`. The total unique buffer count cannot exceed 64.

### 6.5 Profile and Descriptor Limits

| Constant | Value | Applies To |
| --- | --- | --- |
| `MAX_CONTROL_RULES` | 256 | `control_rules.len()` |
| `MAX_BUFFERS` | 64 | Unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` |
| `MAX_BUFFER_BYTES` | 4096 | Each value in `initial_buffers` and `update_buffer` |
| `MAX_STATIC_BYTES_LEN` | 65535 | `static_bytes.bytes.len()` in direct actions and `fallback` |
| `MIN_FORWARD_TIMEOUT_MS` | 1 | Minimum `forward.timeout_ms` |
| `DEFAULT_FORWARD_TIMEOUT_MS` | 200 | Default `forward.timeout_ms` |
| `MAX_FORWARD_TIMEOUT_MS` | 5000 | Maximum `forward.timeout_ms` |
| `MAX_CONFIGS` | 255 | `descriptors.configs.len()` |
| `MAX_HID_SUB_DESCRIPTORS` | 83 | Combined report and physical descriptors per HID descriptor |
| `MAX_STRING_UTF16_UNITS` | 126 | UTF-16LE code units per string entry |
| `DEFAULT_LANG_ID` | 1033 (`0x0409`) | Default `descriptors.strings.lang_id` |

## 7. Validation Rules

Profile checks run first, followed by descriptor compilation and checks. All failures return wire error `invalid_profile`. For the corresponding Rust error enum variants, see [internals.md](internals.md#rust-validation-error-variants).

### 7.1 Hard Errors

Always rejected, even when `allow_nonstandard` is `true`:

| Scope | Condition |
| --- | --- |
| Profile | `control_rules.len() > 256` |
| Profile | Any `initial_buffers` entry exceeds 4096 bytes |
| Profile | Total unique buffer IDs exceed 64 |
| Matcher | `bm_request_type_mask`, `w_value_mask`, or `w_index_mask` set without its value field |
| Matcher | `w_length_min > w_length_max` |
| Action or fallback | `static_bytes.bytes.len() > 65535` |
| Action | `forward.timeout_ms` outside 1..=5000 |
| Configs | `descriptors.configs.len() > 255` |
| Configs | `config_value == 0` or duplicate `config_value` |
| Structured config | Duplicate `(interface_number, alt_setting)` within one config |
| Structured config | Distinct `interface_number` count exceeds 255 |
| Structured config | `endpoints.len()` on an interface alt setting exceeds 255 |
| Structured config | Computed `wTotalLength > 65535` |
| Structured config, HID | Combined report and physical descriptor count exceeds 83 |
| Structured config, HID | Any report or physical descriptor exceeds 65535 bytes |
| Endpoints | Fixed or raw `ep_addr` fails `(ep_addr & 0x0F)` in 1..=15 and `(ep_addr & 0x70) == 0` |
| Endpoints | `(max_packet_size & 0x07FF) == 0` |
| Strings | `strings.lang_id == 0` with non-empty `strings.entries` |
| Strings | Key `"0"` present in `strings.entries` (use `extra_descriptors` to override index 0) |
| Strings | String exceeds 126 UTF-16LE code units |

### 7.2 Standard Violations

When `allow_nonstandard` is `false`, the first violation fails validation. When `true`, each violation is added to `configured.warnings` or logged at daemon startup.

| Scope | Condition | Behavior When `allow_nonstandard: true` |
| --- | --- | --- |
| Shared | `descriptors.configs` is empty | Compiles with 0 configs |
| Raw device | `bytes.len() != 18` or `bytes[1] != 0x01` | Bytes kept verbatim |
| Structured device | `max_packet_size0` invalid for `speed` | Value written verbatim |
| Raw config | `bytes.len() < 9` or `bytes[1] != 0x02` | Bytes kept verbatim |
| Configs | `max_power_ma > 500` or odd | Structured `bMaxPower` uses `(max_power_ma / 2).min(255)` |
| Structured config | `(attributes & 0x80) == 0` or `(attributes & 0x1F) != 0` | Byte written verbatim |
| Structured config | Interface missing `alt_setting == 0` | Sorted interfaces emitted as given |
| Structured config, IAD | `interface_count == 0` or `first_interface + interface_count - 1 > 255` | IAD appended at end of config bytes |
| Structured config, IAD | `first_interface` alt 0 missing from config | IAD appended at end of config bytes |
| Structured config, IAD | IAD range overlaps an earlier accepted IAD | IAD appended at end of config bytes |
| Structured config, HID | `report_descriptors` is empty | Emits `0x21` with `bNumDescriptors = physical_descriptors.len()` |
| Structured config, class | Duplicate `(config_value, interface, alt_setting, desc_type, desc_index)` | Later entry overwrites earlier one |
| Endpoints | `wMaxPacketSize` bits 15:13 nonzero | Value written verbatim |
| Endpoints | Low Speed Bulk endpoint, invalid `mult`, or invalid `base` for `(speed, transfer)` | Value written verbatim |
| Endpoints | Interrupt `bInterval` outside 1..=16 on High/Super, or 0 on Low/Full | Value written verbatim |
