# Hardware, Kernel, and ABI Notes

Linux kernel transfer limits, Allwinner H3 `sunxi-musb` (`musb_hdrc`) controller constraints, and an optional C ABI check for porting `fake-usbd` to new targets. For board setup, see [orange-pi-one-setup.md](orange-pi-one-setup.md). For wire behavior, see [protocol.md](protocol.md).

## 1. Linux < 6.18 `PAGE_SIZE` (4096-Byte) Transfer Limit

Before Linux 6.18, `raw_alloc_io_data()` in `raw_gadget.c` rejected any `io->length > PAGE_SIZE` (4096 bytes on Orange Pi One) with `-EINVAL`. This affects `ep_read`, `ep_write`, `ep0_read`, and `ep0_write`.

Let `eff` be the effective per-microframe packet size derived from `wMaxPacketSize`: `base * (1 + mult)`, where `base = wMaxPacketSize & 0x07FF` and `mult = (wMaxPacketSize >> 11) & 0x03`.

| Transfer Path | Handling in `fake-usbd` | Over 4096 Bytes on Linux < 6.18 |
| --- | --- | --- |
| `EP0` `OUT` (`ep0_read`) | Capped at 4096 bytes (`MAX_EP0_OUT_LEN`). | Requests with `wLength > 4096` are stalled instead of calling `ep0_read`. |
| `EP0` `IN` (`ep0_write`) | Not chunked. Sent in one `USB_RAW_IOCTL_EP0_WRITE` call. | Fails with `-EINVAL` and triggers a best-effort `ep0_stall()`. Keep control `IN` responses at or below 4096 bytes. |
| Bulk `OUT` (`ep_read`) | Defaults to `(4096 / eff) * eff` when `eff <= 4096`, else `eff.min(65536)`. | Fits within 4096 bytes for standard Bulk packet sizes: 8, 16, 32, 64, 512, and 1024 bytes. |
| Interrupt `OUT` (`ep_read`) | Buffer length is `eff.min(65536)`. | High-speed USB 2.0 reaches at most 3072 bytes (`3 * 1024`), staying within 4096 bytes. |
| Endpoint `IN` (`ep_write`) | Tries one unchunked write first. On `-EINVAL` over 4096 bytes, latches `page_size_capped` for the session and chunks. | See rules below. |

Implementation lives in [chunking.rs](../crates/daemon/src/backend/chunking.rs) and [workers.rs](../crates/daemon/src/workers.rs).

### Endpoint `IN` Chunking Rules

Rules for `write_with_page_size_fallback()` when sending over `ep_write`:

- **First attempt unchunked:** If `data.len() <= 4096` or `page_size_capped` is unlatched, `fake-usbd` sends a single `USB_RAW_IOCTL_EP_WRITE`.
- **Per-session latch on `-EINVAL`:** Only `-EINVAL` for payloads over 4096 bytes latches `page_size_capped` and triggers chunking. Other errors propagate directly without latching.
- **Chunk sizing:** Each chunk is `(4096 / eff) * eff` bytes. If chunking triggers when `eff == 0` or `eff > 4096`, `ep_write` returns `Unsupported`.
- **`ZERO` flag placement:** `USB_RAW_IO_FLAGS_ZERO` is set only on the final chunk.
- **Short writes and errors:**
  - A nonzero short intermediate chunk stops chunking and returns `Ok(offset + written)`.
  - A 0-byte chunk returns `PartialWrite` with cumulative `bytes_written` (0 if on the first chunk).
  - An error after earlier chunks succeeded returns `PartialWrite` with cumulative `bytes_written`. An error on the first chunk returns the original error directly.
- **Failure classification:** `PartialWrite` reports `ok: false` with cumulative `bytes_written` and stops queued `IN` jobs on that endpoint unless the underlying error is `Interrupted`.

## 2. Allwinner H3 `sunxi-musb` (`musb_hdrc`) Constraints

### Minimum Speed (`musb_gadget_start`)

Mainline `drivers/usb/musb/musb_gadget.c` returns `-EINVAL` on `USB_RAW_IOCTL_RUN` if `driver->max_speed < USB_SPEED_HIGH`. Profiles for Orange Pi One must set `"speed": "high"`, with `bMaxPacketSize0` 64 and Bulk `wMaxPacketSize` 512.

High-speed Interrupt `bInterval` encodes a polling period of `2^(bInterval - 1) * 125 us`:

| `bInterval` | Polling Period |
| --- | --- |
| 1 | 125 us (every microframe) |
| 4 | 1 ms |
| 7 | 8 ms |
| 8 | 16 ms |
| 10 | 64 ms |
| 16 | 4096 ms |

### PIO-Only 4-Endpoint Layout (`sunxi_musb_mode_cfg_4eps`)

Mainline `drivers/usb/musb/sunxi.c` uses CPU-driven PIO with no DMA. It exposes 4 bidirectional endpoint pairs (`ep1` through `ep4`), each with single-buffered 512-byte TX and RX FIFOs.

Because `hb_iso_tx` and `hb_iso_rx` are 0, `musb_gadget_enable()` rejects any high-bandwidth Interrupt endpoint with `mult > 0` in bits 12:11 of `wMaxPacketSize`. Set `mult` to 0 on `musb_hdrc` profiles.

### In-Kernel `EP0` Interception and Silent `CLEAR_FEATURE(ENDPOINT_HALT)`

`drivers/usb/musb/musb_gadget_ep0.c` handles these standard requests in the kernel without invoking `gadget_setup()`:

- `SET_ADDRESS`
- `GET_STATUS`
- `CLEAR_FEATURE` and `SET_FEATURE` for `DEVICE_REMOTE_WAKEUP`
- `CLEAR_FEATURE` and `SET_FEATURE` for `ENDPOINT_HALT`
- `SET_FEATURE` for `TEST_MODE`

Control rules matching those requests never fire on `musb_hdrc`.

Host-initiated `CLEAR_FEATURE(ENDPOINT_HALT)` also unhalts hardware silently without notifying userspace. A worker parked by `ep_set_halt` or `ep_set_wedge` remains parked until one of these happens:

- The client clears the halt via `ep-halt <ep_addr> --clear` or `ep_clear_halt`.
- The host sends `SET_INTERFACE` for that interface, restarting its endpoint workers.
- The host sends `SET_CONFIGURATION`.
- A USB bus `RESET` arrives.

### `musb_g_ep0_dequeue()` Returns `-EINVAL`

Mainline `musb_g_ep0_dequeue()` always returns `-EINVAL`, leaving `raw_process_ep0_io()` blocked in uninterruptible sleep until `ep0` completes.

- `fake-usbd` never signals `ep0` during normal USB bus resets.
- On `detach` or shutdown, it waits up to 1 s passively, then retries interrupting `ep0` every 15 ms for up to 250 ms so interruptible controllers like `dummy_hcd`, `dwc2`, or `dwc3` can unwind.
- If `ep0` stays stuck in uninterruptible sleep on `musb_hdrc`, the daemon reports `backend_error` warning that the UDC stays bound until a host USB reset or board reboot.

### `musb_gadget_set_wedge()` and `-EAGAIN`

`musb_gadget_set_wedge()` sets `wedged = 1` in the kernel before trying to halt the endpoint. If halting fails with `-EAGAIN`, `fake-usbd` restores its software flag, but `wedged = 1` can stay latched in the kernel. Calling `ep_clear_halt` (`ep-halt <ep_addr> --clear`) invokes `musb_gadget_set_halt(ep, 0)`, clearing `wedged`.

### `musb_gadget_stop()` Re-Registration Caveat

Upstream `musb_gadget_stop()` notes a `FIXME` around re-registering a gadget after unregistering. Verify dynamic profile switching, such as `hid-keyboard.json` to `raw-minimal.json`, on your Armbian kernel version during bring-up.

## 3. Optional Appendix: Verifying `raw_gadget.h` C ABI

Orange Pi One users on Armbian Trixie do not need to run [check_raw_gadget_abi.c](../tools/check_raw_gadget_abi.c). The values below are already verified for `armv7l` Armbian Trixie. Use this check only when porting to another architecture, endianness, or kernel series.

### Compile-Time Checks vs C Headers

[sys.rs](../crates/daemon/src/backend/raw_gadget/sys.rs) enforces `size_of` assertions for all 8 structs, restricts `_IO*` shift encoding to supported architectures (`x86_64`, `x86`, `arm`, `aarch64`, `riscv64`, `riscv32`), and guards `UsbRawEpCaps` for little-endian targets.

It does not cross-check field offsets (`offsetof`), C bitfield ordering inside `usb_raw_ep_caps`, numeric `_IO*` codes, or header macros against target kernel headers.

[check_raw_gadget_abi.c](../tools/check_raw_gadget_abi.c) prints struct sizes, offsets, `usb_raw_ep_caps` bit masks, `USB_RAW_EPS_NUM_MAX`, `USB_RAW_EP_NAME_MAX`, `USB_RAW_EP_ADDR_ANY`, and all 16 `USB_RAW_IOCTL_*` values, exiting 0 for manual comparison. Confirm `UDC_NAME_LENGTH_MAX` (128), `USB_RAW_IO_FLAGS_ZERO` (`0x0001`), and `USB_RAW_EVENT_*` (0 through 6) directly in the target headers if needed.

### Build and Run

On a target board with `gcc` and kernel headers:

```sh
gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o check_raw_gadget_abi
./check_raw_gadget_abi
```

Or cross-compile with the Docker image from [Dockerfile.armv7-trixie](../docker/Dockerfile.armv7-trixie). In PowerShell, use `mkdir -Force out`, `"${PWD}"`, and backtick line continuations:

```sh
mkdir -p out
docker run --rm \
  -v "$PWD:/work:ro" \
  -v "$PWD/out:/out" \
  -w /work \
  fake-usbd-builder:armv7-trixie \
  arm-linux-gnueabihf-gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o /out/check_raw_gadget_abi
scp out/check_raw_gadget_abi orangepi@<board-ip>:/tmp/
```

Run it on the target board:

```sh
chmod +x /tmp/check_raw_gadget_abi
/tmp/check_raw_gadget_abi
```

### Expected Values (Upstream Linux, `armv7l`, Little-Endian)

| Item | Expected Value | Notes |
| --- | --- | --- |
| `sizeof(usb_raw_init)` | 257 | `driver_name` 0, `device_name` 128, `speed` 256 (`__u8`) |
| `sizeof(usb_raw_event)` | 8 | `type` 0, `length` 4, flexible `data[]` 8 |
| `sizeof(usb_raw_ep_io)` | 8 | `ep` 0, `flags` 2, `length` 4, flexible `data[]` 8 |
| `sizeof(usb_raw_ep_caps)` | 4 | `type_control = 0x1`, `type_iso = 0x2`, `type_bulk = 0x4`, `type_int = 0x8`, `dir_in = 0x10`, `dir_out = 0x20` |
| `sizeof(usb_raw_ep_limits)` | 8 | `maxpacket_limit` 0, `max_streams` 2, `reserved` 4 |
| `sizeof(usb_raw_ep_info)` | 32 | `name` 0, `addr` 16, `caps` 20, `limits` 24 |
| `sizeof(usb_raw_eps_info)` | 960 | `30 * 32` |
| `sizeof(usb_endpoint_desc)` | 9 | `struct usb_endpoint_descriptor` |
| `USB_RAW_EPS_NUM_MAX` | 30 | Array length inside `usb_raw_eps_info` |
| `USB_RAW_EP_NAME_MAX` | 16 | `name[]` length inside `usb_raw_ep_info` |
| `USB_RAW_EP_ADDR_ANY` | `0xff` | Sentinel for assignable endpoint address |
| `USB_RAW_IOCTL_INIT` | `0x41015500` | `_IOW('U', 0, struct usb_raw_init)` |
| `USB_RAW_IOCTL_RUN` | `0x5501` | `_IO('U', 1)` |
| `USB_RAW_IOCTL_EVENT_FETCH` | `0x80085502` | `_IOR('U', 2, struct usb_raw_event)` |
| `USB_RAW_IOCTL_EP0_WRITE` | `0x40085503` | `_IOW('U', 3, struct usb_raw_ep_io)` |
| `USB_RAW_IOCTL_EP0_READ` | `0xc0085504` | `_IOWR('U', 4, struct usb_raw_ep_io)` |
| `USB_RAW_IOCTL_EP_ENABLE` | `0x40095505` | `_IOW('U', 5, struct usb_endpoint_descriptor)` |
| `USB_RAW_IOCTL_EP_DISABLE` | `0x40045506` | `_IOW('U', 6, __u32)` |
| `USB_RAW_IOCTL_EP_WRITE` | `0x40085507` | `_IOW('U', 7, struct usb_raw_ep_io)` |
| `USB_RAW_IOCTL_EP_READ` | `0xc0085508` | `_IOWR('U', 8, struct usb_raw_ep_io)` |
| `USB_RAW_IOCTL_CONFIGURE` | `0x5509` | `_IO('U', 9)` |
| `USB_RAW_IOCTL_VBUS_DRAW` | `0x4004550a` | `_IOW('U', 10, __u32)` |
| `USB_RAW_IOCTL_EPS_INFO` | `0x83c0550b` | `_IOR('U', 11, struct usb_raw_eps_info)` |
| `USB_RAW_IOCTL_EP0_STALL` | `0x550c` | `_IO('U', 12)` |
| `USB_RAW_IOCTL_EP_SET_HALT` | `0x4004550d` | `_IOW('U', 13, __u32)` |
| `USB_RAW_IOCTL_EP_CLEAR_HALT` | `0x4004550e` | `_IOW('U', 14, __u32)` |
| `USB_RAW_IOCTL_EP_SET_WEDGE` | `0x4004550f` | `_IOW('U', 15, __u32)` |
