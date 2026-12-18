#!/usr/bin/env python3
"""Feeds synthetic gs_host_frames over /ws (as web/bridge.js does) and checks they reach the MCP tools."""
import asyncio
import json
import struct
import sys
import urllib.request

import websockets

BASE = sys.argv[1] if len(sys.argv) > 1 else "127.0.0.1:8765"


def frame(can_id, data, ts_us, ext=False):
    cid = can_id | (0x80000000 if ext else 0)
    return struct.pack("<IIBBBB8sI", 0xFFFFFFFF, cid, len(data), 0, 0, 0, bytes(data).ljust(8, b"\0"), ts_us)


def mcp(name, **args):
    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}
    req = urllib.request.Request(f"http://{BASE}/mcp", json.dumps(body).encode(), {"Content-Type": "application/json"})
    return json.loads(urllib.request.urlopen(req).read())["result"]


async def main():
    async with websockets.connect(f"ws://{BASE}/ws") as ws:
        await ws.send(json.dumps({"type": "hello", "hw_timestamp": True, "bitrate": 500000, "mode": "listen_only", "device": "test"}))
        assert json.loads(await ws.recv())["type"] == "ready"
        buf = b"".join(frame(0x123, [i & 0xFF, 0xAA], i * 10_000) for i in range(100))
        buf += b"".join(frame(0x18DAF110, [1, 2, 3], i * 20_000, ext=True) for i in range(50))
        await ws.send(buf)
        await asyncio.sleep(0.2)
        s = mcp("get_bus_summary")["structuredContent"]
        ids = {i["id"]: i for i in s["ids"]}
        print("source:", s["source"], "ids:", {k: (v["count"], v["hz"]) for k, v in ids.items()})
        assert ids["0x123"]["count"] == 100 and abs(ids["0x123"]["hz"] - 100) < 1
        assert ids["0x18DAF110"]["count"] == 50
        assert s["source"]["bridge_clients"] == 1 and s["source"]["mode"] == "listen_only"
        await ws.send(b"\0" * 7)
        err = json.loads(await ws.recv())
        assert err["type"] == "error", err
        print("WS OK")


asyncio.run(main())
