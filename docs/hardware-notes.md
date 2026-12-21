# Hardware, Kernel, and ABI Notes

This reference collects Linux kernel transfer limits, Allwinner H3 `sunxi-musb` (`musb_hdrc`) controller constraints, and an optional C ABI porting appendix for `fake-usbd`. For board bring-up and deployment, see [orange-pi-one-setup.md](orange-pi-one-setup.md). For wire messages, binary frame formats, and `EP0` routing, see [protocol.md](protocol.md).

## 1. Linux `< 6.18` `PAGE_SIZE` (`4096`-Byte) Transfer Limit

Before Linux `6.18`, `raw_alloc_io_data()` in `raw_gadget.c` rejected any `io->length > PAGE_SIZE` (`4096` bytes on Orange Pi One) with `-EINVAL`. This limit applies to `ep_read`, `ep_write`, `ep0_read`, and `ep0_write`.

The table below summarizes how `fake-usbd` handles each transfer path on kernels with that limit (see [chunking.rs](../crates/daemon/src/backend/chunking.rs) and [workers.rs](../crates/daemon/src/workers.rs)):

| Transfer Path | Handling in `fake-usbd` | Behavior Over `4096` Bytes on Linux `< 6.18` |
| --- | --- | --- |
| `EP0` `OUT` (`ep0_read`) | Capped at `4096` bytes (`MAX_EP0_OUT_LEN`). | Requests with `wLength > 4096` are stalled instead of issuing `ep0_read`. |
| `EP0` `IN` (`ep0_write`) | **Not chunked.** Sent in a single `USB_RAW_IOCTL_EP0_WRITE` call. | Fails with `-EINVAL`, triggering a best-effort pre-queue `ep0_stall()`. Keep control `IN` responses at or below `4096` bytes on pre-`6.18` kernels. |
| Bulk `OUT` (`ep_read`) | Buffer length defaults to `(4096 / eff) * eff` when `eff <= 4096`, otherwise `eff.min(65536)`. | Fits within `4096` bytes for all standard Bulk packet sizes (`8`, `16`, `32`, `64`, `512`, and `1024` bytes). |
| Interrupt `OUT` (`ep_read`) | Buffer length is `eff.min(65536)`. | High-speed USB 2.0 effective packet sizes reach at most `3072` bytes (`3 * 1024`), so standard reads stay within `4096` bytes. |
| Endpoint `IN` (`ep_write`) | Tries one unchunked write first. On `-EINVAL` for payloads `> 4096` bytes, latches `page_size_capped` for the active session and switches to packet-aligned chunks. | See chunking rules below. |

Here `eff` is the effective per-microframe packet size derived from `wMaxPacketSize`: `base * (1 + mult)`, where `base = wMaxPacketSize & 0x07FF` and `mult = (wMaxPacketSize >> 11) & 0x03`.

### Endpoint `IN` Chunking Rules (`ep_write`)

Once a write larger than `4096` bytes runs through `write_with_page_size_fallback()` in [chunking.rs](../crates/daemon/src/backend/chunking.rs):

- **First attempt is unchunked:** If `data.len() <= 4096` or `page_size_capped` is not yet latched, `fake-usbd` issues a single `USB_RAW_IOCTL_EP_WRITE` call.
- **Per-session latch on `-EINVAL` only:** If `data.len() > 4096` fails with `-EINVAL`, `page_size_capped` is latched for the rest of that attached session and the write retries in chunks. Any other error (such as disconnect) propagates directly without latching.
- **Chunk sizing:** Each chunk is `(4096 / eff) * eff` bytes. If chunking triggers when `eff == 0` or `eff > 4096`, `ep_write` returns `Unsupported`.
- **`ZERO` flag placement:** `USB_RAW_IO_FLAGS_ZERO` (zero-length packet termination) is passed only on the final chunk of the transfer.
- **Short intermediate writes and errors:**
  - If an intermediate chunk returns a nonzero short byte count (`0 < written < chunk.len()`), chunking stops immediately and returns `Ok(offset + written)`.
  - If a chunk returns `0` bytes written (zero-byte short write), chunking returns `PartialWrite` carrying cumulative `bytes_written` (`0` if the first chunk wrote `0` bytes).
  - If a chunk returns an error after earlier chunks succeeded (`offset > 0`), chunking returns `PartialWrite` carrying cumulative `bytes_written`; an error on the first chunk (`offset == 0`) returns the original error directly.
- **Failure classification:** In [workers.rs](../crates/daemon/src/workers.rs), `PartialWrite` reports `ok: false` with the cumulative `bytes_written` count and terminates queued `IN` jobs on that endpoint unless the underlying error is `Interrupted`.

## 2. Allwinner H3 `sunxi-musb` (`musb_hdrc`) Constraints

Keep these mainline Linux `musb_hdrc` behaviors in mind when authoring profiles and debugging on Orange Pi One.

### Minimum Speed (`musb_gadget_start`)

Mainline `drivers/usb/musb/musb_gadget.c` returns `-EINVAL` on `USB_RAW_IOCTL_RUN` if `driver->max_speed < USB_SPEED_HIGH`. Profiles targeting Orange Pi One must set `"speed": "high"` (`bMaxPacketSize0: 64`, Bulk `wMaxPacketSize: 512`).

High-speed Interrupt `bInterval` specifies a polling period of `2^(bInterval - 1) * 125 us`:

| `bInterval` | Polling Period |
| --- | --- |
| `1` | `125 us` (every microframe) |
| `4` | `1 ms` |
| `7` | `8 ms` |
| `8` | `16 ms` |
| `10` | `64 ms` |
| `16` | `4096 ms` |

### PIO-Only 4-Endpoint Layout (`sunxi_musb_mode_cfg_4eps`)

Mainline `drivers/usb/musb/sunxi.c` operates strictly in PIO-only mode (programmed I/O driven by the CPU, with no DMA) and exposes 4 bidirectional hardware endpoint pairs (`ep1` through `ep4`) with single-buffered `512`-byte TX and `512`-byte RX FIFOs.

Because `hb_iso_tx` and `hb_iso_rx` are `0`, `musb_gadget_enable()` rejects any high-bandwidth Interrupt endpoint with `mult > 0` (bits `12:11` of `wMaxPacketSize`). Set `mult` to `0` on `musb_hdrc` profiles.

### In-Kernel `EP0` Interception and Silent `CLEAR_FEATURE(ENDPOINT_HALT)`

`drivers/usb/musb/musb_gadget_ep0.c` handles the following standard requests inside the kernel without invoking `gadget_setup()`:

- `SET_ADDRESS`
- `GET_STATUS`
- `CLEAR_FEATURE` and `SET_FEATURE` for `DEVICE_REMOTE_WAKEUP`
- `CLEAR_FEATURE` and `SET_FEATURE` for `ENDPOINT_HALT`
- `SET_FEATURE` for `TEST_MODE`

Control rules matching those requests never fire on `musb_hdrc`.

In addition, host-initiated `CLEAR_FEATURE(ENDPOINT_HALT)` unhalts hardware silently without notifying userspace. A worker parked via `ep_set_halt` or `ep_set_wedge` remains parked until one of these occurs:

- The client clears the halt (CLI `ep-halt <ep_addr> --clear`, or wire command `ep_clear_halt`).
- The host sends `SET_INTERFACE` for that interface (which tears down and restarts its endpoint workers).
- The host sends `SET_CONFIGURATION`.
- A USB bus `RESET` arrives.

### `musb_g_ep0_dequeue()` Returns `-EINVAL`

Mainline `musb_g_ep0_dequeue()` unconditionally returns `-EINVAL`, and `raw_process_ep0_io()` subsequently blocks in uninterruptible sleep waiting for `ep0` completion. Because canceling an in-flight `ep0` transfer is ineffective on `musb_hdrc`:

- `fake-usbd` never signals `ep0` during normal USB bus resets.
- On final `detach` or daemon shutdown, `fake-usbd` waits up to `1 s` passively for `ep0` to finish, then retries interrupting it every `15 ms` for up to `250 ms` (allowing interruptible controllers such as `dummy_hcd`, `dwc2`, or `dwc3` to unwind).
- If `ep0` remains stuck in kernel uninterruptible sleep (`D` state) on `musb_hdrc`, the daemon reports `backend_error` (`BackendError` in CLI text output) warning that the UDC remains bound until a host USB reset or board reboot.

### `musb_gadget_set_wedge()` and `-EAGAIN`

`musb_gadget_set_wedge()` sets `wedged = 1` in the kernel before attempting to halt the endpoint. If halting fails with `-EAGAIN`, `fake-usbd` restores its software halted flag, yet `wedged = 1` can remain latched inside the kernel. Calling `ep_clear_halt` (CLI `ep-halt <ep_addr> --clear`) invokes `musb_gadget_set_halt(ep, 0)`, which clears `wedged = 0`.

### `musb_gadget_stop()` Re-Registration Caveat

Upstream `musb_gadget_stop()` carries a `FIXME` note regarding re-registering a gadget after unregister. Verify dynamic profile switching (for example, `hid-keyboard.json` to `raw-minimal.json`) on your exact Armbian kernel version during board bring-up.

## 3. Optional Appendix: Checking `raw_gadget.h` C ABI on New Targets

Normal Orange Pi One users on Armbian Trixie do **not** need to compile or run [check_raw_gadget_abi.c](../tools/check_raw_gadget_abi.c). The ABI values below are already verified for `armv7l` Armbian Trixie, and the utility is omitted from the default Docker build flow in [orange-pi-one-setup.md](orange-pi-one-setup.md).

Use this appendix only when porting `fake-usbd` to a different CPU architecture, endianness, or kernel series where `<uapi/linux/usb/raw_gadget.h>` layout could differ.

### What `sys.rs` Checks vs What Requires C Headers

[sys.rs](../crates/daemon/src/backend/raw_gadget/sys.rs) enforces the following at Rust compile time:

- Exact `size_of` assertions for all 8 structs: `UsbRawInit` (`257`), `UsbRawEventHeader` (`8`), `UsbRawEpIoHeader` (`8`), `UsbEndpointDescriptor` (`9`), `UsbRawEpCaps` (`4`), `UsbRawEpLimits` (`8`), `UsbRawEpInfo` (`32`), and `UsbRawEpsInfo` (`960`).
- Architecture guard restricting `_IO*` shift encoding to `x86_64`, `x86`, `arm`, `aarch64`, `riscv64`, and `riscv32`.
- Little-endian guard for `UsbRawEpCaps` bitfield extraction.

[sys.rs](../crates/daemon/src/backend/raw_gadget/sys.rs) does **not** cross-check these items against the target kernel's `<linux/usb/raw_gadget.h>` headers:

- Field offsets (`offsetof`) within each struct.
- C compiler bitfield ordering inside `struct usb_raw_ep_caps`.
- Computed numeric `_IO*` request codes.
- Header macro constants (`UDC_NAME_LENGTH_MAX`, `USB_RAW_EPS_NUM_MAX`, `USB_RAW_EP_NAME_MAX`, `USB_RAW_EP_ADDR_ANY`, `USB_RAW_IO_FLAGS_ZERO`, and `USB_RAW_EVENT_*`).

Note that [check_raw_gadget_abi.c](../tools/check_raw_gadget_abi.c) prints struct sizes, offsets, `usb_raw_ep_caps` bit masks, `USB_RAW_EPS_NUM_MAX`, `USB_RAW_EP_NAME_MAX`, `USB_RAW_EP_ADDR_ANY`, and all 16 `USB_RAW_IOCTL_*` values, then always exits `0` for manual comparison against the table below. It does not print `UDC_NAME_LENGTH_MAX` (`128`), `USB_RAW_IO_FLAGS_ZERO` (`0x0001`), or `USB_RAW_EVENT_*` (`0` through `6`), so confirm those directly in the target headers if needed.

### Building and Running `check_raw_gadget_abi`

On a target board with `gcc` and Linux headers installed (`sh`):

```sh
gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o check_raw_gadget_abi
./check_raw_gadget_abi
```

Without a compiler on the target, cross-compile inside the Docker builder image from [Dockerfile.armv7-trixie](../docker/Dockerfile.armv7-trixie):

On Linux, macOS, or WSL2 (`sh`):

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

In PowerShell on Windows:

```powershell
mkdir -Force out
docker run --rm `
  -v "${PWD}:/work:ro" `
  -v "${PWD}/out:/out" `
  -w /work `
  fake-usbd-builder:armv7-trixie `
  arm-linux-gnueabihf-gcc -Wall -Wextra -O2 tools/check_raw_gadget_abi.c -o /out/check_raw_gadget_abi
scp out/check_raw_gadget_abi orangepi@<board-ip>:/tmp/
```

Then run it on the target board (`sh`):

```sh
chmod +x /tmp/check_raw_gadget_abi
/tmp/check_raw_gadget_abi
```

### Expected Values (Upstream Linux, `armv7l`, Little-Endian)

| Item | Expected Value | Notes |
| --- | --- | --- |
| `sizeof(usb_raw_init)` | `257` | `driver_name` offset `0`, `device_name` offset `128`, `speed` offset `256` (`__u8`) |
| `sizeof(usb_raw_event)` | `8` | `type` offset `0`, `length` offset `4`, flexible `data[]` offset `8` |
| `sizeof(usb_raw_ep_io)` | `8` | `ep` offset `0`, `flags` offset `2`, `length` offset `4`, flexible `data[]` offset `8` |
| `sizeof(usb_raw_ep_caps)` | `4` | `type_control = 0x1`, `type_iso = 0x2`, `type_bulk = 0x4`, `type_int = 0x8`, `dir_in = 0x10`, `dir_out = 0x20` |
| `sizeof(usb_raw_ep_limits)` | `8` | `maxpacket_limit` offset `0`, `max_streams` offset `2`, `reserved` offset `4` |
| `sizeof(usb_raw_ep_info)` | `32` | `name` offset `0`, `addr` offset `16`, `caps` offset `20`, `limits` offset `24` |
| `sizeof(usb_raw_eps_info)` | `960` | `30 * 32` |
| `sizeof(usb_endpoint_desc)` | `9` | `struct usb_endpoint_descriptor` |
| `USB_RAW_EPS_NUM_MAX` | `30` | Array length inside `usb_raw_eps_info` |
| `USB_RAW_EP_NAME_MAX` | `16` | `name[]` length inside `usb_raw_ep_info` |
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
