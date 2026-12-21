# Orange Pi One Setup Guide (`fake-usbd`)

This guide configures an Orange Pi One (Allwinner H3, `armv7l`) running Armbian to expose `/dev/raw-gadget` over its micro-USB OTG port and run `fake-usbd` as a hardened non-root `systemd` service.

## 1. Hardware Wiring and Power

1. Power the Orange Pi One through the **5V/2A DC barrel jack**. Do not rely on back-powering the board over the micro-USB OTG port.
2. Connect a **data-capable micro-USB cable** (not a charge-only cable) from the Orange Pi One's micro-USB OTG port to the host PC under test.
3. Connect Ethernet (or a trusted LAN interface) for WebSocket control traffic.

## 2. Disable Stock Armbian USB Gadget Services

Armbian images often enable a default USB serial or Ethernet gadget (`g_serial`, `g_ether`, `getty@ttyGS0.service`, or a `configfs` gadget) that already claims the UDC. Check and disable anything bound to it:

```sh
ls /sys/class/udc/
cat /sys/class/udc/*/uevent
lsmod | grep -E 'g_|libcomposite|usb_f_|raw_gadget'
systemctl list-units --type=service '*gadget*' '*usb*' '*ttyGS*'
```

Disable conflicting services and remove auto-loaded gadget modules (adjust unit names to match what your image enables):

```sh
sudo systemctl disable --now getty@ttyGS0.service 2>/dev/null || true
sudo systemctl disable --now usb-gadget.service 2>/dev/null || true
sudo modprobe -r g_serial g_ether g_mass_storage 2>/dev/null || true
```

If a `configfs` gadget exists under `/sys/kernel/config/usb_gadget/`, unbind it by clearing its `UDC` file (`echo "" | sudo tee /sys/kernel/config/usb_gadget/<name>/UDC`). Only one gadget driver can bind the UDC at a time.

## 3. Enable OTG Peripheral Mode in the Device Tree

The Allwinner H3 `usb_otg` controller (`usb@1c19000`) must run with `dr_mode = "peripheral"` (recommended for dedicated device emulation) or `dr_mode = "otg"` (requires the OTG ID pin to select device mode).

Inspect the active setting:

```sh
find /proc/device-tree -name dr_mode -exec sh -c 'echo -n "$1: "; tr -d "\0" < "$1"; echo' _ {} \;
```

If `usb@1c19000` is set to `host`, `otg`, or missing, apply the overlay in `deploy/overlays/sun8i-h3-usb-peripheral.dts`:

```dts
/dts-v1/;
/plugin/;

/ {
    compatible = "allwinner,sun8i-h3";

    fragment@0 {
        target-path = "/soc/usb@1c19000";
        __overlay__ {
            dr_mode = "peripheral";
        };
    };

    fragment@1 {
        target-path = "/soc/usb@1c1a000";
        __overlay__ {
            status = "disabled";
        };
    };

    fragment@2 {
        target-path = "/soc/usb@1c1a400";
        __overlay__ {
            status = "disabled";
        };
    };
};
```

On `sun8i-h3-orangepi-one.dtb`, setting `dr_mode = "peripheral"` on `/soc/usb@1c19000` alone is not sufficient: both `/soc/usb@1c1a000` (`ehci0`) and `/soc/usb@1c1a400` (`ohci0`) share `phy0` with `musb`. At boot they force `phy0` into host mode (logging `Changing dr_mode to 1`, reporting `USB-HOST=1` on `extcon0`, and keeping `usb0-vbus` enabled). `fragment@1` and `fragment@2` disable `ehci0` and `ohci0` while leaving `ehci1` (`1c1b000`) and `ohci1` (`1c1b400`) enabled for the full-size USB-A host port.

Verify the node paths from the `find` output above (older or newer DTBs occasionally place them under `/soc/usb@01c19000`), then install and reboot:

```sh
sudo armbian-add-overlay deploy/overlays/sun8i-h3-usb-peripheral.dts
sudo reboot
```

After reboot, verify `dr_mode`, `extcon0`, `usb0-vbus`, and `/sys/class/udc/`:

```sh
tr -d '\0' < /proc/device-tree/soc/usb@1c19000/dr_mode; echo
cat /sys/class/extcon/extcon0/state
sudo grep -E 'usb0-vbus|usb0_id_det' /sys/kernel/debug/gpio
cat /sys/class/udc/*/uevent
```

Expected state: `dr_mode` reports `peripheral`, `extcon0` shows `USB=1` and `USB-HOST=0`, `usb0-vbus` is disabled, and `/sys/class/udc/` lists the controller. `fake-usbd` reads `USB_UDC_NAME=` from `/sys/class/udc/<dev>/uevent` as `driver_name` and uses the directory basename `<dev>` (for example, `musb-hdrc.4.auto`) as `device_name`.

## 4. Kernel Prerequisites (`CONFIG_USB_RAW_GADGET`)

### Built-in Module (Linux >= 5.7)

`CONFIG_USB_RAW_GADGET` entered mainline Linux in `5.7`. Check the running kernel:

```sh
uname -r
grep CONFIG_USB_RAW_GADGET /boot/config-$(uname -r) 2>/dev/null || zgrep CONFIG_USB_RAW_GADGET /proc/config.gz
```

If set to `m`, load it now and persist it across reboots:

```sh
sudo modprobe raw_gadget
echo raw_gadget | sudo tee /etc/modules-load.d/raw-gadget.conf
ls -l /dev/raw-gadget
```

### Out-of-Tree Build (Linux < 5.7)

Kernels older than `5.7` require the out-of-tree `raw_gadget` module from `https://github.com/xairy/raw-gadget`. Install matching kernel headers for `uname -r`, check out the branch matching your exact kernel series (branch mismatch causes ABI or symbol failures), compile `raw_gadget.ko`, install it, and run `depmod -a && modprobe raw_gadget`.

### Linux < 6.18 `PAGE_SIZE` Cap (`4096` Bytes)

Before Linux `6.18`, `raw_alloc_io_data()` in `raw_gadget.c` rejected any `io->length > PAGE_SIZE` (`4096` bytes on Orange Pi One) with `-EINVAL`, affecting `ep_read`, `ep_write`, `ep0_read`, and `ep0_write`. `fake-usbd` handles older kernels automatically:

- `EP0` `OUT` transfers are capped at `4096` bytes (`MAX_EP0_OUT_LEN`).
- Bulk `OUT` read transfers default to the largest packet-aligned size `<= 4096` bytes.
- Endpoint `IN` writes larger than `4096` bytes try one full write first and switch to aligned `<= 4096`-byte chunks if the kernel returns `-EINVAL` (sending `ZERO` only on the final chunk).

## 5. Allwinner H3 `sunxi-musb` (`musb_hdrc`) Constraints

Keep these mainline kernel behaviors in mind when authoring profiles and debugging on Orange Pi One:

- **Minimum speed (`musb_gadget_start`)**: Mainline `drivers/usb/musb/musb_gadget.c` returns `-EINVAL` if `driver->max_speed < USB_SPEED_HIGH`. Use `"speed": "high"` in profiles (`bMaxPacketSize0: 64`, Bulk `wMaxPacketSize: 512`, HS Interrupt `bInterval` period is `2^(bInterval - 1) * 125 us`, so `7` = 8 ms, `8` = 16 ms, `10` = 64 ms).
- **PIO-only 4-endpoint layout (`sunxi_musb_mode_cfg_4eps`)**: Mainline `drivers/usb/musb/sunxi.c` is strictly PIO-only with 4 bidirectional endpoint pairs (`ep1..ep4`) and single-buffered 512 B TX / 512 B RX FIFOs. Because `hb_iso_tx` and `hb_iso_rx` are `0`, `musb_gadget_enable()` rejects any high-bandwidth Interrupt endpoint with `mult > 0` (bits `12:11` of `wMaxPacketSize`).
- **In-kernel `EP0` interception (`musb_gadget_ep0.c`)**: `SET_ADDRESS`, `GET_STATUS`, `CLEAR_FEATURE`/`SET_FEATURE(DEVICE_REMOTE_WAKEUP)`, `CLEAR_FEATURE`/`SET_FEATURE(ENDPOINT_HALT)`, and `SET_FEATURE(TEST_MODE)` are handled inside the kernel without calling `gadget_setup()`. Control rules for those requests never fire on `musb_hdrc`. Host-initiated `CLEAR_FEATURE(ENDPOINT_HALT)` also unhalts hardware silently without notifying userspace, so a worker halted via `ep_set_halt` remains parked until the client calls `ep_clear_halt` or a bus `RESET` / `SET_CONFIGURATION` arrives.
- **`musb_g_ep0_dequeue()` returns `-EINVAL`**: Mainline `musb_g_ep0_dequeue()` unconditionally returns `-EINVAL`, and `raw_process_ep0_io()` subsequently enters uninterruptible `wait_for_completion(&dev->ep0_done)`. `fake-usbd` therefore never signals `ep0` on normal bus resets. On final `detach` or daemon shutdown, it waits up to `1s` passively and then retries `interrupt_ep0()` for `250 ms` (allowing interruptible UDCs such as `dummy_hcd`, `dwc2`, or `dwc3` to unwind). If `ep0_worker` remains stuck in D-state on `musb_hdrc`, `fake-usbd` detaches the thread handle, keeps `fd` release tied to the session `Arc` drop (never leaking via `mem::forget`), and returns `backend_error` noting the UDC stays bound until a host reset or board reboot.
- **`musb_gadget_set_wedge()` and `-EAGAIN`**: `musb_gadget_set_wedge()` sets `wedged = 1` before attempting to halt the endpoint. If halting fails with `-EAGAIN`, `wedged = 1` can stay latched in the kernel until `ep_clear_halt` calls `musb_gadget_set_halt(ep, 0)`, which clears `wedged = 0`.
- **`musb_gadget_stop()` re-registration**: Upstream `musb_gadget_stop()` carries a `FIXME` regarding re-registering gadgets after unregister. Verify dynamic re-enumeration (`hid-keyboard.json` -> `raw-minimal.json`) on your exact Armbian kernel.

## 6. Verify `raw_gadget.h` C ABI on Target

Before deploying a newly cross-compiled binary onto a different kernel version or architecture, run `tools/check_raw_gadget_abi.c` on the Orange Pi One to confirm struct sizes, field offsets, bitfield positions, and `_IO*` request codes match the Rust bindings in `crates/daemon/src/backend/raw_gadget/sys.rs`.

If `gcc` and kernel headers are installed on the board, compile and run it natively:

```sh
gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o check_raw_gadget_abi
./check_raw_gadget_abi
```

If the board has no compiler or headers installed, cross-compile it with `arm-linux-gnueabihf-gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o check_raw_gadget_abi` inside the Docker builder in Section 7, copy it to the board with `scp`, and run `./check_raw_gadget_abi`.

Key expected values on upstream Linux (`armv7l`, little-endian, `<uapi/linux/usb/raw_gadget.h>`):

- `struct usb_raw_init`: `sizeof = 257` (`driver_name = 0`, `device_name = 128`, `speed = 256`, because `speed` is `__u8`), giving `USB_RAW_IOCTL_INIT = 0x41015500`.
- `struct usb_raw_event` prefix: `sizeof = 8` (`USB_RAW_IOCTL_EVENT_FETCH = 0x80085502`).
- `struct usb_raw_ep_io` prefix: `sizeof = 8` (`USB_RAW_IOCTL_EP0_WRITE = 0x40085503`, `EP0_READ = 0xc0085504`, `EP_WRITE = 0x40085507`, `EP_READ = 0xc0085508`).
- `struct usb_endpoint_descriptor`: `sizeof = 9` (`USB_RAW_IOCTL_EP_ENABLE = 0x40095505`).
- `struct usb_raw_ep_caps`: `sizeof = 4` (`type_control = 0x1`, `type_iso = 0x2`, `type_bulk = 0x4`, `type_int = 0x8`, `dir_in = 0x10`, `dir_out = 0x20`).
- `struct usb_raw_ep_limits`: `sizeof = 8`, `struct usb_raw_ep_info`: `sizeof = 32`, `struct usb_raw_eps_info`: `sizeof = 960` (`USB_RAW_IOCTL_EPS_INFO = 0x83c0550b`).
- `_IO` / `__u32` ioctls: `RUN = 0x5501`, `EP_DISABLE = 0x40045506`, `CONFIGURE = 0x5509`, `VBUS_DRAW = 0x4004550a`, `EP0_STALL = 0x550c`, `EP_SET_HALT = 0x4004550d`, `EP_CLEAR_HALT = 0x4004550e`, `EP_SET_WEDGE = 0x4004550f`.

## 7. Cross-Compiling from Windows (`armv7-unknown-linux-gnueabihf`)

Standard `cross` on Windows cannot reliably bind-mount a Windows `rustc.exe` toolchain into a Linux Docker container. Use one of the three approaches below.

### Option A: Docker Builder (`docker/Dockerfile.armv7-trixie`, Recommended on Windows)

`docker/Dockerfile.armv7-trixie` builds on `rust:1-trixie` (Debian 13 Trixie, matching Armbian Trixie `glibc 2.41` and satisfying Rust `>= 1.88` for `sha2 0.11.2+` and edition `2024`).

Build the image once from the repository root:

```sh
docker build -f docker/Dockerfile.armv7-trixie -t fake-usbd-builder:armv7-trixie .
```

Cross-compile `fake-usbd`, `fake-usbd-cli`, and `check_raw_gadget_abi` into `out/`:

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
  sh -eu -c 'cargo build --release --locked --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli && arm-linux-gnueabihf-gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o /out/check_raw_gadget_abi && cp /target/armv7-unknown-linux-gnueabihf/release/fake-usbd /target/armv7-unknown-linux-gnueabihf/release/fake-usbd-cli /out/'
```

### Option B: WSL2 with `arm-linux-gnueabihf-gcc`

Inside an Ubuntu or Debian WSL2 instance (matching the board's `glibc` version):

```sh
sudo apt update
sudo apt install -y gcc-arm-linux-gnueabihf libc6-dev-armhf-cross
rustup target add armv7-unknown-linux-gnueabihf
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
cargo build --release --locked --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
```

### Option C: `Cross.toml` with a Rust `>= 1.88` Container Image

`sha2 0.11.2+` requires Rust `>= 1.88`. Create a `Cross.toml` at the repository root pointing to a Linux container image that ships both `gcc-arm-linux-gnueabihf` and Rust `>= 1.88` (for example, the image built in Option A):

```toml
[target.armv7-unknown-linux-gnueabihf]
image = "fake-usbd-builder:armv7-trixie"
```

Then run inside a Linux environment (or Docker-backed CI runner):

```sh
cross build --release --target armv7-unknown-linux-gnueabihf -p fake-usbd -p fake-usbd-cli
```

Copy the binaries and profiles to the Orange Pi One:

```sh
scp target/armv7-unknown-linux-gnueabihf/release/fake-usbd \
    target/armv7-unknown-linux-gnueabihf/release/fake-usbd-cli \
    orangepi@<board-ip>:/tmp/
```

On the board, install them:

```sh
sudo install -m 0755 /tmp/fake-usbd /usr/local/bin/fake-usbd
sudo install -m 0755 /tmp/fake-usbd-cli /usr/local/bin/fake-usbd-cli
rm /tmp/fake-usbd /tmp/fake-usbd-cli
file /usr/local/bin/fake-usbd
ldd /usr/local/bin/fake-usbd
```

## 8. Dedicated Non-Root User and `udev` Rule

To run all setup steps in Sections 8 and 9 (plus applying the Allwinner H3 overlay from Section 3) in one idempotent pass, stage the binaries, `profiles/`, and `deploy/` files on the board and run:

```sh
sudo sh deploy/setup-board.sh --bin-dir /path/to/binaries
```

Pass `--skip-overlay` when running on a non-Allwinner H3 board or when managing device tree overlays separately. `deploy/setup-board.sh` also works from a flat staging directory containing `fake-usbd`, `fake-usbd-cli`, `profiles/`, `99-raw-gadget.rules`, `fake-usbd.service`, and `sun8i-h3-usb-peripheral.dts`.

To perform the steps manually instead, create a system user and group with no login shell:

```sh
sudo groupadd --system fakeusbd
sudo useradd --system --gid fakeusbd --no-create-home --shell /usr/sbin/nologin fakeusbd
```

Grant `/dev/raw-gadget` access only to `fakeusbd` by installing `deploy/udev/99-raw-gadget.rules` to `/etc/udev/rules.d/99-raw-gadget.rules`:

```udev
SUBSYSTEM=="misc", KERNEL=="raw-gadget", GROUP="fakeusbd", MODE="0660"
```

Reload and trigger `udev`, then verify ownership and permissions:

```sh
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=misc --sysname-match=raw-gadget
ls -l /dev/raw-gadget
# Expected: crw-rw---- 1 root fakeusbd ... /dev/raw-gadget
```

Verify non-root UDC discovery:

```sh
sudo -u fakeusbd /usr/local/bin/fake-usbd --listen 127.0.0.1:8080 &
PID=$!
sleep 1
fake-usbd-cli --url ws://127.0.0.1:8080 list-udcs
kill "$PID"
wait "$PID"
```

## 9. Hardened `systemd` Unit

Store the WebSocket authentication token in a root-owned mode-`0600` `EnvironmentFile`. `systemd` reads `EnvironmentFile=` as `root` before dropping privileges to `User=fakeusbd`, keeping `FAKE_USBD_TOKEN` out of `/proc/<pid>/cmdline` and out of unit definitions:

```sh
sudo install -d -m 0755 /etc/fake-usbd /etc/fake-usbd/profiles
sudo sh -c 'umask 0077; printf "FAKE_USBD_LISTEN=0.0.0.0:8080\nFAKE_USBD_TOKEN=%s\n" "$(openssl rand -hex 32)" > /etc/fake-usbd/env'
sudo chown root:root /etc/fake-usbd/env
sudo chmod 0600 /etc/fake-usbd/env
```

Do not pass `--auth-token` in `ExecStart=`, because command-line arguments are readable by other local users via `/proc/<pid>/cmdline`.

Install `deploy/systemd/fake-usbd.service` to `/etc/systemd/system/fake-usbd.service`:

```ini
[Unit]
Description=fake-usbd USB Raw Gadget Daemon
After=network-online.target systemd-udevd.service
Wants=network-online.target

[Service]
Type=simple
User=fakeusbd
Group=fakeusbd
EnvironmentFile=/etc/fake-usbd/env
ExecStart=/usr/local/bin/fake-usbd
Restart=on-failure
RestartSec=2

# Device access: allow only /dev/raw-gadget.
# Do NOT enable PrivateDevices=yes, which hides /dev/raw-gadget from the service.
DevicePolicy=closed
DeviceAllow=/dev/raw-gadget rw

# Additional hardening (ProtectKernelTunables keeps /sys/class/udc readable).
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictNamespaces=yes
RestrictRealtime=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
ReadOnlyPaths=/etc/fake-usbd/profiles

[Install]
WantedBy=multi-user.target
```

Warning: Never add `PrivateDevices=yes` to this unit. `PrivateDevices=yes` replaces `/dev` with a minimal virtual filesystem that omits `/dev/raw-gadget`, causing `open("/dev/raw-gadget")` to fail with `ENOENT` even when `DeviceAllow=/dev/raw-gadget rw` is set.

If you want a headless device attached at boot, add `--profile /etc/fake-usbd/profiles/<name>.json --attach-on-start` to `ExecStart=` (and set `"disconnect_policy": "keep_attached"` in that profile so it stays attached without a WebSocket controller).

Enable and start the service:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now fake-usbd.service
sudo systemctl status fake-usbd.service
sudo journalctl -u fake-usbd.service -n 50 --no-pager
```

## 10. On-Board Verification Checklist

Export `FAKE_USBD_TOKEN` on your workstation matching `/etc/fake-usbd/env`, then run:

1. **UDC listing**:
   ```sh
   fake-usbd-cli --url ws://<board-ip>:8080 list-udcs
   ```
2. **HID boot keyboard (`profiles/hid-keyboard.json`)**:
   - Run `fake-usbd-cli --url ws://<board-ip>:8080 shell profiles/hid-keyboard.json`.
   - Confirm enumeration on the host PC (`lsusb -v -d 1209:0001` or `dmesg`), send a keypress (`send-ep 0x81 0000040000000000` followed by release `send-ep 0x81 0000000000000000`), verify LED `SET_REPORT` updates `leds`, unplug and replug the OTG cable to confirm recovery without `detach`/`attach`, and leave idle longer than 30 seconds to confirm WebSocket keepalive stability.
3. **Custom HID with Report IDs (`profiles/hid-feature-custom.json`)**:
   - Run `fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --hold --auto-ack`.
   - Verify 8-byte Interrupt `IN`/`OUT` reports with leading Report ID `0x01`, static buffered Feature Report ID `1` (`wValue = 0x0301`), and live forwarded Feature Report ID `2` (`wValue = 0x0302`).
4. **Headless `keep_attached` mode**:
   - Run `fake-usbd-cli --url ws://<board-ip>:8080 apply profiles/hid-feature-custom.json --keep-attached`.
   - Trigger a USB bus reset while detached (verify newly spawned `OUT` workers remain parked), run one-shot `send-ep` and `set-buffer` commands, and reconnect with `shell --auto-ack` to verify retained packets drain cleanly.
5. **Dynamic re-enumeration**:
   - Switch from `profiles/hid-keyboard.json` to `profiles/raw-minimal.json` via `apply` and confirm host re-enumeration succeeds on your Armbian kernel (`musb_gadget_stop()` behavior).
   - Note: `raw-minimal.json` declares vendor class `0xFF` with no Windows driver or MS OS descriptor, so Windows reporting a driver-missing error after reading `Raw Minimal Device` (`VID_1209&PID_0003`) is expected.

## 11. Troubleshooting

| Symptom | Likely Cause | Resolution |
| --- | --- | --- |
| `USB_RAW_IOCTL_RUN` fails with `EINVAL` | Profile sets `speed` below `"high"` on `musb_hdrc` | Set `"speed": "high"` in the profile |
| `PermissionDenied` opening `/dev/raw-gadget` | Missing or unapplied udev rule, or service not in group `fakeusbd` | Check `ls -l /dev/raw-gadget`, reload udev rules, confirm `Group=fakeusbd` |
| `DeviceMissing` / `ENOENT` with `DeviceAllow` present | `PrivateDevices=yes` enabled in `systemd` unit | Remove `PrivateDevices=yes`; keep `DevicePolicy=closed` and `DeviceAllow=/dev/raw-gadget rw` |
| `UdcNotFound` / empty `list-udcs` | Stock gadget active, wrong `dr_mode`, or `raw_gadget` not loaded | Verify `dr_mode` overlay, `modprobe raw_gadget`, and `/sys/class/udc/*/uevent` |
| `state=not attached` / host sees no device | `ehci0`/`ohci0` keeping `phy0` in host mode, or charge-only USB cable | Confirm `extcon0` shows `USB-HOST=0` (`ehci0` and `ohci0` disabled in the overlay), and swap to a known-good data-capable micro-USB cable |
| `EndpointAllocationFailed` | More than 4 endpoint pairs or `mult > 0` on `musb_hdrc` | Reduce endpoints to fit `ep1..ep4` and set `mult = 0` |
| `backend_error` on `detach` leaving UDC busy | `musb_g_ep0_dequeue()` returned `-EINVAL` while an `ep0` ioctl was blocked | Replug/reset host USB port, or reboot the board to release the UDC |
| HTTP `403` from browser client | Unauthenticated daemon rejects upgrades with an `Origin` header | Configure `FAKE_USBD_TOKEN` on the daemon and send it in `hello` |
