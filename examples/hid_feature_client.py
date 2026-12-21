"""Minimal fake-usbd WebSocket client using profiles/hid-feature-custom.json.

Run from the repository root with the `websockets` package installed.

Environment variables:
    FAKE_USBD_URL   WebSocket endpoint (default: ws://127.0.0.1:8080)
    FAKE_USBD_TOKEN Optional bearer token matching daemon FAKE_USBD_TOKEN
"""

import asyncio
import json
import os
import struct
import websockets

PROTOCOL_VERSION = 1
KIND_EP_IN = 0x01
KIND_EP_OUT = 0x02
KIND_EP0_REQ = 0x03
KIND_EP0_IN = 0x04
FLAG_ZERO = 0x01
FLAG_EXPECT_REPLY = 0x02


def encode_frame(kind: int, flags: int, ep_addr: int, req_id: int, payload: bytes) -> bytes:
    return struct.pack("<BBBBI", PROTOCOL_VERSION, kind, flags, ep_addr, req_id) + payload


def derive_ep0_max_pkt(profile: dict) -> int:
    device = profile["descriptors"]["device"]
    if device["mode"] == "structured":
        mps0 = device["max_packet_size0"]
    else:
        tokens = [
            tok[2:] if tok.startswith(("0x", "0X")) else tok
            for tok in device["bytes"].split()
        ]
        raw = bytes.fromhex("".join(tokens))
        mps0 = raw[7] if len(raw) >= 8 else 64
    return 512 if profile.get("speed", "high") == "super" and mps0 == 9 else mps0


async def main() -> None:
    url = os.environ.get("FAKE_USBD_URL", "ws://127.0.0.1:8080")
    token = os.environ.get("FAKE_USBD_TOKEN")

    with open("profiles/hid-feature-custom.json", "r", encoding="utf-8") as f:
        profile = json.load(f)

    ep0_max_pkt = derive_ep0_max_pkt(profile)
    configure_req_id = 1
    resolved_endpoints: list[dict] = []

    async with websockets.connect(url) as ws:
        hello = {"type": "hello", "protocol_version": PROTOCOL_VERSION, "read_only": False}
        if token:
            hello["token"] = token
        await ws.send(json.dumps(hello))
        welcome = json.loads(await ws.recv())
        assert welcome["type"] == "welcome", welcome

        await ws.send(json.dumps({
            "type": "configure",
            "request_id": configure_req_id,
            "profile": profile,
            "attach": True,
        }))

        async for msg in ws:
            if isinstance(msg, str):
                obj = json.loads(msg)
                print("TEXT:", obj)
                if obj.get("request_id") == configure_req_id:
                    if obj.get("type") == "error":
                        raise RuntimeError(f"configure failed: {obj}")
                    if obj.get("type") == "configured" and obj.get("warnings"):
                        print("WARNINGS:", obj["warnings"])
                elif obj.get("type") == "usb_event":
                    ev = obj.get("event", {})
                    if ev.get("event") == "connect":
                        resolved_endpoints = ev.get("resolved_endpoints", [])
                    elif ev.get("event") == "set_configuration" and ev["value"] != 0:
                        cfg_val = ev["value"]
                        in_ep = next(
                            (
                                ep["ep_addr"]
                                for ep in resolved_endpoints
                                if ep["config_value"] == cfg_val
                                and ep["alt_setting"] == 0
                                and (ep["ep_addr"] & 0x80) != 0
                            ),
                            None,
                        )
                        if in_ep is not None:
                            # 8-byte HID Input report with Report ID 0x01.
                            report = bytes([0x01, 0xAA, 0, 0, 0, 0, 0, 0])
                            await ws.send(encode_frame(KIND_EP_IN, 0, in_ep, 42, report))
                continue

            ver, kind, flags, ep_addr, req_id = struct.unpack_from("<BBBBI", msg, 0)
            payload = msg[8:]
            assert ver == PROTOCOL_VERSION

            if kind == KIND_EP_OUT:
                print(f"OUT ep=0x{ep_addr:02x} data={payload.hex()}")
            elif kind == KIND_EP0_REQ:
                timeout_ms = struct.unpack_from("<I", payload, 0)[0]
                bm_req, b_req, w_val, w_idx, w_len = struct.unpack_from("<BBHHH", payload, 4)
                out_data = payload[12:]
                expect_reply = bool(flags & FLAG_EXPECT_REPLY)
                if not expect_reply:
                    print(f"EP0 OUT notify req={req_id} wVal=0x{w_val:04x} data={out_data.hex()}")
                    continue

                is_in = bool(bm_req & 0x80)
                if is_in and w_len > 0:
                    # Feature Report ID 2: 1-byte Report ID + 7-byte payload.
                    reply = bytes([0x02, 1, 2, 3, 4, 5, 6, 7])[:w_len]
                    reply_flags = 0
                    if reply and len(reply) < w_len and len(reply) % ep0_max_pkt == 0:
                        reply_flags |= FLAG_ZERO
                    await ws.send(encode_frame(KIND_EP0_IN, reply_flags, 0, req_id, reply))
                elif w_len == 0:
                    await ws.send(json.dumps({
                        "type": "ep0_response",
                        "request_id": req_id,
                        "action": "ack",
                    }))
                else:
                    print(f"Unexpected EP0 request timeout={timeout_ms} bReq={b_req} wIdx={w_idx}")


asyncio.run(main())
