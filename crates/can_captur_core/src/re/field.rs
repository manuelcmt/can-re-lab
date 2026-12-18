//! Bit-field geometry on payloads of any length (classic CAN and CAN-FD), DBC conventions:
//! little-endian (Intel) start_bit = LSB position; big-endian (Motorola) start_bit = MSB position in
//! sawtooth numbering. Bit `k` = byte `k / 8`, bit `k % 8` (LSB = 0).

use serde::Serialize;

use crate::dbc::{ByteOrder, DbcSignal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct FieldSpec {
    pub start_bit: u16,
    pub length: u8,
    pub byte_order: ByteOrder,
    pub is_signed: bool,
}

impl FieldSpec {
    pub fn little(start_bit: u16, length: u8, is_signed: bool) -> Self {
        Self {
            start_bit,
            length,
            byte_order: ByteOrder::LittleEndian,
            is_signed,
        }
    }

    pub fn big(start_bit: u16, length: u8, is_signed: bool) -> Self {
        Self {
            start_bit,
            length,
            byte_order: ByteOrder::BigEndian,
            is_signed,
        }
    }

    pub fn from_signal(s: &DbcSignal) -> Self {
        Self {
            start_bit: s.start_bit as u16,
            length: s.length,
            byte_order: s.byte_order,
            is_signed: s.is_signed,
        }
    }

    /// Bit positions LSB-first (value significance order) for a payload of `payload_len` bytes.
    pub fn positions(&self, payload_len: usize) -> Option<Vec<u16>> {
        let nbits = payload_len as u32 * 8;
        let len = self.length as u32;
        if len == 0 || len > 64 {
            return None;
        }
        match self.byte_order {
            ByteOrder::LittleEndian => {
                let end = self.start_bit as u32 + len;
                (end <= nbits).then(|| (self.start_bit..end as u16).collect())
            }
            ByteOrder::BigEndian => {
                let mut out = Vec::with_capacity(len as usize);
                let mut bit = self.start_bit as u32;
                for i in 0..len {
                    if bit >= nbits {
                        return None;
                    }
                    out.push(bit as u16);
                    if i + 1 < len {
                        bit = if bit.is_multiple_of(8) {
                            bit + 15
                        } else {
                            bit - 1
                        };
                    }
                }
                out.reverse();
                Some(out)
            }
        }
    }

    pub fn is_byte_aligned(&self) -> bool {
        self.length.is_multiple_of(8)
            && match self.byte_order {
                ByteOrder::LittleEndian => self.start_bit.is_multiple_of(8),
                ByteOrder::BigEndian => self.start_bit % 8 == 7,
            }
    }

    pub fn order_str(&self) -> &'static str {
        match self.byte_order {
            ByteOrder::LittleEndian => "little_endian",
            ByteOrder::BigEndian => "big_endian",
        }
    }

    pub fn describe(&self) -> String {
        format!(
            "start_bit {} length {} {} {}",
            self.start_bit,
            self.length,
            self.order_str(),
            if self.is_signed { "signed" } else { "unsigned" }
        )
    }

    pub fn extractor(&self, payload_len: usize) -> Option<Extractor> {
        Some(Extractor {
            positions: self.positions(payload_len)?,
            is_signed: self.is_signed,
        })
    }
}

/// Precomputed bit positions for fast repeated extraction.
#[derive(Debug, Clone)]
pub struct Extractor {
    pub positions: Vec<u16>,
    pub is_signed: bool,
}

impl Extractor {
    /// Unsigned raw value, or None if the payload is too short for the field.
    pub fn raw(&self, row: &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for (i, p) in self.positions.iter().enumerate() {
            let byte = *row.get(*p as usize / 8)?;
            v |= ((byte >> (p % 8)) as u64 & 1) << i;
        }
        Some(v)
    }

    /// Raw value with two's complement applied when signed.
    pub fn value(&self, row: &[u8]) -> Option<f64> {
        let raw = self.raw(row)?;
        Some(apply_sign(raw, self.positions.len() as u32, self.is_signed))
    }
}

pub fn apply_sign(raw: u64, length: u32, signed: bool) -> f64 {
    if signed && length < 64 && (raw >> (length - 1)) & 1 == 1 {
        (raw | (!0u64 << length)) as i64 as f64
    } else if signed {
        raw as i64 as f64
    } else {
        raw as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dbc_extraction() {
        let payload = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];
        for (sb, len, order) in [
            (8u8, 16u8, ByteOrder::LittleEndian),
            (3, 11, ByteOrder::LittleEndian),
            (7, 16, ByteOrder::BigEndian),
            (21, 9, ByteOrder::BigEndian),
        ] {
            let mut s = DbcSignal::new("X", sb, len, 1.0, 0.0);
            s.byte_order = order;
            let e = FieldSpec::from_signal(&s).extractor(8).unwrap();
            assert_eq!(
                e.raw(&payload).unwrap(),
                s.extract_raw(&payload).unwrap(),
                "{sb}|{len}"
            );
        }
        // FD payload: field in byte 40
        let mut fd = [0u8; 64];
        fd[40] = 0x34;
        fd[41] = 0x12;
        let e = FieldSpec::little(320, 16, false).extractor(64).unwrap();
        assert_eq!(e.raw(&fd), Some(0x1234));
        assert!(FieldSpec::little(320, 16, false).extractor(8).is_none());
        let e = FieldSpec::little(0, 8, true).extractor(8).unwrap();
        assert_eq!(e.value(&[0xFF]), Some(-1.0));
    }
}
