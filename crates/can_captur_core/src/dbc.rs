//! Minimal DBC support: parse `BO_` / `SG_` / `CM_ SG_`, decode physical values, export valid DBC text.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::frame::{format_can_id, id_key, key_parts, CanFrame};

pub const DEFAULT_NODE: &str = "Vector__XXX";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ByteOrder {
    /// `@1`: Intel. `start_bit` is the LSB position.
    LittleEndian,
    /// `@0`: Motorola. `start_bit` is the MSB position (DBC sawtooth numbering).
    BigEndian,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DbcSignal {
    pub name: String,
    pub start_bit: u8,
    pub length: u8,
    pub byte_order: ByteOrder,
    pub is_signed: bool,
    pub factor: f64,
    pub offset: f64,
    pub min: f64,
    pub max: f64,
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiplexer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl DbcSignal {
    pub fn new(name: &str, start_bit: u8, length: u8, factor: f64, offset: f64) -> Self {
        let mut s = Self {
            name: name.to_string(),
            start_bit,
            length,
            byte_order: ByteOrder::LittleEndian,
            is_signed: false,
            factor,
            offset,
            min: 0.0,
            max: 0.0,
            unit: String::new(),
            multiplexer: None,
            comment: None,
        };
        s.set_default_range();
        s
    }

    /// Sets `[min|max]` to the physical range representable by the raw field.
    pub fn set_default_range(&mut self) {
        let len = self.length.clamp(1, 64) as i32;
        let (rmin, rmax) = if self.is_signed {
            (-(2f64.powi(len - 1)), 2f64.powi(len - 1) - 1.0)
        } else {
            (0.0, 2f64.powi(len) - 1.0)
        };
        let a = rmin * self.factor + self.offset;
        let b = rmax * self.factor + self.offset;
        self.min = a.min(b);
        self.max = a.max(b);
    }

    /// Payload bit positions (Intel numbering, 0..63) occupied by the signal, LSB first.
    pub fn bit_positions(&self) -> Result<Vec<u8>, String> {
        if self.length == 0 || self.length > 64 {
            return Err(format!("length must be 1..=64, got {}", self.length));
        }
        if self.start_bit > 63 {
            return Err(format!("start_bit must be 0..=63, got {}", self.start_bit));
        }
        match self.byte_order {
            ByteOrder::LittleEndian => {
                let end = self.start_bit as u32 + self.length as u32;
                if end > 64 {
                    return Err(format!(
                        "start_bit {} + length {} exceeds the 64-bit payload",
                        self.start_bit, self.length
                    ));
                }
                Ok((self.start_bit..end as u8).collect())
            }
            ByteOrder::BigEndian => {
                let mut out = Vec::with_capacity(self.length as usize);
                let mut bit = self.start_bit as u32;
                for i in 0..self.length {
                    if bit > 63 {
                        return Err(format!(
                            "big-endian signal at start_bit {} with length {} runs past byte 7",
                            self.start_bit, self.length
                        ));
                    }
                    out.push(bit as u8);
                    if i + 1 < self.length {
                        bit = if bit.is_multiple_of(8) {
                            bit + 15
                        } else {
                            bit - 1
                        };
                    }
                }
                out.reverse();
                Ok(out)
            }
        }
    }

    pub fn mask(&self) -> Result<u64, String> {
        Ok(self
            .bit_positions()?
            .iter()
            .fold(0u64, |m, b| m | 1u64 << b))
    }

    pub fn extract_raw(&self, payload: &[u8; 8]) -> Result<u64, String> {
        let data = u64::from_le_bytes(*payload);
        let mut raw = 0u64;
        for (i, b) in self.bit_positions()?.iter().enumerate() {
            raw |= ((data >> b) & 1) << i;
        }
        Ok(raw)
    }

    pub fn decode(&self, payload: &[u8; 8]) -> Result<f64, String> {
        let raw = self.extract_raw(payload)?;
        let v = if self.is_signed && self.length < 64 && raw >> (self.length - 1) & 1 == 1 {
            (raw | (!0u64 << self.length)) as i64 as f64
        } else if self.is_signed {
            raw as i64 as f64
        } else {
            raw as f64
        };
        Ok(v * self.factor + self.offset)
    }

    fn to_dbc_line(&self) -> String {
        let mux = self
            .multiplexer
            .as_ref()
            .map(|m| format!(" {m}"))
            .unwrap_or_default();
        format!(
            " SG_ {}{} : {}|{}@{}{} ({},{}) [{}|{}] \"{}\" {}",
            self.name,
            mux,
            self.start_bit,
            self.length,
            if self.byte_order == ByteOrder::LittleEndian {
                1
            } else {
                0
            },
            if self.is_signed { '-' } else { '+' },
            self.factor,
            self.offset,
            self.min,
            self.max,
            self.unit.replace('"', "'"),
            DEFAULT_NODE
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DbcMessage {
    pub id: u32,
    pub is_extended: bool,
    pub name: String,
    pub dlc: u8,
    pub transmitter: String,
    pub signals: Vec<DbcSignal>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DecodedSignal {
    pub name: String,
    pub value: f64,
    pub raw: u64,
    pub unit: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DbcDatabase {
    pub messages: BTreeMap<u32, DbcMessage>,
}

pub fn is_valid_identifier(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

impl DbcDatabase {
    pub fn message(&self, id: u32, is_extended: bool) -> Option<&DbcMessage> {
        self.messages.get(&id_key(id, is_extended))
    }

    pub fn signal_count(&self) -> usize {
        self.messages.values().map(|m| m.signals.len()).sum()
    }

    /// Adds (or with `replace`, overwrites by name) a signal after validating its name and bit layout.
    /// Fails if it overlaps another non-multiplexed signal of the same message.
    pub fn add_signal(
        &mut self,
        id: u32,
        is_extended: bool,
        dlc: u8,
        signal: DbcSignal,
        replace: bool,
    ) -> Result<(), String> {
        if !is_valid_identifier(&signal.name) {
            return Err(format!(
                "invalid signal name '{}': use letters, digits and '_' and do not start with a digit",
                signal.name
            ));
        }
        if !signal.factor.is_finite() || signal.factor == 0.0 || !signal.offset.is_finite() {
            return Err("factor must be finite and non-zero, offset must be finite".into());
        }
        let mask = signal.mask()?;
        let max_bit = 63 - mask.leading_zeros() as u8;
        let msg = self
            .messages
            .entry(id_key(id, is_extended))
            .or_insert_with(|| DbcMessage {
                id,
                is_extended,
                name: default_message_name(id, is_extended),
                dlc,
                transmitter: DEFAULT_NODE.into(),
                signals: vec![],
            });
        msg.dlc = msg.dlc.max(dlc).max(max_bit / 8 + 1);
        if let Some(pos) = msg.signals.iter().position(|s| s.name == signal.name) {
            if !replace {
                return Err(format!(
                    "signal '{}' already exists in {}; pass replace=true to overwrite",
                    signal.name, msg.name
                ));
            }
            msg.signals.remove(pos);
        }
        if signal.multiplexer.is_none() {
            for other in msg.signals.iter().filter(|s| s.multiplexer.is_none()) {
                if other.mask()? & mask != 0 {
                    return Err(format!(
                        "bits overlap existing signal '{}' ({}|{}) in {}",
                        other.name, other.start_bit, other.length, msg.name
                    ));
                }
            }
        }
        msg.signals.push(signal);
        msg.signals
            .sort_by_key(|s| s.mask().map(|m| m.trailing_zeros()).unwrap_or(64));
        Ok(())
    }

    pub fn remove_signal(&mut self, id: u32, is_extended: bool, name: &str) -> bool {
        let key = id_key(id, is_extended);
        let Some(msg) = self.messages.get_mut(&key) else {
            return false;
        };
        let before = msg.signals.len();
        msg.signals.retain(|s| s.name != name);
        let removed = msg.signals.len() != before;
        if msg.signals.is_empty() {
            self.messages.remove(&key);
        }
        removed
    }

    pub fn decode(&self, frame: &CanFrame) -> Vec<DecodedSignal> {
        let Some(msg) = self.messages.get(&id_key(frame.id, frame.is_extended)) else {
            return vec![];
        };
        msg.signals
            .iter()
            .filter_map(|s| {
                Some(DecodedSignal {
                    name: s.name.clone(),
                    value: s.decode(&frame.payload).ok()?,
                    raw: s.extract_raw(&frame.payload).ok()?,
                    unit: s.unit.clone(),
                })
            })
            .collect()
    }

    /// Merges messages/signals from `other`; signals in `other` replace same-named ones.
    pub fn merge(&mut self, other: DbcDatabase) {
        for (key, msg) in other.messages {
            match self.messages.get_mut(&key) {
                None => {
                    self.messages.insert(key, msg);
                }
                Some(existing) => {
                    existing.name = msg.name;
                    existing.dlc = existing.dlc.max(msg.dlc);
                    for s in msg.signals {
                        existing.signals.retain(|e| e.name != s.name);
                        existing.signals.push(s);
                    }
                }
            }
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut db = DbcDatabase::default();
        let mut current: Option<u32> = None;
        for (lineno, line) in text.lines().enumerate() {
            let t = line.trim();
            let err = |m: &str| format!("line {}: {m}: '{t}'", lineno + 1);
            if let Some(rest) = t.strip_prefix("BO_ ") {
                // BO_ <id> <name>: <dlc> <transmitter>
                let (head, tail) = rest.split_once(':').ok_or_else(|| err("missing ':'"))?;
                let mut h = head.split_whitespace();
                let raw_id: u32 = h
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| err("bad id"))?;
                let name = h.next().ok_or_else(|| err("missing name"))?.to_string();
                let mut tl = tail.split_whitespace();
                let dlc: u8 = tl
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| err("bad dlc"))?;
                let transmitter = tl.next().unwrap_or(DEFAULT_NODE).to_string();
                let is_extended = raw_id & 0x8000_0000 != 0;
                let id = raw_id & 0x1FFF_FFFF;
                if raw_id == 0xC000_0000 {
                    // VECTOR__INDEPENDENT_SIG_MSG pseudo-message
                    current = None;
                    continue;
                }
                let key = id_key(id, is_extended);
                db.messages.insert(
                    key,
                    DbcMessage {
                        id,
                        is_extended,
                        name,
                        dlc,
                        transmitter,
                        signals: vec![],
                    },
                );
                current = Some(key);
            } else if let Some(rest) = t.strip_prefix("SG_ ") {
                let Some(key) = current else { continue };
                let sig = parse_signal(rest).map_err(|m| err(&m))?;
                if let Some(msg) = db.messages.get_mut(&key) {
                    msg.signals.push(sig);
                }
            } else if let Some(rest) = t.strip_prefix("CM_ SG_ ") {
                // CM_ SG_ <id> <signal> "<comment>";
                let mut it = rest.splitn(3, ' ');
                let (Some(id), Some(name), Some(c)) = (it.next(), it.next(), it.next()) else {
                    continue;
                };
                let Ok(raw_id) = id.parse::<u32>() else {
                    continue;
                };
                let key = id_key(raw_id & 0x1FFF_FFFF, raw_id & 0x8000_0000 != 0);
                let comment = c
                    .trim()
                    .trim_end_matches(';')
                    .trim()
                    .trim_matches('"')
                    .to_string();
                if let Some(s) = db
                    .messages
                    .get_mut(&key)
                    .and_then(|m| m.signals.iter_mut().find(|s| s.name == name))
                {
                    s.comment = Some(comment);
                }
            } else if !t.is_empty() {
                current = if t.starts_with("SG_") { current } else { None };
            }
        }
        Ok(db)
    }

    pub fn to_dbc_string(&self) -> String {
        let mut out = String::from("VERSION \"\"\n\n\nNS_ :\n\tCM_\n\nBS_:\n\nBU_: ");
        out.push_str(DEFAULT_NODE);
        out.push_str("\n\n");
        for msg in self.messages.values() {
            out.push_str(&format!(
                "BO_ {} {}: {} {}\n",
                dbc_raw_id(msg.id, msg.is_extended),
                msg.name,
                msg.dlc,
                msg.transmitter
            ));
            for s in &msg.signals {
                out.push_str(&s.to_dbc_line());
                out.push('\n');
            }
            out.push('\n');
        }
        for msg in self.messages.values() {
            for s in &msg.signals {
                if let Some(c) = &s.comment {
                    out.push_str(&format!(
                        "CM_ SG_ {} {} \"{}\";\n",
                        dbc_raw_id(msg.id, msg.is_extended),
                        s.name,
                        c.replace('"', "'")
                    ));
                }
            }
        }
        out
    }

    pub fn message_keys(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.messages.keys().map(|k| key_parts(*k))
    }
}

fn dbc_raw_id(id: u32, is_extended: bool) -> u32 {
    if is_extended {
        id | 0x8000_0000
    } else {
        id
    }
}

pub fn default_message_name(id: u32, is_extended: bool) -> String {
    format!("MSG_{}", &format_can_id(id, is_extended)[2..])
}

fn parse_signal(rest: &str) -> Result<DbcSignal, String> {
    // <name> [mux] : <start>|<len>@<order><sign> (<factor>,<offset>) [<min>|<max>] "<unit>" <receivers>
    let (head, tail) = rest.split_once(':').ok_or("missing ':'")?;
    let mut h = head.split_whitespace();
    let name = h.next().ok_or("missing signal name")?.to_string();
    let multiplexer = h.next().map(str::to_string);
    let tail = tail.trim();
    let (layout, tail) = tail.split_once(' ').ok_or("missing scaling")?;
    let (start, rest) = layout.split_once('|').ok_or("bad layout")?;
    let (len, rest) = rest.split_once('@').ok_or("bad layout")?;
    let mut rc = rest.chars();
    let byte_order = match rc.next() {
        Some('1') => ByteOrder::LittleEndian,
        Some('0') => ByteOrder::BigEndian,
        _ => return Err("bad byte order".into()),
    };
    let is_signed = match rc.next() {
        Some('-') => true,
        Some('+') => false,
        _ => return Err("bad sign".into()),
    };
    let between = |s: &str, a: char, b: char| -> Option<(String, String)> {
        let i = s.find(a)?;
        let j = s[i + 1..].find(b)? + i + 1;
        Some((s[i + 1..j].to_string(), s[j + 1..].to_string()))
    };
    let (scale, tail) = between(tail, '(', ')').ok_or("missing (factor,offset)")?;
    let (range, tail) = between(&tail, '[', ']').ok_or("missing [min|max]")?;
    let (unit, _) = between(&tail, '"', '"').unwrap_or_default();
    let (f, o) = scale.split_once(',').ok_or("bad (factor,offset)")?;
    let (mn, mx) = range.split_once('|').ok_or("bad [min|max]")?;
    let num = |s: &str| {
        s.trim()
            .parse::<f64>()
            .map_err(|_| format!("bad number '{s}'"))
    };
    Ok(DbcSignal {
        name,
        start_bit: start.trim().parse().map_err(|_| "bad start bit")?,
        length: len.trim().parse().map_err(|_| "bad length")?,
        byte_order,
        is_signed,
        factor: num(f)?,
        offset: num(o)?,
        min: num(mn)?,
        max: num(mx)?,
        unit,
        multiplexer,
        comment: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"VERSION ""

BO_ 2364540158 EEC1: 8 Vector__XXX
 SG_ EngineSpeed : 24|16@1+ (0.125,0) [0|8031.875] "rpm" Vector__XXX
 SG_ Torque : 7|12@0- (0.5,-10) [-1034|1013.5] "Nm" Vector__XXX

BO_ 416 Brakes: 8 ABS
 SG_ BrakePressed : 12|1@1+ (1,0) [0|1] "" Vector__XXX

CM_ SG_ 416 BrakePressed "found by wizard";
"#;

    #[test]
    fn parse_decode_export_roundtrip() {
        let db = DbcDatabase::parse(SAMPLE).unwrap();
        assert_eq!(db.signal_count(), 3);
        let eec1 = db.message(0x0CF0_04FE, true).unwrap();
        assert_eq!(eec1.name, "EEC1");

        // EngineSpeed raw = 0x1F40 (8000) -> 1000 rpm, little endian at bytes 3..4
        let f = CanFrame::new(
            0,
            0x0CF0_04FE,
            true,
            &[0xFF, 0x00, 0x00, 0x40, 0x1F, 0, 0, 0],
        );
        let d = db.decode(&f);
        let rpm = d.iter().find(|s| s.name == "EngineSpeed").unwrap();
        assert_eq!(rpm.value, 1000.0);
        // Torque: Motorola MSB at bit 7, 12 bits -> byte0 (0xFF) + high nibble byte1 (0x0) = 0xFF0 = -16 signed
        let tq = d.iter().find(|s| s.name == "Torque").unwrap();
        assert_eq!(tq.raw, 0xFF0);
        assert_eq!(tq.value, -16.0 * 0.5 - 10.0);

        let text = db.to_dbc_string();
        let db2 = DbcDatabase::parse(&text).unwrap();
        assert_eq!(db2.messages, db.messages);
        assert!(text.contains("CM_ SG_ 416 BrakePressed \"found by wizard\";"));
    }

    #[test]
    fn motorola_positions() {
        let mut s = DbcSignal::new("X", 7, 16, 1.0, 0.0);
        s.byte_order = ByteOrder::BigEndian;
        let p = s.bit_positions().unwrap();
        // MSB bit 7 of byte 0 down to bit 0 of byte 1 (= bit 8)
        assert_eq!(p.first(), Some(&8));
        assert_eq!(p.last(), Some(&7));
        assert_eq!(
            s.extract_raw(&[0x12, 0x34, 0, 0, 0, 0, 0, 0]).unwrap(),
            0x1234
        );
        s.start_bit = 63;
        s.length = 2;
        assert_eq!(s.bit_positions().unwrap(), vec![62, 63]);
        s.start_bit = 56;
        assert!(s.bit_positions().is_err());
    }

    #[test]
    fn validates_overlap_and_names() {
        let mut db = DbcDatabase::default();
        db.add_signal(0x1A0, false, 8, DbcSignal::new("A", 0, 8, 1.0, 0.0), false)
            .unwrap();
        assert!(db
            .add_signal(0x1A0, false, 8, DbcSignal::new("B", 4, 8, 1.0, 0.0), false)
            .is_err());
        assert!(db
            .add_signal(
                0x1A0,
                false,
                8,
                DbcSignal::new("9bad", 8, 8, 1.0, 0.0),
                false
            )
            .is_err());
        assert!(db
            .add_signal(0x1A0, false, 8, DbcSignal::new("A", 8, 8, 1.0, 0.0), false)
            .is_err());
        db.add_signal(0x1A0, false, 8, DbcSignal::new("A", 8, 8, 1.0, 0.0), true)
            .unwrap();
        assert!(db
            .add_signal(0x1A0, false, 8, DbcSignal::new("C", 60, 8, 1.0, 0.0), false)
            .is_err());
        assert_eq!(db.message(0x1A0, false).unwrap().name, "MSG_1A0");
    }
}
