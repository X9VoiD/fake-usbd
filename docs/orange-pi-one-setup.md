# Orange Pi One Setup Guide

Configure an Orange Pi One (Allwinner H3, `armv7l`) running Armbian Trixie to expose `/dev/raw-gadget` over its micro-USB OTG port and run `fake-usbd` as a hardened non-root `systemd` service.

For related reference material, see [protocol.md](protocol.md), [profile-schema.md](profile-schema.md), [cli.md](cli.md), and [hardware-notes.md](hardware-notes.md).

## 1. Hardware Wiring and Power

1. Power the board through the **5V/2A DC barrel jack**. Do not back-power it over the micro-USB OTG port.
2. Connect a **data-capable micro-USB cable** from the OTG port to the host PC under test. Charge-only cables will not enumerate.
3. Connect Ethernet or a trusted LAN interface for WebSocket control traffic.

## 2. Build and Stage

Cross-compile `fake-usbd` and `fake-usbd-cli` for `armv7-unknown-linux-gnueabihf`. Option A is recommended on Windows because standard `cross` cannot reliably bind-mount a Windows `rustc.exe` toolchain into a Linux container.

### Option A: Docker Builder (Recommended on Windows)

[docker/Dockerfile.armv7-trixie](../docker/Dockerfile.armv7-trixie) targets Armbian Trixie on `armv7l` using `rust:1-trixie`. Build the image once from the repository root:

```sh
docker build -f docker/Dockerfile.armv7-trixie -t fake-usbd-builder:armv7-trixie .
```

Cross-compile into `out/` from PowerShell on Windows:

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

### Option B: WSL2 with `arm-linux-gnueabihf-gcc`

Inside an Ubuntu or Debian WSL2 instance matching the board's `glibc` version:

```sh
sudo apt update
sudo apt install -y gcc-arm-linux-gnueabihf libc6-dev-armhf-cross
rustup target add armv7-unknown-linux-gnueabihf
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
cargo build --release --locked --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
```

Binaries are written to `target/armv7-unknown-linux-gnueabihf/release/`.

### Option C: `Cross.toml` in a Linux Environment

Create a `Cross.toml` at the repository root pointing to a Rust 1.88+ cross-compilation image such as the one from Option A:

```toml
[target.armv7-unknown-linux-gnueabihf]
image = "fake-usbd-builder:armv7-trixie"
```

Run `cross`:

```sh
cross build --release --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
```

Binaries are written to `target/armv7-unknown-linux-gnueabihf/release/`.

### Copy to the Board

Copy both binaries, `profiles/`, and `deploy/` into `/tmp/fake-usbd-stage/`. Replace `out` with `target/armv7-unknown-linux-gnueabihf/release` if you built with Option B or C.

```sh
ssh orangepi@<board-ip> "mkdir -p /tmp/fake-usbd-stage"
scp out/fake-usbd out/fake-usbd-cli orangepi@<board-ip>:/tmp/fake-usbd-stage/
scp -r profiles deploy orangepi@<board-ip>:/tmp/fake-usbd-stage/
```

### Staging Layout

[deploy/setup-board.sh](../deploy/setup-board.sh) accepts two layouts:

- **Repository layout**, created by the commands above: `fake-usbd`, `fake-usbd-cli`, `profiles/*.json`, and `deploy/{setup-board.sh,overlays/sun8i-h3-usb-peripheral.dts,udev/99-raw-gadget.rules,systemd/fake-usbd.service}`.
- **Flat layout**: a single directory holding `fake-usbd`, `fake-usbd-cli`, `setup-board.sh`, `profiles/*.json`, `99-raw-gadget.rules`, `fake-usbd.service`, and `sun8i-h3-usb-peripheral.dts`.

## 3. Run `deploy/setup-board.sh` (Recommended)

Run the idempotent installer on the board:

```sh
sudo sh /tmp/fake-usbd-stage/deploy/setup-board.sh --bin-dir /tmp/fake-usbd-stage
```

Pass `--skip-overlay` on non-Allwinner H3 boards or when managing device tree overlays separately.

What the script handles:

- Installs `fake-usbd` and `fake-usbd-cli` to `/usr/local/bin/` and profiles to `/etc/fake-usbd/profiles/`.
- Creates the `fakeusbd` system group and login-disabled user if absent.
- Checks `CONFIG_USB_RAW_GADGET`, persists and loads `raw_gadget` when built as a module, installs [99-raw-gadget.rules](../deploy/udev/99-raw-gadget.rules), and verifies `/dev/raw-gadget` is `root:fakeusbd` with mode 0660.
- Atomically creates `/etc/fake-usbd/env` (mode 0600, `root:root`, `FAKE_USBD_LISTEN=0.0.0.0:8080`, random 64-hex `FAKE_USBD_TOKEN`), or repairs permissions and checks for missing keys if the file exists.
- Applies [sun8i-h3-usb-peripheral.dts](../deploy/overlays/sun8i-h3-usb-peripheral.dts) via `armbian-add-overlay` when not already active or staged.
- Installs, enables, and restarts [fake-usbd.service](../deploy/systemd/fake-usbd.service), printing status and recent logs on failure.
- Warns if conflicting stock USB gadget services, modules, or `configfs` bindings are active, or if no usable UDC appears once no reboot is pending.

What remains manual:

- Physical wiring and power from Section 1.
- Disabling any conflicting stock gadget service or module flagged by the script. It does not auto-disable them so USB serial or Ethernet console access stays intact. See [Disable Stock Armbian USB Gadget Services](#disable-stock-armbian-usb-gadget-services).
- Rebooting after a newly applied or updated overlay.
- Building an out-of-tree `raw_gadget` module on Linux older than 5.7, and running host-side enumeration tests.

### Reboot and Post-Reboot Verification

If the script requests a reboot, run `sudo reboot` on the board. Afterward, verify device tree mode, `extcon0`, `usb0-vbus`, and `/sys/class/udc/`:

```sh
tr -d '\0' < /proc/device-tree/soc/usb@1c19000/dr_mode; echo
cat /sys/class/extcon/extcon0/state
sudo grep -E 'usb0-vbus|usb0_id_det' /sys/kernel/debug/gpio
cat /sys/class/udc/*/uevent
```

Expected state: `dr_mode` prints `peripheral`, `extcon0` shows `USB=1` and `USB-HOST=0`, `usb0-vbus` is disabled, and `/sys/class/udc/` lists the controller. `fake-usbd` uses `USB_UDC_NAME=` as `driver_name` and the directory basename, such as `musb-hdrc.4.auto`, as `device_name`.

Once verified, remove the staging directory on the board:

```sh
rm -rf /tmp/fake-usbd-stage
```

## 4. On-Board Verification Checklist

Read `FAKE_USBD_TOKEN` on the board:

```sh
sudo grep '^FAKE_USBD_TOKEN=' /etc/fake-usbd/env
```

Export that token on your workstation:

```sh
# Linux / macOS / WSL2
export FAKE_USBD_TOKEN="<token-from-board>"
```

```powershell
# PowerShell on Windows
$env:FAKE_USBD_TOKEN = "<token-from-board>"
```

The commands below assume your working directory is the repository root. If running directly on the board, use `/etc/fake-usbd/profiles/*.json`.

1. **UDC listing**

   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 list-udcs
   ```

2. **HID boot keyboard** with [profiles/hid-keyboard.json](../profiles/hid-keyboard.json)

   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 shell profiles/hid-keyboard.json
   ```

   - Confirm enumeration on the host PC with `lsusb -v -d 1209:0001` or `dmesg`.
   - Send a keypress with `send-ep 0x81 0000040000000000`, then release with `send-ep 0x81 0000000000000000`.
   - Toggle Num Lock or Caps Lock on the host PC and verify LED `SET_REPORT` updates buffer `leds`.
   - Unplug and replug the OTG cable to confirm recovery without `detach` or `attach`.
   - Leave the session idle over 30 seconds to verify WebSocket keepalive stability.

3. **Custom HID with Report IDs** using [profiles/hid-feature-custom.json](../profiles/hid-feature-custom.json)

   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --hold --auto-ack
   ```

   - Verify 8-byte Interrupt `IN` and `OUT` reports starting with Report ID `0x01`.
   - Verify buffered Feature Report ID 1 (`wValue = 0x0301`, initial value `0100000000000000`, `notify_on_write: true`).
   - Verify forwarded Feature Report ID 2 (`wValue = 0x0302`) reaches the client. Under `--auto-ack`, the CLI answers `GET_REPORT` for ID 2 with a 0-byte payload. Use `shell` with `ep0-data <req_id> <16-hex-chars>` to return an 8-byte report.

4. **Headless `keep_attached` mode**

   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --keep-attached
   ```

   - Trigger a USB bus reset while detached and confirm new `OUT` workers remain parked.
   - Run one-shot `send-ep` and `set-buffer` commands.
   - Reconnect with `fake-usbd-cli --url ws://<board-ip>:8080 shell --auto-ack` and verify retained `OUT` packets drain.

5. **Dynamic re-enumeration**

   - Switch from [profiles/hid-keyboard.json](../profiles/hid-keyboard.json) to [profiles/raw-minimal.json](../profiles/raw-minimal.json) via `apply` and confirm re-enumeration succeeds on your kernel. See [`musb_gadget_stop()`](hardware-notes.md#musb_gadget_stop-re-registration-caveat).
   - `raw-minimal.json` uses vendor class `0xFF` without a Microsoft OS descriptor, so Windows reporting a missing driver for `Raw Minimal Device` (`VID_1209&PID_0003`) is expected.

## 5. Troubleshooting

CLI text output prints PascalCase error names such as `UdcNotFound`. With `--json`, it prints wire `snake_case` values such as `udc_not_found`.

| Symptom (CLI / `--json`) | Likely Cause | Resolution |
| --- | --- | --- |
| `BackendError` / `backend_error`: `ioctl USB_RAW_IOCTL_RUN failed with errno 22` | Profile `speed` is below `"high"` on `musb_hdrc` | Set `"speed": "high"`. See [Speed Matrix](profile-schema.md#3-usb-speed-matrix). |
| `BackendError` / `backend_error`: `permission denied accessing raw gadget device` | Missing or unapplied `udev` rule, or wrong service group | Check `ls -l /dev/raw-gadget`, reload `udev` rules, and confirm `Group=fakeusbd`. |
| `BackendError` / `backend_error`: `raw gadget device is missing` (`ENOENT`) | `PrivateDevices=yes` in `systemd` unit, or `raw_gadget` unloaded | Remove `PrivateDevices=yes`, keep `DevicePolicy=closed` and `DeviceAllow=/dev/raw-gadget rw`, and verify `/dev/raw-gadget`. |
| `UdcNotFound` / `udc_not_found`, or empty `list-udcs` | Stock gadget active, wrong `dr_mode`, or `raw_gadget` unloaded | Check `dr_mode`, `modprobe raw_gadget`, and `/sys/class/udc/*/uevent`. |
| Host sees no device, or `extcon0` shows `USB-HOST=1` | `ehci0`/`ohci0` still active on `phy0`, or charge-only cable | Apply the overlay disabling `ehci0` and `ohci0`, reboot, and test with a data-capable cable. |
| `EndpointAllocationFailed` / `endpoint_allocation_failed` | Over 4 endpoint pairs or `mult > 0` on `musb_hdrc` | Fit endpoints into `ep1` through `ep4` and set `mult` to 0. See [4-Endpoint Layout](hardware-notes.md#pio-only-4-endpoint-layout-sunxi_musb_mode_cfg_4eps). |
| `BackendError` / `backend_error` on `detach` leaving UDC busy | `musb_g_ep0_dequeue()` returned `-EINVAL` while `ep0` blocked | Reset or replug the host USB port, or reboot the board. |
| `Busy` / `busy` on a CLI command | Another client holds the single controller slot | Close the other session, or use `--keep-attached` for separate one-shot commands. |
| `systemd` fails with `status=226/NAMESPACE` | `/etc/fake-usbd/profiles` is missing | Run `sudo install -d -m 0755 /etc/fake-usbd/profiles` or rerun `deploy/setup-board.sh`. |
| HTTP 403 from a browser client | Unauthenticated daemon rejects upgrades with an `Origin` header | Configure `FAKE_USBD_TOKEN` and send it in `hello`. See [Security Policy](protocol.md#2-security-authentication-and-origin-policy). |

## Appendix A: Manual Setup Without `setup-board.sh`

All commands in this appendix run on the Orange Pi One.

### Disable Stock Armbian USB Gadget Services

Armbian images often enable a stock USB serial or Ethernet gadget (`g_serial`, `g_ether`, `getty@ttyGS0.service`, or a `configfs` gadget) that claims the UDC. Inspect active units and modules:

```sh
ls /sys/class/udc/
cat /sys/class/udc/*/uevent
lsmod | grep -E 'g_|libcomposite|usb_f_|raw_gadget'
systemctl list-units --type=service '*gadget*' '*usb*' '*ttyGS*'
systemctl list-unit-files '*gadget*' '*usb*' '*ttyGS*'
```

Disable conflicting services and unload gadget modules. Skip anything you rely on for console or SSH access:

```sh
sudo systemctl disable --now getty@ttyGS0.service 2>/dev/null || true
sudo systemctl disable --now usb-gadget.service 2>/dev/null || true
sudo modprobe -r g_serial g_ether g_mass_storage g_multi 2>/dev/null || true
```

Only one gadget driver can bind the UDC at a time. To unbind a `configfs` gadget under `/sys/kernel/config/usb_gadget/`, clear its `UDC` file: `echo "" | sudo tee /sys/kernel/config/usb_gadget/<name>/UDC`.

### Enable OTG Peripheral Mode in the Device Tree

The Allwinner H3 `usb_otg` controller at `usb@1c19000` must use `dr_mode = "peripheral"` (recommended) or `"otg"`. Check the active setting:

```sh
find /proc/device-tree -name dr_mode -exec sh -c 'echo -n "$1: "; tr -d "\0" < "$1"; echo' _ {} \;
```

Setting `dr_mode = "peripheral"` alone is not enough on `sun8i-h3-orangepi-one.dtb`. Controllers `ehci0` (`/soc/usb@1c1a000`) and `ohci0` (`/soc/usb@1c1a400`) share `phy0` with `musb` and force host mode at boot.

[sun8i-h3-usb-peripheral.dts](../deploy/overlays/sun8i-h3-usb-peripheral.dts) sets `dr_mode = "peripheral"` and disables `ehci0` and `ohci0`, leaving `ehci1` (`/soc/usb@1c1b000`) and `ohci1` (`/soc/usb@1c1b400`) active for the full-size USB-A port.

Confirm the node paths from `find` above (older DTBs sometimes use `/soc/usb@01c19000`), then apply the overlay and reboot:

```sh
sudo armbian-add-overlay /tmp/fake-usbd-stage/deploy/overlays/sun8i-h3-usb-peripheral.dts
sudo reboot
```

### Kernel Prerequisite: `CONFIG_USB_RAW_GADGET`

`CONFIG_USB_RAW_GADGET` entered mainline Linux in 5.7. Check the running kernel:

```sh
uname -r
grep CONFIG_USB_RAW_GADGET /boot/config-$(uname -r) 2>/dev/null || zgrep CONFIG_USB_RAW_GADGET /proc/config.gz
```

If set to `m`, load and persist it:

```sh
sudo modprobe raw_gadget
echo raw_gadget | sudo tee /etc/modules-load.d/raw-gadget.conf
ls -l /dev/raw-gadget
```

On kernels older than 5.7, build [xairy/raw-gadget](https://github.com/xairy/raw-gadget) from the matching branch against your kernel headers, install `raw_gadget.ko`, and run `sudo depmod -a && sudo modprobe raw_gadget`.

### Install Binaries, User, and `udev` Rule

Install binaries and check architecture and linked libraries:

```sh
sudo install -m 0755 /tmp/fake-usbd-stage/fake-usbd /usr/local/bin/fake-usbd
sudo install -m 0755 /tmp/fake-usbd-stage/fake-usbd-cli /usr/local/bin/fake-usbd-cli
file /usr/local/bin/fake-usbd
ldd /usr/local/bin/fake-usbd
```

Create the dedicated non-root user and install [99-raw-gadget.rules](../deploy/udev/99-raw-gadget.rules):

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

Verify non-root UDC discovery on a free port, or stop `fake-usbd.service` first:

```sh
sudo -u fakeusbd /usr/local/bin/fake-usbd --listen 127.0.0.1:18080 &
PID=$!
sleep 1
/usr/local/bin/fake-usbd-cli --url ws://127.0.0.1:18080 list-udcs
sudo kill "$PID"
wait "$PID" 2>/dev/null || true
```

### Create `/etc/fake-usbd/env`

Store `FAKE_USBD_TOKEN` in a root-owned mode 0600 `EnvironmentFile` instead of passing `--auth-token` in `ExecStart=`. See [Security Policy](protocol.md#2-security-authentication-and-origin-policy). The guard below avoids rotating an existing token:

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

Install and start [fake-usbd.service](../deploy/systemd/fake-usbd.service):

```sh
sudo install -m 0644 /tmp/fake-usbd-stage/deploy/systemd/fake-usbd.service /etc/systemd/system/fake-usbd.service
sudo systemctl daemon-reload
sudo systemctl enable --now fake-usbd.service
sudo systemctl status fake-usbd.service --no-pager
sudo journalctl -u fake-usbd.service -n 50 --no-pager
```

Unit requirements:

- `/etc/fake-usbd/profiles` must exist before starting because `ReadOnlyPaths=/etc/fake-usbd/profiles` fails with `status=226/NAMESPACE` otherwise.
- Keep `DevicePolicy=closed` and `DeviceAllow=/dev/raw-gadget rw`. Do not enable `PrivateDevices=yes`, which hides `/dev/raw-gadget` and triggers `ENOENT`.
- To attach a headless profile at boot with `"disconnect_policy": "keep_attached"`, add a drop-in override via `sudo systemctl edit fake-usbd.service` so rerunning `deploy/setup-board.sh` preserves it:

```ini
[Service]
ExecStart=
ExecStart=/usr/local/bin/fake-usbd --profile /etc/fake-usbd/profiles/<name>.json --attach-on-start
```
