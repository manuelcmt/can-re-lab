//! OBD2 (SAE J1979) mode 01/09 and UDS ReadDataByIdentifier support: request frames, ISO-TP
//! reassembly, decoding, and turning responses found in a trace into a reference series.
//! Only read services are allowed.

use std::collections::BTreeMap;

use serde::Serialize;

use super::trace::{RefKind, RefSample, Trace};
use crate::frame::{key_parts, CanFrame};

/// Read-only services: OBD2 current data (01), vehicle info (09), KWP2000 read local id (21), UDS RDBI (22).
pub const ALLOWED_SERVICES: [u8; 4] = [0x01, 0x09, 0x21, 0x22];
pub const PAD: u8 = 0xAA;
pub const OBD2_FUNCTIONAL_ID: u32 = 0x7DF;

pub struct Pid {
    pub pid: u8,
    pub name: &'static str,
    pub unit: &'static str,
    pub bytes: usize,
    pub decode: fn(&[u8]) -> f64,
}

fn ab(d: &[u8]) -> f64 {
    256.0 * d[0] as f64 + d[1] as f64
}

pub const PIDS: &[Pid] = &[
    Pid {
        pid: 0x04,
        name: "EngineLoad",
        unit: "%",
        bytes: 1,
        decode: |d| d[0] as f64 * 100.0 / 255.0,
    },
    Pid {
        pid: 0x05,
        name: "CoolantTemp",
        unit: "degC",
        bytes: 1,
        decode: |d| d[0] as f64 - 40.0,
    },
    Pid {
        pid: 0x0B,
        name: "IntakeManifoldPressure",
        unit: "kPa",
        bytes: 1,
        decode: |d| d[0] as f64,
    },
    Pid {
        pid: 0x0C,
        name: "EngineSpeed",
        unit: "rpm",
        bytes: 2,
        decode: |d| ab(d) / 4.0,
    },
    Pid {
        pid: 0x0D,
        name: "VehicleSpeed",
        unit: "km/h",
        bytes: 1,
        decode: |d| d[0] as f64,
    },
    Pid {
        pid: 0x0F,
        name: "IntakeAirTemp",
        unit: "degC",
        bytes: 1,
        decode: |d| d[0] as f64 - 40.0,
    },
    Pid {
        pid: 0x10,
        name: "MafAirFlow",
        unit: "g/s",
        bytes: 2,
        decode: |d| ab(d) / 100.0,
    },
    Pid {
        pid: 0x11,
        name: "ThrottlePosition",
        unit: "%",
        bytes: 1,
        decode: |d| d[0] as f64 * 100.0 / 255.0,
    },
    Pid {
        pid: 0x1F,
        name: "RunTimeSinceStart",
        unit: "s",
        bytes: 2,
        decode: ab,
    },
    Pid {
        pid: 0x2F,
        name: "FuelLevel",
        unit: "%",
        bytes: 1,
        decode: |d| d[0] as f64 * 100.0 / 255.0,
    },
    Pid {
        pid: 0x33,
        name: "BarometricPressure",
        unit: "kPa",
        bytes: 1,
        decode: |d| d[0] as f64,
    },
    Pid {
        pid: 0x42,
        name: "ControlModuleVoltage",
        unit: "V",
        bytes: 2,
        decode: |d| ab(d) / 1000.0,
    },
    Pid {
        pid: 0x46,
        name: "AmbientAirTemp",
        unit: "degC",
        bytes: 1,
        decode: |d| d[0] as f64 - 40.0,
    },
    Pid {
        pid: 0x49,
        name: "AcceleratorPedalD",
        unit: "%",
        bytes: 1,
        decode: |d| d[0] as f64 * 100.0 / 255.0,
    },
    Pid {
        pid: 0x5C,
        name: "EngineOilTemp",
        unit: "degC",
        bytes: 1,
        decode: |d| d[0] as f64 - 40.0,
    },
    Pid {
        pid: 0x5E,
        name: "EngineFuelRate",
        unit: "L/h",
        bytes: 2,
        decode: |d| ab(d) / 20.0,
    },
    Pid {
        pid: 0xA6,
        name: "Odometer",
        unit: "km",
        bytes: 4,
        decode: |d| (u32::from_be_bytes([d[0], d[1], d[2], d[3]])) as f64 / 10.0,
    },
];

pub fn pid_info(pid: u8) -> Option<&'static Pid> {
    PIDS.iter().find(|p| p.pid == pid)
}

/// Response IDs of the standard OBD2/UDS addressing: 0x7E8..0x7EF and 0x18DAF1xx.
pub fn is_diag_response(id: u32, ext: bool) -> bool {
    if ext {
        id & 0x1FFF_FF00 == 0x18DA_F100
    } else {
        (0x7E8..=0x7EF).contains(&id)
    }
}

/// Physical request ID that pairs with a response ID (where flow control frames go).
pub fn physical_request_id(id: u32, ext: bool) -> u32 {
    if ext {
        0x18DA_0000 | (id & 0xFF) << 8 | 0xF1
    } else {
        id - 8
    }
}

pub fn single_frame(payload: &[u8]) -> Result<[u8; 8], String> {
    if payload.is_empty() || payload.len() > 7 {
        return Err("request payload must be 1..7 bytes".into());
    }
    if !ALLOWED_SERVICES.contains(&payload[0]) {
        return Err(format!(
            "service 0x{:02X} refused: only read services 01, 09, 21 and 22 are allowed",
            payload[0]
        ));
    }
    let mut f = [PAD; 8];
    f[0] = payload.len() as u8;
    f[1..=payload.len()].copy_from_slice(payload);
    Ok(f)
}

pub fn flow_control() -> [u8; 8] {
    [0x30, 0x00, 0x00, PAD, PAD, PAD, PAD, PAD]
}

/// ISO-TP receive side for one CAN ID (classic CAN).
#[derive(Debug, Default, Clone)]
pub struct Reassembler {
    buf: Vec<u8>,
    total: Option<usize>,
    sn: u8,
    t0: u64,
}

pub enum IsoTp {
    Complete {
        t_us: u64,
        payload: Vec<u8>,
    },
    /// A first frame arrived: the tester must send a flow control frame.
    NeedFlowControl,
    Pending,
}

impl Reassembler {
    pub fn feed(&mut self, t_us: u64, d: &[u8]) -> IsoTp {
        let Some(pci) = d.first().map(|b| b >> 4) else {
            return IsoTp::Pending;
        };
        match pci {
            0 => {
                self.total = None;
                let ln = (d[0] & 0x0F) as usize;
                if ln > 0 && ln < d.len() {
                    IsoTp::Complete {
                        t_us,
                        payload: d[1..1 + ln].to_vec(),
                    }
                } else {
                    IsoTp::Pending
                }
            }
            1 if d.len() > 2 => {
                self.total = Some(((d[0] as usize & 0x0F) << 8) | d[1] as usize);
                self.buf = d[2..].to_vec();
                self.sn = 1;
                self.t0 = t_us;
                IsoTp::NeedFlowControl
            }
            2 => {
                let Some(total) = self.total else {
                    return IsoTp::Pending;
                };
                if d[0] & 0x0F != self.sn % 16 {
                    self.total = None;
                    return IsoTp::Pending;
                }
                self.sn = self.sn.wrapping_add(1);
                self.buf.extend_from_slice(&d[1..]);
                if self.buf.len() >= total {
                    self.total = None;
                    let mut p = std::mem::take(&mut self.buf);
                    p.truncate(total);
                    IsoTp::Complete {
                        t_us: self.t0,
                        payload: p,
                    }
                } else {
                    IsoTp::Pending
                }
            }
            _ => IsoTp::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Answer {
    pub request: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub raw: String,
}

/// Decodes a complete diagnostic response payload (positive responses only).
pub fn decode_response(p: &[u8]) -> Option<Answer> {
    let raw = crate::frame::hex_bytes(p);
    match p {
        [0x41, pid, data @ ..] => {
            let info = pid_info(*pid);
            Some(Answer {
                request: format!("01 {:02X}", pid),
                name: info.map_or_else(|| format!("PID_{:02X}", pid), |i| i.name.to_string()),
                value: info
                    .filter(|i| data.len() >= i.bytes)
                    .map(|i| super::stats::round_to((i.decode)(data), 4)),
                unit: info.map_or("", |i| i.unit).to_string(),
                text: None,
                raw,
            })
        }
        [0x49, 0x02, _count, vin @ ..] => Some(Answer {
            request: "09 02".into(),
            name: "VIN".into(),
            value: None,
            unit: String::new(),
            text: Some(
                vin.iter()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .map(|c| *c as char)
                    .collect(),
            ),
            raw,
        }),
        [0x49, pid, ..] => Some(Answer {
            request: format!("09 {:02X}", pid),
            name: format!("INFO_{:02X}", pid),
            value: None,
            unit: String::new(),
            text: None,
            raw,
        }),
        [0x62, hi, lo, ..] => Some(Answer {
            request: format!("22 {:02X}{:02X}", hi, lo),
            name: format!("DID_{:02X}{:02X}", hi, lo),
            value: None,
            unit: String::new(),
            text: None,
            raw,
        }),
        [0x61, id, ..] => Some(Answer {
            request: format!("21 {:02X}", id),
            name: format!("LID_{:02X}", id),
            value: None,
            unit: String::new(),
            text: None,
            raw,
        }),
        [0x7F, svc, nrc, ..] => Some(Answer {
            request: format!("{:02X}", svc),
            name: "NegativeResponse".into(),
            value: Some(*nrc as f64),
            unit: String::new(),
            text: Some(format!("NRC 0x{nrc:02X}")),
            raw,
        }),
        _ => None,
    }
}

/// Reassembles every diagnostic response in a trace (time of the first frame).
pub fn responses(trace: &Trace) -> Vec<(u64, u32, Vec<u8>)> {
    let mut asm: BTreeMap<u32, Reassembler> = BTreeMap::new();
    let mut out = vec![];
    for (t, key, data) in trace.frames() {
        let (id, ext) = key_parts(key);
        if !is_diag_response(id, ext) {
            continue;
        }
        if let IsoTp::Complete { t_us, payload } = asm.entry(key).or_default().feed(t, data) {
            out.push((t_us, key, payload));
        }
    }
    out
}

/// OBD2 mode 01 `pid` answers in the trace as a value reference.
pub fn reference_from_pid(
    trace: &Trace,
    pid: u8,
) -> Result<(Vec<RefSample>, &'static Pid), String> {
    let info = pid_info(pid).ok_or_else(|| format!("PID 0x{pid:02X} has no built-in formula"))?;
    let samples: Vec<RefSample> = responses(trace)
        .into_iter()
        .filter_map(|(t, _, p)| match p.as_slice() {
            [0x41, q, data @ ..] if *q == pid && data.len() >= info.bytes => Some(RefSample {
                t_us: t,
                kind: RefKind::Value,
                value: (info.decode)(data),
                label: Some(info.name.to_string()),
            }),
            _ => None,
        })
        .collect();
    if samples.len() < 2 {
        return Err(format!(
            "only {} answers to OBD2 PID 0x{pid:02X} in '{}': poll it with obd2_read during the recording",
            samples.len(),
            trace.name
        ));
    }
    Ok((samples, info))
}

/// Decodes a DBC signal of message `key` over a trace into a value reference.
pub fn reference_from_signal(
    trace: &Trace,
    key: u32,
    sig: &crate::dbc::DbcSignal,
) -> Result<Vec<RefSample>, String> {
    let g = trace.group(key).ok_or_else(|| {
        format!(
            "{} is not in '{}'",
            crate::frame::format_key(key),
            trace.name
        )
    })?;
    let ex = super::field::FieldSpec::from_signal(sig)
        .extractor(g.width)
        .ok_or("signal does not fit the payload")?;
    Ok((0..g.len())
        .filter_map(|i| {
            ex.value(g.row(i)).map(|v| RefSample {
                t_us: (g.t[i] * 1e6).round() as u64,
                kind: RefKind::Value,
                value: v * sig.factor + sig.offset,
                label: Some(sig.name.clone()),
            })
        })
        .collect())
}

/// Frames for a flow control answer to a first frame received on `resp`.
pub fn flow_control_frame(resp: &CanFrame) -> CanFrame {
    CanFrame::new(
        0,
        physical_request_id(resp.id, resp.is_extended),
        resp.is_extended,
        &flow_control(),
    )
    .with_channel(resp.channel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;

    #[test]
    fn requests_and_reassembly() {
        assert_eq!(
            single_frame(&[0x01, 0x0D]).unwrap(),
            [2, 1, 0x0D, PAD, PAD, PAD, PAD, PAD]
        );
        assert!(single_frame(&[0x2E, 0xF1, 0x90]).is_err()); // write refused
        assert!(single_frame(&[0x11, 0x01]).is_err()); // ECU reset refused
        let mut r = Reassembler::default();
        let vin = b"WVWZZZ1KZAW000001";
        let mut p = vec![0x49, 0x02, 0x01];
        p.extend_from_slice(vin);
        assert!(matches!(
            r.feed(
                1,
                &[0x10, p.len() as u8, p[0], p[1], p[2], p[3], p[4], p[5]]
            ),
            IsoTp::NeedFlowControl
        ));
        assert!(matches!(
            r.feed(2, &[0x21, p[6], p[7], p[8], p[9], p[10], p[11], p[12]]),
            IsoTp::Pending
        ));
        let IsoTp::Complete { t_us, payload } =
            r.feed(3, &[0x22, p[13], p[14], p[15], p[16], p[17], p[18], p[19]])
        else {
            panic!()
        };
        assert_eq!((t_us, payload.as_slice()), (1, p.as_slice()));
        assert_eq!(
            decode_response(&payload).unwrap().text.unwrap(),
            "WVWZZZ1KZAW000001"
        );
        assert_eq!(physical_request_id(0x7E8, false), 0x7E0);
        assert_eq!(physical_request_id(0x18DA_F110, true), 0x18DA_10F1);

        let mut t = Trace::new("obd");
        for i in 0..5u64 {
            t.push(
                i * 100_000,
                key_of(0x7E8, false, 0),
                &[3, 0x41, 0x0D, 40 + i as u8, PAD, PAD, PAD, PAD],
            );
            t.push(
                i * 100_000 + 5,
                key_of(0x7E8, false, 0),
                &[4, 0x41, 0x0C, 0x1A, 0xF8, PAD, PAD, PAD],
            );
        }
        let (s, info) = reference_from_pid(&t, 0x0D).unwrap();
        assert_eq!((s.len(), s[4].value, info.unit), (5, 44.0, "km/h"));
        assert_eq!(
            decode_response(&[0x41, 0x0C, 0x1A, 0xF8]).unwrap().value,
            Some(1726.0)
        );
    }
}
