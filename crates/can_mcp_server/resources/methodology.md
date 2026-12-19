# CAN signal reverse-engineering methodology (CAN Lab)

Adapted from CSS Electronics' "CAN bus reverse engineering skills" (MIT License,
https://github.com/CSS-Electronics/can-bus-reverse-engineering-skills) and their article
"CAN bus reverse engineering with AI". Tool names refer to this MCP server.

## 1. Decide the signal type first
- **Discrete** (door, lock, gear, button): usually 1-2 bits, factor 1, offset 0.
  - Can be held: record **holds** (anchor tags per state) or use capture_baseline + capture_action_diff.
  - Truly momentary: record **events** and use correlate_signal(type="events").
- **Continuous** (speed, RPM, steering, pedal, SoC): usually 1-2 bytes, often byte-aligned. Needs a
  **reference** series and a scale/offset.

## 2. Safety
- Live vehicle: keep the adapter **listen-only** (silent). Never reverse engineer on a moving vehicle.
- Normal (ACK) mode only for a single node on a bench, or for OBD2/UDS read requests.
- obd2_read transmits: only read services 01/09/21/22, only after the user explicitly agrees
  (call it once without confirm_transmit to show the plan). Parked, ignition on, other OBD dongles removed.

## 3. Get a reference
Every analysis compares raw data with a reference:
1. **On-bus reference (best):** OBD2 PIDs (speed 0x0D, rpm 0x0C, coolant 0x05, throttle 0x11) polled with
   obd2_read during a recording, then reference_from_obd2. Or a known DBC signal (GPS module, sister-car
   DBC) via reference_from_signal. Machine-precise, near-zero lag. The tools exclude the reference's own IDs.
2. **Human reference:** start_recording(reference="sweep") shows a slider in the lab page; the user tracks
   the real value continuously. reference="holds" shows tag buttons for steady known values.
3. **Offline:** import_trace with a webCAN CSV / candump log and an optional sidecar CSV (epoch;kind;label;value).

**Landmark steps (preferred, works in a real car):** start_recording(reference="steps", visual="steering",
steps=[{say, value, known}]). Script positions a driver can feel or see: centre (0, known), locks (known=false,
ordinal), quarter/half turns (+/-90, 180, known: spokes vertical / logo upside down); pedals: released (known),
floored (ordinal). The user confirms each position and holds 2 s; the server gets the holds with gaps for the moves,
so identification has no reaction-time drift. Identify with correlate_signal / bitsearch_signal (no ref_window_s),
calibrate with fit_signal(ref_window_s=1.5) on the known steps, verify both ways. In a real car only the rest states
(centre, released) are exact: run propose_scales(quantity=..., show=true) and let the user pick the interpretation whose
landmark readings make sense (e.g. locks +/-450 deg at x1 = steering-wheel angle, +/-45 deg at x0.1 = road-wheel
angle); register the choice from get_user_picks.

**Live ranking during a sweep:** while the slider is up, the lab page scores every field of every ID
(start bit x length 4..24 x byte order x sign, +/-3 s lag) against the slider over the last 30 s, on the
GPU (WebGPU) or in JavaScript, and shows live gauges for the best fields with a provisional scale. The user
presses "This one" on the gauge that follows the real value; get_user_picks returns it with a ready-made
confirm_chain (stop_recording -> bitsearch_signal -> fit_signal register -> verify_signal). In a wizard:
start the sweep, tell the user to watch the gauges and press "This one", poll get_user_picks, then run the
chain. A pick is a lead: the chain decides.

Two excitations: a **sweep** to identify (continuous variation makes ranking discriminating and reveals the
full field width) and **holds** to calibrate (clean anchors for scale/offset). For a discrete state, holds only.

## 4. Pipeline
1. survey_bus(recording, baseline_recording): which IDs/bytes move; counters (excluded) and checksum-like
   bytes (hint only). Do not theorize from a calm scan: the delta and the correlation decide.
2. correlate_signal: ranks (ID, byte, width, byte order) by lag-searched Spearman; ties broken by R^2.
   Several IDs tying at the top is normal (a car carries speed on several IDs): compare r2, confirm the
   best with bitsearch. correlate's #1 is a result to confirm, not to discard because of a "story".
3. bitsearch_signal(can_id, lag_s): every start bit x length x byte order x sign. Ranked by R^2, then a
   reference-free plausibility (wraps, jumps, smoothness), then parsimony (a wider read that only appends
   bits adding no fit is demoted; extra LSBs that continue the flip-rate cascade are kept).
4. fit_signal: scale first (Theil-Sen), then offset; rounds to OEM values only if the decode moves <= 1%
   of range; tidies decimals; re-fits through the rest state (speed at rest = 0). A non-round scale or a
   large anchor miss means the geometry is probably wrong: go back to bitsearch.
5. verify_signal: PASS / UNCONFIRMED. UNCONFIRMED is a stop: do not blame the reference. "Matches when
   parked but not in motion" = scrambled/partial field. Verifying on a second recording is the strongest
   check against overfitting.
6. register (fit_signal register=true or register_dbc_signal), then export_dbc.

## 5. Ready-made DBCs are leads, not results
lookup_vehicle_dbc finds DBC files for 800+ cars (CSS Electronics vehicle DBC database; files have their own
licenses, mostly CC BY-SA 4.0 or MIT). check_dbc tells whether a DBC fits this bus (IDs + lengths, and
whether its counters count: an unrelated DBC often matches 10-20% of IDs by chance, but its counters do not
count) and which signals are confirmed, other_scale, plausible, no_change or contradicted.
Many cars from ~2015 have a gateway: the OBD2 connector shows no broadcast data.

## 6. Conventions
- Bits: DBC Intel numbering, bit = byte*8 + bit_in_byte, bit 0 = LSB of byte 0.
- little_endian start_bit = LSB; big_endian (Motorola) start_bit = MSB in DBC sawtooth numbering.
- IDs: 0x1A0 (11-bit), 0x18FEF100 (29-bit); a channel suffix 0x1A0@1 selects adapter channel 1.
  The same ID on two channels is two different messages.
- Lag: positive lag_s = the reference lags the bus (human reaction time).
