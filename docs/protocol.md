# `fake-usbd` Wire Protocol (Version 1)

WebSocket control and data protocol spoken by `fake-usbd` and `fake-usbd-cli`. A session completes a `hello`/`welcome` handshake as a `controller` or `observer`, configures and attaches a device profile, and exchanges JSON text messages alongside little-endian binary frames for raw endpoint payloads and forwarded `EP0` requests.

Related documents: [profile-schema.md](profile-schema.md) for profile JSON and descriptors, [cli.md](cli.md) for CLI workflows and NDJSON output, [hardware-notes.md](hardware-notes.md) for transfer limits and controller caveats, and [internals.md](internals.md) for daemon implementation details.

## Contents

- [1. Transport, Keepalive, and Endpoint](#1-transport-keepalive-and-endpoint)
- [2. Security, Authentication, and `Origin` Policy](#2-security-authentication-and-origin-policy)
- [3. Glossary and Wire Limits](#3-glossary-and-wire-limits)
- [4. Handshake and Roles](#4-handshake-and-roles)
- [5. Shared Data Types and Bitfields](#5-shared-data-types-and-bitfields)
- [6. JSON Text Frames](#6-json-text-frames)
- [7. Device Lifecycle and State Transitions](#7-device-lifecycle-and-state-transitions)
- [8. Binary Frame Byte Layouts](#8-binary-frame-byte-layouts)
- [9. `EP0` Control Routing and Action Matrix](#9-ep0-control-routing-and-action-matrix)
- [10. Observer Tap Stream](#10-observer-tap-stream)

## 1. Transport, Keepalive, and Endpoint

- Default URL: `ws://127.0.0.1:8080`.
- Daemon flags and env vars: `--listen <ADDR>` or `FAKE_USBD_LISTEN`, and `--auth-token <TOKEN>` or `FAKE_USBD_TOKEN`. On `fake-usbd-cli`, pass `--token <TOKEN>` or set `FAKE_USBD_TOKEN`.
- Framing: UTF-8 JSON text frames for control messages and lifecycle events. Little-endian binary frames for raw USB payloads and forwarded `EP0` requests.
- TLS is not built in. Plain `ws://` is for loopback or trusted LANs. Put a TLS-terminating reverse proxy in front over untrusted networks.

### Keepalive

The daemon sends an RFC 6455 `Ping` every 10 seconds and checks whether 25 seconds have passed since the last received frame (`Text`, `Binary`, `Ping`, or `Pong`) on each 10-second tick. An idle connection therefore drops in 25 to 35 seconds without sending a WebSocket `Close` frame.

Standard WebSocket libraries reply with `Pong` automatically. Async clients must keep polling and flushing the socket so `Pong` frames reach the wire.

## 2. Security, Authentication, and `Origin` Policy

Because `fake-usbd` can emulate keyboards and other input devices, leaving the port unauthenticated lets any reachable peer inject input into the attached host.

- **Pre-shared token:** Set `FAKE_USBD_TOKEN` or pass `--auth-token <TOKEN>`. Empty strings are rejected by both daemon and CLI. Prefer a mode 0600 environment file so secrets stay out of `/proc/<pid>/cmdline`.
- **Non-loopback warning:** The daemon logs a warning when bound to a non-loopback address without authentication.
- **`Origin` guard:** When authentication is disabled, upgrades carrying an `Origin` header fail with HTTP 403 Forbidden to prevent cross-site WebSocket hijacking. Browser clients always send `Origin` and therefore require authentication.
- **Pre-auth concurrency caps:** At most 8 concurrent pre-auth connections globally and 2 per IP address. Excess TCP connections drop immediately without an HTTP response.
- **Pre-auth deadline:** A 5-second deadline starts on TCP accept and covers both the HTTP upgrade and a valid `hello` frame.
- **Message size cap:** Both pre-auth and post-auth messages over 1048576 bytes (1 MiB) fail at the WebSocket transport layer without a JSON `payload_too_large` frame.
- **Pre-auth frame limits:**
  - Text or binary messages from 4097 to 1048576 bytes fail with `error: payload_too_large` and close before JSON parsing.
  - Binary frames up to 4096 bytes fail with `error: invalid_request` and close.
  - Up to 8 `Ping` frames receive a `Pong`. A 9th `Ping` closes with a WebSocket `Close` frame and no JSON error.
  - `Pong` and raw `Frame` items are ignored.

## 3. Glossary and Wire Limits

- **ZLP:** Zero-length packet. Terminates a variable-length USB transfer whose length is an exact multiple of the endpoint's max packet size.
- **NAK backpressure:** When an endpoint `OUT` queue is full, the daemon stops reading from that endpoint so the controller returns NAK until space frees up.
- **Session op:** A serialized device operation covering `reset`, `disconnect`, `SET_CONFIGURATION`, `SET_INTERFACE`, and endpoint halt or wedge commands.

| Constant | Value | Meaning |
| --- | --- | --- |
| `PROTOCOL_VERSION` | 1 | `u16` in `hello.protocol_version`; truncated to `u8` in binary header byte 0 |
| `BINARY_HEADER_LEN` | 8 | Fixed header size in bytes for binary frames |
| `MAX_WS_MESSAGE_BYTES` | 1048576 (1 MiB) | Maximum WebSocket message and frame size |
| `MAX_PRE_AUTH_MESSAGE_BYTES` | 4096 (4 KiB) | Maximum message length before `hello` completes |
| `MAX_EP0_OUT_LEN` | 4096 (4 KiB) | Maximum `EP0` `OUT` data stage length accepted |
| `MAX_EP_IN_PAYLOAD_BYTES` | 65536 (64 KiB) | Maximum payload size in one `0x01 EpInData` frame |
| `MAX_EP_IN_QUEUE_BYTES` | 524288 (512 KiB) | Maximum queued `IN` bytes per endpoint |
| `MAX_EP_IN_QUEUE_ITEMS` | 64 | Maximum queued `IN` writes per endpoint |
| `MAX_TOTAL_IN_QUEUE_ITEMS` | 256 | Maximum queued and in-flight `IN` writes across all endpoints |
| `MAX_EP_OUT_QUEUE_BYTES` | 524288 (512 KiB) | Maximum queued `OUT` bytes per endpoint before NAK backpressure |
| `MAX_EP_OUT_QUEUE_ITEMS` | 256 | Maximum queued `OUT` packets per endpoint before NAK backpressure |
| `MAX_BUFFER_BYTES` | 4096 (4 KiB) | Maximum size of any control buffer |
| `MAX_TAP_PAYLOAD_BYTES` | 65536 (64 KiB) | Maximum payload bytes captured in any tap record before truncation |
| `MAX_TAP_STRING_BYTES` | 1024 | Maximum UTF-8 bytes kept in echoed tap string fields |
| `TAP_MAX_SUBSCRIBERS` | 6 | Maximum concurrent tap subscribers within the 8-observer cap |
| `RECONNECT_SETTLE_MS` | 150 | Delay in ms after teardown before opening a new session during `configure(attach=true)` |

For profile and descriptor limits, see [profile-schema.md](profile-schema.md#65-profile-and-descriptor-limits). For internal daemon constants, see [internals.md](internals.md#internal-constants).

## 4. Handshake and Roles

### Handshake Flow

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server (Pre-Auth)
    participant E as Engine

    C->>S: TCP connect + HTTP Upgrade
    alt Auth disabled and Origin header present
        S-->>C: HTTP 403 Forbidden (close)
    else Pre-auth cap exceeded (8 global or 2 per IP)
        S--xC: Drop TCP immediately
    else Upgrade accepted (5s deadline starts after accept)
        opt Up to 8 Ping frames
            C->>S: Ping
            S-->>C: Pong
        end
        Note over C,S: 9th Ping closes silently without JSON error
        C->>S: Text frame (hello)
        alt Frame > 1 MiB
            S--xC: WS protocol error
        else Byte length > 4096 (text or binary)
            S-->>C: error payload_too_large (close)
        else Binary <= 4096 bytes
            S-->>C: error invalid_request (close)
        else 1. Malformed JSON or unknown field
            S-->>C: error invalid_request (close)
        else 2. Valid non-hello ClientMessage
            S-->>C: error auth_required (close)
        else 3. Auth enabled and token missing/null
            S-->>C: error auth_required (close)
        else 3. Auth enabled and token mismatch
            S-->>C: error auth_failed (close)
        else 4. protocol_version != 1
            S-->>C: error version_mismatch (close)
        else 5. read_only is false and observe is set
            S-->>C: error invalid_request (close)
        else 6. Role cap full (1 controller / 8 observers / 6 tap subscribers)
            S-->>C: error busy (close)
        else Accepted
            S->>E: Register controller or subscribe tap (before welcome)
            S-->>C: welcome (with nested status)
        end
    end
```

### `hello` (Client to Server)

```json
{
  "type": "hello",
  "protocol_version": 1,
  "token": "optional-shared-secret",
  "read_only": false
}
```

To subscribe to the passive observer tap stream, set `read_only` to `true` and include an optional `observe` object:

```json
{
  "type": "hello",
  "protocol_version": 1,
  "token": "optional-shared-secret",
  "read_only": true,
  "observe": {
    "categories": ["ep0", "ep_in", "ep_out"],
    "endpoints": [0, 128, 129],
    "include_payload": true,
    "max_payload_bytes": 4096
  }
}
```

- `hello` must be the first frame other than `Ping`, `Pong`, or raw `Frame`.
- `token` accepts omission or `null` and is ignored when auth is disabled.
- `read_only` defaults to `false` when omitted and rejects `null`.
- `observe` is optional and omitted on serialization when unset, keeping plain `hello` messages compatible with older protocol version 1 daemons that reject unknown fields.
- Token authentication and `protocol_version` checks run before `observe` validation. Setting `observe` when `read_only` is `false` returns `error: invalid_request` and closes the connection.
- For tap subscribers, registration runs after acquiring an observer slot and before sending `welcome`, preventing a race between `welcome` and early tap events.
- Token comparison runs in constant time over SHA-256 digests.
- Sending a second `hello` after authentication returns `error: invalid_request` with `request_id: null` without closing.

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

`status` is always nested under the `"status"` key in both `welcome` and `status` messages.

### Roles and Observable Backpressure

- **`controller` (`read_only: false`):** Single active owner allowed to configure, attach, detach, update buffers, answer `EP0` requests, send `IN` data, and manage halt or wedge state. Sending server-to-client binary kinds `0x02` or `0x03` returns `error: invalid_request` with `request_id: null` without closing.
- **`observer` (`read_only: true`):** Up to 8 concurrent read-only connections. At most 6 (`TAP_MAX_SUBSCRIBERS`) may subscribe to the tap stream, reserving 2 slots for one-shot `list_udcs` and `get_status` diagnostics. Plain observers without `observe` receive no `tap` messages. `list_udcs` and `get_status` never wait on active controller session operations. Mutating JSON messages, repeated `hello`, malformed JSON, or binary frames return `error: invalid_request` with `request_id: null` without closing.
- **Backpressure:**
  - `buffer_written` notifications drop under heavy outbound load to protect control traffic.
  - A slow controller that fills the outbound control queue is disconnected, except for `list_udcs` replies, which drop silently. On a forwarded `EP0` request expecting a reply, its `fallback` runs immediately.
  - When a command queue is full, JSON commands receive `error: busy` and `0x01 EpInData` receives `ep_write_result` with `ok: false`.
  - When an `OUT` queue hits 256 items or 524288 bytes (512 KiB), NAK backpressure pauses host reads until the controller drains packets.
  - Bulk `OUT` floods are interleaved with control traffic so they cannot starve replies or events.

For internal channel capacities and task wiring, see [internals.md](internals.md#channel-architecture-and-backpressure).

## 5. Shared Data Types and Bitfields

### `HexBytes`

Hex fields serialize as compact lowercase hexadecimal strings, such as `"09022200"`. Deserialization is whitespace-tolerant:

- `""` or whitespace-only decodes to an empty byte vector.
- Each whitespace-separated token may start with one optional `0x` or `0X` prefix.
- Bare `"0x"`, double prefixes like `"0x0x01"`, non-whitespace separators such as `:` or `-`, odd nibble counts within a token, and non-hex characters are rejected.

### `u8_map` String Keys

Integer-keyed maps (`strings.entries` and `active_alt_settings`) use decimal string keys, such as `{"0": 0, "1": 2}`. Out-of-range strings, non-decimal strings, and duplicate parsed values such as `"01"` and `"1"` are rejected.

### Bitfields

`bmRequestType`, byte 0 of `SetupPacket`:

| Bits | Mask | Field | Values |
| --- | --- | --- | --- |
| 7 | `0x80` | Data direction | 0 = Host-to-Device (`OUT`), 1 = Device-to-Host (`IN`) |
| 6:5 | `0x60` | Request type | 0 (`0x00`) = Standard, 1 (`0x20`) = Class, 2 (`0x40`) = Vendor, 3 (`0x60`) = Reserved |
| 4:0 | `0x1F` | Recipient | 0 = Device, 1 = Interface, 2 = Endpoint, 3 = Other, 4..=31 = Reserved |

`wValue` for `GET_DESCRIPTOR` (`bRequest = 0x06`):

| Bits | Mask | Field | Description |
| --- | --- | --- | --- |
| 15:8 | `0xFF00` | `desc_type` | `0x01` Device, `0x02` Configuration, `0x03` String, `0x0F` BOS, `0x21` HID, `0x22` HID Report, `0x23` HID Physical |
| 7:0 | `0x00FF` | `desc_index` | 0-based descriptor index |

`bEndpointAddress` (used in `ResolvedEndpoint.ep_addr`, halt/wedge commands, descriptors, and binary frames `0x01`/`0x02`):

| Bits | Mask | Field | Values |
| --- | --- | --- | --- |
| 7 | `0x80` | Direction | 0 = `OUT`, 1 = `IN` |
| 6:4 | `0x70` | Reserved | Must be 0 for non-EP0 endpoints |
| 3:0 | `0x0F` | Endpoint number | 1..=15 for non-EP0 endpoints; 0 is `EP0` |

Binary frame `flags`, byte 2 of the 8-byte header:

| Bits | Mask | Name | Description |
| --- | --- | --- | --- |
| 7:2 | `0xFC` | Reserved | Must be 0 on all frame kinds |
| 1 | `0x02` | `EXPECT_REPLY` | `0x03 Ep0Request` only. 1 requires a reply; 0 is notification-only. |
| 0 | `0x01` | `ZERO` | `0x01 EpInData` and `0x04 Ep0InData` only. Sends a trailing ZLP. |

Descriptor bitfields for `bmAttributes` and `wMaxPacketSize` are in [profile-schema.md](profile-schema.md#4-descriptor-binary-layouts-and-bitfields).

### Enumerations

All enums serialize as `snake_case`:

- `UsbSpeed` (Linux `ch9` numeric value): `"low"` (1), `"full"` (2), `"high"` (3, default), `"super"` (5). Value 4 is unused.
- `EpDir`: `"in"` | `"out"`
- `EpTransfer`: `"interrupt"` | `"bulk"`
- `DisconnectPolicy`: `"detach"` (default) | `"keep_attached"`
- `ClientRole`: `"controller"` | `"observer"`
- `DeviceState`: `"idle"` (default) | `"configured"` | `"attaching"` | `"attached"` | `"suspended"` | `"detaching"`
- `Ep0ReplyAction`: `"ack"` | `"stall"`

### `ErrorCode` Reference

| Code | Emitted When | Closes Connection? |
| --- | --- | --- |
| `auth_required` | Non-`hello` sent before handshake, or auth enabled with missing or `null` token | Yes |
| `auth_failed` | Auth enabled and token does not match | Yes |
| `version_mismatch` | `hello.protocol_version != 1` | Yes |
| `busy` | Role cap or tap subscriber limit full at handshake, mutating command during `attaching`/`detaching`, or command queue full | Yes pre-auth; No post-auth |
| `invalid_request` | Pre-auth: binary <= 4096 B, malformed JSON, unknown field, or `observe` set with `read_only: false`. Frame or reply: repeated `hello`, observer mutating or binary frame, controller `0x02`/`0x03`, invalid `0x04` or `ep0_response` shape, or invalid reply to pending `0x03`. Command: `attach` while attached, ambiguous UDC match, or invalid/inactive/`EP0` `ep_addr`. | Yes pre-auth; No post-auth |
| `invalid_profile` | Profile validation or descriptor compilation fails | No |
| `unknown_buffer` | `update_buffer` names a buffer absent from the profile | No |
| `unknown_request` | Nonzero `request_id` does not match a pending reply-expected `0x03` | No |
| `not_configured` | `attach` or `update_buffer` in `idle` | No |
| `not_attached` | Halt or wedge command outside `attached` or `suspended` | No |
| `udc_not_found` | Zero UDCs match profile or daemon filters | No |
| `endpoint_allocation_failed` | Endpoint allocation fails on `connect` (triggers auto-detach) | No |
| `backend_error` | Missing `/dev/raw-gadget`, permission error, ioctl failure, fatal `fetch_event`, or teardown worker leak | No |
| `payload_too_large` | Pre-auth message in 4097..=1048576 B, or `update_buffer.data` > 4096 B for a known buffer | Yes pre-auth; No post-auth |

### Structs

`UdcEntry`:

```json
{ "driver_name": "musb-hdrc", "device_name": "musb-hdrc.4.auto" }
```

`SetupPacket` (JSON integers, 8 bytes little-endian on the USB wire):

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

`active_config` is `null` whenever the device is unconfigured.

## 6. JSON Text Frames

All `ClientMessage` variants use `"type"` as their `snake_case` discriminator and reject unknown fields. `ServerMessage` and `BusEvent` accept unknown fields.

### Client to Server (`ClientMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `hello` | `protocol_version: u16`, `token?: string \| null`, `read_only?: bool`, `observe?: ObserveFilter \| null` | Must be first. `read_only` defaults to `false` and rejects `null`. `observe` requires `read_only: true` and is omitted when unset. |
| `list_udcs` | `request_id?: u32 \| null` | Allowed for both roles. Controller calls wait behind active session ops, and the reply drops silently if the outbound queue is full. |
| `get_status` | `request_id?: u32 \| null` | Allowed for both roles. Controller calls wait behind active session ops. |
| `configure` | `request_id?: u32 \| null`, `profile: DeviceProfile`, `attach: bool` | `attach` is required and rejects `null`. Pre-validates profile (and UDC when `attach: true`) before detaching any live session. Ambiguous UDC returns `invalid_request`. |
| `attach` | `request_id?: u32 \| null` | Attaches the loaded profile. Ambiguous UDC match returns `invalid_request`. |
| `detach` | `request_id?: u32 \| null` | Idempotent in `idle` and `configured`. Clean detach keeps any prior `status.error`. |
| `update_buffer` | `request_id?: u32 \| null`, `buffer_id: string`, `data: HexBytes` | Checks `unknown_buffer` before `payload_too_large`. |
| `ep0_response` | `request_id: u32`, `action: "ack" \| "stall"` | `request_id` required. Prioritized ahead of regular commands; silent on success. |
| `ep_set_halt` | `request_id?: u32 \| null`, `ep_addr: u8` | No-op `command_ack` if halted. Otherwise halts hardware and, on success, drains queued `IN` writes (`"endpoint halted"`). |
| `ep_clear_halt` | `request_id?: u32 \| null`, `ep_addr: u8` | Clears both halted and wedged flags and resumes the worker. |
| `ep_set_wedge` | `request_id?: u32 \| null`, `ep_addr: u8` | Always calls hardware wedge. On success, marks halted and wedged and drains queued `IN` writes (`"endpoint wedged"`). |

### Server to Client (`ServerMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `welcome` | `protocol_version: u16`, `daemon_version: string`, `auth_required: bool`, `role: ClientRole`, `status: DaemonStatus` | Sent once after valid `hello` |
| `command_ack` | `request_id: u32 \| null`, `command: string` | `command` matches the `ClientMessage` `type` tag |
| `udcs` | `request_id: u32 \| null`, `udcs: UdcEntry[]` | Reply to `list_udcs` |
| `status` | `request_id: u32 \| null`, `status: DaemonStatus` | Reply to `get_status` |
| `configured` | `request_id: u32 \| null`, `warnings: string[]` | Terminal reply for `configure`. Omitted if disconnected mid-operation. With `attach: true`, sent after session open. See Section 7 for rollback rules. |
| `usb_event` | `event: BusEvent` | Asynchronous bus notification |
| `ep_write_result` | `ep_addr: u8`, `request_id: u32`, `ok: bool`, `bytes_written: u32`, `error: string \| null` | Completion for `0x01 EpInData`, except writes discarded during explicit `detach` |
| `tap` | `record: TapRecord` | Passive USB or control-plane trace event sent only to observers that subscribed via `hello.observe`. See [Section 10](#10-observer-tap-stream). |
| `error` | `code: ErrorCode`, `message: string`, `request_id: u32 \| null` | Protocol, validation, state, or backend error |

### `BusEvent` Variants (inside `usb_event.event`)

Tagged by `"event"` in `snake_case`:

| `event` | Fields | Notes |
| --- | --- | --- |
| `connect` | `resolved_endpoints: ResolvedEndpoint[]` | Emitted once after endpoint allocation succeeds |
| `reset` | none | Bus reset |
| `suspend` | none | Host suspended bus, emitted even if already `suspended` |
| `resume` | none | Host resumed bus |
| `disconnect` | none | Host disconnected |
| `set_configuration` | `value: u8` | Sent after `SET_CONFIGURATION` succeeds; 0 means unconfigured |
| `set_interface` | `interface: u8`, `alt_setting: u8` | Sent after `SET_INTERFACE` succeeds |
| `buffer_written` | `buffer_id: string`, `setup: SetupPacket`, `data: HexBytes`, `total_len: u32`, `truncated: bool` | `data` capped at 256 bytes (`truncated: true` if larger); droppable under load |

For the `DeviceProfile` schema, see [profile-schema.md](profile-schema.md).

## 7. Device Lifecycle and State Transitions

```mermaid
stateDiagram-v2
    [*] --> idle
    idle --> configured: configure(attach=false)
    idle --> attaching: configure(attach=true)
    attaching --> idle: UDC precheck failed
    configured --> attaching: attach / configure(attach=true)
    attaching --> configured: open failed / controller disconnect(detach)
    attaching --> attached: open ok
    attached --> suspended: usb_event suspend
    suspended --> attached: usb_event resume / control / reset / disconnect
    attached --> detaching: detach / reconfigure / disconnect(detach) / fatal error / alloc fail
    suspended --> detaching: detach / reconfigure / disconnect(detach) / fatal error / alloc fail
    detaching --> configured: teardown complete
    detaching --> attaching: reconfigure(attach=true) after 150ms settle
```

| Current State | Event or Command | Result / Next State |
| --- | --- | --- |
| `idle` | `configure(attach=false)` | Validates profile, loads profile and buffers, enters `configured`, sends `configured` |
| `idle` | `configure(attach=true)` | Prechecks UDC in `attaching`. Precheck failure reverts to `idle` (`status.error: null`) and sends `error`. Success enters `attached` (`resolved_endpoints: []` until `connect`) and sends `configured`. Open failure enters `configured` with the new profile, sets `status.error`, and sends `error`. |
| `idle` | `detach` | Idempotent `command_ack`; stays `idle` |
| `idle` | `attach`, `update_buffer` | `error: not_configured` |
| `idle`, `configured` | Halt or wedge command | `error: not_attached` |
| `configured` | `configure(attach=false)` | Clears `error`, replaces profile and buffers, stays `configured` |
| `configured` | `configure(attach=true)` | Clears `error` and prechecks UDC in `attaching`. Precheck failure keeps the old profile, old buffers, and `status.error: null`. After precheck passes, loads the new profile and buffers; open failure stays `configured` with the new profile and `status.error` set. |
| `configured` | `attach` | Clears `error`, validates UDC (fail sets `status.error`), keeps buffers, enters `attached` |
| `configured` | `detach` | Idempotent `command_ack`; stays `configured` |
| `configured`, `attached`, `suspended` | `update_buffer` | Updates buffer in place and sends `command_ack`, or returns `unknown_buffer` / `payload_too_large` |
| `attaching`, `detaching` | Mutating JSON command | `error: busy`. `0x01` returns `ep_write_result ok: false`; `ep0_response`/`0x04` return `unknown_request`. |
| `attached`, `suspended` | `attach` | `error: invalid_request` |
| `attached`, `suspended` | `detach` | Drops pending `IN` completions, clears endpoints/config/halts/wedges, keeps buffers, calls `vbus_draw(0)` if clean, enters `configured` |
| `attached`, `suspended` | `configure(attach=false)` | Pre-validates before detaching, then loads new profile in `configured`. A teardown worker leak still loads it, sets `status.error`, and emits `backend_error`. |
| `attached`, `suspended` | `configure(attach=true)` | Pre-validates profile and UDC before detaching (precheck failure leaves the session untouched). On teardown worker leak, loads the new profile, aborts attach in `configured`, sets `status.error`, and emits `backend_error`. Otherwise waits 150 ms before reopening. |
| `attached`, `suspended` | Halt or wedge command | Unknown, inactive, or `EP0` returns `invalid_request`. Valid active endpoint runs serialized session op. |
| `attached`, `suspended` | `usb_event: connect` | Allocates endpoints and populates `resolved_endpoints`. Failure emits `endpoint_allocation_failed` and auto-detaches. |
| `attached`, `suspended` | `usb_event: reset`, `disconnect` | Resets session state while preserving `resolved_endpoints`. See notes below. |
| `attached`, `suspended` | `SET_CONFIGURATION`, `SET_INTERFACE` | Runs serialized session op with `vbus_draw` and rollback. See notes below. |
| `attached` | `usb_event: suspend` | Enters `suspended` and emits `usb_event: suspend` |
| `suspended` | `usb_event: resume`, `control` | Returns to `attached`. `resume` emits an event; `control` transitions silently before routing. |
| `attached`, `suspended` | Fatal `fetch_event` or teardown error | Auto-detaches to `configured`, sets `status.error`, emits `backend_error` with `request_id: null` |

Key transition details:

- **Reset and disconnect:**
  - Drops pending `forward`, uncommitted buffer writes, and deferred `SETUP` packets, and marks any in-flight `EP0` op stale for cleanup stall without signaling `ep0`.
  - Disables active non-EP0 endpoints and fails drained `IN` writes with `"cancelled by USB reset"` or `"cancelled by USB disconnect"`.
  - Clears `active_config`, `active_alt_settings`, halts/wedges, and `OUT` queues, calls best-effort `vbus_draw(0)`, and returns `suspended` to `attached`.
  - Keeps `resolved_endpoints` intact for replug re-enumeration. Any teardown worker leak triggers auto-detach with `backend_error`.
- **`SET_CONFIGURATION` and `SET_INTERFACE`:**
  - Non-zero configs call `vbus_draw((max_power_ma / 2).min(255))`; config 0 calls `vbus_draw(0)`.
  - On failure, the daemon rolls back to the prior config or alt setting, sets `status.error`, and stalls `EP0`.
  - If rollback also fails, it resets to unconfigured with all endpoints disabled and `vbus_draw(0)`.
  - Any teardown worker leak triggers auto-detach with `backend_error`.
- **Disconnect during transition under `detach`:** The controller slot stays reserved until an active transition or session op completes so a replacement controller receives `busy`. Disconnecting during a session op triggers detach once it finishes. During reconfigure precheck or teardown, disconnect handling applies the new profile's `disconnect_policy`. See [internals.md](internals.md#server-engine-and-codec-notes).
- **Disconnect under `keep_attached`:** The gadget stays attached, `OUT` workers park without interrupting in-flight reads, and pending reply-expected `EP0` forwards execute their `fallback` immediately. On reconnect, workers resume and retained `OUT` packets flush.

## 8. Binary Frame Byte Layouts

Every binary frame starts with an 8-byte little-endian header:

| Offset | Size | Field | Description |
| --- | --- | --- | --- |
| 0 | 1 | `version` | Must be 1 |
| 1 | 1 | `kind` | `0x01` `EpInData`, `0x02` `EpOutData`, `0x03` `Ep0Request`, `0x04` `Ep0InData` |
| 2 | 1 | `flags` | Bit 0 `ZERO`, bit 1 `EXPECT_REPLY`. Reserved bits fail with `invalid_request`. |
| 3 | 1 | `ep_addr` | Resolved `bEndpointAddress` for `0x01`/`0x02`; must be 0 for `0x03`/`0x04` |
| 4 | 4 | `request_id` | Little-endian `u32`; semantics depend on `kind` |

### Frame Kinds and Payloads (Offset 8+)

| Kind | Dir | Valid Flags | `ep_addr` | `request_id` | Payload (Offset 8+) |
| --- | --- | --- | --- | --- | --- |
| `0x01` `EpInData` | C -> S | `0x00`, `ZERO` | IN EP | Client-chosen (0 allowed), echoed in `ep_write_result` | 0..=65536 raw `IN` bytes (0 sends a ZLP) |
| `0x02` `EpOutData` | S -> C | `0x00` | OUT EP | 0 | Raw `OUT` bytes (0 is a valid ZLP) |
| `0x03` `Ep0Request` | S -> C | `0x00`, `EXPECT_REPLY` | 0 | Nonzero monotonic `u32` (wraps skipping 0) | See table below |
| `0x04` `Ep0InData` | C -> S | `0x00`, `ZERO` | 0 | Nonzero; must match pending `0x03` | 0..=`w_length` raw `IN` bytes (`IN` with `w_length > 0` only; silent on success) |

#### `0x03 Ep0Request` Payload

| Offset | Size | Field | Type / Constraint |
| --- | --- | --- | --- |
| 8..12 | 4 | `timeout_ms` | `u32` LE (> 0 if `EXPECT_REPLY=1`, else 0) |
| 12 | 1 | `bm_request_type` | `u8` |
| 13 | 1 | `b_request` | `u8` |
| 14..16 | 2 | `w_value` | `u16` LE |
| 16..18 | 2 | `w_index` | `u16` LE |
| 18..20 | 2 | `w_length` | `u16` LE |
| 20.. | 0+ | `out_data` | Empty if `EXPECT_REPLY=1`; `OUT` bytes if `EXPECT_REPLY=0` |

### Frame Semantics

- **No `auto_zlp` on `0x04 Ep0InData`:** The client's `ZERO` flag is forwarded verbatim. When a non-empty reply is strictly shorter than `wLength` and an exact multiple of `ep0_max_packet_size`, set `ZERO` explicitly so the host ends the data stage.
- **`0x04` errors:** `request_id == 0` fails with `invalid_request` (`request_id: null`). Any nonzero unknown or expired `request_id` fails with `unknown_request` echoing that ID.
- **`0x01 EpInData` pre-queue rejections:** Emit `ep_write_result` with `ok: false`, `bytes_written: 0`, and `error` set, leaving the session alive. Triggered by any of: state other than `attached` (including `suspended`), unconfigured device, non-`IN` or `EP0` address, payload over 65536 bytes, halted endpoint, exceeded queue cap, dead or inactive worker, or full command queue.
- **Chunked `ep_write` fallback:** On pre-6.18 kernels, an intermediate error or 0-byte chunk emits `ok: false` with cumulative `bytes_written`, while a nonzero short intermediate chunk returns `ok: true` with cumulative `bytes_written`. See [hardware-notes.md](hardware-notes.md#endpoint-in-chunking-rules).

## 9. `EP0` Control Routing and Action Matrix

```mermaid
flowchart TD
    S["SETUP packet arrives"] --> INF{"EP0 op in flight?"}
    INF -->|"Yes"| DEF["Defer SETUP (150 ms timer; overwrites prior)"]
    DEF -->|"Op done or 150 ms timeout"| RULES
    INF -->|"No"| RULES["1. Scan control_rules in profile order"]
    RULES -->|"Match"| ACT["Resolve ControlAction"]
    RULES -->|"No match"| ISSTD{"Standard request (type 0)?"}
    ISSTD -->|"Yes, before connect"| STALL["Stall EP0"]
    ISSTD -->|"Yes, built-in handler"| STD["2. Built-in handler (malformed/missing stalls)"]
    ISSTD -->|"No, or unhandled standard"| DFLT["3. default_unmatched (default: forward 200 ms, fallback stall)"]
    DFLT --> ACT
    ACT --> WORK["Submit EP0 or session op"]
    STD --> WORK
```

Effective `ep0_max_packet_size` derivation is defined in [profile-schema.md](profile-schema.md#3-usb-speed-matrix).

### Built-in Standard Request Handlers

Before `connect` completes, every request with `bmRequestType & 0x60 == 0x00` stalls immediately without falling through to `default_unmatched`. Matching a `control_rules` entry skips the built-in handler and its side effects. Built-in `IN` responses always use `truncate: true, auto_zlp: true`.

| `(bmRequestType, bRequest)` | Request | Preconditions / Lookup Order | Response / Failure Behavior |
| --- | --- | --- | --- |
| `(0x00, 0x05)` | `SET_ADDRESS` | `wLength == 0`, `wIndex == 0`, `wValue <= 127` | Stalls otherwise |
| `(0x80, 0x06)` | `GET_DESCRIPTOR` (Device) | Checks `extra_descriptors` for `(type, index, wIndex)` then `(type, index, 0)` if `wIndex != 0`. Then: `0x01` index 0, `0x02` `configs[index]`, or `0x03` (index 0 ignores `wIndex` and tries `(0, 0)`; nonzero tries `(wIndex, index)` then `(lang_id, index)`). | Stalls immediately if missing |
| `(0x81, 0x06)` | `GET_DESCRIPTOR` (Interface) | `active_config != 0`, `wIndex <= 255`. Looks up `(active_config, iface, current_alt, type, index)`, falling back to `alt = 0`. | Stalls immediately if missing |
| `(0x80, 0x08)` | `GET_CONFIGURATION` | `wLength == 1`, `wValue == 0`, `wIndex == 0` | Returns `[active_config]` or stalls |
| `(0x00, 0x09)` | `SET_CONFIGURATION` | `wLength == 0`, `wIndex == 0`, `wValue <= 255`; 0 or valid config | Runs session op with rollback, else stalls |
| `(0x81, 0x0A)` | `GET_INTERFACE` | `active_config != 0`, `wLength == 1`, `wValue == 0`, `wIndex <= 255`, interface exists | Returns `[current_alt]` or stalls |
| `(0x01, 0x0B)` | `SET_INTERFACE` | `active_config != 0`, `wLength == 0`, `wIndex <= 255`, `wValue <= 255`, `(iface, alt)` exists | Runs session op clearing halts/wedges with rollback, else stalls |
| `(0x80, 0x00)` | `GET_STATUS` (Device) | `wLength == 2`, `wValue == 0`, `wIndex == 0` | Returns `[self_powered, 0]` (`configs[0]` if unconfigured) or stalls |
| `(0x81, 0x00)` | `GET_STATUS` (Interface) | `active_config != 0`, `wLength == 2`, `wValue == 0`, `wIndex <= 255`, interface exists | Returns `[0, 0]` or stalls |
| `(0x82, 0x00)` | `GET_STATUS` (Endpoint) | `wLength == 2`, `wValue == 0`, `wIndex <= 255` | `EP0` returns `[0, 0]` even when unconfigured; active non-`EP0` returns `[halted, 0]` |
| `(0x02, 0x01)` | `CLEAR_FEATURE` (`ENDPOINT_HALT`) | `wValue == 0`, `wLength == 0`, `wIndex <= 255`, active endpoint | ACKs without clearing if wedged; else runs session op |
| `(0x02, 0x03)` | `SET_FEATURE` (`ENDPOINT_HALT`) | `wValue == 0`, `wLength == 0`, `wIndex <= 255`, active endpoint | ACKs if halted; else runs session op |
| `(0x00 \| 0x01, 0x01 \| 0x03)` | Device/Interface `CLEAR`/`SET_FEATURE` | None | Stalls unconditionally |
| Other standard requests | `SET_DESCRIPTOR`, `SYNCH_FRAME`, `0x82 GET_DESCRIPTOR` | Not built-in | Falls through to `default_unmatched` |

### `EP0` Action Matrix

| Action | `IN` (`wLength > 0`) | `IN` (`wLength == 0`) | `OUT` (`wLength == 0`) | `OUT` (`wLength > 0`) |
| --- | --- | --- | --- | --- |
| `static_bytes` (or fallback) | `ep0_write` with `truncate` and `auto_zlp` | `ep0_read(0)` if empty, else stall | `ep0_read(0)` if empty, else stall | Stall |
| `ack` (or fallback) | `ep0_write(&[], false)` | `ep0_read(0)` | `ep0_read(0)` | `ep0_read(wLength)` if <= 4096, else stall |
| `buffer` | Same as `static_bytes` with `truncate: true, auto_zlp: true` | `ep0_read(0)` if empty, else stall | `ep0_read(0)`; buffer unchanged, no event | `ep0_read(wLength)` if <= 4096, else stall; commits buffer and optionally notifies (`notify_on_write: true`) after non-stale completion |
| `forward` | Sends `0x03` (`EXPECT_REPLY=1`); applies `fallback` on detach, full queue, timeout, or `keep_attached` disconnect | Same as `IN` (`wLength > 0`) | Same as `IN` (`wLength > 0`) | Stalls if > 4096; else reads immediately and sends notification-only `0x03` (`EXPECT_REPLY=0`, `timeout_ms=0`, `out_data`) after non-stale completion if connected |
| `stall` (or fallback) | Stall | Stall | Stall | Stall |

`auto_zlp` formula, evaluated after optional truncation to `wLength`:

```text
zero = auto_zlp
    && ep0_max_packet_size > 0
    && !final_data.is_empty()
    && final_data.len() < wLength
    && final_data.len() % ep0_max_packet_size == 0
```

> **Warning on `truncate: false`:** When `bytes.len() > wLength` and `truncate` is `false`, the daemon passes the full slice to `ep0_write`. This violates normal USB semantics for fuzzing purposes and may be rejected or stalled by the UDC driver or host.

**Why `EP0` `OUT` (`wLength > 0`) is notification-only:** In Linux `raw_gadget.c`, `USB_RAW_IOCTL_EP0_READ` consumes the data stage and completes the status ACK immediately, so stalling based on `OUT` payload bytes is impossible. To stall based on `SETUP` header fields, add a `stall` rule in `control_rules`.

### Forwarded `0x03 Ep0Request` Handshake

```mermaid
sequenceDiagram
    participant H as USB Host
    participant D as fake-usbd
    participant C as Controller

    alt EXPECT_REPLY = 1 (IN wLength > 0, or wLength == 0)
        H->>D: SETUP
        D-->>C: 0x03 Ep0Request (flags=0x02, timeout_ms > 0, no out_data)
        alt Invalid reply (ack for IN>0, oversized 0x04, or 0x04 for wLength==0)
            C->>D: invalid reply
            D-->>C: error invalid_request (request stays pending)
        else Valid reply before timeout
            C->>D: 0x04 Ep0InData (IN>0) or ep0_response ack/stall
            D->>H: Data/ACK/Stall (silent to client on success)
        else Timeout or disconnect (keep_attached)
            D->>H: Execute fallback action
            opt Late reply arrives
                C->>D: late reply
                D-->>C: error unknown_request
            end
        end
    else EXPECT_REPLY = 0 (OUT wLength > 0)
        H->>D: SETUP + OUT data
        D->>H: Immediate ep0_read(wLength) + status ACK
        D-->>C: 0x03 Ep0Request (flags=0x00, timeout_ms=0, out_data)
        opt Client replies anyway
            C->>D: reply with request_id
            D-->>C: error unknown_request
        end
    end
```

### Valid Replies to Forwarded `0x03 Ep0Request`

| Request Shape | `EXPECT_REPLY` | Valid Reply | Invalid Reply Behavior |
| --- | --- | --- | --- |
| `IN`, `wLength > 0` | 1 | `0x04 Ep0InData` (`<= wLength`) or `ep0_response stall` | `ack` or oversized `0x04` returns `invalid_request` echoing `request_id`; request stays pending |
| `wLength == 0` | 1 | `ep0_response` (`ack` or `stall`) | `0x04 Ep0InData` returns `invalid_request` echoing `request_id`; request stays pending |
| `OUT`, `wLength > 0` | 0 | None | Any nonzero `request_id` reply returns `unknown_request`; `0x04` with ID 0 fails with `invalid_request` |
| Unknown or expired ID | N/A | N/A | Returns `unknown_request` without affecting the session |

## 10. Observer Tap Stream

An observer subscribes by passing an `ObserveFilter` object in `hello.observe` with `read_only: true`. Matched events arrive as `ServerMessage::Tap` frames whose `"record"` field holds a `TapRecord`. Using `"record"` avoids triple `"event.event.event"` nesting for bus events.

Any authenticated observer can subscribe to the tap stream and read USB payloads plus state-mutating control commands such as `update_buffer` and `configure`. When authentication is disabled, loopback clients can do the same. `hello` frames and `FAKE_USBD_TOKEN` are never emitted into the tap stream.

### `ObserveFilter` and `ObserveCategory`

`ObserveFilter` rejects unknown fields. All fields are optional and use the defaults listed below:

| Field | Type | Default | Semantics |
| --- | --- | --- | --- |
| `categories` | `ObserveCategory[] \| null` | `null` | `null` matches all categories. An empty array `[]` matches only `dropped` notices. |
| `endpoints` | `u8[] \| null` | `null` | `null` matches all events. Otherwise matches strictly when the record has an `ep_addr` in the set. `EP0` uses `0x00` (0) for `OUT` and `0x80` (128) for `IN`. Unknown addresses match nothing. |
| `include_payload` | `bool` | `true` | When `false`, clears `data` to `""`, keeps length fields intact, and marks `truncated: true` when the original length was nonzero. |
| `max_payload_bytes` | `u32 \| null` | `null` | Optional byte cap for `data`. Effective cap is `min(max_payload_bytes, 65536)`. Value 0 clears `data` while preserving lengths. |

`ObserveCategory` values (`snake_case`): `"bus"`, `"ep0"`, `"ep_in"`, `"ep_out"`, `"control"`.

Payload and string limits:

- `MAX_TAP_PAYLOAD_BYTES` (65536 bytes) caps every tap payload before fan-out, preserving the original `data_len` or `total_len` and setting `truncated: true` when truncated.
- Existing `truncated: true` flags are always preserved, such as `buffer_written` previews over 256 bytes, even when `max_payload_bytes` exceeds 256.
- Zero-length packets stay `truncated: false` under both `include_payload: false` and `max_payload_bytes: 0`.
- `MAX_TAP_STRING_BYTES` (1024 bytes) caps echoed untrusted strings on UTF-8 character boundaries so frames stay within `MAX_WS_MESSAGE_BYTES` (1048576 bytes). This applies to `profile_name`, `command.detail.buffer_id`, `bus.event.buffer_written.buffer_id`, `command_result.message`, `command_result.warnings` entries, `ep0_reply.error`, `ep0_complete.error`, and `ep_in_complete.error`.
- When `endpoints` is set, non-endpoint events are excluded (`bus`, non-endpoint `control`, and uncorrelated `ep0_reply` where `ep_addr` is `null`).
- `dropped` records always bypass `categories` and `endpoints` filters.

### `TapRecord` Envelope

Every `ServerMessage::Tap` wraps a `TapRecord` under `"record"`:

| Field | Type | Description |
| --- | --- | --- |
| `seq` | `u64` | Monotonic daemon-wide sequence number starting at 1. Always 0 for per-subscriber `dropped` notices. |
| `ts_unix_ms` | `u64` | Wall-clock Unix timestamp in milliseconds |
| `mono_us` | `u64` | Monotonic daemon clock timestamp in microseconds |
| payload fields | flattened | Fields from `TapPayload`, tagged by `"kind"` in `snake_case`. Optional fields serialize as `null`, and empty arrays serialize as `[]`. |

### Tap Helper Enums and `CommandTapDetail`

All enums serialize as `snake_case`:

- `Ep0Source`: `"rule"`, `"builtin"`, `"default"`, `"fallback"`, `"unrouted"`. `"unrouted"` is used when a deferred `SETUP` is dropped before routing.
- `Ep0SetupAction`: `"write_in"`, `"read_out"`, `"read_out_buffer"`, `"read_out_notify"`, `"stall"`, `"forward"`, `"set_configuration"`, `"set_interface"`, `"set_endpoint_halt"`, `"clear_endpoint_halt"`, `"deferred_dropped"`.
- `Ep0ReplyKind`: `"ack"`, `"stall"`, `"in_data"`.
- `Ep0Outcome`: `"written"`, `"read"`, `"stalled"`, `"error"`, `"stale"`.

`CommandTapDetail` is tagged by `"kind"` in `snake_case`:

| `kind` | Fields | Notes |
| --- | --- | --- |
| `configure` | `profile_name: string`, `attach: bool`, `speed: UsbSpeed`, `disconnect_policy: DisconnectPolicy`, `num_configs: u32`, `num_rules: u32` | Compact profile metadata instead of raw profile JSON |
| `update_buffer` | `buffer_id: string`, `data: HexBytes`, `data_len: u32`, `truncated: bool` | Payload obeys `MAX_TAP_PAYLOAD_BYTES` and filter limits |
| `endpoint` | `ep_addr: u8` | Used by `ep_set_halt`, `ep_clear_halt`, and `ep_set_wedge` |
| `none` | none | Used by `attach` and `detach` |

### `TapPayload` Variants

| `kind` | Category | `ep_addr` Filter Value | Fields |
| --- | --- | --- | --- |
| `bus` | `bus` | `null` | `event: BusEvent` |
| `ep0_setup` | `ep0` | `setup.bm_request_type & 0x80` | `tx_id: u64`, `setup: SetupPacket`, `source: Ep0Source`, `action: Ep0SetupAction` |
| `ep0_forwarded` | `ep0` | `setup.bm_request_type & 0x80` | `tx_id: u64`, `request_id: u32`, `expect_reply: bool`, `timeout_ms: u32`, `setup: SetupPacket`, `data: HexBytes`, `data_len: u32`, `truncated: bool` |
| `ep0_reply` | `ep0` | `ep_addr` (`0x80` for `in_data`, `setup.bm_request_type & 0x80` if correlated, else `null`) | `tx_id: u64 \| null`, `request_id: u32`, `ep_addr: u8 \| null`, `action: Ep0ReplyKind`, `zero: bool`, `data: HexBytes`, `data_len: u32`, `truncated: bool`, `accepted: bool`, `error: string \| null` |
| `ep0_complete` | `ep0` | `setup.bm_request_type & 0x80` | `tx_id: u64`, `setup: SetupPacket`, `outcome: Ep0Outcome`, `zero: bool`, `data: HexBytes`, `data_len: u32`, `truncated: bool`, `error: string \| null` |
| `ep_in_submit` | `ep_in` | `ep_addr` | `ep_addr: u8`, `request_id: u32`, `zero: bool`, `data: HexBytes`, `data_len: u32`, `truncated: bool` |
| `ep_in_complete` | `ep_in` | `ep_addr` | `ep_addr: u8`, `request_id: u32`, `ok: bool`, `bytes_written: u32`, `error: string \| null` |
| `ep_out_data` | `ep_out` | `ep_addr` | `ep_addr: u8`, `data: HexBytes`, `data_len: u32`, `truncated: bool` |
| `command` | `control` | `detail.ep_addr` when `detail.kind` is `endpoint`, else `null` | `command: string`, `request_id: u32 \| null`, `detail: CommandTapDetail` |
| `command_result` | `control` | `ep_addr` | `command: string`, `request_id: u32 \| null`, `ep_addr: u8 \| null`, `ok: bool`, `error_code: ErrorCode \| null`, `message: string \| null`, `warnings: string[]` |
| `dropped` | always delivered | `null` | `count: u64` |

Emission notes:

- `command` and `command_result` cover the 7 state-mutating commands: `configure`, `attach`, `detach`, `update_buffer`, `ep_set_halt`, `ep_clear_halt`, and `ep_set_wedge`. `list_udcs`, `get_status`, `hello`, and internal startup attach are excluded.
- `bus` events emit even when no controller is attached or when `lane1` is congested. `buffer_written` obeys payload limits and preserves `truncated: true` when the 256-byte preview truncated it.
- Overwritten or discarded deferred `SETUP` packets emit `ep0_setup` with `source: "unrouted"` and `action: "deferred_dropped"`, paired with `ep0_complete` having `outcome: "stale"`.
- `ep_in_complete` covers pre-queue rejections, command-queue-full rejections, completed writes, reset or disconnect cancellations, `SET_CONFIGURATION` or `SET_INTERFACE` cancellations, host or client halt and wedge cancellations, and explicit `detach` cancellations (`"cancelled by detach"`).

### Overflow (`dropped`) Semantics

Each tap subscriber reads from a bounded queue so slow observers never stall USB workers, the controller, or other subscribers. See [internals.md](internals.md#tap-hub-and-subscriber-queues) for queue bounds and memory limits.

- When a subscriber's queue is full, newly matching records are discarded and counted for that subscriber.
- The resulting `dropped` record carries `seq: 0` and never consumes the daemon's global `seq` counter.
- When a later record is accepted, the `dropped` record is delivered immediately before it and reuses that record's `ts_unix_ms` and `mono_us` so `mono_us` stays monotonic.
- When the queue drains with trailing drops pending, the `dropped` record is delivered at the tail using current timestamps.

### NDJSON Example

The 3 lines below show a `GET_DESCRIPTOR` setup, a per-subscriber gap notice for 12 dropped records (`seq` 42 through 53), and the matching completion reusing the completion's timestamps:

```json
{"type":"tap","record":{"seq":41,"ts_unix_ms":1766338700120,"mono_us":4512000,"kind":"ep0_setup","tx_id":7,"setup":{"bm_request_type":128,"b_request":6,"w_value":256,"w_index":0,"w_length":18},"source":"builtin","action":"write_in"}}
{"type":"tap","record":{"seq":0,"ts_unix_ms":1766338700121,"mono_us":4513200,"kind":"dropped","count":12}}
{"type":"tap","record":{"seq":54,"ts_unix_ms":1766338700121,"mono_us":4513200,"kind":"ep0_complete","tx_id":7,"setup":{"bm_request_type":128,"b_request":6,"w_value":256,"w_index":0,"w_length":18},"outcome":"written","zero":false,"data":"120100020000004066610100000101020001","data_len":18,"truncated":false,"error":null}}
```
