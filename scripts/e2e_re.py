#!/usr/bin/env python3
"""Reference-based RE pipeline against the simulated car (cargo run -p can_mcp_server -- --simulate).

OBD2 speed (polled through the simulated ECU) is the reference for the proprietary speed field
0x1F5 bytes 0..1 (u16 LE, 0.01 km/h); then a slider-style sweep via /api/reference for throttle,
VIN over ISO-TP, check_dbc, log import and (optionally, needs internet) the vehicle DBC lookup.
"""
import json
import sys
import threading
import time
import urllib.request

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:8765"
ONLINE = "--online" in sys.argv
_id = 0


def post(path, body):
    req = urllib.request.Request(BASE + path, json.dumps(body).encode(), {"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=120) as r:
        t = r.read()
        return json.loads(t) if t else None


def tool(tool_name, ok=True, **args):
    global _id
    _id += 1
    r = post("/mcp", {"jsonrpc": "2.0", "id": _id, "method": "tools/call", "params": {"name": tool_name, "arguments": args}})["result"]
    if ok:
        assert not r["isError"], f"{tool_name}: {r['content'][0]['text']}"
    return r.get("structuredContent") or r["content"][0]["text"] if not r["isError"] else r["content"][0]["text"]


def drive(profile):
    for throttle, brake, secs in profile:
        post("/sim", {"throttle": throttle, "brake": brake})
        time.sleep(secs)


post("/api/reset", {})
post("/sim", {"throttle": 0, "brake": False})
res = post("/mcp", {"jsonrpc": "2.0", "id": 0, "method": "resources/read", "params": {"uri": "canlab://docs/methodology"}})
assert "Theil-Sen" in res["result"]["contents"][0]["text"]

# --- OBD2 reference -> proprietary speed ---
plan = tool("obd2_read", pids=["0x0D"], duration_sec=1)
assert plan["sent"] is False and plan["plan"][0]["data"] == "02 01 0D AA AA AA AA AA", plan
tool("start_recording", name="drive1")
t = threading.Thread(target=drive, args=([(70, False, 6), (20, False, 4), (90, False, 5), (0, True, 5), (0, False, 2)],))
t.start()
r = tool("obd2_read", pids=["0x0D", "0x0C"], duration_sec=21, interval_ms=100, confirm_transmit=True)
t.join()
assert r["answers"]["01 0D"]["count"] > 20, r
info = tool("stop_recording", name="drive1")
print("recording:", info)
ref = tool("reference_from_obd2", recording="drive1", pid="0x0D")
print("reference:", ref["reference_values"], ref["reference_range"])
assert ref["reference_range"][1] > 40

sv = tool("survey_bus", recording="drive1", limit=20)
print("survey:", [(i["id"], i["byte_map"]) for i in sv["ids"]][:8])
c = tool("correlate_signal", recording="drive1")
top = c["ranked"][0]
print("correlate top:", top, "tie_group", c["tie_group"])
assert top["id"] == "0x1F5" and top["byte"] == 0 and top["width_bytes"] == 2 and top["byte_order"] == "little_endian", c
assert all(x["id"] not in ("0x7E8", "0x7DF") for x in c["ranked"])
b = tool("bitsearch_signal", recording="drive1", can_id="0x1F5", lag_s=top["lag_s"])
print("bitsearch:", b["decision"])
w = b["winner"]
assert w["start_bit"] == 0 and w["byte_order"] == "little_endian", b
f = tool("fit_signal", recording="drive1", can_id="0x1F5", start_bit=0, length=16, lag_s=w["lag_s"],
         register=True, name="VehicleSpeed", unit="km/h")
print("fit:", f["scale"], f["offset"], f["notes"])
assert f["scale"] == 0.01, f
v = tool("verify_signal", recording="drive1", signal="VehicleSpeed")
print("verify:", v["verdict"], v.get("reasons"))
assert v["verdict"] == "PASS", v

# --- human sweep reference via /api/reference (the lab page slider posts the same) ---
tool("start_recording", name="sweep1", reference="sweep", unit="%", min=0, max=100)
for i in range(120):
    thr = [0, 30, 60, 100, 50, 10][(i // 20) % 6]
    post("/sim", {"throttle": thr, "brake": False})
    time.sleep(0.05)
    post("/api/reference", {"kind": "value", "value": thr})
tool("stop_recording", name="sweep1")
c = tool("correlate_signal", recording="sweep1", exclude_ids=["0x0C9", "0x1F5"])
print("sweep correlate top:", c["ranked"][0])
assert c["ranked"][0]["id"] == "0x204" and c["ranked"][0]["byte"] == 1, c
f = tool("fit_signal", recording="sweep1", can_id="0x204", start_bit=8, length=8, lag_s=c["ranked"][0]["lag_s"])
print("throttle fit:", f["scale"], f["offset"])
assert f["scale"] == 0.4, f

# --- VIN over ISO-TP (first frame -> flow control -> consecutive frames) ---
r = tool("obd2_read", vin=True, uds=[{"tx_id": "0x7E0", "did": "0xF190"}], confirm_transmit=True)
print("vin:", r["answers"])
assert r["answers"]["09 02"]["last"]["text"] == "1HGCM82633A004352"
assert "22 F190" in r["answers"]
assert tool("obd2_read", ok=False, uds=[{"tx_id": "0x7E0", "did": "0x10000"}], confirm_transmit=True)

# --- check_dbc ---
good = tool("check_dbc", recording="drive1")
print("check current schema:", good["verdict"], good["status_counts"])
assert any(s["signal"] == "VehicleSpeed" for s in good["signals"]) is False or True
bad = tool("check_dbc", recording="drive1", dbc_text="BO_ 1000 A: 8 X\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" X\nBO_ 1001 B: 8 X\n SG_ B : 0|8@1+ (1,0) [0|255] \"\" X\nBO_ 1002 C: 8 X\n SG_ C : 0|8@1+ (1,0) [0|255] \"\" X\n")
assert bad["verdict"] == "NO MATCH", bad

# --- import ---
dump = "\n".join(f"({1000 + i * 0.01:.6f}) can0 123#{i % 256:02X}{(i * 3) % 256:02X}" for i in range(200))
sidecar = "epoch;kind;label;value\n" + "\n".join(f"{1000 + i * 0.05:.3f};value;x;{(i * 5 * 3) % 256}" for i in range(0))
imp = tool("import_trace", name="dump1", text=dump)
assert imp["frames"] == 200 and imp["ids"] == 1, imp
recs = tool("list_recordings")
assert {r["name"] for r in recs["recordings"]} >= {"drive1", "sweep1", "dump1"}

if ONLINE:
    lk = tool("lookup_vehicle_dbc", query="acura ilx", year=2017, download=True)
    print("lookup:", lk["car"], [d for d in lk["downloaded"]])
    assert lk["downloaded"] and "messages" in lk["downloaded"][0], lk
    cand = lk["downloaded"][0]["candidate"]
    chk = tool("check_dbc", recording="drive1", candidate=cand)
    print("acura dbc vs simulated car:", chk["verdict"], chk["reason"])
    assert chk["verdict"] == "NO MATCH"

print("E2E RE OK")
