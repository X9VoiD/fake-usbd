# `fake-usbd-cli` Reference

Command-line client reference covering workflows, interactive `shell` commands, `--json` NDJSON schemas, and one-shot caveats. For global flag tables, see [README.md](../README.md). For the WebSocket protocol, see [protocol.md](protocol.md).

## Flag Notes

- `apply <profile>`:
  - `--no-attach` conflicts with `--keep-attached`.
  - `--keep-attached` overrides the profile JSON `disconnect_policy` to `"keep_attached"`.
  - `--auto-ack` and `--auto-stall` require `--hold` and are mutually exclusive.
- `monitor [--auto-ack | --auto-stall]` connects as `controller`, not `observer`, so it can reply to forwarded `0x03` requests.
- `shell [profile] [--auto-ack | --auto-stall]` opens an interactive controller session, optionally applying `<profile>` on start.
- Across `apply --hold`, `monitor`, and `shell`, `--auto-ack` sends a 0-byte `0x04 Ep0InData` for `IN` requests with `wLength > 0` and `ep0_response ack` when `wLength == 0`. `--auto-stall` sends `ep0_response stall` for every reply-expected `0x03` request.
- `send-ep <ep_addr> <hex_bytes> [--zlp]` and `set-buffer <buffer_id> <hex_bytes>` require `<hex_bytes>`. Pass `""` for a zero-length packet or empty buffer. Inside `shell`, `[hex]` is optional.

## Workflows

Only one `controller` can connect at a time. Pick one of two patterns.

### Long-Lived Session

Use `--hold` or `shell` with default `disconnect_policy: "detach"`:

```sh
# Read-only observer query, safe at any time
fake-usbd-cli --url ws://127.0.0.1:8080 list-udcs

# Apply hid-keyboard.json and hold the controller slot; Ctrl+C detaches
fake-usbd-cli --url ws://127.0.0.1:8080 --json apply profiles/hid-keyboard.json --hold

# Interactive shell for send-ep, set-buffer, and ep0-* commands
fake-usbd-cli --url ws://127.0.0.1:8080 shell profiles/hid-keyboard.json --auto-ack
```

### Headless Multi-Command Session

Use `--keep-attached` when separate commands must run sequentially:

```sh
# Attach with disconnect_policy overridden to keep_attached, then exit
fake-usbd-cli --url ws://127.0.0.1:8080 apply profiles/hid-keyboard.json --keep-attached

# Send an 8-byte HID boot keyboard report pressing 'a' (usage 0x04) on EP1 IN
fake-usbd-cli --url ws://127.0.0.1:8080 send-ep 0x81 0000040000000000

# Update a named control buffer
fake-usbd-cli --url ws://127.0.0.1:8080 set-buffer last_key 0000040000000000

# Detach when finished
fake-usbd-cli --url ws://127.0.0.1:8080 detach
```

### One-Shot Caveats

- Against a `detach` profile, exiting `apply` (without `--hold` or `--keep-attached`), `send-ep`, `set-buffer`, or `ep-halt` disconnects the controller and tears down the gadget. The CLI prints a warning to stderr.
- Against a `keep_attached` daemon, `send-ep`, `set-buffer`, and `ep-halt` do not stay open to drain `OUT` endpoints. Packets buffer until the [OUT queue limit](protocol.md#3-glossary-and-wire-limits) is reached, triggering USB NAK backpressure. Reconnect a long-lived controller (`monitor`, `shell`, or `apply --hold`) to drain them.

## Interactive `shell` Commands

| Command | Wire Message or Frame | Notes |
| --- | --- | --- |
| `status` | `get_status` | Requests `DaemonStatus` snapshot |
| `list-udcs` | `list_udcs` | Lists available UDC entries |
| `send-ep <ep_addr> [hex] [--zlp]` | `0x01 EpInData` | Omitting `[hex]` sends an empty payload |
| `set-buffer <id> [hex]` | `update_buffer` | Omitting `[hex]` clears the buffer |
| `ep-halt <ep_addr> [--clear \| --wedge]` | `ep_set_halt`, `ep_clear_halt`, `ep_set_wedge` | `--clear` and `--wedge` are mutually exclusive |
| `ep0-ack <req_id>` | `ep0_response` (`ack`) | `<req_id>` is a decimal `u32` |
| `ep0-stall <req_id>` | `ep0_response` (`stall`) | `<req_id>` is a decimal `u32` |
| `ep0-data <req_id> [hex] [--zlp]` | `0x04 Ep0InData` | Omitting `[hex]` sends an empty reply |
| `attach` | `attach` | Attaches the loaded profile |
| `detach` | `detach` | Detaches the active session |
| `apply <path> [--no-attach]` | `configure` | Loads profile JSON from `<path>` |
| `help` | None | Prints commands to stderr when `--json` is set |
| `quit` | None | Closes the connection and exits |

## `--json` NDJSON Output

One-shot commands (`list-udcs`, `status`, `apply` without `--hold`, `detach`, `send-ep`, `set-buffer`, `ep-halt`) emit one JSON line matching `ServerMessage` verbatim.

Streaming modes (`apply --hold`, `monitor`, `shell`) emit one JSON line per message. Server-sent binary frames `0x02` and `0x03` are formatted as:

| `type` | Fields | Notes |
| --- | --- | --- |
| `ep_out_data` | `ep_addr: u8`, `data: string` | `data` is compact lowercase hex, or `""` for a ZLP |
| `ep0_request` | `request_id: u32`, `expect_reply: bool`, `timeout_ms: u32`, `setup: SetupPacket`, `data: string` | `data` is compact lowercase hex for `out_data`, or `""` when `expect_reply` is `true` |

## Python Client Example

See [examples/hid_feature_client.py](../examples/hid_feature_client.py) for a runnable `websockets` client that configures `profiles/hid-feature-custom.json`, sends an HID Input report on `set_configuration`, and handles forwarded `EP0` Feature Report ID 2 requests with explicit `ZERO` flag handling.
