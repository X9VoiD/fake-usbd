# `fake-usbd` Wire Protocol (Version 1)

This document specifies the WebSocket control and data protocol implemented by `fake-usbd` and `fake-usbd-cli`.

## 1. Transport and Endpoint

- Default URL: `ws://127.0.0.1:8080`
- Listen address configuration: `--listen <ADDR>` or `FAKE_USBD_LISTEN` (default `127.0.0.1:8080`)
- Framing: JSON text frames for control messages and lifecycle events; compact little-endian binary frames for raw USB payloads and forwarded `EP0` requests.
- TLS: Not built in. Plain `ws://` is intended for loopback or trusted LAN networks. Run behind a TLS-terminating reverse proxy if traffic crosses an untrusted network.

### Keepalive

The daemon sends an RFC 6455 `Ping` frame every 10 seconds and closes the connection if no client activity (frame or `Pong`) arrives within 25 seconds. Standard WebSocket client libraries generate `Pong` automatically, though async clients must ensure the underlying stream is polled and flushed so queued `Pong` frames reach the wire.

## 2. Security, Authentication, and `Origin` Policy

Because `fake-usbd` can emulate arbitrary USB devices including keyboards, exposing the WebSocket port without authentication lets any reachable peer inject input into the attached host PC.

- Pre-shared token: Set `FAKE_USBD_TOKEN` (recommended) or pass `--auth-token <TOKEN>`. Empty string `""` is rejected by both daemon and CLI. Prefer `FAKE_USBD_TOKEN` via a mode-`0600` environment file so the secret is not visible in `/proc/<pid>/cmdline`.
- Non-loopback warning: After binding the listener, the daemon checks `!local_addr.ip().to_canonical().is_loopback()`. If bound to a non-loopback address without a token, it logs a warning.
- `Origin` guard (Cross-Site WebSocket Hijacking protection): When authentication is disabled, any HTTP upgrade request carrying an `Origin` header is rejected with HTTP `403 Forbidden`. Browser clients always send `Origin`, so browser-based tools require `--auth-token` / `FAKE_USBD_TOKEN`.
- Pre-auth concurrency caps: At most 8 concurrent pre-auth connections globally and at most 2 per canonical IP (`IpAddr::to_canonical()`). Excess TCP connections are dropped immediately in the accept loop without sending an HTTP response.
- Pre-auth deadline: A single 5-second absolute deadline covers TCP accept, WebSocket HTTP upgrade, and receipt of a valid `hello` frame.
- Pre-auth frame limits:
  - Messages larger than `4096` bytes (`MAX_PRE_AUTH_MESSAGE_BYTES`) fail with `error` code `payload_too_large` and close immediately before JSON parsing.
  - Binary frames up to `4096` bytes received before `hello` fail with `error` code `invalid_request` and close immediately.
  - Up to 8 WebSocket `Ping` frames received before `hello` are answered and flushed.

## 3. Protocol Constants and Limits

| Constant | Value | Meaning |
| --- | --- | --- |
| `PROTOCOL_VERSION` | `1` | Required `hello.protocol_version` and binary frame header byte 0 |
| `BINARY_HEADER_LEN` | `8` | Fixed header size in bytes for all binary frames |
| `MAX_WS_MESSAGE_BYTES` | `1_048_576` (1 MiB) | Maximum WebSocket message and frame size after auth |
| `MAX_PRE_AUTH_MESSAGE_BYTES` | `4_096` (4 KiB) | Maximum WebSocket message size before `hello` completes |
| `MAX_EP0_OUT_LEN` | `4_096` (4 KiB) | Maximum `EP0` `OUT` data stage length accepted for `ack`, `buffer`, or `forward` |
| `MAX_EP_IN_PAYLOAD_BYTES` | `65_536` (64 KiB) | Maximum payload size in a single `0x01 EpInData` frame |
| `MAX_EP_IN_QUEUE_BYTES` | `524_288` (512 KiB) | Maximum queued `IN` bytes per endpoint |
| `MAX_EP_IN_QUEUE_ITEMS` | `64` | Maximum queued `IN` writes per endpoint |
| `MAX_TOTAL_IN_QUEUE_ITEMS` | `256` | Maximum queued/in-flight `IN` writes globally across all endpoints |
| `MAX_EP_OUT_QUEUE_BYTES` | `524_288` (512 KiB) | Maximum queued `OUT` bytes per endpoint before NAK backpressure |
| `MAX_EP_OUT_QUEUE_ITEMS` | `256` | Maximum queued `OUT` packets per endpoint before NAK backpressure |
| `MAX_BUFFER_BYTES` | `4_096` (4 KiB) | Maximum size of any buffer in `initial_buffers` or `update_buffer` |
| `RECONNECT_SETTLE_MS` | `150` | Delay between tearing down an attached session and opening a new one during `configure(attach=true)` |
| Max `control_rules` | `256` | Maximum rules per profile |
| Max unique `buffer_id`s | `64` | Total unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` |
| `forward.timeout_ms` | `1..=5000` (default `200`) | Relative timeout for forwarded `EP0` requests awaiting a reply |
| `static_bytes.bytes` | `0..=65_535` | Maximum byte length for static `EP0` responses |

## 4. Connection Handshake and Roles

### `hello` (Client to Server)

The first non-`Ping` frame on every connection must be a JSON text frame matching:

```json
{
  "type": "hello",
  "protocol_version": 1,
  "token": "optional-shared-secret",
  "read_only": false
}
```

Validation runs in this order:

1. Malformed JSON fails with `invalid_request` and closes.
2. Any valid client message other than `hello` fails with `auth_required` and closes.
3. If daemon authentication is enabled: missing `token` fails with `auth_required`; wrong `token` fails with `auth_failed` (checked with constant-time SHA-256 comparison). If authentication is disabled, `token: ""` or omitted is ignored.
4. `protocol_version != 1` fails with `version_mismatch` and closes.
5. Role capacity check: at most 1 `controller` (`read_only: false`) and at most 8 concurrent `observer` (`read_only: true`) connections. Exceeding either cap fails with `busy` and closes.

Sending a second `hello` on an already authenticated connection returns `error` with code `invalid_request` without closing the session.

### `welcome` (Server to Client)

```json
{
  "type": "welcome",
  "protocol_version": 1,
  "daemon_version": "0.1.0",
  "auth_required": true,
  "role": "controller",
  "status": {
    "state": "idle",
    "active_profile": null,
    "active_config": null,
    "active_alt_settings": {},
    "disconnect_policy": "detach",
    "resolved_endpoints": [],
    "error": null
  }
}
```

Note that `status` is always nested as a `status` field inside `welcome` and `status` messages (never flattened).

### Roles and Backpressure

- `controller` (`read_only: false`): Single active owner allowed to configure, attach, detach, update buffers, send `EP0` replies, send `IN` payloads, and control endpoint halt/wedge states.
- `observer` (`read_only: true`): Up to 8 concurrent read-only connections. `list_udcs` and `get_status` remain accessible even while a controller is attached or attaching. Any mutating JSON command or any binary frame sent by an observer fails with `invalid_request`.
- Outbound priority and eviction: Control messages, `0x03 Ep0Request`, `ep_write_result`, and lifecycle `usb_event`s travel on an internal queue of capacity `512` with a 5-second per-send timeout. `buffer_written` notifications are emitted only when that queue has more than `64` free slots; otherwise they are dropped to protect critical traffic. If the queue fills completely, the daemon evicts the controller connection. `0x02 EpOutData` frames are pulled round-robin from a daemon-lifetime `OUT` queue polled fairly alongside incoming frames and keepalive pings so sustained Bulk `OUT` traffic does not starve control messages.

## 5. Shared Data Types

### `HexBytes`

Hex fields serialize as compact lowercase hexadecimal strings (for example, `"09022200"`). Deserialization is whitespace-tolerant:

- `""` or whitespace-only yields an empty byte vector.
- Each whitespace-separated token may carry a single optional `0x` or `0X` prefix.
- Bare `"0x"`, non-whitespace separators (such as `:`), odd nibble counts within a token (such as `"0x1"`), and non-hex characters are rejected.

### `u8_map` String Keys

Because JSON object keys are strings and tagged enums buffer fields internally in `serde`, integer-keyed maps (`strings.entries` in `DeviceProfile` and `active_alt_settings` in `DaemonStatus`) serialize and deserialize keys as decimal strings (for example, `{"0": 0, "1": 2}`). Invalid integer strings and duplicate parsed values (such as `"01"` and `"1"`) are rejected.

### Enumerations

- `UsbSpeed` (JSON `snake_case`, kernel value in parentheses): `"low"` (`1`), `"full"` (`2`), `"high"` (`3`, default), `"super"` (`5`, matching `<uapi/linux/usb/ch9.h>`; `4` is `USB_SPEED_WIRELESS` and is not used).
- `EpDir`: `"in"` | `"out"`
- `EpTransfer`: `"interrupt"` | `"bulk"`
- `DisconnectPolicy`: `"detach"` (default) | `"keep_attached"`
- `ClientRole`: `"controller"` | `"observer"`
- `DeviceState`: `"idle"` | `"configured"` | `"attaching"` | `"attached"` | `"suspended"` | `"detaching"`
- `Ep0ReplyAction`: `"ack"` | `"stall"`
- `ErrorCode`: `"auth_required"` | `"auth_failed"` | `"version_mismatch"` | `"busy"` | `"invalid_request"` | `"invalid_profile"` | `"unknown_buffer"` | `"unknown_request"` | `"not_configured"` | `"not_attached"` | `"udc_not_found"` | `"endpoint_allocation_failed"` | `"backend_error"` | `"payload_too_large"`

### Structs

`UdcEntry`:
```json
{ "driver_name": "musb-hdrc", "device_name": "musb-hdrc.1.auto" }
```

`SetupPacket` (JSON integers, 8 bytes little-endian on USB wire):
```json
{ "bm_request_type": 161, "b_request": 1, "w_value": 769, "w_index": 0, "w_length": 8 }
```

`ResolvedEndpoint`:
```json
{
  "ep_addr": 129,
  "config_value": 1,
  "interface": 0,
  "alt_setting": 0,
  "transfer": "interrupt",
  "max_packet_size": 8,
  "hw_name": "ep1in",
  "halted": false,
  "wedged": false
}
```
`halted` and `wedged` are `true` only when the endpoint belongs to `active_config` and its interface's current `active_alt_settings` entry.

`DaemonStatus`:
```json
{
  "state": "attached",
  "active_profile": "hid-keyboard",
  "active_config": 1,
  "active_alt_settings": { "0": 0 },
  "disconnect_policy": "detach",
  "resolved_endpoints": [],
  "error": null
}
```

## 6. JSON Text Frames

All `ClientMessage` variants reject unknown fields (`deny_unknown_fields`) and use `"type"` as the discriminator tag (`snake_case`).

### Client to Server (`ClientMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `hello` | `protocol_version: u16`, `token?: string`, `read_only?: bool` | Must be the first message; default `read_only: false` |
| `list_udcs` | `request_id?: u32` | Allowed for `controller` and `observer`, even while attaching |
| `get_status` | `request_id?: u32` | Allowed for `controller` and `observer`, returns snapshot |
| `configure` | `request_id?: u32`, `profile: DeviceProfile`, `attach: bool` | Pre-validates profile (and UDC when `attach: true`) before detaching any live session |
| `attach` | `request_id?: u32` | Attaches the loaded profile |
| `detach` | `request_id?: u32` | Idempotent in `idle` and `configured` |
| `update_buffer` | `request_id?: u32`, `buffer_id: string`, `data: HexBytes` | `data` > `4096` bytes returns `payload_too_large`; unknown ID returns `unknown_buffer` |
| `ep0_response` | `request_id: u32`, `action: "ack" \| "stall"` | Silent on success; errors on invalid reply or unknown/timed-out `request_id` |
| `ep_set_halt` | `request_id?: u32`, `ep_addr: u8` | No-op `command_ack` if already halted |
| `ep_clear_halt` | `request_id?: u32`, `ep_addr: u8` | Parks worker, calls `ep_clear_halt`, clears both halted and wedged flags |
| `ep_set_wedge` | `request_id?: u32`, `ep_addr: u8` | Marks both halted and wedged; drains queued `IN` writes on success |

### Server to Client (`ServerMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `welcome` | `protocol_version`, `daemon_version`, `auth_required`, `role`, `status` | Sent once after valid `hello` |
| `command_ack` | `request_id: u32 \| null`, `command: string` | `command` equals the exact `ClientMessage` `type` tag (for example, `"detach"`) |
| `udcs` | `request_id: u32 \| null`, `udcs: UdcEntry[]` | Reply to `list_udcs` |
| `status` | `request_id: u32 \| null`, `status: DaemonStatus` | Reply to `get_status` |
| `configured` | `request_id: u32 \| null`, `warnings: string[]` | Exactly one terminal reply per `configure`: when `attach: true`, sent only after the session opens; if compile succeeds and attach fails, daemon stays in `configured` and sends `error` instead |
| `usb_event` | `event: BusEvent` | Asynchronous bus notification |
| `ep_write_result` | `ep_addr: u8`, `request_id: u32`, `ok: bool`, `bytes_written: u32`, `error: string \| null` | Completion for every `0x01 EpInData` frame |
| `error` | `code: ErrorCode`, `message: string`, `request_id: u32 \| null` | Protocol, validation, state, or backend error |

### `BusEvent` Variants (inside `usb_event.event`)

Tagged by `"event"` (`snake_case`):

- `{"event": "connect", "resolved_endpoints": [...]}`
- `{"event": "reset"}`
- `{"event": "suspend"}`
- `{"event": "resume"}`
- `{"event": "disconnect"}`
- `{"event": "set_configuration", "value": 1}`
- `{"event": "set_interface", "interface": 0, "alt_setting": 0}`
- `{"event": "buffer_written", "buffer_id": "leds", "setup": {...}, "data": "01", "total_len": 1, "truncated": false}` (`data` is capped at 256 bytes; `truncated: true` indicates `total_len > 256`; dropped under queue pressure when free capacity `<= 64`)

### `DeviceProfile` Summary

All profile structs use `deny_unknown_fields`. Example profiles live in `profiles/hid-keyboard.json`, `profiles/hid-feature-custom.json`, and `profiles/raw-minimal.json`.

- Top-level fields: `name`, `speed` (default `"high"`), `udc_driver?`, `udc_device?`, `disconnect_policy` (default `"detach"`), `allow_nonstandard` (default `false`), `descriptors`, `control_rules` (default `[]`), `default_unmatched` (default `forward` with `timeout_ms: 200`, `fallback: stall`), `initial_buffers` (default `{}`).
- `descriptors.device`: tagged by `"mode"`: `"structured"` or `"raw"` (`bytes`). `num_configurations` defaults to `configs.len()`.
- `descriptors.configs[]`: tagged by `"mode"`:
  - `"structured"`: `config_value`, `attributes`, `max_power_ma`, `config_string_index`, `iads[]`, `interfaces[]`. Interfaces are sorted by `(interface_number, alt_setting)` before emission, with each IAD emitted immediately before `(first_interface, 0)`.
  - `"raw"`: `config_value` (routing metadata kept separate from `bytes[5]` so malformed wire values remain fuzzable), `max_power_ma`, `bytes`, `interfaces[]` (`{ interface_number, alt_setting }`), `endpoints[]` (flat `RawConfigEndpointMeta`: `{ ep_addr, transfer, max_packet_size, interval, interface, alt_setting }`). `auto` endpoints are forbidden in raw configs.
- `class_descriptors[]`: tagged by `"mode"`:
  - `"hid"`: `bcd_hid`, `country_code`, `report_descriptors[]`, `physical_descriptors[]`. Emits descriptor type `0x21` in the config and registers `0x21` (index 0) plus 0-based `0x22` (report) and `0x23` (physical) entries for interface `GET_DESCRIPTOR` (`0x81`).
  - `"raw"`: `desc_type`, `desc_index`, `include_in_config`, `bytes`.
- `endpoints[].address`: tagged by `"mode"`: `{"mode": "fixed", "ep_addr": 129}` or `{"mode": "auto", "dir": "in"}`.
- `descriptors.strings`: `lang_id` (default `1033`, `0x0409`) and `entries` (`u8_map` string keys, index `0` forbidden). Multi-locale or raw string descriptors (including custom LANGID index `0`) belong in `descriptors.extra_descriptors`, which is checked before generated strings.
- `control_rules[]`: `{ name?, matcher, action }`. `matcher` supports optional `bm_request_type`, `bm_request_type_mask`, `b_request`, `w_value`, `w_value_mask`, `w_index`, `w_index_mask`, `w_length_min`, `w_length_max` (mask without value, or `w_length_min > w_length_max`, is rejected).
- `action`: tagged by `"action"`:
  - `{"action": "static_bytes", "bytes": "...", "truncate": true, "auto_zlp": true}`
  - `{"action": "buffer", "buffer_id": "...", "notify_on_write": false}`
  - `{"action": "ack"}`
  - `{"action": "stall"}`
  - `{"action": "forward", "timeout_ms": 200, "fallback": {"action": "stall" | "ack" | "static_bytes", ...}}`
- Unconditional hard errors (rejected even with `allow_nonstandard: true`): `configs.len() > 255`, `config_value == 0`, duplicate `config_value`, duplicate `(interface_number, alt_setting)` in a config, `u8` overflow on distinct interface count or endpoint count, structured `wTotalLength > 65535`, HID `bNumDescriptors > 83` or descriptor length `> 65535`, string UTF-16LE length `> 126` code units, string key `0`, `lang_id == 0` with non-empty `entries`, invalid non-EP0 address on `fixed` or `RawConfigEndpointMeta`, and `(wMaxPacketSize & 0x07FF) == 0`.
- Standard checks (error when `allow_nonstandard: false`, warning when `true`): non-empty `configs`, `alt_setting == 0` present per interface, non-empty HID `report_descriptors`, raw device length `18` / type `1`, raw config length `>= 9` / type `2`, config `attributes` bit 7 set and bits `4:0 == 0`, `max_power_ma <= 500` and even, valid `max_packet_size0` for speed, `wMaxPacketSize` bits `15:13 == 0` and `mult == 0` where required, speed/transfer packet-size ranges, and interrupt `bInterval` ranges (`1..=16` HS/SS, `1..=255` FS/LS; `0..=255` allowed for Bulk).

## 7. State Transitions and Preconditions

| Current State | Input | Result / Next State |
| --- | --- | --- |
| `idle` | `configure(attach=false)` | Validates and compiles profile; enters `configured`; sends `configured` |
| `idle` | `configure(attach=true)` | Validates profile and UDC; enters `attaching`, then `attached` (`resolved_endpoints: []` until `connect`); sends `configured` (or stays `configured` with `error` if attach fails) |
| `idle` | `detach` | Idempotent `command_ack`; stays `idle` |
| `idle` | `attach` / `update_buffer` | `error: not_configured` |
| `idle` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | `error: not_attached` |
| `configured` | `configure(attach=false)` | Clears `error`, replaces profile and `buffers`; stays `configured` |
| `configured` | `configure(attach=true)` | Clears `error`, validates UDC, replaces profile and `buffers`; enters `attaching` -> `attached` |
| `configured` | `attach` | Clears `error`, validates UDC, preserves `buffers`; enters `attaching` -> `attached` |
| `configured` | `detach` | Idempotent `command_ack`; stays `configured` |
| `configured` | `update_buffer` | Allowed on loaded profile; sends `command_ack` (or `unknown_buffer`) |
| `configured` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | `error: not_attached` |
| `attaching` / `detaching` | Any mutating command | `error: busy` (disconnect during `attaching` under `detach` records cancellation and tears down once `open_session` returns) |
| `attached` / `suspended` | `attach` | `error: invalid_request` |
| `attached` / `suspended` | `detach` | Enters `detaching`, clears `resolved_endpoints`, `active_config = 0`, `active_alt_settings`, halts/wedges, preserves `buffers`; enters `configured` |
| `attached` / `suspended` | `configure(attach=false)` | Pre-validates new profile before detaching; loads profile in `configured` |
| `attached` / `suspended` | `configure(attach=true)` | Pre-validates new profile and UDC before detaching; waits `150 ms` after detach before opening new session; aborts attach and stays `configured` with `backend_error` if teardown times out |
| `attached` / `suspended` | `update_buffer` | Updates buffer in place; sends `command_ack` |
| `attached` / `suspended` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | Unknown, inactive, or EP0 returns `invalid_request`; valid active EP runs serialized hardware op |
| Any state | `list_udcs` / `get_status` | Succeeds for both `controller` and `observer` |
| `attached` / `suspended` | `usb_event: connect` | Allocates endpoints once, stores `resolved_endpoints`; on allocation failure emits `endpoint_allocation_failed` and auto-tears down to `configured` |
| `attached` / `suspended` | `usb_event: reset` / `disconnect` | Disables active non-EP0 EPs, fails queued/in-flight `IN` writes, clears `active_config = 0`, `active_alt_settings`, halts/wedges, and `OUT` queues, calls best-effort `vbus_draw(0)`, transitions `suspended -> attached`, **preserves `resolved_endpoints`** so cable replug re-enumerates without another `connect` |
| `attached` | `usb_event: suspend` | Enters `suspended` |
| `suspended` | `usb_event: resume` / `control` | Returns to `attached` |
| `attached` / `suspended` | Fatal `fetch_event` or teardown error | Auto-tears down to `configured`, populates `status.error`, emits `error: backend_error` with `request_id: null` |

### `keep_attached` Disconnect and One-Shot CLI Caveat

- Under `disconnect_policy: "detach"` (default), closing the controller WebSocket detaches the USB gadget. One-shot CLI commands such as `send-ep`, `set-buffer`, and `ep-halt` connect, issue their command, and immediately disconnect; on a `detach` profile they tear down the gadget on exit, so the CLI prints a warning to stderr.
- Under `disconnect_policy: "keep_attached"`, closing the controller WebSocket leaves the gadget attached: active `OUT` workers pause without being interrupted (at most one already-queued transfer lands cleanly in the retained `OUT` queue), and pending forwarded `EP0` requests immediately take their `fallback`. When a new controller reconnects, retained `OUT` packets flush immediately.
- One-shot CLI `OUT` drain caveat: When using `send-ep` or `set-buffer` against a `keep_attached` daemon, those commands do not linger to drain `OUT` endpoints. `OUT` packets stay queued in daemon memory until `MAX_EP_OUT_QUEUE_ITEMS` (`256`) or `MAX_EP_OUT_QUEUE_BYTES` (`512 KiB`) fills, at which point USB NAK backpressure holds off the host until a long-lived controller (`monitor`, `shell`, or `apply --hold`) reconnects and drains them.

## 8. Binary Frame Layout

All binary frames begin with an 8-byte little-endian header:

| Offset | Size | Field | Description |
| --- | --- | --- | --- |
| `0` | `1` | `version` | Must be `1` |
| `1` | `1` | `kind` | `0x01` `EpInData`, `0x02` `EpOutData`, `0x03` `Ep0Request`, `0x04` `Ep0InData` |
| `2` | `1` | `flags` | Bit `0` (`0x01`) = `ZERO`; bit `1` (`0x02`) = `EXPECT_REPLY`; reserved/disallowed bits return `invalid_request` |
| `3` | `1` | `ep_addr` | Resolved `bEndpointAddress` for `0x01`/`0x02`; must be `0` for `0x03`/`0x04` |
| `4` | `4` | `request_id` | `u32` little-endian (semantics depend on `kind`) |
| `8` | `N` | `payload` | Kind-specific bytes |

| Kind | Direction | Valid Flags | `request_id` | Payload |
| --- | --- | --- | --- | --- |
| `0x01` `EpInData` | Client to Server | `ZERO` (`0x01`) optional | Client-chosen (`0` allowed); echoed in `ep_write_result` | Raw `IN` bytes (`0` bytes sends a ZLP; max `65_536` bytes) |
| `0x02` `EpOutData` | Server to Client | `0` | `0` | Raw `OUT` bytes (`0` bytes is a valid USB ZLP) |
| `0x03` `Ep0Request` | Server to Client | `EXPECT_REPLY` (`0x02`) | Daemon-lifetime monotonic nonzero `u32` | `[timeout_ms: u32 LE][setup: 8 bytes LE][out_data: 0+ bytes]` (length `>= 12`; exactly `12` and `timeout_ms > 0` when `EXPECT_REPLY == 1`; `timeout_ms == 0` when `EXPECT_REPLY == 0`) |
| `0x04` `Ep0InData` | Client to Server | `ZERO` (`0x01`) optional | Must match `0x03.request_id` | Raw `IN` bytes (`data.len() <= wLength`; only valid for `IN` with `wLength > 0`; silent on success) |

Important `0x04 Ep0InData` behavior: the daemon does **not** apply `auto_zlp` to `0x04 Ep0InData` replies. When replying with a non-empty payload whose length is strictly less than `wLength` and an exact multiple of `bMaxPacketSize0` (for example, `64` bytes when the host asked for `128` at High Speed), the client must set flag bit `0` (`ZERO = 0x01`) explicitly so the host terminates the data stage instead of waiting for another packet.

Failed `0x01 EpInData` writes (unconfigured `active_config == 0`, `suspended`, host disconnected, not attached, unknown/disabled/halted/dead/`OUT` endpoint, payload `> 64 KiB`, or queue limit exceeded) emit `ep_write_result` with `ok: false`, `bytes_written: 0`, and an `error` message without tearing down the session.

## 9. `EP0` Control Routing and 3x4 Action Matrix

Control request precedence:

1. `control_rules` evaluated in order (matching a rule skips built-in standard side effects).
2. Built-in standard handlers (`SET_ADDRESS`, `GET_DESCRIPTOR` device `0x80` checking `extra_descriptors` first, `GET_DESCRIPTOR` interface `0x81`, `GET_CONFIGURATION`, `SET_CONFIGURATION`, `GET_INTERFACE`, `SET_INTERFACE`, `GET_STATUS`, `CLEAR_FEATURE`/`SET_FEATURE(ENDPOINT_HALT)`). Malformed standard requests and missing descriptors stall immediately without falling through to `default_unmatched`. Built-in `IN` responses use `truncate: true, auto_zlp: true`.
3. `default_unmatched` (defaults to `forward` with `timeout_ms: 200`, `fallback: stall`).

Effective `ep0_max_packet_size` is `512` when `speed == "super"` and device descriptor byte 7 is `9`, otherwise device descriptor byte 7 (`64` if fewer than 8 bytes).

| Action | `IN` (`wLength > 0`) | `wLength == 0` (`IN` or `OUT`) | `OUT` (`wLength > 0`) |
| --- | --- | --- | --- |
| `static_bytes` (and `fallback: static_bytes`) | `ep0_write` with `truncate` and post-truncation `auto_zlp` (see formula below) | `ep0_read(0)` if `bytes` is empty, else `ep0_stall()` | `ep0_stall()` |
| `ack` (and `fallback: ack`) | `ep0_write(&[], false)` | `ep0_read(0)` | `ep0_read(wLength)` if `wLength <= 4096`, else `ep0_stall()` |
| `buffer` | Same as `static_bytes` with `truncate: true, auto_zlp: true` | `ep0_read(0)` without modifying buffer or emitting `buffer_written` | `ep0_read(wLength)` if `wLength <= 4096`, else `ep0_stall()`; commits buffer and optionally emits `buffer_written` only after non-stale completion |
| `forward` | Sends `0x03` (`EXPECT_REPLY = 1`, `timeout_ms`); applies `fallback` immediately if detached, timed out, or disconnected under `keep_attached` | Sends `0x03` (`EXPECT_REPLY = 1`, `timeout_ms`); applies `fallback` immediately if detached, timed out, or disconnected under `keep_attached` | `ep0_stall()` if `wLength > 4096`; otherwise calls `ep0_read(wLength)` immediately and sends notification-only `0x03` (`EXPECT_REPLY = 0`, `timeout_ms = 0`, `out_data`) |

`auto_zlp` formula (after optional truncation to `wLength`):

```text
zero = auto_zlp
    && ep0_max_packet_size > 0
    && !final_data.is_empty()
    && final_data.len() < wLength
    && final_data.len() % ep0_max_packet_size == 0
```

Warning on `truncate: false`: When `truncate` is set to `false` and `bytes.len() > wLength`, the daemon passes the entire byte slice to `ep0_write` without truncating. This is intended for fuzzing or testing host truncation handling, violates standard USB control transfer semantics, and may be rejected or stalled by the UDC driver or host controller.

Why `EP0` `OUT` (`wLength > 0`) is notification-only: In Linux `raw_gadget.c`, `USB_RAW_IOCTL_EP0_READ` consumes the data stage and completes the status ACK immediately, clearing `ep0_out_pending`. Post-read stalling based on `OUT` payload contents is impossible in Raw Gadget. To stall based on `SETUP` header fields (`bmRequestType`, `bRequest`, `wValue`, `wIndex`, `wLength`), match the request with a `stall` rule.

### Valid Replies to Forwarded `0x03 Ep0Request`

| Request Shape | `EXPECT_REPLY` | Valid Reply | Invalid Reply Behavior |
| --- | --- | --- | --- |
| `IN`, `wLength > 0` | `1` | `0x04 Ep0InData` (`data.len() <= wLength`) or `ep0_response { action: "stall" }` | `ack` or oversized `0x04` returns `error: invalid_request` and keeps the request pending until a valid reply or timeout |
| `wLength == 0` (`IN` or `OUT`) | `1` | `ep0_response { action: "ack" \| "stall" }` | `0x04 Ep0InData` returns `error: invalid_request` and keeps the request pending until a valid reply or timeout |
| `OUT`, `wLength > 0` | `0` | None (notification only) | Any reply returns `error: unknown_request` |
| Unknown or timed-out `request_id` | N/A | N/A | Returns `error: unknown_request` without disturbing the active session |

## 10. Hardware and Kernel Caveats

### Linux `< 6.18` `4096`-Byte Transfer Limit

Before Linux `6.18`, `raw_alloc_io_data()` in `raw_gadget.c` rejected any `io->length > PAGE_SIZE` (`4096` bytes on 4 KiB-page systems such as `armv7l` and `x86_64`) with `-EINVAL`. This affected `ep_read`, `ep_write`, `ep0_read`, and `ep0_write`. `fake-usbd` handles this automatically:

- `EP0` `OUT` transfers are capped at `MAX_EP0_OUT_LEN = 4096`.
- Bulk `OUT` read buffers default to the largest multiple of effective packet size `<= 4096` (or `eff` itself if `eff > 4096`).
- `ep_write` attempts a single unchunked write first; only when `data.len() > 4096` fails with `EINVAL` does it switch to aligned chunks of `(4096 / eff) * eff` bytes, passing `ZERO` only on the final chunk. If an intermediate chunk returns a short write or error after partial progress, `ep_write_result` reports the cumulative `bytes_written`.

### Allwinner H3 `musb_hdrc` Caveats

When running on `musb_hdrc` (such as Orange Pi One):

- In-kernel `EP0` interception: `musb_gadget_ep0.c` handles `SET_ADDRESS`, `GET_STATUS`, `CLEAR_FEATURE`/`SET_FEATURE(DEVICE_REMOTE_WAKEUP)`, `CLEAR_FEATURE`/`SET_FEATURE(ENDPOINT_HALT)`, and `SET_FEATURE(TEST_MODE)` directly in the kernel without invoking `gadget_setup()`. Control rules matching those requests do not fire on `musb_hdrc`.
- Silent unhalt: Host-initiated `CLEAR_FEATURE(ENDPOINT_HALT)` unhalts hardware without notifying userspace. If a worker was parked by `ep_set_halt`, unpark it explicitly with `ep_clear_halt` (or via USB `RESET` / `SET_CONFIGURATION`).
- Speed check: `musb_gadget_start()` returns `-EINVAL` if `driver->max_speed < USB_SPEED_HIGH`. Use `"speed": "high"` in profiles.
- High-bandwidth `mult`: Mainline `sunxi-musb` is PIO-only with `hb_iso_tx == 0` and `hb_iso_rx == 0`, so `musb_gadget_enable()` rejects Interrupt endpoints with `mult > 0`.
- `musb_gadget_set_wedge()` sets `wedged = 1` before halting. If halting fails with `-EAGAIN`, `wedged = 1` may remain set in the kernel until `ep_clear_halt` runs.
- `musb_g_ep0_dequeue()` unconditionally returns `-EINVAL`, so an in-flight `ep0` transfer on `musb_hdrc` cannot be cancelled during a bus reset. During final `detach` or daemon shutdown, `fake-usbd` waits up to `1s` passively and `250 ms` actively before detaching the worker handle and returning `backend_error`.
- `musb_gadget_stop()` carries an upstream `FIXME` concerning re-registration after unregister; test dynamic re-enumeration on the target kernel.

## 11. Client Examples

### CLI Quick Start

```sh
# Read-only UDC discovery
fake-usbd-cli --url ws://127.0.0.1:8080 list-udcs

# Apply a profile and stay attached (JSON events as NDJSON)
fake-usbd-cli --url ws://127.0.0.1:8080 --json apply profiles/hid-keyboard.json --hold

# Send an 8-byte HID boot keyboard report (press 'a', usage 0x04) on EP1 IN
fake-usbd-cli --url ws://127.0.0.1:8080 send-ep 0x81 0000040000000000

# Update a control buffer
fake-usbd-cli --url ws://127.0.0.1:8080 set-buffer last_key 0000040000000000

# Interactive shell against a keep_attached daemon
fake-usbd-cli --url ws://127.0.0.1:8080 shell --auto-ack
```

### Python (`websockets`) Example

```python
import asyncio
import json
import os
import struct
import websockets

PROTOCOL_VERSION = 1
KIND_EP_IN = 0x01
KIND_EP_OUT = 0x02
KIND_EP0_REQ = 0x03
KIND_EP0_IN = 0x04
FLAG_ZERO = 0x01
FLAG_EXPECT_REPLY = 0x02

def encode_frame(kind: int, flags: int, ep_addr: int, req_id: int, payload: bytes) -> bytes:
    return struct.pack("<BBBBI", PROTOCOL_VERSION, kind, flags, ep_addr, req_id) + payload

async def main() -> None:
    url = os.environ.get("FAKE_USBD_URL", "ws://127.0.0.1:8080")
    token = os.environ.get("FAKE_USBD_TOKEN")
    ep0_max_pkt = 64

    with open("profiles/hid-feature-custom.json", "r", encoding="utf-8") as f:
        profile = json.load(f)

    async with websockets.connect(url) as ws:
        hello = {"type": "hello", "protocol_version": PROTOCOL_VERSION, "read_only": False}
        if token:
            hello["token"] = token
        await ws.send(json.dumps(hello))
        welcome = json.loads(await ws.recv())
        assert welcome["type"] == "welcome", welcome

        await ws.send(json.dumps({
            "type": "configure",
            "request_id": 1,
            "profile": profile,
            "attach": True,
        }))

        async for msg in ws:
            if isinstance(msg, str):
                obj = json.loads(msg)
                print("TEXT:", obj)
                if (
                    obj.get("type") == "usb_event"
                    and obj.get("event", {}).get("event") == "set_configuration"
                    and obj["event"]["value"] != 0
                ):
                    # Example 8-byte HID Input report with Report ID 0x01 on EP1 IN.
                    await ws.send(encode_frame(KIND_EP_IN, 0, 0x81, 42, bytes([0x01, 0xAA, 0, 0, 0, 0, 0, 0])))
                continue

            ver, kind, flags, ep_addr, req_id = struct.unpack_from("<BBBBI", msg, 0)
            payload = msg[8:]
            assert ver == PROTOCOL_VERSION

            if kind == KIND_EP_OUT:
                print(f"OUT ep=0x{ep_addr:02x} data={payload.hex()}")
            elif kind == KIND_EP0_REQ:
                timeout_ms = struct.unpack_from("<I", payload, 0)[0]
                bm_req, b_req, w_val, w_idx, w_len = struct.unpack_from("<BBHHH", payload, 4)
                out_data = payload[12:]
                expect_reply = bool(flags & FLAG_EXPECT_REPLY)
                if not expect_reply:
                    print(f"EP0 OUT notify req={req_id} wVal=0x{w_val:04x} data={out_data.hex()}")
                    continue

                is_in = bool(bm_req & 0x80)
                if is_in and w_len > 0:
                    # Feature Report ID 2: 1-byte Report ID + 7-byte payload.
                    reply = bytes([0x02, 1, 2, 3, 4, 5, 6, 7])[:w_len]
                    reply_flags = 0
                    if reply and len(reply) < w_len and len(reply) % ep0_max_pkt == 0:
                        reply_flags |= FLAG_ZERO
                    await ws.send(encode_frame(KIND_EP0_IN, reply_flags, 0, req_id, reply))
                elif w_len == 0:
                    await ws.send(json.dumps({
                        "type": "ep0_response",
                        "request_id": req_id,
                        "action": "ack",
                    }))
                else:
                    print(f"Unexpected EP0 request timeout={timeout_ms} bReq={b_req} wIdx={w_idx}")

asyncio.run(main())
```

Note that `0x04 Ep0InData` is silent on success, and `reply_flags |= FLAG_ZERO` handles the case where a client reply is a non-empty multiple of `bMaxPacketSize0` strictly shorter than `wLength`.
