//! Simulated vehicle bus (500 kbps passenger car) for development and tests without hardware.
//! Frames are encoded as `gs_host_frame`s with hardware timestamps and fed through the same
//! ingestion path as the WebUSB bridge.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use can_captur_core::gs_usb::GsHostFrame;
use can_captur_core::CanFrame;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Controls {
    pub brake: bool,
    /// 0..100 %
    pub throttle: f64,
    /// degrees, + = left
    pub steering: f64,
    pub left_blinker: bool,
    pub right_blinker: bool,
    pub driver_door_open: bool,
}

static CONTROLS: Mutex<Controls> = Mutex::new(Controls {
    brake: false,
    throttle: 0.0,
    steering: 0.0,
    left_blinker: false,
    right_blinker: false,
    driver_door_open: false,
});

fn controls() -> Controls {
    CONTROLS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// `POST /sim` with any subset of the control fields, e.g. `{"brake": true}`.
pub async fn control(
    State(_): State<Arc<AppState>>,
    Json(patch): Json<serde_json::Value>,
) -> Json<Controls> {
    let mut c = CONTROLS.lock().unwrap_or_else(|p| p.into_inner());
    let mut v = serde_json::to_value(&*c).unwrap_or_default();
    if let (Some(obj), Some(p)) = (v.as_object_mut(), patch.as_object()) {
        for (k, val) in p {
            if obj.contains_key(k) {
                obj.insert(k.clone(), val.clone());
            }
        }
    }
    if let Ok(n) = serde_json::from_value(v) {
        *c = n;
    }
    Json(c.clone())
}

pub async fn get_state(State(_): State<Arc<AppState>>) -> Json<Controls> {
    Json(controls())
}

struct Msg {
    id: u32,
    ext: bool,
    period_ms: u64,
    next_ms: u64,
    counter: u8,
}

fn xor_checksum(d: &mut [u8; 8]) {
    d[7] = d[..7].iter().fold(0x5A, |a, b| a ^ b);
}

pub async fn run(state: Arc<AppState>) {
    state.source().simulated = true;
    let mut msgs = [
        (0x0C9, false, 10),      // engine rpm + counter/checksum
        (0x1A0, false, 20),      // brake switch + pressure
        (0x1F5, false, 50),      // vehicle speed + gear
        (0x204, false, 30),      // throttle pedal
        (0x2E4, false, 20),      // steering angle (signed, 0.1 deg)
        (0x3D1, false, 100),     // body: blinkers, doors
        (0x18FEF100, true, 100), // J1939-style cruise/vehicle speed
    ]
    .map(|(id, ext, period_ms)| Msg {
        id,
        ext,
        period_ms,
        next_ms: 0,
        counter: 0,
    });
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    let mut rng: u32 = 0x1234_5678;
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut rpm = 800.0f64;
    loop {
        tick.tick().await;
        let now_ms = state.started.elapsed().as_millis() as u64;
        let c = controls();
        let target = 800.0 + c.throttle * 45.0;
        rpm += (target - rpm) * 0.05;
        let mut buf = Vec::new();
        for m in msgs.iter_mut() {
            if now_ms < m.next_ms {
                continue;
            }
            m.next_ms = now_ms + m.period_ms;
            m.counter = m.counter.wrapping_add(1);
            let mut d = [0u8; 8];
            match m.id {
                0x0C9 => {
                    let jitter = (rand() % 9) as f64 - 4.0;
                    let raw = ((rpm + jitter) * 4.0) as u16;
                    d[0] = m.counter & 0x0F;
                    d[1..3].copy_from_slice(&raw.to_le_bytes());
                    d[4] = 0x5C; // coolant
                    xor_checksum(&mut d);
                }
                0x1A0 => {
                    if c.brake {
                        d[1] |= 0x10;
                        d[2] = 120 + (rand() % 4) as u8;
                    }
                    d[6] = m.counter & 0x0F;
                    xor_checksum(&mut d);
                }
                0x1F5 => {
                    d[3] = 0x04; // gear D
                    d[0..2].copy_from_slice(&((c.throttle * 30.0) as u16).to_le_bytes());
                }
                0x204 => {
                    d[1] = (c.throttle.clamp(0.0, 100.0) * 2.5) as u8;
                    d[0] = m.counter;
                }
                0x2E4 => {
                    let raw = (c.steering * 10.0) as i16;
                    d[0..2].copy_from_slice(&raw.to_le_bytes());
                    xor_checksum(&mut d);
                }
                0x3D1 => {
                    let blink_on = (now_ms / 333).is_multiple_of(2);
                    if c.left_blinker && blink_on {
                        d[0] |= 0x01;
                    }
                    if c.right_blinker && blink_on {
                        d[0] |= 0x02;
                    }
                    if c.driver_door_open {
                        d[2] |= 0x80;
                    }
                }
                _ => {
                    d[0] = 0xFF;
                    d[5] = 0xC3;
                }
            }
            let f = CanFrame {
                timestamp_us: now_ms * 1000,
                id: m.id,
                is_extended: m.ext,
                dlc: 8,
                payload: d,
            };
            buf.extend(GsHostFrame::from_can_frame(&f, true).encode());
        }
        if !buf.is_empty() {
            state.engine().push_gs_usb_buffer(&buf, true, 0);
        }
    }
}
