# `fake-usbd-cli` Reference

Command-line client reference covering workflows, interactive `shell` commands, observer tap capture, `.pcap` export, `--json` NDJSON schemas, and one-shot caveats. For global flag tables, see [README.md](../README.md). For the WebSocket protocol, see [protocol.md](protocol.md).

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

## Observer Tap and PCAP Export

`observe` connects as a read-only observer subscribed to `hello.observe`, so it never claims the `controller` slot. `to-pcap` converts saved or piped NDJSON captures into `LINKTYPE_USBPCAP` (DLT 249) `.pcap` files offline. See [protocol.md](protocol.md#10-observer-tap-stream) for the underlying wire schema.

### `observe` Flags

Server-side flags are sent in `hello.observe` and filtered by the daemon before queuing:

| Flag | Values | Notes |
| --- | --- | --- |
| `--category <LIST>` | `bus`, `ep0`, `ep_in`, `ep_out`, `control` | Repeatable or comma-separated |
| `--ep <LIST>` | Decimal or `0x` hex `u8` | Repeatable or comma-separated. `EP0` uses `0x00` (`OUT`) and `0x80` (`IN`). |
| `--metadata-only` | boolean | Sets `include_payload: false`. Conflicts with `--max-payload-bytes` and `--grep-hex`. |
| `--max-payload-bytes <N>` | `u32` | Caps payload `data` on the daemon (hard ceiling 65536 bytes) |

Client-side flags run inside `fake-usbd-cli` after receiving matched records:

| Flag | Values | Notes |
| --- | --- | --- |
| `--min-len <N>` | `u32` | Matches original `data_len`, `total_len`, or `bytes_written`. Records without a length fail when `N > 0`. |
| `--grep-hex <HEX>` | `HexBytes` | Raw byte subsequence match over `data` plus 8-byte `setup` on `EP0` records. Rejects empty `""`. |
| `--b-request <CODE>` | Decimal or `0x` hex `u8` | Repeatable or comma-separated. Matches `ep0_setup`, `ep0_forwarded`, `ep0_complete`, and `bus` `buffer_written`. |
| `--only-errors` | boolean | Matches failed `ep0_complete`, rejected `ep0_reply`, failed `ep_in_complete`, and failed `command_result` |

`dropped` notices always bypass both server-side and client-side filters.

Output behavior:

- `--pcap <PATH>` writes live USB traffic as `LINKTYPE_USBPCAP` (DLT 249). The file is not created until after `hello` and `welcome` succeed.
- Pairing `--pcap` with `--metadata-only` or `--max-payload-bytes` prints a warning to stderr because truncated payloads cannot be recovered in the `.pcap` file.
- With global `--json`, line 1 is the `welcome` message so downstream `to-pcap` has `resolved_endpoints`, `active_config`, and `active_alt_settings` for mid-session PCAP parity. Subsequent lines are matched `ServerMessage::Tap` objects.
- In text mode, stdout receives compact single-line summaries (`[seq] +12.345ms ...`) with hex previews capped at 32 bytes. `dropped` and disconnect notices print to stderr.
- `BrokenPipe` on stdout, `Ctrl+C`, and clean server close flush `--pcap` and exit 0.

### `to-pcap <INPUT> <OUTPUT>`

- `<INPUT>` is an NDJSON file path or `-` for stdin. It accepts `ServerMessage::Tap` envelopes, bare `TapRecord` lines, and `welcome` or `status` lines for seeding endpoint metadata.
- `<OUTPUT>` is the destination `.pcap` file path.
- Accepts `--category`, `--ep`, `--min-len`, `--grep-hex`, `--b-request`, and `--only-errors`.
- Updates transfer-type, device-address, and pending `IN` submit state before applying filters, so filtered exports keep Interrupt vs Bulk types and `IN` payloads (including for `--grep-hex`).
- Prints packets-written and records-skipped totals to stderr, or `{"packets_written": N, "records_skipped": M}` to stdout under global `--json`. `records_skipped` counts tap records that neither emitted packets nor were retained as matching pending transfer state.
- Malformed JSON exits non-zero with the 1-based line number.
- When `<INPUT>` is a file path, `<INPUT>` is opened before creating `<OUTPUT>`, and identical input and output paths are rejected.

### Live Capture and Filter Caveats

- `observe` sends `--category` and `--ep` to the daemon, so filtered-out `bus` events (`set_configuration`, `set_interface`, `reset`, `disconnect`) and `ep_in_submit` records never reach `--pcap`. For accurate transfer types, device addresses, and `IN` payloads in `--pcap`, omit `--category` and `--ep` during live capture and filter offline with `to-pcap`.
- When archiving or piping `observe --json` for later `to-pcap` conversion, also omit `--min-len`, `--grep-hex`, and `--only-errors` during live capture and apply them in `to-pcap`. Those client-side filters drop paired `ep_in_submit` and Control `OUT` `ep0_setup` lines from stdout while live `--pcap` still observes them beforehand, which breaks live-vs-offline parity.
- Both `observe --pcap` and `to-pcap` anchor timestamps on the first emitted PCAP packet, so unfiltered `observe --json` captures produce byte-identical live and offline exports.
- `dropped` records are tap gap markers and emit no PCAP packet.
- On the Orange Pi One, `musb_hdrc` intercepts `SET_ADDRESS` in the kernel, so `SET_ADDRESS` packets appear on `dummy_hcd` and `MockBackend` but not on `musb_hdrc`.

### Capture and Wireshark Recipes

```sh
# Capture NDJSON and a live .pcap together (welcome is written as line 1)
fake-usbd-cli --json observe --pcap live.pcap | tee capture.ndjson

# Convert a saved NDJSON archive offline
fake-usbd-cli to-pcap capture.ndjson offline.pcap

# Pipe live NDJSON through offline filtering into a focused .pcap
fake-usbd-cli --json observe | fake-usbd-cli to-pcap - --ep 0x81 ep1-in.pcap

# Watch control commands and EP0 errors without payloads
fake-usbd-cli observe --category control,ep0 --only-errors

# Inspect with tshark or open directly in Wireshark (DLT 249 LINKTYPE_USBPCAP)
tshark -r live.pcap
```

## `--json` NDJSON Output

One-shot commands (`list-udcs`, `status`, `apply` without `--hold`, `detach`, `send-ep`, `set-buffer`, `ep-halt`) emit one JSON line matching `ServerMessage` verbatim. `to-pcap` emits a single summary object with `packets_written` and `records_skipped`.

Streaming modes (`apply --hold`, `monitor`, `shell`, `observe`) emit one JSON line per message. `observe --json` emits `welcome` as line 1 followed by `ServerMessage::Tap` lines. Server-sent binary frames `0x02` and `0x03` are formatted as:

| `type` | Fields | Notes |
| --- | --- | --- |
| `ep_out_data` | `ep_addr: u8`, `data: string` | `data` is compact lowercase hex, or `""` for a ZLP |
| `ep0_request` | `request_id: u32`, `expect_reply: bool`, `timeout_ms: u32`, `setup: SetupPacket`, `data: string` | `data` is compact lowercase hex for `out_data`, or `""` when `expect_reply` is `true` |

## Python Client Example

See [examples/hid_feature_client.py](../examples/hid_feature_client.py) for a runnable `websockets` client that configures `profiles/hid-feature-custom.json`, sends an HID Input report on `set_configuration`, and handles forwarded `EP0` Feature Report ID 2 requests with explicit `ZERO` flag handling.
