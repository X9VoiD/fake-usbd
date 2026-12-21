# Orange Pi One Setup Guide (`fake-usbd`)

This guide configures an Orange Pi One (Allwinner H3, `armv7l`) running Armbian Trixie to expose `/dev/raw-gadget` over its micro-USB OTG port and run `fake-usbd` as a hardened non-root `systemd` service.

See [Wire Protocol Specification](protocol.md) for the WebSocket API, [Profile and Descriptor Schema](profile-schema.md) for profile authoring, and [Hardware and Kernel Notes](hardware-notes.md) for Linux `< 6.18` transfer limits, Allwinner H3 `musb_hdrc` constraints, and optional C ABI verification.

## 1. Hardware Wiring and Power

1. Power the Orange Pi One through the **5V/2A DC barrel jack**. Do not rely on back-powering the board over the micro-USB OTG port.
2. Connect a **data-capable micro-USB cable** (not a charge-only cable) from the micro-USB OTG port to the host PC under test.
3. Connect Ethernet (or a trusted LAN interface) for WebSocket control traffic.

## 2. Build and Stage

Cross-compile `fake-usbd` and `fake-usbd-cli` for `armv7-unknown-linux-gnueabihf`. Standard `cross` on Windows cannot reliably bind-mount a Windows `rustc.exe` toolchain into a Linux container, so Option A uses a dedicated Docker builder.

### Option A: Docker Builder (Recommended on Windows)

[docker/Dockerfile.armv7-trixie](../docker/Dockerfile.armv7-trixie) builds on `rust:1-trixie` (Debian 13 Trixie, matching Armbian Trixie `glibc 2.41`, satisfying Rust `>= 1.88` for `sha2 0.11.2+` and supporting edition `2024`).

Build the image once from the repository root (`PowerShell on Windows` or `Linux / WSL2`):

```sh
docker build -f docker/Dockerfile.armv7-trixie -t fake-usbd-builder:armv7-trixie .
```

Cross-compile `fake-usbd` and `fake-usbd-cli` into `out/` (`PowerShell on Windows`):

```powershell
mkdir -Force out
docker run --rm `
  -v "${PWD}:/work:ro" `
  -v "${PWD}/out:/out" `
  -v fake-usbd-cargo-cache:/usr/local/cargo/registry `
  -v fake-usbd-target:/target `
  -e CARGO_TARGET_DIR=/target `
  -w /work `
  fake-usbd-builder:armv7-trixie `
  sh -eu -c 'cargo build --release --locked --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli && cp /target/armv7-unknown-linux-gnueabihf/release/fake-usbd /target/armv7-unknown-linux-gnueabihf/release/fake-usbd-cli /out/'
```

Copy the binaries, `profiles/`, and `deploy/` to the board (`PowerShell on Windows`):

```powershell
ssh orangepi@<board-ip> "mkdir -p /tmp/fake-usbd-stage"
scp out/fake-usbd out/fake-usbd-cli orangepi@<board-ip>:/tmp/fake-usbd-stage/
scp -r profiles deploy orangepi@<board-ip>:/tmp/fake-usbd-stage/
```

### Option B: WSL2 with `arm-linux-gnueabihf-gcc`

Inside an Ubuntu or Debian WSL2 instance matching the board's `glibc` version (`Linux / WSL2`):

```sh
sudo apt update
sudo apt install -y gcc-arm-linux-gnueabihf libc6-dev-armhf-cross
rustup target add armv7-unknown-linux-gnueabihf
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
cargo build --release --locked --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
```

Copy the binaries, `profiles/`, and `deploy/` from `target/armv7-unknown-linux-gnueabihf/release/` (`Linux / WSL2`):

```sh
ssh orangepi@<board-ip> "mkdir -p /tmp/fake-usbd-stage"
scp target/armv7-unknown-linux-gnueabihf/release/fake-usbd \
    target/armv7-unknown-linux-gnueabihf/release/fake-usbd-cli \
    orangepi@<board-ip>:/tmp/fake-usbd-stage/
scp -r profiles deploy orangepi@<board-ip>:/tmp/fake-usbd-stage/
```

### Option C: `Cross.toml` with a Rust `>= 1.88` Container Image

`sha2 0.11.2+` requires Rust `>= 1.88`. Create a `Cross.toml` at the repository root referencing a Linux container image with both `gcc-arm-linux-gnueabihf` and Rust `>= 1.88` (such as the image built in Option A):

```toml
[target.armv7-unknown-linux-gnueabihf]
image = "fake-usbd-builder:armv7-trixie"
```

Build and copy inside a Linux environment or Docker-backed CI runner (`Linux / WSL2`):

```sh
cross build --release --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
ssh orangepi@<board-ip> "mkdir -p /tmp/fake-usbd-stage"
scp target/armv7-unknown-linux-gnueabihf/release/fake-usbd \
    target/armv7-unknown-linux-gnueabihf/release/fake-usbd-cli \
    orangepi@<board-ip>:/tmp/fake-usbd-stage/
scp -r profiles deploy orangepi@<board-ip>:/tmp/fake-usbd-stage/
```

### Staging Layout

[deploy/setup-board.sh](../deploy/setup-board.sh) supports two staging layouts:

- **Repository layout** (used by the `scp` commands above): `fake-usbd`, `fake-usbd-cli`, `profiles/*.json`, and `deploy/{setup-board.sh,overlays/sun8i-h3-usb-peripheral.dts,udev/99-raw-gadget.rules,systemd/fake-usbd.service}`.
- **Flat staging layout**: a single directory holding `fake-usbd`, `fake-usbd-cli`, `setup-board.sh`, `profiles/*.json`, `99-raw-gadget.rules`, `fake-usbd.service`, and `sun8i-h3-usb-peripheral.dts`.

## 3. Run `deploy/setup-board.sh` (Recommended)

Run the idempotent installer (`On Orange Pi One`):

```sh
sudo sh /tmp/fake-usbd-stage/deploy/setup-board.sh --bin-dir /tmp/fake-usbd-stage
```

Pass `--skip-overlay` on non-Allwinner H3 boards or when managing device tree overlays separately.

What `deploy/setup-board.sh` automates:

- Installs `fake-usbd` and `fake-usbd-cli` to `/usr/local/bin/` and profiles to `/etc/fake-usbd/profiles/`.
- Creates the `fakeusbd` system group and login-disabled user if missing.
- Checks `CONFIG_USB_RAW_GADGET` before modifying `/etc/modules-load.d/raw-gadget.conf` or calling `modprobe raw_gadget`, installs [99-raw-gadget.rules](../deploy/udev/99-raw-gadget.rules), reloads `udev`, and verifies `/dev/raw-gadget` is `root:fakeusbd:660`.
- Atomically creates `/etc/fake-usbd/env` (mode `0600`, `root:root`, `FAKE_USBD_LISTEN=0.0.0.0:8080`, random 64-hex `FAKE_USBD_TOKEN`) when absent, or enforces ownership/mode and checks for missing keys when already present.
- Detects whether [sun8i-h3-usb-peripheral.dts](../deploy/overlays/sun8i-h3-usb-peripheral.dts) is already active, partially applied, or staged pending reboot before invoking `armbian-add-overlay`.
- Installs, enables, and restarts [fake-usbd.service](../deploy/systemd/fake-usbd.service), printing `systemctl status` and recent `journalctl` logs if startup fails.
- Emits warnings if conflicting stock USB gadget services, modules, or `configfs` bindings are active, or if no UDC with `USB_UDC_NAME=` appears once no reboot is pending.

What remains manual:

- Physical wiring and power (Section 1).
- Disabling any conflicting stock gadget service, module, or `configfs` binding if the script warns about one (auto-disabling is avoided so USB serial/Ethernet console access is not interrupted). See [Appendix A](#disable-stock-armbian-usb-gadget-services).
- Rebooting after the device tree overlay is newly applied or updated.
- Building an out-of-tree `raw_gadget` module on Linux `< 5.7` and running host-side USB enumeration tests.

### Reboot and Post-Reboot Verification

If `deploy/setup-board.sh` reports that a reboot is required, reboot now (`On Orange Pi One`):

```sh
sudo reboot
```

After reboot, confirm `dr_mode`, `extcon0`, `usb0-vbus`, and `/sys/class/udc/` (`On Orange Pi One`):

```sh
tr -d '\0' < /proc/device-tree/soc/usb@1c19000/dr_mode; echo
cat /sys/class/extcon/extcon0/state
sudo grep -E 'usb0-vbus|usb0_id_det' /sys/kernel/debug/gpio
cat /sys/class/udc/*/uevent
```

Expected state: `dr_mode` prints `peripheral`, `extcon0` shows `USB=1` and `USB-HOST=0`, `usb0-vbus` is disabled, and `/sys/class/udc/` lists the controller. `fake-usbd` reads `USB_UDC_NAME=` from `/sys/class/udc/<dev>/uevent` as `driver_name` and uses the directory basename `<dev>` (for example, `musb-hdrc.4.auto`) as `device_name`.

Once verified, you can remove the temporary staging directory (`On Orange Pi One`):

```sh
rm -rf /tmp/fake-usbd-stage
```

## 4. On-Board Verification Checklist

Read `FAKE_USBD_TOKEN` from `/etc/fake-usbd/env` (`On Orange Pi One`):

```sh
sudo grep '^FAKE_USBD_TOKEN=' /etc/fake-usbd/env
```

Export that value on your workstation (`Linux / macOS / WSL2`):

```sh
export FAKE_USBD_TOKEN="<token-from-board>"
```

Or in `PowerShell on Windows`:

```powershell
$env:FAKE_USBD_TOKEN = "<token-from-board>"
```

Commands below assume your workstation working directory is the repository root (referencing `profiles/*.json`). On the board itself, use `/etc/fake-usbd/profiles/*.json`.

1. **UDC listing** (`Workstation`):
   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 list-udcs
   ```
2. **HID boot keyboard ([profiles/hid-keyboard.json](../profiles/hid-keyboard.json))** (`Workstation`):
   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 shell profiles/hid-keyboard.json
   ```
   - Confirm enumeration on the host PC (`lsusb -v -d 1209:0001` or `dmesg`).
   - Send a keypress (`send-ep 0x81 0000040000000000`) followed by release (`send-ep 0x81 0000000000000000`).
   - Toggle Num/Caps Lock on the host PC to verify LED `SET_REPORT` updates buffer `leds`.
   - Unplug and replug the OTG cable to confirm recovery without `detach` or `attach`.
   - Leave the session idle longer than 30 seconds to confirm WebSocket keepalive stability.
3. **Custom HID with Report IDs ([profiles/hid-feature-custom.json](../profiles/hid-feature-custom.json))** (`Workstation`):
   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --hold --auto-ack
   ```
   - Verify 8-byte Interrupt `IN` and `OUT` reports with leading Report ID `0x01`.
   - Verify buffered Feature Report ID `1` (`wValue = 0x0301`, initialized to `0100000000000000`, configured with `notify_on_write: true`).
   - Verify forwarded Feature Report ID `2` (`wValue = 0x0302`) reaches the client. Under `--auto-ack`, `fake-usbd-cli` replies to `GET_REPORT` for ID `2` with a 0-byte `Ep0InData` payload rather than an 8-byte report; use `shell` with `ep0-data <req_id> <16-hex-chars>` to return an 8-byte Feature Report manually.
4. **Headless `keep_attached` mode** (`Workstation`):
   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --keep-attached
   ```
   - Trigger a USB bus reset while detached and confirm newly spawned `OUT` workers remain parked.
   - Run one-shot `send-ep` and `set-buffer` commands.
   - Reconnect with `fake-usbd-cli --url ws://<board-ip>:8080 shell --auto-ack` to verify retained `OUT` packets drain cleanly.
5. **Dynamic re-enumeration** (`Workstation`):
   - Switch from [profiles/hid-keyboard.json](../profiles/hid-keyboard.json) to [profiles/raw-minimal.json](../profiles/raw-minimal.json) via `apply` and confirm host re-enumeration succeeds on your Armbian kernel (`musb_gadget_stop()` behavior in [Hardware and Kernel Notes](hardware-notes.md)).
   - `raw-minimal.json` declares vendor class `0xFF` with no Windows driver or Microsoft OS (MS OS) descriptor (metadata used by Windows to auto-bind a driver such as WinUSB), so Windows reporting a missing driver after reading `Raw Minimal Device` (`VID_1209&PID_0003`) is expected.

## 5. Troubleshooting

CLI text output prints Rust/Debug `ErrorCode` names (for example, `UdcNotFound`), while `--json` prints wire `snake_case` values (`udc_not_found`).

| Symptom (CLI / `--json`) | Likely Cause | Resolution |
| --- | --- | --- |
| `BackendError` / `backend_error`: `ioctl USB_RAW_IOCTL_RUN failed with errno 22` | Profile sets `speed` below `"high"` on `musb_hdrc` | Set `"speed": "high"` in the profile (see [Profile Schema](profile-schema.md)) |
| `BackendError` / `backend_error`: `permission denied accessing raw gadget device` | Missing or unapplied `udev` rule, or service not in group `fakeusbd` | Check `ls -l /dev/raw-gadget`, reload `udev` rules, and confirm `Group=fakeusbd` |
| `BackendError` / `backend_error`: `raw gadget device is missing` (`ENOENT`) | `PrivateDevices=yes` enabled in `systemd` unit, or `raw_gadget` not loaded | Remove `PrivateDevices=yes` (keep `DevicePolicy=closed` and `DeviceAllow=/dev/raw-gadget rw`), and verify `/dev/raw-gadget` exists |
| `UdcNotFound` / `udc_not_found`, or empty `list-udcs` | Stock gadget active, wrong `dr_mode`, or `raw_gadget` not loaded | Check `dr_mode`, `modprobe raw_gadget`, and `/sys/class/udc/*/uevent` |
| Host sees no device, or `extcon0` shows `USB-HOST=1` | `ehci0`/`ohci0` still active on `phy0`, or charge-only USB cable | Apply the overlay disabling `ehci0`/`ohci0`, reboot, and swap to a known-good data-capable micro-USB cable |
| `EndpointAllocationFailed` / `endpoint_allocation_failed` | More than 4 endpoint pairs or `mult > 0` on `musb_hdrc` | Fit endpoints into `ep1..ep4` and set `mult = 0` (see [Hardware and Kernel Notes](hardware-notes.md)) |
| `BackendError` / `backend_error` on `detach` leaving UDC busy | `musb_g_ep0_dequeue()` returned `-EINVAL` while an `ep0` ioctl was blocked | Replug or reset the host USB port, or reboot the board to release the UDC |
| `Busy` / `busy` on a CLI command | Another client (for example, `apply --hold` or `shell`) holds the controller slot | Close the first session or use `--keep-attached` for separate one-shot commands |
| `systemd` fails with `status=226/NAMESPACE` | `/etc/fake-usbd/profiles` does not exist while `ReadOnlyPaths=/etc/fake-usbd/profiles` is set | Create it with `sudo install -d -m 0755 /etc/fake-usbd/profiles` or rerun `deploy/setup-board.sh` |
| HTTP `403` from browser client | Unauthenticated daemon rejects upgrades carrying an `Origin` header | Configure `FAKE_USBD_TOKEN` on the daemon and send it in `hello` (see [Security Policy](protocol.md#2-security-authentication-and-origin-policy)) |

## Appendix A: Manual Setup (Without `setup-board.sh`)

### Disable Stock Armbian USB Gadget Services

Armbian images often enable a default USB serial or Ethernet gadget (`g_serial`, `g_ether`, `getty@ttyGS0.service`, or a `configfs` gadget) that already claims the UDC. Inspect active and installed units and modules (`On Orange Pi One`):

```sh
ls /sys/class/udc/
cat /sys/class/udc/*/uevent
lsmod | grep -E 'g_|libcomposite|usb_f_|raw_gadget'
systemctl list-units --type=service '*gadget*' '*usb*' '*ttyGS*'
systemctl list-unit-files '*gadget*' '*usb*' '*ttyGS*'
```

Disable conflicting services and remove auto-loaded gadget modules (skip anything you rely on for console or SSH access; `On Orange Pi One`):

```sh
sudo systemctl disable --now getty@ttyGS0.service 2>/dev/null || true
sudo systemctl disable --now usb-gadget.service 2>/dev/null || true
sudo modprobe -r g_serial g_ether g_mass_storage g_multi 2>/dev/null || true
```

If a `configfs` gadget exists under `/sys/kernel/config/usb_gadget/`, unbind it by clearing its `UDC` file (`echo "" | sudo tee /sys/kernel/config/usb_gadget/<name>/UDC`). Only one gadget driver can bind the UDC at a time.

### Enable OTG Peripheral Mode in the Device Tree

The Allwinner H3 `usb_otg` controller (`usb@1c19000`) must run with `dr_mode = "peripheral"` (recommended) or `dr_mode = "otg"`. Inspect the active setting (`On Orange Pi One`):

```sh
find /proc/device-tree -name dr_mode -exec sh -c 'echo -n "$1: "; tr -d "\0" < "$1"; echo' _ {} \;
```

Apply [deploy/overlays/sun8i-h3-usb-peripheral.dts](../deploy/overlays/sun8i-h3-usb-peripheral.dts). Setting `dr_mode = "peripheral"` alone is insufficient on `sun8i-h3-orangepi-one.dtb`: `ehci0` (`/soc/usb@1c1a000`) and `ohci0` (`/soc/usb@1c1a400`) share `phy0` with `musb` and force host mode at boot (`USB-HOST=1` on `extcon0`, `usb0-vbus` enabled). The overlay sets `dr_mode = "peripheral"` and disables `ehci0` and `ohci0` while keeping `ehci1` (`1c1b000`) and `ohci1` (`1c1b400`) active for the full-size USB-A port.

Verify the node paths from `find` above (older DTBs occasionally use `/soc/usb@01c19000`), then install and reboot (`On Orange Pi One`):

```sh
sudo armbian-add-overlay /tmp/fake-usbd-stage/deploy/overlays/sun8i-h3-usb-peripheral.dts
sudo reboot
```

### Kernel Prerequisite (`CONFIG_USB_RAW_GADGET`)

`CONFIG_USB_RAW_GADGET` entered mainline Linux in `5.7`. Check the running kernel (`On Orange Pi One`):

```sh
uname -r
grep CONFIG_USB_RAW_GADGET /boot/config-$(uname -r) 2>/dev/null || zgrep CONFIG_USB_RAW_GADGET /proc/config.gz
```

If set to `m`, load and persist it (`On Orange Pi One`):

```sh
sudo modprobe raw_gadget
echo raw_gadget | sudo tee /etc/modules-load.d/raw-gadget.conf
ls -l /dev/raw-gadget
```

On kernels older than `5.7`, build the out-of-tree module from `https://github.com/xairy/raw-gadget` against matching kernel headers and the exact branch for your kernel series, install `raw_gadget.ko`, and run `sudo depmod -a && sudo modprobe raw_gadget`.

### Install Binaries, User, and `udev` Rule

Install the binaries and verify architecture and dynamic libraries (`On Orange Pi One`):

```sh
sudo install -m 0755 /tmp/fake-usbd-stage/fake-usbd /usr/local/bin/fake-usbd
sudo install -m 0755 /tmp/fake-usbd-stage/fake-usbd-cli /usr/local/bin/fake-usbd-cli
file /usr/local/bin/fake-usbd
ldd /usr/local/bin/fake-usbd
```

Create the dedicated non-root user and install [deploy/udev/99-raw-gadget.rules](../deploy/udev/99-raw-gadget.rules) (`On Orange Pi One`):

```sh
sudo groupadd --system fakeusbd
sudo useradd --system --gid fakeusbd --no-create-home --shell /usr/sbin/nologin fakeusbd
sudo install -m 0644 /tmp/fake-usbd-stage/deploy/udev/99-raw-gadget.rules /etc/udev/rules.d/99-raw-gadget.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=misc --sysname-match=raw-gadget
sudo udevadm settle --timeout=10
ls -l /dev/raw-gadget
# Expected: crw-rw---- 1 root fakeusbd ... /dev/raw-gadget
```

Verify non-root UDC discovery using a non-colliding port (or stop `fake-usbd.service` first; `On Orange Pi One`):

```sh
sudo -u fakeusbd /usr/local/bin/fake-usbd --listen 127.0.0.1:18080 &
PID=$!
sleep 1
/usr/local/bin/fake-usbd-cli --url ws://127.0.0.1:18080 list-udcs
sudo kill "$PID"
wait "$PID" 2>/dev/null || true
```

### Create `/etc/fake-usbd/env` Safely

Store `FAKE_USBD_TOKEN` in a root-owned mode-`0600` `EnvironmentFile` rather than passing `--auth-token` in `ExecStart=` (see [Security, Authentication, and `Origin` Policy](protocol.md#2-security-authentication-and-origin-policy)). Guard against accidentally overwriting and rotating an existing token (`On Orange Pi One`):

```sh
sudo install -d -m 0755 /etc/fake-usbd /etc/fake-usbd/profiles
sudo install -m 0644 /tmp/fake-usbd-stage/profiles/*.json /etc/fake-usbd/profiles/
if [ ! -f /etc/fake-usbd/env ]; then
    sudo sh -c 'umask 0077; printf "FAKE_USBD_LISTEN=0.0.0.0:8080\nFAKE_USBD_TOKEN=%s\n" "$(openssl rand -hex 32)" > /etc/fake-usbd/env'
fi
sudo chown root:root /etc/fake-usbd/env
sudo chmod 0600 /etc/fake-usbd/env
```

### Install Hardened `systemd` Unit

Install [deploy/systemd/fake-usbd.service](../deploy/systemd/fake-usbd.service) (`On Orange Pi One`):

```sh
sudo install -m 0644 /tmp/fake-usbd-stage/deploy/systemd/fake-usbd.service /etc/systemd/system/fake-usbd.service
sudo systemctl daemon-reload
sudo systemctl enable --now fake-usbd.service
sudo systemctl status fake-usbd.service --no-pager
sudo journalctl -u fake-usbd.service -n 50 --no-pager
```

Key unit requirements:

- Ensure `/etc/fake-usbd/profiles` exists before starting the unit, because `ReadOnlyPaths=/etc/fake-usbd/profiles` fails with `status=226/NAMESPACE` if the directory is missing.
- Keep `DevicePolicy=closed` with `DeviceAllow=/dev/raw-gadget rw`. Never enable `PrivateDevices=yes`, which hides `/dev/raw-gadget` and causes `ENOENT`.
- To attach a headless profile automatically at boot (setting `"disconnect_policy": "keep_attached"` in that profile), create a drop-in override with `sudo systemctl edit fake-usbd.service` instead of editing `/etc/systemd/system/fake-usbd.service` directly, so rerunning `deploy/setup-board.sh` preserves your override:

```ini
[Service]
ExecStart=
ExecStart=/usr/local/bin/fake-usbd --profile /etc/fake-usbd/profiles/<name>.json --attach-on-start
```

## Appendix B: Hardware and Kernel Notes

See [Hardware and Kernel Notes](hardware-notes.md) for:

- Linux `< 6.18` `PAGE_SIZE` (`4096`-byte) transfer limits, including `ep_write` chunking behavior and the unchunked `ep0_write` caveat.
- Allwinner H3 `sunxi-musb` (`musb_hdrc`) speed, endpoint, FIFO, in-kernel `EP0`, dequeue, wedge, and re-registration constraints.
- Optional C ABI verification using `tools/check_raw_gadget_abi.c` when porting to a new architecture or kernel series.
