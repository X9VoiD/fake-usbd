# Daemon Internals

Contributor reference covering `fake-usbd` internal channels, constants, implementation details, and Rust validation error types. For the externally observable wire contract, see [protocol.md](protocol.md). For the profile JSON format, see [profile-schema.md](profile-schema.md).

## Channel Architecture and Backpressure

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

| Channel or Path | Capacity | Full or Slow Behavior |
| --- | --- | --- |
| `cmd_tx` | 256 | JSON commands receive `error: busy`. `0x01 EpInData` receives `ep_write_result` with `ok: false`, `bytes_written: 0`, and `error: "daemon command queue full"`. |
| `urgent_tx` | 256 | Awaits capacity without dropping. Carries `ep0_response`, `0x04 Ep0InData`, connect/disconnect, and shutdown. |
| `lane1` | 512 | Drops `buffer_written` when free slots are 64 or fewer. For other items, calls `evict_controller()`. |
| `OutRegistry` | 256 items / 512 KiB per EP | Worker parks without calling `ep_read`, triggering USB NAK backpressure. |
| Direct WS errors | Immediate | Uses `WS_SEND_TIMEOUT` (5 s). Send failure disconnects. |

Queue behavior details:

- The engine pauses reading `cmd_rx` while a `session_op` runs (`reset`, `disconnect`, `SET_CONFIGURATION`, `SET_INTERFACE`, or `ep_*halt/wedge`), so controller `list_udcs` and `get_status` wait for it to finish. Observers bypass `cmd_tx`.
- `evict_controller()` drops `lane1_tx` asynchronously so the WS task closes and sends `ControllerDisconnected`.
- For `ListUdcs`, `spawn_blocking` sends via `try_send` and drops the reply silently if `lane1` is full. For `EXPECT_REPLY=1` `Forward`, a full `lane1` evicts the controller and runs `fallback`.
- `OutRegistry` is polled round-robin inside a non-biased `tokio::select!` after draining up to 8 (`LANE1_BATCH_LIMIT`) `lane1` items per loop, preventing Bulk `OUT` floods from starving control messages.
- Malformed JSON, decode failures, repeated `hello`, server-to-client binary kinds, and `cmd_tx`-full replies bypass `lane1` and write directly to the socket.

## Internal Constants

| Constant | Value | Meaning | Source |
| --- | --- | --- | --- |
| `PRE_AUTH_MAX_TOTAL` | 8 | Global concurrent pre-auth connection cap | `crates/daemon/src/server.rs` |
| `PRE_AUTH_MAX_PER_IP` | 2 | Per-canonical-IP concurrent pre-auth connection cap | `crates/daemon/src/server.rs` |
| `OBSERVER_MAX_TOTAL` | 8 | Maximum concurrent `observer` connections | `crates/daemon/src/server.rs` |
| `PRE_AUTH_TIMEOUT` | 5 s | Deadline covering HTTP upgrade and `hello` after TCP accept | `crates/daemon/src/server.rs` |
| `MAX_PRE_AUTH_PINGS` | 8 | Maximum `Ping` frames answered before `hello` | `crates/daemon/src/server.rs` |
| `WS_SEND_TIMEOUT` | 5 s | Per-frame WebSocket write, flush, and close timeout | `crates/daemon/src/server.rs` |
| `WS_PING_INTERVAL` | 10 s | Interval between daemon `Ping` frames and idle checks | `crates/daemon/src/server.rs` |
| `WS_PONG_TIMEOUT` | 25 s | Idle threshold checked on each `WS_PING_INTERVAL` tick | `crates/daemon/src/server.rs` |
| `LANE1_BATCH_LIMIT` | 8 | Maximum `lane1` items drained per loop iteration before re-polling `select!` | `crates/daemon/src/server.rs` |
| `CMD_CHANNEL_CAP` | 256 | Capacity of `cmd_tx` from controller task to engine | `crates/daemon/src/engine.rs` |
| `URGENT_CHANNEL_CAP` | 256 | Capacity of `urgent_tx` | `crates/daemon/src/engine.rs` |
| `LANE1_CHANNEL_CAP` | 512 | Capacity of outbound `lane1` channel from engine to controller task | `crates/daemon/src/engine.rs` |
| `BUFFER_WRITTEN_MIN_CAPACITY` | 64 | `buffer_written` emits only when `lane1` has strictly more than 64 free slots | `crates/daemon/src/engine.rs` |
| `BUFFER_WRITTEN_MAX_PREVIEW_BYTES` | 256 | Maximum bytes copied into `buffer_written.data` before truncation | `crates/daemon/src/engine.rs` |
| `DEFERRED_CONTROL_TIMEOUT` | 150 ms | Max wait for a new `SETUP` packet arriving while an `EP0` op is in flight | `crates/daemon/src/engine.rs` |
| `EVENT_CHANNEL_CAP` | 64 | Capacity of `event_rx` from `event_reader` thread to engine | `crates/daemon/src/workers.rs` |
| `IN_DONE_CHANNEL_CAP` | 512 | Capacity of `in_done_rx` from `IN` endpoint workers to engine | `crates/daemon/src/workers.rs` |
| `INTERRUPT_POLL_INTERVAL` | 15 ms | Retry interval for single-shot worker interrupt signals during park or teardown | `crates/daemon/src/workers.rs` |
| `WORKER_INTERRUPT_TIMEOUT` | 1000 ms | Maximum wait to park or join `event_reader` or an endpoint worker | `crates/daemon/src/workers.rs` |
| `EP0_TEARDOWN_PASSIVE_WAIT` | 1000 ms | Passive wait for `ep0_worker` exit before calling `interrupt_ep0()` | `crates/daemon/src/workers.rs` |
| `EP0_TEARDOWN_GRACE_WAIT` | 250 ms | Active `interrupt_ep0()` retry window after passive wait expires | `crates/daemon/src/workers.rs` |
| `MAX_TRANSFER_LEN` | 65536 | Upper clamp on `ep_read` buffer length for `OUT` endpoints | `crates/daemon/src/workers.rs` |
| `BULK_OUT_DEFAULT_LEN` | 4096 | Target aligned read length for Bulk `OUT` workers | `crates/daemon/src/workers.rs` |
| `RAW_GADGET_LEGACY_MAX_IO_LEN` | 4096 | Chunk ceiling when pre-6.18 `raw_gadget.c` returns `EINVAL` on `ep_write` | `crates/daemon/src/backend/chunking.rs` |
| `MAX_CONSECUTIVE_UNKNOWN_EVENTS` | 8 | Consecutive unknown `raw_gadget` events before `fetch_event` returns `Unsupported` | `crates/daemon/src/backend/raw_gadget/mod.rs` |
| `UDC_NAME_LENGTH_MAX` | 128 | Buffer size for `driver_name` and `device_name` C strings, max 127 non-NUL bytes | `crates/daemon/src/backend/raw_gadget/sys.rs` |

## Server, Engine, and Codec Notes

- **Canonical IP checks:** Non-loopback warnings and per-IP pre-auth caps use `IpAddr::to_canonical()`.
- **Constant-time token check:** Candidate tokens are hashed with SHA-256 and compared against the pre-hashed expected digest using a branchless XOR fold wrapped in `std::hint::black_box`.
- **Transport size cap:** Messages over 1048576 bytes fail inside `tokio-tungstenite` before JSON parsing, both pre-auth and post-auth, with no JSON `payload_too_large` frame.
- **Disconnect handling during transitions:**
  - When a controller disconnects during `attaching` or `detaching` under `detach`, the engine records `cancel_attach` and holds the controller semaphore permit until teardown finishes so a replacement controller receives `busy`.
  - During `PrecheckConfigure` or `Detaching(Reconfigure)`, disconnect handling reads the new profile's `disconnect_policy`.
  - When a controller disconnects during a `session_op` under `detach`, the engine sets `pending_disconnect_detach = true` and holds the semaphore permit until `session_op` finishes, then detaches.
  - Under `keep_attached`, active `OUT` workers are marked `client_detached = true` and park without interruption; any in-flight `ep_read` lands in the retained `OUT` queue.
- **Codec vs engine validation:** `BinaryFrame::decode` checks header framing and `0x04` nonzero `request_id`. It skips `MAX_EP_IN_PAYLOAD_BYTES` and `0x01` `ep_addr` direction bits, which the engine enforces.
- **Raw config metadata:** During compilation, `interfaces` is unioned with every `(ep.interface, ep.alt_setting)` from `endpoints` and deduplicated and sorted in a `BTreeSet`.
- **Non-configured state:** `DaemonStatus.active_config` is stored internally as `0` and serialized as `null` when unconfigured.

## Rust Validation Error Variants

All variants below map to wire error code `invalid_profile` with a descriptive message.

### `ProfileError`

| Variant | Scope | Condition |
| --- | --- | --- |
| `TooManyControlRules` | Profile | `control_rules.len() > 256` |
| `InitialBufferTooLarge` | Profile | Any `initial_buffers` value exceeds 4096 bytes |
| `MaskWithoutValue` | Matcher | `bm_request_type_mask`, `w_value_mask`, or `w_index_mask` set without its matching value field |
| `InvalidLengthRange` | Matcher | `w_length_min > w_length_max` |
| `StaticBytesTooLarge` | Action / Fallback | `static_bytes.bytes.len() > 65535` |
| `InvalidForwardTimeout` | Action | `forward.timeout_ms` outside 1..=5000 |
| `TooManyBuffers` | Profile | Total unique buffer IDs across `initial_buffers`, `control_rules`, and `default_unmatched` exceeds 64 |

### `DescriptorError`

| Variant | Scope | Condition |
| --- | --- | --- |
| `TooManyConfigs` | Shared | `descriptors.configs.len() > 255` |
| `ZeroConfigValue` | Shared | `config_value == 0` |
| `DuplicateConfigValue` | Shared | Duplicate `config_value` across `descriptors.configs` |
| `DuplicateInterfaceAlt` | Structured config | Duplicate `(interface_number, alt_setting)` within one config |
| `TooManyInterfaces` | Structured config | Distinct `interface_number` count exceeds 255 |
| `TooManyEndpoints` | Structured config | `endpoints.len()` on an interface alt setting exceeds 255 |
| `ConfigDescriptorTooLong` | Structured config | Computed `wTotalLength > 65535` |
| `HidDescriptorCountOverflow` | Structured config, HID | `report_descriptors.len() + physical_descriptors.len() > 83` |
| `HidDescriptorTooLong` | Structured config, HID | Any report or physical descriptor exceeds 65535 bytes |
| `InvalidEndpointAddress` | Shared | Fixed endpoint or `RawConfigEndpointMeta` fails `(ep_addr & 0x0F)` in 1..=15 and `(ep_addr & 0x70) == 0` |
| `ZeroBaseMaxPacketSize` | Shared | `(max_packet_size & 0x07FF) == 0` |
| `MissingLangId` | Strings | `strings.lang_id == 0` while `strings.entries` is non-empty |
| `ReservedStringIndexZero` | Strings | Key `"0"` present in `strings.entries` |
| `StringTooLong` | Strings | String exceeds 126 UTF-16LE code units |
| `StandardViolation` | Standard checks | Emitted when `allow_nonstandard` is `false` on the first standard violation |
