# `fake-usbd` Wire Protocol (Version 1)

This specification defines the WebSocket control and data protocol spoken by `fake-usbd` and `fake-usbd-cli`, covering client implementers, protocol testers, and operators automating USB device emulation.

A typical session opens a WebSocket connection, completes the `hello`/`welcome` handshake as either a `controller` or an `observer`, configures and attaches a device profile (see [profile-schema.md](profile-schema.md)), and exchanges JSON control messages alongside compact little-endian binary frames for raw endpoint payloads and forwarded `EP0` (control endpoint 0) requests. See [README.md](../README.md) for installation and quick start, [orange-pi-one-setup.md](orange-pi-one-setup.md) for board setup, and [hardware-notes.md](hardware-notes.md) for kernel and controller caveats.

## Contents

- [1. Transport, Keepalive, and Endpoint](#1-transport-keepalive-and-endpoint)
- [2. Security, Authentication, and `Origin` Policy](#2-security-authentication-and-origin-policy)
- [3. Protocol Constants and Daemon Internals](#3-protocol-constants-and-daemon-internals)
- [4. Handshake, Roles, and Concurrency](#4-handshake-roles-and-concurrency)
- [5. Shared Data Types and Bitfields](#5-shared-data-types-and-bitfields)
- [6. JSON Text Frames](#6-json-text-frames)
- [7. Device Lifecycle and State Transitions](#7-device-lifecycle-and-state-transitions)
- [8. Binary Frame Byte Layouts](#8-binary-frame-byte-layouts)
- [9. `EP0` Control Routing and Action Matrix](#9-ep0-control-routing-and-action-matrix)
- [10. Hardware and Kernel Caveats](#10-hardware-and-kernel-caveats)
- [11. CLI Reference, NDJSON Output, and Client Examples](#11-cli-reference-ndjson-output-and-client-examples)

## 1. Transport, Keepalive, and Endpoint

- Default URL: `ws://127.0.0.1:8080`
- Daemon listen address: `--listen <ADDR>` or `FAKE_USBD_LISTEN` (default `127.0.0.1:8080`)
- Daemon authentication flag: `--auth-token <TOKEN>` or `FAKE_USBD_TOKEN` (the client CLI flag is `--token <TOKEN>`, which also reads `FAKE_USBD_TOKEN`)
- Framing: JSON UTF-8 text frames for control messages and lifecycle events; compact little-endian binary frames for raw USB payloads and forwarded `EP0` requests.
- TLS: Not built in. Plain `ws://` is intended for loopback or trusted LAN segments. Run behind a TLS-terminating reverse proxy if traffic crosses an untrusted network.

### Keepalive

The daemon sends an RFC 6455 `Ping` frame every 10 seconds (`WS_PING_INTERVAL`) and checks `last_activity.elapsed() >= 25 seconds` (`WS_PONG_TIMEOUT`) on each 10-second tick. Any received WebSocket frame (`Text`, `Binary`, `Ping`, or `Pong`) resets `last_activity`.

Because expiration is checked only on the 10-second interval tick rather than by a separate 25-second timer, an idle connection closes in `[25s, 35s)` after the last received frame. On timeout, the daemon drops the socket without sending a WebSocket `Close` frame. Standard client libraries generate `Pong` automatically, though async clients must continue polling and flushing the underlying stream so queued `Pong` frames reach the wire.

## 2. Security, Authentication, and `Origin` Policy

Because `fake-usbd` can emulate arbitrary USB devices including keyboards, exposing the WebSocket port without authentication allows any reachable peer to inject input into the attached host PC.

- Pre-shared token: Set `FAKE_USBD_TOKEN` (recommended) or pass `--auth-token <TOKEN>` to `fake-usbd` (`--token <TOKEN>` on `fake-usbd-cli`). Empty string `""` is rejected by both daemon and CLI. Prefer `FAKE_USBD_TOKEN` via a mode-`0600` environment file so the secret stays out of `/proc/<pid>/cmdline`.
- Non-loopback warning: After binding the listener, the daemon checks `!local_addr.ip().to_canonical().is_loopback()`. If bound to a non-loopback address without a token, it logs a warning.
- `Origin` guard (Cross-Site WebSocket Hijacking protection): When authentication is disabled, any HTTP upgrade request carrying an `Origin` header is rejected with HTTP `403 Forbidden`. Browser clients always send `Origin`, so browser-based tools require authentication.
- Pre-auth concurrency caps: At most `8` concurrent pre-auth connections globally (`PRE_AUTH_MAX_TOTAL`) and at most `2` per canonical IP (`PRE_AUTH_MAX_PER_IP`, using `IpAddr::to_canonical()`). Excess TCP connections are dropped immediately in the accept loop without sending an HTTP response.
- Pre-auth deadline: A single 5-second absolute deadline (`PRE_AUTH_TIMEOUT`) starts immediately after `listener.accept()` returns and covers both the WebSocket HTTP upgrade and receipt of a valid `hello` frame.
- Pre-auth frame limits:
  - Messages larger than `1048576` bytes (`MAX_WS_MESSAGE_BYTES`) fail at the WebSocket protocol layer inside `tokio-tungstenite` (both pre-auth and post-auth), without emitting a JSON `payload_too_large` error frame.
  - Text or binary messages in `4097..=1048576` bytes received before `hello` (measured by byte length, `text.len()` or `bin.len()`) fail with `error` code `payload_too_large` and close immediately before JSON parsing.
  - Binary frames up to `4096` bytes received before `hello` fail with `error` code `invalid_request` and close immediately.
  - Up to `8` WebSocket `Ping` frames (`MAX_PRE_AUTH_PINGS`) received before `hello` are answered and flushed. A 9th `Ping` closes the connection silently with a WebSocket `Close` frame and no JSON `error` message.
  - `Pong` frames and raw `Frame` items received before `hello` are silently ignored.

## 3. Protocol Constants and Daemon Internals

Two terms used throughout this specification:

- **ZLP** (zero-length packet): A USB data transfer containing 0 payload bytes, used to terminate a variable-length transfer whose length is an exact multiple of the endpoint's maximum packet size.
- **NAK backpressure**: When the daemon's `OUT` queue for an endpoint is full, its worker stops issuing `ep_read` calls, leaving the USB controller to reply with NAK tokens so the host pauses until queue space frees up.

### Table A: Wire and Protocol Limits

| Constant | Value | Meaning | Source |
| --- | --- | --- | --- |
| `PROTOCOL_VERSION` | `1` | `u16` required in `hello.protocol_version`; truncated to `u8` in binary header byte 0 | `crates/protocol/src/wire.rs` |
| `BINARY_HEADER_LEN` | `8` | Fixed header size in bytes for all binary frames | `crates/protocol/src/wire.rs` |
| `MAX_WS_MESSAGE_BYTES` | `1048576` (1 MiB) | Maximum WebSocket message and frame size enforced at the transport layer | `crates/protocol/src/wire.rs` |
| `MAX_PRE_AUTH_MESSAGE_BYTES` | `4096` (4 KiB) | Maximum message byte length before `hello` completes | `crates/protocol/src/wire.rs` |
| `MAX_EP0_OUT_LEN` | `4096` (4 KiB) | Maximum `EP0` `OUT` data stage length accepted for `ack`, `buffer`, or `forward` | `crates/protocol/src/wire.rs` |
| `MAX_EP_IN_PAYLOAD_BYTES` | `65536` (64 KiB) | Maximum payload size in a single `0x01 EpInData` frame | `crates/protocol/src/wire.rs` |
| `MAX_EP_IN_QUEUE_BYTES` | `524288` (512 KiB) | Maximum queued `IN` bytes per endpoint | `crates/protocol/src/wire.rs` |
| `MAX_EP_IN_QUEUE_ITEMS` | `64` | Maximum queued `IN` writes per endpoint | `crates/protocol/src/wire.rs` |
| `MAX_TOTAL_IN_QUEUE_ITEMS` | `256` | Maximum queued and in-flight `IN` writes globally across all endpoints | `crates/protocol/src/wire.rs` |
| `MAX_EP_OUT_QUEUE_BYTES` | `524288` (512 KiB) | Maximum queued `OUT` bytes per endpoint before NAK backpressure | `crates/protocol/src/wire.rs` |
| `MAX_EP_OUT_QUEUE_ITEMS` | `256` | Maximum queued `OUT` packets per endpoint before NAK backpressure | `crates/protocol/src/wire.rs` |
| `MAX_BUFFER_BYTES` | `4096` (4 KiB) | Maximum size of any buffer in `initial_buffers` or `update_buffer` | `crates/protocol/src/wire.rs` |
| `RECONNECT_SETTLE_MS` | `150` | Delay in ms after teardown before opening a new session during `configure(attach=true)` | `crates/protocol/src/wire.rs` |
| `MAX_CONTROL_RULES` | `256` | Maximum `control_rules` entries per profile | `crates/protocol/src/profile.rs` |
| `MAX_BUFFERS` | `64` | Maximum unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` | `crates/protocol/src/profile.rs` |
| `MIN_FORWARD_TIMEOUT_MS` | `1` | Minimum allowed `forward.timeout_ms` | `crates/protocol/src/profile.rs` |
| `MAX_FORWARD_TIMEOUT_MS` | `5000` | Maximum allowed `forward.timeout_ms` | `crates/protocol/src/profile.rs` |
| `DEFAULT_FORWARD_TIMEOUT_MS` | `200` | Default `forward.timeout_ms` when omitted | `crates/protocol/src/profile.rs` |
| `MAX_STATIC_BYTES_LEN` | `65535` | Maximum byte length for `static_bytes.bytes` (including `forward.fallback`) | `crates/protocol/src/profile.rs` |
| `MAX_CONFIGS` | `255` | Maximum entries in `descriptors.configs` | `crates/protocol/src/descriptor.rs` |
| `MAX_HID_SUB_DESCRIPTORS` | `83` | Maximum combined report and physical descriptors per HID descriptor | `crates/protocol/src/descriptor.rs` |
| `MAX_STRING_UTF16_UNITS` | `126` | Maximum UTF-16LE code units per string descriptor entry | `crates/protocol/src/descriptor.rs` |
| `DEFAULT_LANG_ID` | `1033` (`0x0409`) | Default `strings.lang_id` (US English) | `crates/protocol/src/descriptor.rs` |

### Table B: Daemon Internal Constants

| Constant | Value | Meaning | Source |
| --- | --- | --- | --- |
| `PRE_AUTH_MAX_TOTAL` | `8` | Global concurrent pre-auth connection cap | `crates/daemon/src/server.rs` |
| `PRE_AUTH_MAX_PER_IP` | `2` | Per-canonical-IP concurrent pre-auth connection cap | `crates/daemon/src/server.rs` |
| `OBSERVER_MAX_TOTAL` | `8` | Maximum concurrent `observer` connections | `crates/daemon/src/server.rs` |
| `PRE_AUTH_TIMEOUT` | `5 s` | Deadline covering HTTP upgrade and `hello` after TCP accept | `crates/daemon/src/server.rs` |
| `MAX_PRE_AUTH_PINGS` | `8` | Maximum `Ping` frames answered before `hello` | `crates/daemon/src/server.rs` |
| `WS_SEND_TIMEOUT` | `5 s` | Per-frame WebSocket write/flush/close timeout | `crates/daemon/src/server.rs` |
| `WS_PING_INTERVAL` | `10 s` | Interval between daemon-initiated WebSocket `Ping` frames and idle checks | `crates/daemon/src/server.rs` |
| `WS_PONG_TIMEOUT` | `25 s` | Idle threshold checked on each `WS_PING_INTERVAL` tick | `crates/daemon/src/server.rs` |
| `LANE1_BATCH_LIMIT` | `8` | Maximum Lane 1 items drained per loop iteration before re-polling `select!` | `crates/daemon/src/server.rs` |
| `CMD_CHANNEL_CAP` | `256` | Capacity of `cmd_tx` from controller task to engine | `crates/daemon/src/engine.rs` |
| `URGENT_CHANNEL_CAP` | `256` | Capacity of `urgent_tx` (connect/disconnect, `ep0_response`, `0x04`, shutdown) | `crates/daemon/src/engine.rs` |
| `LANE1_CHANNEL_CAP` | `512` | Capacity of outbound `lane1` channel from engine to controller task | `crates/daemon/src/engine.rs` |
| `BUFFER_WRITTEN_MIN_CAPACITY` | `64` | `buffer_written` emitted only when `lane1` has strictly more than `64` free slots | `crates/daemon/src/engine.rs` |
| `BUFFER_WRITTEN_MAX_PREVIEW_BYTES` | `256` | Maximum bytes copied into `buffer_written.data` before truncation | `crates/daemon/src/engine.rs` |
| `DEFERRED_CONTROL_TIMEOUT` | `150 ms` | Max wait for a new `SETUP` packet arriving while an `EP0` op is in flight | `crates/daemon/src/engine.rs` |
| `EVENT_CHANNEL_CAP` | `64` | Capacity of `event_rx` from `event_reader` thread to engine | `crates/daemon/src/workers.rs` |
| `IN_DONE_CHANNEL_CAP` | `512` | Capacity of `in_done_rx` from `IN` endpoint workers to engine | `crates/daemon/src/workers.rs` |
| `INTERRUPT_POLL_INTERVAL` | `15 ms` | Retry interval for single-shot worker interrupt signals during park or teardown | `crates/daemon/src/workers.rs` |
| `WORKER_INTERRUPT_TIMEOUT` | `1000 ms` | Maximum wait to park or join `event_reader` or an endpoint worker | `crates/daemon/src/workers.rs` |
| `EP0_TEARDOWN_PASSIVE_WAIT` | `1000 ms` | Passive wait for `ep0_worker` exit before sending `interrupt_ep0()` | `crates/daemon/src/workers.rs` |
| `EP0_TEARDOWN_GRACE_WAIT` | `250 ms` | Active `interrupt_ep0()` retry window after passive wait expires | `crates/daemon/src/workers.rs` |
| `MAX_TRANSFER_LEN` | `65536` | Upper clamp on `ep_read` buffer length computed for `OUT` endpoints | `crates/daemon/src/workers.rs` |
| `BULK_OUT_DEFAULT_LEN` | `4096` | Target aligned read length for Bulk `OUT` workers | `crates/daemon/src/workers.rs` |
| `RAW_GADGET_LEGACY_MAX_IO_LEN` | `4096` | Chunk ceiling when pre-6.18 `raw_gadget.c` returns `EINVAL` on `ep_write` | `crates/daemon/src/backend/chunking.rs` |
| `MAX_CONSECUTIVE_UNKNOWN_EVENTS` | `8` | Consecutive unknown `raw_gadget` events before `fetch_event` returns `Unsupported` | `crates/daemon/src/backend/raw_gadget/mod.rs` |
| `UDC_NAME_LENGTH_MAX` | `128` | Buffer size for `driver_name`/`device_name` C strings (max 127 non-NUL bytes) | `crates/daemon/src/backend/raw_gadget/sys.rs` |

## 4. Handshake, Roles, and Concurrency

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
        opt Up to 8 Ping frames (Pong and Frame ignored)
            C->>S: Ping
            S-->>C: Pong (flushed)
        end
        Note over C,S: 9th Ping closes silently without JSON error
        C->>S: Text frame (hello)
        alt Frame > 1 MiB
            S--xC: WS protocol error (no JSON error frame)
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
        else 3. Auth enabled and token mismatch (SHA-256)
            S-->>C: error auth_failed (close)
        else 4. protocol_version != 1
            S-->>C: error version_mismatch (close)
        else 5. Role cap full (1 controller / 8 observers)
            S-->>C: error busy (close)
        else Handshake accepted
            S->>E: Register controller (if read_only is false)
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

- `hello` must be the first frame other than `Ping`, `Pong`, or raw `Frame`.
- `token` accepts an omitted field or `null` (`Option<String>`); when auth is disabled, `token` is ignored.
- `read_only` defaults to `false` when omitted, and rejects `null` (must be a JSON boolean).
- Constant-time token verification hashes the candidate with SHA-256 and compares against the pre-hashed expected digest with a branchless XOR fold wrapped in `std::hint::black_box`.
- Sending a second `hello` after authentication returns `error` with code `invalid_request` and `request_id: null` without closing the connection.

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

`status` is always nested inside a `"status"` field in both `welcome` and `status` messages (never flattened).

### Roles, Queues, and Backpressure

```mermaid
flowchart LR
    WS["Controller WS Loop"] -->|"list_udcs, get_status, configure, attach, detach, update_buffer, ep_*halt/wedge, 0x01"| CMD["cmd_tx (cap 256)"]
    WS -->|"ep0_response, 0x04 Ep0InData, connect/disconnect"| URG["urgent_tx (cap 256)"]
    CMD --> ENG["Engine Task"]
    URG --> ENG
    ENG -->|"control replies, 0x03 Ep0Request, ep_write_result, lifecycle usb_event"| L1["lane1 (cap 512, batch 8)"]
    ENG -.->|"buffer_written only if free > 64"| L1
    L1 -->|"WS_SEND_TIMEOUT 5s"| WS
    OUTQ["OutRegistry (round-robin, 256 items / 512 KiB per EP)"] -->|"non-biased select!"| WS
    ENG <-->|"spawn_blocking"| WRK["Workers (event_reader, ep0_worker, ep_in, ep_out)"]
    WRK -->|"ep_out packets"| OUTQ
```

- `controller` (`read_only: false`): Single active owner permitted to configure, attach, detach, update buffers, reply to `EP0` requests, send `IN` data, and manage endpoint halt/wedge state. Sending server-to-client binary kinds (`0x02` or `0x03`) returns `error: invalid_request` with `request_id: null` without closing.
- `observer` (`read_only: true`): Up to `8` concurrent read-only connections. `list_udcs` and `get_status` run directly inside the observer task without entering `cmd_tx`, so they remain responsive even while a controller is attaching, detaching, or executing a `session_op`. Any mutating JSON message (even if it includes a `request_id`), repeated `hello`, malformed JSON, or binary frame returns `error: invalid_request` with `request_id: null` without closing.

| Channel / Path | Capacity | Full / Slow Behavior | Notes |
| --- | --- | --- | --- |
| `cmd_tx` (controller to engine) | `256` | JSON commands get `error: busy` directly on WS; `0x01 EpInData` gets `ep_write_result { ok: false, bytes_written: 0, error: "daemon command queue full" }` directly on WS | Engine pauses reading `cmd_rx` while a `session_op` (`reset`, `disconnect`, `SET_CONFIGURATION`, `SET_INTERFACE`, or `ep_*halt/wedge`) runs, so controller `list_udcs` and `get_status` wait until `session_op` finishes |
| `urgent_tx` (controller to engine) | `256` | Awaits capacity (backpressure, never drops) | Carries `ep0_response`, `0x04 Ep0InData`, controller connect/disconnect, and shutdown |
| `lane1` (engine to controller) | `512` | `buffer_written` is dropped when free slots `<= 64`. Other items call `evict_controller()`, dropping `lane1_tx` asynchronously so the WS task closes and sends `ControllerDisconnected` | For `ListUdcs`, `spawn_blocking` sends directly via `try_send` and silently drops the `udcs` reply if `lane1` is full. For `EXPECT_REPLY=1` `Forward`, a full `lane1` evicts the controller and immediately executes `fallback` |
| `OutRegistry` (`0x02 EpOutData`) | `256` items / `524288` B per EP | Worker parks without issuing `ep_read` (USB NAK backpressure) | Pulled round-robin inside a non-biased `tokio::select!` after draining up to `8` (`LANE1_BATCH_LIMIT`) `lane1` items per loop, preventing Bulk `OUT` floods from starving control messages |
| Direct WS errors | Immediate | Uses `WS_SEND_TIMEOUT` (5 s); send failure disconnects | Malformed JSON, decode failures, second `hello`, server-to-client binary kinds, and `cmd_tx` full replies bypass `lane1` |

## 5. Shared Data Types and Bitfields

### `HexBytes`

Hex fields serialize as compact lowercase hexadecimal strings (for example, `"09022200"`). Deserialization is whitespace-tolerant:

- `""` or whitespace-only yields an empty byte vector.
- Each whitespace-separated token may carry a single optional `0x` or `0X` prefix.
- Bare `"0x"`, double prefixes (`"0x0x01"`), non-whitespace separators (such as `:` or `-`), odd nibble counts within a token (such as `"0x1"`), and non-hex characters are rejected.

### `u8_map` String Keys

Because JSON object keys are strings and internally tagged enums buffer fields through `serde`, integer-keyed maps (`strings.entries` in `DeviceProfile` and `active_alt_settings` in `DaemonStatus`) serialize and deserialize keys as decimal strings (for example, `{"0": 0, "1": 2}`). Out-of-range strings, non-decimal strings, and duplicate parsed values (such as `"01"` and `"1"`) are rejected.

### Bitfields

USB `bmRequestType` (byte 0 of `SetupPacket`):

| Bits | Mask | Field | Values |
| --- | --- | --- | --- |
| `7` | `0x80` | Data direction | `0` = Host-to-Device (`OUT`), `1` = Device-to-Host (`IN`) |
| `6:5` | `0x60` | Request type | `0` (`0x00`) = Standard, `1` (`0x20`) = Class, `2` (`0x40`) = Vendor, `3` (`0x60`) = Reserved |
| `4:0` | `0x1F` | Recipient | `0` = Device, `1` = Interface, `2` = Endpoint, `3` = Other, `4..=31` = Reserved |

USB `wValue` for `GET_DESCRIPTOR` (`bRequest = 0x06`):

| Bits | Mask | Field | Description |
| --- | --- | --- | --- |
| `15:8` | `0xFF00` | `desc_type` | Descriptor type (`0x01` Device, `0x02` Configuration, `0x03` String, `0x0F` BOS, `0x21` HID, `0x22` HID Report, `0x23` HID Physical) |
| `7:0` | `0x00FF` | `desc_index` | 0-based descriptor index |

USB `bEndpointAddress` (used in `ResolvedEndpoint.ep_addr`, `ep_set_halt`, `ep_clear_halt`, `ep_set_wedge`, and binary frames `0x01`/`0x02`):

| Bits | Mask | Field | Values |
| --- | --- | --- | --- |
| `7` | `0x80` | Direction | `0` = `OUT`, `1` = `IN` |
| `6:4` | `0x70` | Reserved | Must be `0` for non-EP0 endpoints |
| `3:0` | `0x0F` | Endpoint number | `1..=15` for non-EP0 endpoints (`0` is `EP0`) |

Binary frame `flags` (byte 2 of the 8-byte binary header):

| Bits | Mask | Name | Description |
| --- | --- | --- | --- |
| `7:2` | `0xFC` | Reserved | Must be `0` on all frame kinds |
| `1` | `0x02` | `EXPECT_REPLY` | Valid only on `0x03 Ep0Request`. `1` = client must reply; `0` = notification-only |
| `0` | `0x01` | `ZERO` | Valid only on `0x01 EpInData` and `0x04 Ep0InData`. Sends a trailing ZLP after payload |

Descriptor bitfields (`bmAttributes` for configuration and endpoint descriptors, and `wMaxPacketSize`) are documented in [profile-schema.md](profile-schema.md).

### Enumerations

All enums serialize as JSON `snake_case`:

- `UsbSpeed` (Linux `<uapi/linux/usb/ch9.h>` numeric value in parentheses): `"low"` (`1`), `"full"` (`2`), `"high"` (`3`, default), `"super"` (`5`; value `4` is `USB_SPEED_WIRELESS` and is unused).
- `EpDir`: `"in"` | `"out"`
- `EpTransfer`: `"interrupt"` | `"bulk"`
- `DisconnectPolicy`: `"detach"` (default) | `"keep_attached"`
- `ClientRole`: `"controller"` | `"observer"`
- `DeviceState`: `"idle"` (default) | `"configured"` | `"attaching"` | `"attached"` | `"suspended"` | `"detaching"`
- `Ep0ReplyAction`: `"ack"` | `"stall"`

### `ErrorCode` Reference

| Code | Emitted When | Closes Connection? |
| --- | --- | --- |
| `auth_required` | Valid non-`hello` sent before handshake, or auth enabled and `token` omitted or `null` | Yes |
| `auth_failed` | Auth enabled and `token` does not match SHA-256 digest | Yes |
| `version_mismatch` | `hello.protocol_version != 1` | Yes |
| `busy` | Controller/observer cap exceeded at handshake; mutating command during `attaching`/`detaching`; or `cmd_tx` full | Yes at handshake; No post-auth |
| `invalid_request` | Malformed JSON, unknown field, pre-auth binary `<= 4096` B, repeated `hello`, observer mutating/binary frame, controller `0x02`/`0x03` frame, invalid `0x04`/`ep0_response` shape, `attach` while already attached, ambiguous UDC match (2+), invalid/inactive/EP0 `ep_addr`, or `BackendError::InvalidEndpoint` | Yes pre-auth; No post-auth |
| `invalid_profile` | `DeviceProfile::validate_and_compile()` fails | No |
| `unknown_buffer` | `update_buffer` references a `buffer_id` not present in the loaded profile | No |
| `unknown_request` | `ep0_response` or `0x04 Ep0InData` has a nonzero `request_id` not matching a pending reply-expected `0x03` | No |
| `not_configured` | `attach` or `update_buffer` in `idle` | No |
| `not_attached` | `ep_set_halt`, `ep_clear_halt`, or `ep_set_wedge` outside `attached`/`suspended` | No |
| `udc_not_found` | Zero UDCs match profile/daemon `--udc-driver`/`--udc-device` filters | No |
| `endpoint_allocation_failed` | Hardware endpoint slot allocation or first-fit simulation fails on `connect` (triggers auto-detach) | No |
| `backend_error` | Missing `/dev/raw-gadget`, permission denied, ioctl failure, fatal `fetch_event`, or teardown worker leak | No |
| `payload_too_large` | Pre-auth message in `4097..=1048576` B, or `update_buffer.data` `> 4096` B (for a known `buffer_id`) | Yes pre-auth; No post-auth |

### Structs

`UdcEntry`:
```json
{ "driver_name": "musb-hdrc", "device_name": "musb-hdrc.4.auto" }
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
`active_config` is `null` whenever the device is unconfigured (internally tracked as `0`).

## 6. JSON Text Frames

All `ClientMessage` variants use `"type"` as the discriminator tag (`snake_case`) and enforce `deny_unknown_fields`. `ServerMessage` and `BusEvent` do not set `deny_unknown_fields`.

### Client to Server (`ClientMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `hello` | `protocol_version: u16`, `token?: string \| null`, `read_only?: bool` | Must be first; `read_only` defaults to `false` when omitted and rejects `null` |
| `list_udcs` | `request_id?: u32 \| null` | Allowed for `controller` and `observer`. Observer bypasses `cmd_tx`; controller waits if `session_op` is active and reply drops silently if `lane1` is full |
| `get_status` | `request_id?: u32 \| null` | Allowed for `controller` and `observer`. Observer bypasses `cmd_tx`; controller waits if `session_op` is active |
| `configure` | `request_id?: u32 \| null`, `profile: DeviceProfile`, `attach: bool` | `attach` is required (rejects `null`). Pre-validates profile (and UDC when `attach: true`) before detaching any live session. Ambiguous UDC (2+ matches) returns `invalid_request` |
| `attach` | `request_id?: u32 \| null` | Attaches the loaded profile; ambiguous UDC returns `invalid_request` |
| `detach` | `request_id?: u32 \| null` | Idempotent in `idle` and `configured`; clean detach does not clear a prior `status.error` |
| `update_buffer` | `request_id?: u32 \| null`, `buffer_id: string`, `data: HexBytes` | Checks `unknown_buffer` first, then `data.len() > 4096` (`payload_too_large`) |
| `ep0_response` | `request_id: u32`, `action: "ack" \| "stall"` | `request_id` is required. Sent over `urgent_tx`; silent on success |
| `ep_set_halt` | `request_id?: u32 \| null`, `ep_addr: u8` | No-op `command_ack` if already halted; otherwise parks worker, halts hardware, and drains queued `IN` writes (`"endpoint halted"`) on success |
| `ep_clear_halt` | `request_id?: u32 \| null`, `ep_addr: u8` | Parks worker, calls `ep_clear_halt`, clears both halted and wedged flags, and resumes worker on success |
| `ep_set_wedge` | `request_id?: u32 \| null`, `ep_addr: u8` | Always calls `ep_set_wedge` (not short-circuited when halted); marks both halted and wedged and drains queued `IN` writes (`"endpoint wedged"`) on success |

### Server to Client (`ServerMessage`)

| `type` | Fields | Notes |
| --- | --- | --- |
| `welcome` | `protocol_version: u16`, `daemon_version: string`, `auth_required: bool`, `role: ClientRole`, `status: DaemonStatus` | Sent once after valid `hello` |
| `command_ack` | `request_id: u32 \| null`, `command: string` | `command` equals the exact `ClientMessage` `type` tag (for example, `"detach"`) |
| `udcs` | `request_id: u32 \| null`, `udcs: UdcEntry[]` | Reply to `list_udcs` |
| `status` | `request_id: u32 \| null`, `status: DaemonStatus` | Reply to `get_status` |
| `configured` | `request_id: u32 \| null`, `warnings: string[]` | At most one terminal reply per `configure` (omitted if controller disconnects or shuts down mid-lifecycle). When `attach: true`, sent only after the session opens. If UDC precheck fails, `idle` stays `idle` and `configured` retains its old profile (`status.error: null`). Only after precheck succeeds and `load_profile` runs does an `open_session` failure leave `configured` with the new profile and `status.error` set |
| `usb_event` | `event: BusEvent` | Asynchronous bus notification |
| `ep_write_result` | `ep_addr: u8`, `request_id: u32`, `ok: bool`, `bytes_written: u32`, `error: string \| null` | Completion for every `0x01 EpInData` frame (except writes discarded during explicit `detach`) |
| `error` | `code: ErrorCode`, `message: string`, `request_id: u32 \| null` | Protocol, validation, state, or backend error |

### `BusEvent` Variants (inside `usb_event.event`)

Tagged by `"event"` (`snake_case`):

| `event` | Fields | Notes |
| --- | --- | --- |
| `connect` | `resolved_endpoints: ResolvedEndpoint[]` | Emitted once after endpoint allocation succeeds |
| `reset` | none | Bus reset |
| `suspend` | none | Host suspended bus (emitted even if already `suspended`) |
| `resume` | none | Host resumed bus |
| `disconnect` | none | Host disconnected |
| `set_configuration` | `value: u8` | Emitted after `SET_CONFIGURATION` succeeds (`0` means unconfigured) |
| `set_interface` | `interface: u8`, `alt_setting: u8` | Emitted after `SET_INTERFACE` succeeds |
| `buffer_written` | `buffer_id: string`, `setup: SetupPacket`, `data: HexBytes`, `total_len: u32`, `truncated: bool` | `data` capped at `256` bytes (`truncated: true` when `total_len > 256`); dropped when `lane1` has `<= 64` free slots |

### `DeviceProfile` Schema

All profile JSON structs use `deny_unknown_fields`. Full field tables, descriptor binary layouts, bitfields, USB speed matrices, and hard versus standard validation rules are maintained in [profile-schema.md](profile-schema.md). Example profiles live in [hid-keyboard.json](../profiles/hid-keyboard.json), [hid-feature-custom.json](../profiles/hid-feature-custom.json), and [raw-minimal.json](../profiles/raw-minimal.json).

## 7. Device Lifecycle and State Transitions

```mermaid
stateDiagram-v2
    [*] --> idle
    idle --> configured: configure(attach=false)
    idle --> attaching: configure(attach=true)
    attaching --> idle: UDC precheck failed
    configured --> attaching: attach / configure(attach=true)
    attaching --> configured: open_session failed / cancel_attach
    attaching --> attached: open_session ok
    attached --> suspended: usb_event suspend
    suspended --> attached: usb_event resume / control / reset / disconnect
    attached --> detaching: detach / reconfigure / disconnect(detach) / fatal error / alloc fail
    suspended --> detaching: detach / reconfigure / disconnect(detach) / fatal error / alloc fail
    detaching --> configured: teardown complete
    detaching --> attaching: reconfigure(attach=true) after 150ms settle
```

| Current State | Event / Command | Result / Next State |
| --- | --- | --- |
| `idle` | `configure(attach=false)` | Validates and compiles profile; loads profile and buffers; enters `configured`; sends `configured` |
| `idle` | `configure(attach=true)` | Validates profile and starts UDC precheck in `attaching`. If precheck fails, reverts to `idle` (profile not loaded, `status.error: null`) and sends `error`. If precheck succeeds, loads profile, opens session, enters `attached` (`resolved_endpoints: []` until `connect`), and sends `configured`. If `open_session` fails, enters `configured` with new profile and `status.error` set, and sends `error` |
| `idle` | `detach` | Idempotent `command_ack`; stays `idle` |
| `idle` | `attach` / `update_buffer` | `error: not_configured` |
| `idle` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | `error: not_attached` |
| `configured` | `configure(attach=false)` | Clears `error`, replaces profile and `buffers`, stays `configured` |
| `configured` | `configure(attach=true)` | Clears `error` and enters `attaching` for UDC precheck. If precheck fails, reverts to `configured` with old profile and old `buffers` intact (`status.error: null`). Only after precheck succeeds are profile and `buffers` replaced before opening the session |
| `configured` | `attach` | Clears `error`, validates UDC (on precheck failure, stays `configured` with `status.error` populated), preserves `buffers`, enters `attaching` then `attached` |
| `configured` | `detach` | Idempotent `command_ack`; stays `configured` |
| `configured` | `update_buffer` | Checks `unknown_buffer` then `payload_too_large`; sends `command_ack` on success |
| `configured` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | `error: not_attached` |
| `attaching` / `detaching` | Any mutating JSON command | `error: busy`. (`0x01 EpInData` gets `ep_write_result ok: false`; `ep0_response`/`0x04` get `unknown_request`) |
| `attaching` / `detaching` | Controller disconnect (under `detach`) | Records `cancel_attach` and holds the controller semaphore permit until teardown completes so a replacement controller gets `busy`. During `PrecheckConfigure` or `Detaching(Reconfigure)`, uses the **new** profile's `disconnect_policy` |
| `attached` / `suspended` | `attach` | `error: invalid_request` |
| `attached` / `suspended` | `detach` | Enters `detaching`, drops `in_done_rx` (no `ep_write_result` emitted for discarded `IN` writes), clears `resolved_endpoints`, `active_config: null`, `active_alt_settings`, halts/wedges, preserves `buffers`, calls `vbus_draw(0)` if no leak; enters `configured` (clean detach keeps any prior `status.error`; leak sets `status.error` and sends `error: backend_error`) |
| `attached` / `suspended` | `configure(attach=false)` | Pre-validates new profile before detaching; loads new profile in `configured` (on teardown leak, still loads new profile, sets `status.error`, and sends `error: backend_error`) |
| `attached` / `suspended` | `configure(attach=true)` | Pre-validates new profile and UDC before detaching (if precheck fails, stays `attached`/`suspended` untouched). On detach leak, loads new profile, aborts attach, stays `configured` with `status.error` and `error: backend_error`. Otherwise waits `150 ms` (`RECONNECT_SETTLE_MS`) before opening the new session |
| `attached` / `suspended` | `update_buffer` | Updates buffer in place; sends `command_ack` (or `unknown_buffer` / `payload_too_large`) |
| `attached` / `suspended` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | Unknown, inactive, or `EP0` returns `invalid_request`; valid active EP runs serialized `session_op` |
| `attached` / `suspended` | Controller disconnect during `session_op` (under `detach`) | Sets `pending_disconnect_detach = true` and holds the controller semaphore permit until `session_op` finishes, then detaches |
| Any state | `list_udcs` / `get_status` | Always succeeds immediately for `observer`; for `controller`, queued behind any active `session_op` |
| `attached` / `suspended` | `usb_event: connect` | Allocates endpoints once and stores `resolved_endpoints`; on allocation failure emits `error: endpoint_allocation_failed` and auto-detaches to `configured` |
| `attached` / `suspended` | `usb_event: reset` / `disconnect` | Drops pending `forward`, `pending_ep0_commit`, and `deferred_control`; marks any in-flight `EP0` op stale for cleanup stall without signaling `ep0`; disables active non-EP0 EPs; fails drained `IN` writes (`"cancelled by USB reset"` / `"cancelled by USB disconnect"`); clears `active_config: null`, `active_alt_settings`, halts/wedges, and `OUT` queues; calls best-effort `vbus_draw(0)`; transitions `suspended` to `attached`; **preserves `resolved_endpoints`** for replug re-enumeration. If a worker leaks, auto-detaches with `backend_error` |
| `attached` / `suspended` | `SET_CONFIGURATION` / `SET_INTERFACE` | Runs in `session_op`; calls `vbus_draw((max_power_ma / 2).min(255))` on non-zero config (`vbus_draw(0)` on config `0`). On enable/`configure` failure, rolls back to prior config/alt (or resets to unconfigured `active_config: null` with all EPs disabled and `vbus_draw(0)` if restore fails), sets `status.error`, and stalls `EP0`. Worker leak triggers auto-detach with `backend_error` |
| `attached` | `usb_event: suspend` | Enters `suspended` and emits `usb_event: suspend` |
| `suspended` | `usb_event: resume` / `control` | Returns to `attached` (`resume` emits `usb_event: resume`; `control` transitions silently before routing) |
| `attached` / `suspended` | Fatal `fetch_event` or teardown error | Auto-detaches to `configured`, populates `status.error`, emits `error: backend_error` with `request_id: null` |

### `keep_attached` Controller Disconnect

Under `disconnect_policy: "keep_attached"`, closing the controller WebSocket leaves the gadget attached:

- Active `OUT` workers are marked `client_detached = true` and park without being interrupted (an already-running `ep_read` lands cleanly in the retained `OUT` queue).
- Pending forwarded `EP0` requests (`EXPECT_REPLY = 1`) immediately execute their `fallback`.
- When a new controller reconnects, `OUT` workers resume and retained `OUT` packets flush immediately.
- One-shot CLI behavior and `OUT` queue drainage caveats appear in [Section 11](#11-cli-reference-ndjson-output-and-client-examples).

## 8. Binary Frame Byte Layouts

All binary frames start with the same 8-byte little-endian header:

| Offset | Size | Field | Description |
| --- | --- | --- | --- |
| `0` | `1` | `version` | Must be `1` (`PROTOCOL_VERSION as u8`) |
| `1` | `1` | `kind` | `0x01` `EpInData`, `0x02` `EpOutData`, `0x03` `Ep0Request`, `0x04` `Ep0InData` |
| `2` | `1` | `flags` | Bit `0` (`0x01`) `ZERO`; bit `1` (`0x02`) `EXPECT_REPLY`; reserved/disallowed bits fail with `invalid_request` |
| `3` | `1` | `ep_addr` | Resolved `bEndpointAddress` for `0x01`/`0x02`; must be `0` for `0x03`/`0x04` |
| `4` | `4` | `request_id` | `u32` little-endian (semantics depend on `kind`) |
| `8` | `N` | `payload` | Kind-specific bytes |

### Kind Summary

| Kind | Direction | Valid Flags | `request_id` | Payload Rule |
| --- | --- | --- | --- | --- |
| `0x01` `EpInData` | Client to Server | `0x00` or `ZERO` (`0x01`) | Client-chosen (`0` allowed); echoed in `ep_write_result` | Raw `IN` bytes (`0` bytes sends a ZLP; engine enforces max `65536` bytes) |
| `0x02` `EpOutData` | Server to Client | `0x00` | Must be `0` | Raw `OUT` bytes (`0` bytes is a valid USB ZLP) |
| `0x03` `Ep0Request` | Server to Client | `0x00` or `EXPECT_REPLY` (`0x02`) | Daemon-lifetime monotonic nonzero `u32` (wraps skipping `0`) | Length `>= 12`; when `EXPECT_REPLY == 1`, length must be `12` and `timeout_ms > 0`; when `EXPECT_REPLY == 0`, `timeout_ms` must be `0` |
| `0x04` `Ep0InData` | Client to Server | `0x00` or `ZERO` (`0x01`) | Nonzero; must match pending `0x03.request_id` | Raw `IN` bytes (`data.len() <= w_length`; valid only for `IN` with `w_length > 0`; silent on success) |

### Absolute Byte Offsets by Kind

| Kind | Offset | Size | Field | Type / Constraint |
| --- | --- | --- | --- | --- |
| `0x01` `EpInData` | `0..8` | `8` | Header | `version=1`, `kind=0x01`, `flags in {0x00, 0x01}`, `ep_addr`, `request_id` |
| `0x01` `EpInData` | `8..` | `0..=65536` | `data` | Raw `IN` payload (`0` bytes = ZLP) |
| `0x02` `EpOutData` | `0..8` | `8` | Header | `version=1`, `kind=0x02`, `flags=0x00`, `ep_addr`, `request_id=0` |
| `0x02` `EpOutData` | `8..` | `0+` | `data` | Raw `OUT` payload (`0` bytes = ZLP) |
| `0x03` `Ep0Request` | `0..8` | `8` | Header | `version=1`, `kind=0x03`, `flags in {0x00, 0x02}`, `ep_addr=0`, `request_id != 0` |
| `0x03` `Ep0Request` | `8..12` | `4` | `timeout_ms` | `u32` LE (`> 0` if `EXPECT_REPLY=1`; `0` if `EXPECT_REPLY=0`) |
| `0x03` `Ep0Request` | `12` | `1` | `bm_request_type` | `u8` |
| `0x03` `Ep0Request` | `13` | `1` | `b_request` | `u8` |
| `0x03` `Ep0Request` | `14..16` | `2` | `w_value` | `u16` LE |
| `0x03` `Ep0Request` | `16..18` | `2` | `w_index` | `u16` LE |
| `0x03` `Ep0Request` | `18..20` | `2` | `w_length` | `u16` LE |
| `0x03` `Ep0Request` | `20..` | `0+` | `out_data` | Empty if `EXPECT_REPLY=1`; `OUT` data bytes if `EXPECT_REPLY=0` |
| `0x04` `Ep0InData` | `0..8` | `8` | Header | `version=1`, `kind=0x04`, `flags in {0x00, 0x01}`, `ep_addr=0`, `request_id != 0` |
| `0x04` `Ep0InData` | `8..` | `0..=w_length` | `data` | Raw `IN` reply payload |

### Frame Semantics Notes

- **No `auto_zlp` on `0x04 Ep0InData`**: The daemon passes the client's `ZERO` flag verbatim to `ep0_write`. When sending a non-empty reply strictly shorter than `wLength` that is an exact multiple of `ep0_max_packet_size` (for example, `64` bytes when `wLength` is `128` at High Speed), the client must set `ZERO` (`0x01`) explicitly so the host terminates the data stage.
- **Codec vs engine checks**: `BinaryFrame::decode` rejects `0x04` with `request_id == 0` as `invalid_request` (with `request_id: null`), whereas a nonzero unknown or expired `request_id` returns `unknown_request` (echoing that `request_id`). `BinaryFrame::decode` does not check `MAX_EP_IN_PAYLOAD_BYTES` or `0x01` `ep_addr` direction bits; the engine enforces those.
- **`0x01 EpInData` failures**: Pre-queue rejections (not `attached`, `suspended`, `active_config == 0`, `ep_addr` not `IN` or `EP0`, payload `> 65536`, halted, global item limit `256`, per-EP item limit `64`, per-EP byte limit `524288`, unknown/inactive/dead worker, or `cmd_tx` full) emit `ep_write_result` with `ok: false`, `bytes_written: 0`, and `error` set, without tearing down the session. During a chunked write fallback (see [hardware-notes.md](hardware-notes.md)), an intermediate error or 0-byte chunk emits `ok: false` with cumulative `bytes_written` (`PartialWrite`), a nonzero short intermediate chunk returns `ok: true` with cumulative `bytes_written`, and `eff == 0 || eff > 4096` fails with `Unsupported`.

## 9. `EP0` Control Routing and Action Matrix

```mermaid
flowchart TD
    S["SETUP packet arrives"] --> INF{"EP0 op InFlight?"}
    INF -->|"Yes"| DEF["Store in deferred_control (150ms timer; overwrites prior)"]
    DEF -->|"Op done or 150ms timeout"| RULES
    INF -->|"No"| RULES["1. Scan control_rules in profile order"]
    RULES -->|"Match"| ACT["Resolve ControlAction"]
    RULES -->|"No match"| ISSTD{"bmRequestType & 0x60 == 0x00?"}
    ISSTD -->|"Yes, resolved == None"| STALL["ep0_stall()"]
    ISSTD -->|"Yes, handled standard"| STD["Built-in handler (malformed/missing stalls immediately)"]
    ISSTD -->|"No, or unhandled standard"| DFLT["3. default_unmatched (default: forward 200ms, fallback stall)"]
    DFLT --> ACT
    ACT --> WORK["Submit Ep0Cmd or SessionOp"]
    STD --> WORK
```

Effective `ep0_max_packet_size` is `512` when `speed == "super"` and device descriptor byte 7 is `9`, otherwise device descriptor byte 7 (`64` if `resolved` is absent or raw device descriptor has fewer than 8 bytes).

### Built-in Standard Request Handlers

When `resolved` is `None` (before `connect` completes), every request with `bmRequestType & 0x60 == 0x00` stalls immediately instead of falling through to `default_unmatched`. Built-in `IN` responses always use `truncate: true, auto_zlp: true`.

| `(bmRequestType, bRequest)` | Request | Preconditions / Lookup Order | Notes / Failure Behavior |
| --- | --- | --- | --- |
| `(0x00, 0x05)` | `SET_ADDRESS` | `wLength == 0`, `wIndex == 0`, `wValue <= 127` | `ep0_read(0)`; otherwise stalls |
| `(0x80, 0x06)` | `GET_DESCRIPTOR` (Device) | Checks `extra_descriptors` for `(type, index, wIndex)` then `(type, index, 0)` if `wIndex != 0`. Otherwise: `0x01` (`index == 0`) device; `0x02` 0-based `configs[index]`; `0x03` (`index == 0` ignores `wIndex` and looks up `(0, 0)`, non-zero tries `(wIndex, index)` then `(resolved.lang_id, index)`) | Missing descriptor stalls immediately (no fallthrough) |
| `(0x81, 0x06)` | `GET_DESCRIPTOR` (Interface) | `active_config != 0`, `wIndex <= 255`. Looks up `(active_config, iface, current_alt, type, index)`, falling back to `alt = 0` when `current_alt != 0` | Missing descriptor stalls immediately (no fallthrough) |
| `(0x80, 0x08)` | `GET_CONFIGURATION` | `wLength == 1`, `wValue == 0`, `wIndex == 0` | Returns `[active_config]`; otherwise stalls |
| `(0x00, 0x09)` | `SET_CONFIGURATION` | `wLength == 0`, `wIndex == 0`, `wValue <= 255`; `value == 0` or exists in `configs` | Runs `session_op` with `vbus_draw` and rollback on error; otherwise stalls |
| `(0x81, 0x0A)` | `GET_INTERFACE` | `active_config != 0`, `wLength == 1`, `wValue == 0`, `wIndex <= 255`, interface exists | Returns `[current_alt]`; otherwise stalls |
| `(0x01, 0x0B)` | `SET_INTERFACE` | `active_config != 0`, `wLength == 0`, `wIndex <= 255`, `wValue <= 255`, `(iface, alt)` exists | Runs `session_op` clearing interface halts/wedges with rollback on error; otherwise stalls |
| `(0x80, 0x00)` | `GET_STATUS` (Device) | `wLength == 2`, `wValue == 0`, `wIndex == 0` | Returns `[self_powered, 0]` (uses `configs[0]` when `active_config == 0`); otherwise stalls |
| `(0x81, 0x00)` | `GET_STATUS` (Interface) | `active_config != 0`, `wLength == 2`, `wValue == 0`, `wIndex <= 255`, interface exists | Returns `[0, 0]`; otherwise stalls |
| `(0x82, 0x00)` | `GET_STATUS` (Endpoint) | `wLength == 2`, `wValue == 0`, `wIndex <= 255` | `0x00`/`0x80` return `[0, 0]` even when unconfigured; non-EP0 must be active and returns `[halted, 0]` |
| `(0x02, 0x01)` | `CLEAR_FEATURE` (`ENDPOINT_HALT`) | `wValue == 0`, `wLength == 0`, `wIndex <= 255`, active endpoint | If wedged, ACKs (`ep0_read(0)`) without clearing halt; otherwise runs `session_op` |
| `(0x02, 0x03)` | `SET_FEATURE` (`ENDPOINT_HALT`) | `wValue == 0`, `wLength == 0`, `wIndex <= 255`, active endpoint | If already halted, ACKs (`ep0_read(0)`); otherwise runs `session_op` |
| `(0x00 \| 0x01, 0x01 \| 0x03)` | Device/Interface `CLEAR`/`SET_FEATURE` | None | Stalls unconditionally (does not fall through to `default_unmatched`) |
| Other standard requests | e.g., `SET_DESCRIPTOR`, `SYNCH_FRAME`, `0x82 GET_DESCRIPTOR` | Not handled built-in | Falls through to `default_unmatched` |

Matching a `control_rules` entry skips built-in standard handlers and their side effects.

### `EP0` Action Matrix

Behavior of every `ControlAction` (and `FallbackAction` where applicable) by direction and `wLength`:

| Action | `IN` (`wLength > 0`) | `IN` (`wLength == 0`) | `OUT` (`wLength == 0`) | `OUT` (`wLength > 0`) |
| --- | --- | --- | --- | --- |
| `static_bytes` (and `fallback: static_bytes`) | `ep0_write` with `truncate` and post-truncation `auto_zlp` (formula below) | `ep0_read(0)` if `bytes` is empty, else `ep0_stall()` | `ep0_read(0)` if `bytes` is empty, else `ep0_stall()` | `ep0_stall()` |
| `ack` (and `fallback: ack`) | `ep0_write(&[], false)` | `ep0_read(0)` | `ep0_read(0)` | `ep0_read(wLength)` if `wLength <= 4096`, else `ep0_stall()` |
| `buffer` | Same as `static_bytes` with `truncate: true, auto_zlp: true` | `ep0_read(0)` if buffer is empty, else `ep0_stall()` | `ep0_read(0)` without modifying buffer or emitting `buffer_written` | `ep0_read(wLength)` if `wLength <= 4096`, else `ep0_stall()`; commits buffer and optionally emits `buffer_written` only after non-stale completion |
| `forward` | Sends `0x03` (`EXPECT_REPLY=1`, `timeout_ms`); applies `fallback` if detached, `lane1` full, timed out, or disconnected under `keep_attached` | Sends `0x03` (`EXPECT_REPLY=1`, `timeout_ms`); applies `fallback` under the same conditions | Sends `0x03` (`EXPECT_REPLY=1`, `timeout_ms`); applies `fallback` under the same conditions | `ep0_stall()` if `wLength > 4096`; otherwise calls `ep0_read(wLength)` immediately and sends notification-only `0x03` (`EXPECT_REPLY=0`, `timeout_ms=0`, `out_data`) after non-stale completion if connected |
| `stall` (and `fallback: stall`) | `ep0_stall()` | `ep0_stall()` | `ep0_stall()` | `ep0_stall()` |

`auto_zlp` formula (evaluated after optional truncation to `wLength`):

```text
zero = auto_zlp
    && ep0_max_packet_size > 0
    && !final_data.is_empty()
    && final_data.len() < wLength
    && final_data.len() % ep0_max_packet_size == 0
```

Warning on `truncate: false`: When `truncate` is `false` and `bytes.len() > wLength`, the daemon passes the entire byte slice to `ep0_write` without truncating. This is intended for fuzzing or testing host truncation handling, violates standard USB control transfer semantics, and may be rejected or stalled by the UDC driver or host controller.

Why `EP0` `OUT` (`wLength > 0`) is notification-only: In Linux `raw_gadget.c`, `USB_RAW_IOCTL_EP0_READ` consumes the data stage and completes the status ACK immediately, clearing `ep0_out_pending`. Post-read stalling based on `OUT` payload contents is impossible in Raw Gadget. To stall based on `SETUP` header fields (`bmRequestType`, `bRequest`, `wValue`, `wIndex`, `wLength`), match the request with a `stall` rule.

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
| `IN`, `wLength > 0` | `1` | `0x04 Ep0InData` (`data.len() <= wLength`) or `ep0_response { action: "stall" }` | `ack` or oversized `0x04` returns `error: invalid_request` (echoing `request_id`) and keeps the request pending until a valid reply or timeout |
| `wLength == 0` (`IN` or `OUT`) | `1` | `ep0_response { action: "ack" \| "stall" }` | `0x04 Ep0InData` returns `error: invalid_request` (echoing `request_id`) and keeps the request pending until a valid reply or timeout |
| `OUT`, `wLength > 0` | `0` | None (notification only) | Any reply with nonzero `request_id` returns `error: unknown_request` (`0x04` with `request_id: 0` fails decode with `invalid_request`) |
| Unknown or timed-out `request_id` | N/A | N/A | Returns `error: unknown_request` without disturbing the active session |

## 10. Hardware and Kernel Caveats

See [hardware-notes.md](hardware-notes.md) for the Linux `< 6.18` `4096`-byte `PAGE_SIZE` transfer limit (including `ep0_write` non-chunking and `ep_write` per-session latching), Allwinner H3 `sunxi-musb` (`musb_hdrc`) constraints, and the optional `raw_gadget.h` C ABI check appendix.

## 11. CLI Reference, NDJSON Output, and Client Examples

### CLI Notes and Workflow Separation

Global flags on `fake-usbd-cli`: `--url <URL>` (default `ws://127.0.0.1:8080`; note the CLI does **not** read `FAKE_USBD_URL`), `--token <TOKEN>` (also reads `FAKE_USBD_TOKEN`), and `--json`.

Subcommand flags worth noting:

- `apply <profile>`: `--no-attach` (conflicts with `--keep-attached`), `--hold`, `--keep-attached` (overrides the profile JSON's `disconnect_policy` to `"keep_attached"`), `--auto-ack` / `--auto-stall` (require `--hold`, mutually exclusive).
- `monitor [--auto-ack|--auto-stall]`: connects as `controller` (not `observer`) so it can receive `0x03` and send automatic replies (`--auto-ack` sends a 0-byte `0x04 Ep0InData` for `IN` with `wLength > 0` and `ep0_response ack` for `wLength == 0`).
- `shell [profile] [--auto-ack|--auto-stall]`: interactive controller session.
- `send-ep <ep_addr> <hex_bytes> [--zlp]` and `set-buffer <buffer_id> <hex_bytes>`: `<hex_bytes>` is required on the CLI (pass `""` for a ZLP or empty buffer), whereas `[hex]` is optional inside `shell`.
- `ep-halt <ep_addr> [--clear|--wedge]`: `--clear` and `--wedge` are mutually exclusive.

Because only one `controller` may connect at a time, choose one of two workflows:

Long-lived session (`--hold` or `shell`, works with `disconnect_policy: "detach"`):
```sh
# Read-only observer discovery (safe at any time)
fake-usbd-cli --url ws://127.0.0.1:8080 list-udcs

# Apply hid-keyboard.json and hold the controller slot (Ctrl+C detaches)
fake-usbd-cli --url ws://127.0.0.1:8080 --json apply profiles/hid-keyboard.json --hold

# Or start an interactive shell where you can run send-ep, set-buffer, and ep0-*
fake-usbd-cli --url ws://127.0.0.1:8080 shell profiles/hid-keyboard.json --auto-ack
```

Headless multi-command session (`--keep-attached`, exits between commands):
```sh
# Attach and override disconnect_policy to keep_attached, then exit
fake-usbd-cli --url ws://127.0.0.1:8080 apply profiles/hid-keyboard.json --keep-attached

# Send an 8-byte HID boot keyboard report (press 'a', usage 0x04) on EP1 IN
fake-usbd-cli --url ws://127.0.0.1:8080 send-ep 0x81 0000040000000000

# Update a control buffer
fake-usbd-cli --url ws://127.0.0.1:8080 set-buffer last_key 0000040000000000

# Detach explicitly when finished
fake-usbd-cli --url ws://127.0.0.1:8080 detach
```

One-shot CLI caveats:

- Against a `detach` profile, exiting `apply` (without `--hold`/`--keep-attached`), `send-ep`, `set-buffer`, or `ep-halt` disconnects the controller and tears down the gadget; the CLI prints a warning to stderr.
- Against a `keep_attached` daemon, `send-ep`, `set-buffer`, and `ep-halt` do not linger to drain `OUT` endpoints. `OUT` packets accumulate in daemon memory until `MAX_EP_OUT_QUEUE_ITEMS` (`256`) or `MAX_EP_OUT_QUEUE_BYTES` (`524288`) fills, triggering USB NAK backpressure until a long-lived controller (`monitor`, `shell`, or `apply --hold`) reconnects and drains them.

### Interactive `shell` Commands

| Command | Wire Message / Frame | Notes |
| --- | --- | --- |
| `status` | `get_status` | Requests `DaemonStatus` snapshot |
| `list-udcs` | `list_udcs` | Lists available UDC entries |
| `send-ep <ep_addr> [hex] [--zlp]` | `0x01 EpInData` | `[hex]` omitted sends empty payload |
| `set-buffer <id> [hex]` | `update_buffer` | `[hex]` omitted clears buffer to empty |
| `ep-halt <ep_addr> [--clear\|--wedge]` | `ep_set_halt` / `ep_clear_halt` / `ep_set_wedge` | `--clear` and `--wedge` mutually exclusive |
| `ep0-ack <req_id>` | `ep0_response` (`ack`) | `<req_id>` is decimal `u32` |
| `ep0-stall <req_id>` | `ep0_response` (`stall`) | `<req_id>` is decimal `u32` |
| `ep0-data <req_id> [hex] [--zlp]` | `0x04 Ep0InData` | `[hex]` omitted sends empty reply |
| `attach` | `attach` | Attaches loaded profile |
| `detach` | `detach` | Detaches active session |
| `apply <path> [--no-attach]` | `configure` | Loads profile JSON from `<path>` |
| `help` | None | Prints command list (to stderr under `--json`) |
| `quit` | None | Closes connection and exits shell |

### `--json` NDJSON Output Schemas

One-shot commands (`list-udcs`, `status`, `apply` without `--hold`, `detach`, `send-ep`, `set-buffer`, `ep-halt`) emit a single JSON line containing the exact `ServerMessage`. Streaming modes (`apply --hold`, `monitor`, `shell`) emit one JSON line per message, formatting server-sent binary frames (`0x02` and `0x03`) as:

| `type` | Fields | Notes |
| --- | --- | --- |
| `ep_out_data` | `ep_addr: u8`, `data: string` | `data` is compact lowercase hex (`""` for ZLP) |
| `ep0_request` | `request_id: u32`, `expect_reply: bool`, `timeout_ms: u32`, `setup: SetupPacket`, `data: string` | `data` is compact lowercase hex for `out_data` (`""` when `expect_reply: true`) |

### Python (`websockets`) Example

The `FAKE_USBD_URL` environment variable below is read only by this script (`fake-usbd-cli` uses `--url`).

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


def derive_ep0_max_pkt(profile: dict) -> int:
    device = profile["descriptors"]["device"]
    if device["mode"] == "structured":
        mps0 = device["max_packet_size0"]
    else:
        tokens = [
            tok[2:] if tok.startswith(("0x", "0X")) else tok
            for tok in device["bytes"].split()
        ]
        raw = bytes.fromhex("".join(tokens))
        mps0 = raw[7] if len(raw) >= 8 else 64
    return 512 if profile.get("speed", "high") == "super" and mps0 == 9 else mps0


async def main() -> None:
    url = os.environ.get("FAKE_USBD_URL", "ws://127.0.0.1:8080")
    token = os.environ.get("FAKE_USBD_TOKEN")

    with open("profiles/hid-feature-custom.json", "r", encoding="utf-8") as f:
        profile = json.load(f)

    ep0_max_pkt = derive_ep0_max_pkt(profile)
    configure_req_id = 1
    resolved_endpoints: list[dict] = []

    async with websockets.connect(url) as ws:
        hello = {"type": "hello", "protocol_version": PROTOCOL_VERSION, "read_only": False}
        if token:
            hello["token"] = token
        await ws.send(json.dumps(hello))
        welcome = json.loads(await ws.recv())
        assert welcome["type"] == "welcome", welcome

        await ws.send(json.dumps({
            "type": "configure",
            "request_id": configure_req_id,
            "profile": profile,
            "attach": True,
        }))

        async for msg in ws:
            if isinstance(msg, str):
                obj = json.loads(msg)
                print("TEXT:", obj)
                if obj.get("request_id") == configure_req_id:
                    if obj.get("type") == "error":
                        raise RuntimeError(f"configure failed: {obj}")
                    if obj.get("type") == "configured" and obj.get("warnings"):
                        print("WARNINGS:", obj["warnings"])
                elif obj.get("type") == "usb_event":
                    ev = obj.get("event", {})
                    if ev.get("event") == "connect":
                        resolved_endpoints = ev.get("resolved_endpoints", [])
                    elif ev.get("event") == "set_configuration" and ev["value"] != 0:
                        cfg_val = ev["value"]
                        in_ep = next(
                            (
                                ep["ep_addr"]
                                for ep in resolved_endpoints
                                if ep["config_value"] == cfg_val
                                and ep["alt_setting"] == 0
                                and (ep["ep_addr"] & 0x80) != 0
                            ),
                            None,
                        )
                        if in_ep is not None:
                            # 8-byte HID Input report with Report ID 0x01.
                            report = bytes([0x01, 0xAA, 0, 0, 0, 0, 0, 0])
                            await ws.send(encode_frame(KIND_EP_IN, 0, in_ep, 42, report))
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
