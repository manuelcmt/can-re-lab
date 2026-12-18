#!/usr/bin/env python3
"""End-to-end wizard check against `can_mcp_server --simulate` over Streamable HTTP MCP.

Usage: cargo run -p can_mcp_server -- --simulate &  python3 scripts/e2e_sim.py
"""
import json
import sys
import threading
import time
import urllib.request

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:8765"
_id = 0


def post(path, body):
    req = urllib.request.Request(BASE + path, json.dumps(body).encode(), {"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=90) as r:
        raw = r.read()
        return json.loads(raw) if raw else None


def rpc(method, params=None):
    global _id
    _id += 1
    resp = post("/mcp", {"jsonrpc": "2.0", "id": _id, "method": method, "params": params or {}})
    assert "error" not in resp, resp
    return resp["result"]


def tool(tool_name, **args):
    res = rpc("tools/call", {"name": tool_name, "arguments": args})
    assert not res["isError"], res["content"][0]["text"]
    return res.get("structuredContent") or res["content"][0]["text"]


def act(controls, during, name, delay=0.5, duration=3):
    """Runs capture_action_diff while applying `controls` shortly after the window opens."""
    out = {}
    t = threading.Thread(target=lambda: out.setdefault("r", tool("capture_action_diff", action_name=name, duration_sec=duration)))
    t.start()
    time.sleep(delay)
    post("/sim", controls)
    time.sleep(during)
    t.join()
    post("/sim", {k: (False if isinstance(v, bool) else 0) for k, v in controls.items()})
    return out["r"]


init = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}})
print("server:", init["serverInfo"], "protocol:", init["protocolVersion"])
post("/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"})
print("tools:", [t["name"] for t in rpc("tools/list")["tools"]])
time.sleep(1)

s = tool("get_bus_summary")
print(f"summary: {s['active_ids']} ids, {s['frames_per_sec']} fps, load {s.get('bus_load_pct')}%")
for i in s["ids"]:
    print(f"  {i['id']:>11} {i['hz']:6.1f} Hz  {i['label']:<17} {i['data']}")

b = tool("capture_baseline", duration_sec=3)
print("baseline:", {k: b[k] for k in ("frames", "ids", "noisy_ids", "noise_bits")})

d = act({"brake": True}, 1.5, "brake_pedal")
top = d["changed_ids"][0]
print("brake diff top:", top["id"], "bits", [x["bit"] for x in top["bits"]], "candidates", top["candidates"])
assert top["id"] == "0x1A0" and any(x["bit"] == 12 for x in top["bits"]), d

d = act({"throttle": 60}, 2, "throttle_pedal")
print("throttle diff ids:", [(c["id"], c["candidates"]) for c in d["changed_ids"][:4]])
assert any(c["id"] == "0x204" for c in d["changed_ids"]), d

print(tool("get_bit_heatmap", can_id="0x1A0", history=2)["grid"])
r = tool("register_dbc_signal", can_id="0x1A0", name="BrakePedalPressed", start_bit=12, length=1, factor=1, offset=0, comment="capture_action_diff brake_pedal")
print("registered:", r)
r = tool("register_dbc_signal", can_id="0x204", name="ThrottlePosition", start_bit=8, length=8, factor=0.4, offset=0, unit="%")
print("registered:", r)
bad = rpc("tools/call", {"name": "register_dbc_signal", "arguments": {"can_id": "0x1A0", "name": "Overlap", "start_bit": 10, "length": 4, "factor": 1, "offset": 0}})
assert bad["isError"], bad
print("overlap rejected:", bad["content"][0]["text"])
post("/sim", {"throttle": 50})
time.sleep(0.3)
print("decoded:", json.dumps(tool("decode_signals")))
dbc = tool("export_dbc")
print(dbc)
assert "SG_ BrakePedalPressed : 12|1@1+ (1,0) [0|1]" in dbc and "SG_ ThrottlePosition : 8|8@1+ (0.4,0)" in dbc
print("E2E OK")
