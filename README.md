# fake-usbd

A configurable Linux USB device emulator written in Rust. It binds a USB Device Controller (UDC) through Linux Raw Gadget (`/dev/raw-gadget`) and exposes a WebSocket control API so a remote client over Ethernet or Wi-Fi can define descriptors, attach or detach dynamically, handle control endpoint 0 (`EP0`) requests, and exchange Interrupt and Bulk I/O.

## Capabilities

- Byte-exact USB emulation with structured descriptor definitions and raw byte overrides for device, configuration, interface, string, HID/class, and extra descriptors (`allow_nonstandard` mode supports fuzzing and non-standard lengths).
- Hybrid `EP0` handling that serves configured descriptors and static or buffered control responses locally on the board, forwarding unmatched or opted-in requests over WebSocket with a configurable timeout and fallback.
- Control (`EP0`), Interrupt (`IN`/`OUT`), and Bulk (`IN`/`OUT`) transfers, multiple configurations and alternate settings, dynamic re-enumeration, and halt, clear-halt, and wedge (a persistent halt that ignores host `CLEAR_FEATURE`) operations.
- WebSocket protocol pairing JSON text frames for control messages and events with fixed 8-byte little-endian binary frames for raw `EP0` and endpoint payloads (`ws://`, optional bearer token authentication via `FAKE_USBD_TOKEN`, unauthenticated `Origin` rejection).
- Single active controller ownership at a time, read-only observer queries (`list_udcs`, `get_status`), and per-profile `detach` (default) or `keep_attached` disconnect behavior.

## Supported Hardware and Prerequisites

`fake-usbd` runs on any Linux board that provides:

- A UDC configured in peripheral or OTG device mode (exposed under `/sys/class/udc/`).
- Linux Raw Gadget (`/dev/raw-gadget`, mainline `CONFIG_USB_RAW_GADGET` in Linux `>= 5.7`, or the matching out-of-tree `xairy/raw-gadget` module on older kernels). Kernels older than `6.18` cap single `raw_gadget` I/O transfers at `PAGE_SIZE` (`4096` bytes); see [docs/hardware-notes.md](docs/hardware-notes.md) for transfer chunking and `EP0` limits.
- Rust `>= 1.88` when building from source (`edition = "2024"` requires Rust `>= 1.85`; `sha2 0.11.2+`, locked at `0.11.3`, requires Rust `>= 1.88`). On non-Linux hosts, the workspace compiles with a stub backend and an invariant-checking `MockBackend` for automated tests.

**Officially supported board:** The included deployment scripts, device-tree overlay, cross-compilation Dockerfile, and setup guide target the **Orange Pi One** (Allwinner H3, `musb_hdrc`, Armbian Trixie), which is the officially supported and hardware-verified board. Other Linux SBCs with `/dev/raw-gadget` and a working UDC can run `fake-usbd` directly with adapted overlay and deployment files (pass `--skip-overlay` to [`deploy/setup-board.sh`](deploy/setup-board.sh) to skip the Allwinner H3 overlay).

## Repository Layout

| Path | Description |
| --- | --- |
| [`crates/protocol`](crates/protocol) | `fake-usbd-protocol` library: USB types, descriptor compiler, profile schema, and WebSocket wire codec |
| [`crates/daemon`](crates/daemon) | `fake-usbd` daemon and library (`raw_gadget`, `StubBackend`, `MockBackend`, router, allocator, workers, engine, WebSocket server) |
| [`crates/cli`](crates/cli) | `fake-usbd-cli` client (`list-udcs`, `status`, `apply`, `detach`, `send-ep`, `set-buffer`, `ep-halt`, `monitor`, `shell`) |
| [`profiles/`](profiles/) | Example profiles: [`hid-keyboard.json`](profiles/hid-keyboard.json), [`hid-feature-custom.json`](profiles/hid-feature-custom.json), [`raw-minimal.json`](profiles/raw-minimal.json) |
| [`deploy/`](deploy/) | [`setup-board.sh`](deploy/setup-board.sh), [`overlays/sun8i-h3-usb-peripheral.dts`](deploy/overlays/sun8i-h3-usb-peripheral.dts), [`udev/99-raw-gadget.rules`](deploy/udev/99-raw-gadget.rules), [`systemd/fake-usbd.service`](deploy/systemd/fake-usbd.service) |
| [`docker/Dockerfile.armv7-trixie`](docker/Dockerfile.armv7-trixie) | Cross-compilation builder (`armv7-unknown-linux-gnueabihf`, `glibc 2.41`) |
| [`tools/check_raw_gadget_abi.c`](tools/check_raw_gadget_abi.c) | Optional C ABI porting utility for verifying `<linux/usb/raw_gadget.h>` on new targets |
| [`docs/`](docs/) | [`protocol.md`](docs/protocol.md), [`profile-schema.md`](docs/profile-schema.md), [`orange-pi-one-setup.md`](docs/orange-pi-one-setup.md), [`hardware-notes.md`](docs/hardware-notes.md) |

## Quick Start

### Build and Test Locally

```sh
cargo test --workspace
cargo build --workspace
```

### Deploy to Orange Pi One

See [docs/orange-pi-one-setup.md](docs/orange-pi-one-setup.md) for wiring, cross-compilation, one-command installation via `deploy/setup-board.sh`, verification, troubleshooting, and manual setup details.

### Basic Usage

#### Local Loopback

Start the daemon on loopback (default `127.0.0.1:8080`):

```sh
fake-usbd --listen 127.0.0.1:8080
```

Connect from the same machine with `fake-usbd-cli` (`--url` defaults to `ws://127.0.0.1:8080`):

```sh
fake-usbd-cli list-udcs
fake-usbd-cli status
fake-usbd-cli apply profiles/hid-keyboard.json --no-attach
```

#### Remote LAN Board

On the board, bind a LAN interface and require authentication via `FAKE_USBD_TOKEN` (the installed `systemd` service reads both from `/etc/fake-usbd/env`):

```sh
export FAKE_USBD_LISTEN=0.0.0.0:8080
export FAKE_USBD_TOKEN="<your-token>"
fake-usbd
```

On the workstation, export the matching `FAKE_USBD_TOKEN` (PowerShell: `$env:FAKE_USBD_TOKEN = "<your-token>"`) and pass `--url ws://<board-ip>:8080`:

```sh
export FAKE_USBD_TOKEN="<your-token>"
fake-usbd-cli --url ws://<board-ip>:8080 list-udcs
fake-usbd-cli --url ws://<board-ip>:8080 shell profiles/hid-keyboard.json
fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --hold --auto-ack
```

For headless multi-command scripting, apply a profile with `--keep-attached` (which overrides the profile's `disconnect_policy`) and invoke `send-ep`, `set-buffer`, or `ep-halt` after the `apply` command exits; do not run another controller command while `apply --hold` holds the single controller slot. See [docs/protocol.md](docs/protocol.md) for the interactive `shell` commands, `--json` NDJSON schemas, WebSocket wire format, binary frames, and `EP0` Action Matrix.

## Daemon and CLI Reference

### `fake-usbd` Flags and Environment Variables

| Flag | Env Var | Default | Notes |
| --- | --- | --- | --- |
| `--listen <ADDR>` | `FAKE_USBD_LISTEN` | `127.0.0.1:8080` | WebSocket bind address |
| `--auth-token <TOKEN>` | `FAKE_USBD_TOKEN` | none | Optional bearer token; empty string is rejected (prefer env var) |
| `--profile <PATH>` | none | none | Startup JSON device profile loaded into `configured` state |
| `--attach-on-start` | none | `false` | Immediately attach the startup profile (requires `--profile`) |
| `--udc-driver <NAME>` | none | none | Default UDC driver override (profile fields take precedence) |
| `--udc-device <NAME>` | none | none | Default UDC device override (profile fields take precedence) |
| `--log-level <FILTER>` | `RUST_LOG` | `info` | Log level filter (`RUST_LOG` takes precedence when set) |

### `fake-usbd-cli` Global Flags

| Flag | Env Var | Default | Notes |
| --- | --- | --- | --- |
| `--url <URL>` | none | `ws://127.0.0.1:8080` | WebSocket URL (`fake-usbd-cli` does not read `FAKE_USBD_URL`) |
| `--token <TOKEN>` | `FAKE_USBD_TOKEN` | none | Optional bearer token; empty string is rejected (prefer env var) |
| `--json` | none | `false` | Emit JSON (single object for one-shot commands, NDJSON for streams) |

### `fake-usbd-cli` Subcommands

| Subcommand | Role | Purpose |
| --- | --- | --- |
| `list-udcs` | observer | List available UDCs (`driver_name` and `device_name`) |
| `status` | observer | Show current daemon state, active config, and resolved endpoints |
| `apply <profile> [--no-attach] [--hold] [--keep-attached] [--auto-ack \| --auto-stall]` | controller | Validate, load, and optionally attach a profile (`--auto-ack`/`--auto-stall` require `--hold`; `--no-attach` conflicts with `--keep-attached`) |
| `detach` | controller | Detach the active USB gadget |
| `send-ep <ep_addr> <hex_bytes> [--zlp]` | controller | Send raw bytes on an `IN` endpoint (`<hex_bytes>` is required; pass `""` for a zero-length packet) |
| `set-buffer <buffer_id> <hex_bytes>` | controller | Update a named control buffer (`<hex_bytes>` is required) |
| `ep-halt <ep_addr> [--clear \| --wedge]` | controller | Halt an active endpoint, clear halt/wedge (`--clear`), or wedge it (`--wedge`) |
| `monitor [--auto-ack \| --auto-stall]` | controller | Stream bus events and forwarded `EP0` requests |
| `shell [profile] [--auto-ack \| --auto-stall]` | controller | Interactive REPL with optional startup profile (type `help` inside the shell, or see [docs/protocol.md](docs/protocol.md)) |

## Security Notes

- Plain `ws://` is intended for loopback or trusted LANs. The daemon binds `127.0.0.1:8080` by default, logs a warning when bound to a non-loopback address without `FAKE_USBD_TOKEN`, and should sit behind a TLS-terminating reverse proxy if traffic crosses an untrusted network.
- Supply the bearer token via `FAKE_USBD_TOKEN` (for example, in a root-owned mode-`0600` `systemd` `EnvironmentFile`) rather than `--auth-token` or `--token` so it is not exposed in `/proc/<pid>/cmdline`.
- When authentication is disabled, HTTP upgrade requests carrying an `Origin` header are rejected with `403 Forbidden` to prevent cross-site WebSocket hijacking. See [Security, Authentication, and Origin Policy](docs/protocol.md#2-security-authentication-and-origin-policy) for pre-auth limits and token validation details.

## Documentation

- [Wire Protocol Specification](docs/protocol.md)
- [Device Profile and Descriptor Schema](docs/profile-schema.md)
- [Orange Pi One Setup Guide](docs/orange-pi-one-setup.md)
- [Hardware, Kernel, and ABI Notes](docs/hardware-notes.md)
