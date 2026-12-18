use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CanFrame {
    pub timestamp_us: u64,
    pub id: u32,
    pub is_extended: bool,
    pub dlc: u8,
    pub payload: [u8; 8],
    /// Adapter channel (0..=3).
    pub channel: u8,
}

impl CanFrame {
    pub fn new(timestamp_us: u64, id: u32, is_extended: bool, data: &[u8]) -> Self {
        let mut payload = [0u8; 8];
        let n = data.len().min(8);
        payload[..n].copy_from_slice(&data[..n]);
        Self {
            timestamp_us,
            id,
            is_extended,
            dlc: n as u8,
            payload,
            channel: 0,
        }
    }

    pub fn with_channel(mut self, channel: u8) -> Self {
        self.channel = channel & CHANNEL_MAX;
        self
    }

    /// Key that keeps 11-bit/29-bit identifiers and adapter channels apart.
    pub fn key(&self) -> u32 {
        key_of(self.id, self.is_extended, self.channel)
    }

    /// Payload as a little-endian u64: bit `n` is byte `n / 8`, bit `n % 8` (DBC Intel numbering).
    pub fn bits(&self) -> u64 {
        u64::from_le_bytes(self.payload)
    }
}

pub const CHANNEL_MAX: u8 = 3;

/// Channel-independent key (used by the DBC schema).
pub fn id_key(id: u32, is_extended: bool) -> u32 {
    key_of(id, is_extended, 0)
}

/// Packs identifier, IDE flag and channel (bits 29..30) into one key.
pub fn key_of(id: u32, is_extended: bool, channel: u8) -> u32 {
    (id & 0x1FFF_FFFF)
        | if is_extended { 0x8000_0000 } else { 0 }
        | ((channel & CHANNEL_MAX) as u32) << 29
}

pub fn key_parts(key: u32) -> (u32, bool) {
    (key & 0x1FFF_FFFF, key & 0x8000_0000 != 0)
}

pub fn key_channel(key: u32) -> u8 {
    ((key >> 29) & 3) as u8
}

/// `0x1A0` on channel 0, `0x1A0@1` on channel 1.
pub fn format_key(key: u32) -> String {
    let (id, ext) = key_parts(key);
    match key_channel(key) {
        0 => format_can_id(id, ext),
        ch => format!("{}@{ch}", format_can_id(id, ext)),
    }
}

/// Parses `0x1A0`, `0x18FEF100` or `0x1A0@1` (channel suffix) into a key.
pub fn parse_key(s: &str) -> Option<u32> {
    let (id, ch) = match s.trim().split_once('@') {
        Some((id, ch)) => (
            id,
            ch.trim().parse::<u8>().ok().filter(|c| *c <= CHANNEL_MAX)?,
        ),
        None => (s, 0),
    };
    let (id, ext) = parse_can_id(id)?;
    Some(key_of(id, ext, ch))
}

/// `0x1A0` for standard IDs, `0x18FEF100` (8 hex digits) for extended IDs.
pub fn format_can_id(id: u32, is_extended: bool) -> String {
    if is_extended {
        format!("0x{:08X}", id)
    } else {
        format!("0x{:03X}", id)
    }
}

/// Parses a CAN identifier written in hex (`0x1A0`, `1A0`, `0x18FEF100`).
/// Values above 0x7FF or written with more than 3 hex digits are treated as extended (29-bit).
pub fn parse_can_id(s: &str) -> Option<(u32, bool)> {
    let t = s.trim();
    let hex = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    let id = u32::from_str_radix(hex, 16).ok()?;
    if id > 0x1FFF_FFFF {
        return None;
    }
    Some((id, id > 0x7FF || hex.len() > 3))
}

pub fn hex_bytes(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 3);
    for (i, b) in data.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{:02X}", b));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ids() {
        assert_eq!(parse_can_id("0x1A0"), Some((0x1A0, false)));
        assert_eq!(parse_can_id("7DF"), Some((0x7DF, false)));
        assert_eq!(parse_can_id("0x18FEF100"), Some((0x18FE_F100, true)));
        assert_eq!(parse_can_id("0x00000100"), Some((0x100, true)));
        assert_eq!(parse_can_id("zz"), None);
        assert_eq!(format_can_id(0x1A0, false), "0x1A0");
        assert_eq!(format_can_id(0x100, true), "0x00000100");
        let k = parse_key("0x1A0@2").unwrap();
        assert_eq!((key_parts(k), key_channel(k)), ((0x1A0, false), 2));
        assert_eq!(format_key(k), "0x1A0@2");
        assert_eq!(parse_key("0x18FEF100"), Some(key_of(0x18FE_F100, true, 0)));
        assert_eq!(parse_key("0x1A0@9"), None);
    }
}
