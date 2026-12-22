# fake-usbd

A configurable Linux USB device emulator written in Rust. It binds a USB Device Controller (UDC) through Linux Raw Gadget (`/dev/raw-gadget`) and exposes a WebSocket control API so a remote client can define descriptors, attach or detach dynamically, handle `EP0` control requests, and exchange Interrupt and Bulk I/O.

In other words, you may emulate any USB device and control it through WebSocket, including connection/disconnection events. This project's main purpose is for fuzz testing and verification of OS-specific behaviors.

## Capabilities

- Byte-exact USB emulation with structured descriptor definitions with raw byte overrides for device, configuration, interface, string, HID/class, and extra descriptors. An `allow_nonstandard` mode permits fuzzing and non-standard lengths.
- Hybrid `EP0` handling that serves configured descriptors and static or buffered control responses locally, and forwards unmatched or opted-in requests over WebSocket with a timeout and fallback.
- Control, Interrupt, and Bulk transfers, multiple configurations and alternate settings, dynamic re-enumeration, and endpoint halt, clear-halt, and wedge operations.
- WebSocket protocol pairing JSON text frames for control messages and events with 8-byte little-endian binary frames for raw payloads. Supports optional bearer token auth via `FAKE_USBD_TOKEN` and rejects unauthenticated upgrades with an `Origin` header.
- Single active controller slot with concurrent read-only observers (`list_udcs`, `get_status`) and per-profile `detach` or `keep_attached` disconnect behavior.
- Passive observer tap streaming (`observe`) for USB and control-plane events with server-side and client-side filtering, plus Wireshark-ready `.pcap` export (`to-pcap` and `observe --pcap`).

## Supported Hardware and Prerequisites

Any Linux board with the following can run `fake-usbd`:

- A UDC configured in peripheral or OTG device mode under `/sys/class/udc/`.
- Linux Raw Gadget at `/dev/raw-gadget`: mainline `CONFIG_USB_RAW_GADGET` on Linux 5.7 or newer, or the matching `xairy/raw-gadget` out-of-tree module on older kernels. Pre-6.18 kernels cap single transfers at `PAGE_SIZE` (4096 bytes). See [docs/hardware-notes.md](docs/hardware-notes.md).
- Rust 1.88 or newer to build from source. Non-Linux hosts compile with a stub backend and `MockBackend` for automated tests.

Currently, the only officially supported and hardware-verified board is the **Orange Pi One** (Allwinner H3, `musb_hdrc`, Armbian Trixie). Other Linux SBCs can run `fake-usbd` with adapted overlay and deployment files. Pass `--skip-overlay` to [`deploy/setup-board.sh`](deploy/setup-board.sh) to skip the Allwinner H3 overlay.

## Repository Layout

| Path | Description |
| --- | --- |
| [`crates/protocol`](crates/protocol) | `fake-usbd-protocol` library: USB types, descriptor compiler, profile schema, and wire codec |
| [`crates/daemon`](crates/daemon) | `fake-usbd` daemon and library: backends, router, allocator, workers, engine, and WebSocket server |
| [`crates/cli`](crates/cli) | `fake-usbd-cli` command-line client |
| [`profiles/`](profiles/) | Example profiles: [`hid-keyboard.json`](profiles/hid-keyboard.json), [`hid-feature-custom.json`](profiles/hid-feature-custom.json), [`raw-minimal.json`](profiles/raw-minimal.json) |
| [`examples/`](examples/) | Runnable Python client: [`hid_feature_client.py`](examples/hid_feature_client.py) |
| [`deploy/`](deploy/) | [`setup-board.sh`](deploy/setup-board.sh), [`overlays/sun8i-h3-usb-peripheral.dts`](deploy/overlays/sun8i-h3-usb-peripheral.dts), [`udev/99-raw-gadget.rules`](deploy/udev/99-raw-gadget.rules), [`systemd/fake-usbd.service`](deploy/systemd/fake-usbd.service) |
| [`docker/Dockerfile.armv7-trixie`](docker/Dockerfile.armv7-trixie) | Cross-compilation image for `armv7-unknown-linux-gnueabihf` on Debian Trixie |
| [`tools/check_raw_gadget_abi.c`](tools/check_raw_gadget_abi.c) | Optional C ABI verification utility for porting to new targets |
| [`docs/`](docs/) | Documentation listed below |

## Quick Start

### Build and Test Locally

```sh
cargo test --workspace
cargo build --workspace
```

### Deploy to Orange Pi One

Follow [docs/orange-pi-one-setup.md](docs/orange-pi-one-setup.md) for wiring, cross-compilation, installation with `deploy/setup-board.sh`, verification, and troubleshooting.

### Basic Usage

Local loopback using default address `127.0.0.1:8080`:

```sh
fake-usbd --listen 127.0.0.1:8080
```

From the same host (`--url` defaults to `ws://127.0.0.1:8080`):

```sh
fake-usbd-cli list-udcs
fake-usbd-cli status
fake-usbd-cli apply profiles/hid-keyboard.json --no-attach
```

Remote board over LAN, with authentication enabled:

```sh
# On the board (systemd reads both values from /etc/fake-usbd/env)
export FAKE_USBD_LISTEN=0.0.0.0:8080
export FAKE_USBD_TOKEN="<your-token>"
fake-usbd
```

On the workstation, export the same `FAKE_USBD_TOKEN` (in PowerShell: `$env:FAKE_USBD_TOKEN = "<your-token>"`):

```sh
export FAKE_USBD_TOKEN="<your-token>"
fake-usbd-cli --url ws://<board-ip>:8080 list-udcs
fake-usbd-cli --url ws://<board-ip>:8080 shell profiles/hid-keyboard.json
fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --hold --auto-ack
```

For headless scripting across multiple commands, pass `--keep-attached` to `apply`. It overrides the profile's `disconnect_policy` so `send-ep`, `set-buffer`, and `ep-halt` can run after `apply` exits. Do not run other controller commands while `apply --hold` is active.

See [docs/cli.md](docs/cli.md) for workflows, interactive `shell` commands, and NDJSON output.

## Daemon and CLI Reference

### `fake-usbd` Flags and Environment Variables

| Flag | Env Var | Default | Notes |
| --- | --- | --- | --- |
| `--listen <ADDR>` | `FAKE_USBD_LISTEN` | `127.0.0.1:8080` | WebSocket bind address |
| `--auth-token <TOKEN>` | `FAKE_USBD_TOKEN` | none | Optional bearer token. Empty strings are rejected. |
| `--profile <PATH>` | none | none | Startup JSON profile loaded into `configured` state |
| `--attach-on-start` | none | `false` | Attach the startup profile immediately. Requires `--profile`. |
| `--udc-driver <NAME>` | none | none | Default UDC driver override. Profile fields take precedence. |
| `--udc-device <NAME>` | none | none | Default UDC device override. Profile fields take precedence. |
| `--log-level <FILTER>` | `RUST_LOG` | `info` | Log filter. `RUST_LOG` takes precedence when set. |

### `fake-usbd-cli` Global Flags

| Flag | Env Var | Default | Notes |
| --- | --- | --- | --- |
| `--url <URL>` | none | `ws://127.0.0.1:8080` | WebSocket URL. Does not read `FAKE_USBD_URL`. |
| `--token <TOKEN>` | `FAKE_USBD_TOKEN` | none | Optional bearer token. Empty strings are rejected. |
| `--json` | none | `false` | Emit JSON objects for one-shot commands or NDJSON for streams |

### `fake-usbd-cli` Subcommands

| Subcommand | Role | Purpose |
| --- | --- | --- |
| `list-udcs` | observer | List available UDCs |
| `status` | observer | Show daemon state, active config, and resolved endpoints |
| `apply <profile>` | controller | Validate, load, and optionally attach a profile. Flags: `--no-attach`, `--hold`, `--keep-attached`, `--auto-ack`, `--auto-stall`. |
| `detach` | controller | Detach the active USB gadget |
| `send-ep <ep_addr> <hex_bytes> [--zlp]` | controller | Send raw bytes on an `IN` endpoint. Pass `""` for a zero-length packet. |
| `set-buffer <buffer_id> <hex_bytes>` | controller | Update a named control buffer |
| `ep-halt <ep_addr> [--clear \| --wedge]` | controller | Halt an active endpoint, clear halt and wedge, or wedge it |
| `monitor [--auto-ack \| --auto-stall]` | controller | Stream bus events and forwarded `EP0` requests |
| `shell [profile] [--auto-ack \| --auto-stall]` | controller | Interactive REPL with an optional startup profile |
| `observe [filters] [--pcap <path>]` | observer | Stream filtered USB and control-plane tap records without claiming the controller slot |
| `to-pcap <input\|-> <output> [filters]` | offline | Convert NDJSON tap captures (or stdin) to `LINKTYPE_USBPCAP` `.pcap` files |

### Observe and PCAP Capture

```sh
# Stream NDJSON (line 1 is welcome for mid-session PCAP parity) while writing live.pcap
fake-usbd-cli --json observe --pcap live.pcap | tee capture.ndjson

# Convert the archive offline and keep only EP1 IN traffic
fake-usbd-cli to-pcap capture.ndjson ep1-in.pcap --ep 0x81

# Inspect in Wireshark or tshark (LINKTYPE_USBPCAP, DLT 249)
tshark -r live.pcap
```

Avoid passing `--category` or `--ep` with `observe --pcap` when you need full endpoint metadata or `IN` payloads, because those filters run on the daemon before packets reach the PCAP encoder. When piping `observe --json` for `to-pcap`, omit client-side filters (`--min-len`, `--grep-hex`, `--only-errors`) as well and apply them in `to-pcap`. See [docs/cli.md](docs/cli.md#observer-tap-and-pcap-export) for all flags, filter caveats, and recipes.

See [docs/cli.md](docs/cli.md) for flag conflict rules, workflow examples, and `shell` commands.

## Security Notes

- Plain `ws://` is intended for loopback or trusted LANs. The daemon binds `127.0.0.1:8080` by default and logs a warning if bound to a non-loopback address without `FAKE_USBD_TOKEN`. Use a TLS-terminating reverse proxy over untrusted networks.
- Pass tokens via `FAKE_USBD_TOKEN` in a root-owned mode 0600 file rather than CLI flags, keeping them out of `/proc/<pid>/cmdline`.
- When authentication is disabled, upgrades carrying an `Origin` header fail with HTTP 403 Forbidden. See [Security, Authentication, and `Origin` Policy](docs/protocol.md#2-security-authentication-and-origin-policy).

## Documentation

- [Orange Pi One Setup Guide](docs/orange-pi-one-setup.md)
- [CLI Reference](docs/cli.md)
- [Wire Protocol Specification](docs/protocol.md)
- [Device Profile and Descriptor Schema](docs/profile-schema.md)
- [Hardware, Kernel, and ABI Notes](docs/hardware-notes.md)
- [Daemon Internals](docs/internals.md)

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this repository by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
