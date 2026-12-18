//! Binary `struct gs_host_frame` decoding (candleLight / gs_usb firmware, little-endian).
//!
//! ```text
//! offset  size  field
//!  0      4     echo_id      (0xFFFFFFFF for received frames, otherwise TX echo)
//!  4      4     can_id       (CAN_EFF_FLAG 0x80000000, CAN_RTR_FLAG 0x40000000, CAN_ERR_FLAG 0x20000000)
//!  8      1     can_dlc
//!  9      1     channel
//! 10      1     flags        (GS_CAN_FLAG_OVERFLOW = 1)
//! 11      1     reserved
//! 12      8|64  data         (64 when flags has GS_CAN_FLAG_FD)
//! 20|76   4     timestamp_us (only when GS_CAN_MODE_HW_TIMESTAMP is enabled)
//! ```
//!
//! Classic frames are 20/24 bytes; CAN-FD frames are 76/80 bytes.

use crate::frame::CanFrame;

pub const GS_HOST_FRAME_HDR_SIZE: usize = 12;
pub const GS_HOST_FRAME_SIZE: usize = 20;
pub const GS_HOST_FRAME_SIZE_TS: usize = 24;
pub const GS_CAN_FLAG_FD: u8 = 1 << 1;
const FD_DLC2LEN: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];
pub const GS_ECHO_ID_RX: u32 = 0xFFFF_FFFF;
pub const CAN_EFF_FLAG: u32 = 0x8000_0000;
pub const CAN_RTR_FLAG: u32 = 0x4000_0000;
pub const CAN_ERR_FLAG: u32 = 0x2000_0000;
pub const GS_CAN_FLAG_OVERFLOW: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GsHostFrame {
    pub echo_id: u32,
    pub can_id: u32,
    pub dlc: u8,
    pub channel: u8,
    pub flags: u8,
    /// Payload area (only the first `len` bytes are meaningful).
    pub data: [u8; 64],
    /// Real payload length (up to 64 for CAN-FD).
    pub len: u8,
    pub timestamp_us: Option<u32>,
}

impl GsHostFrame {
    /// Parses one frame from the start of `raw`; FD frames are detected from the wire flags.
    pub fn parse(raw: &[u8], hw_timestamp: bool) -> Option<Self> {
        if raw.len() < GS_HOST_FRAME_HDR_SIZE {
            return None;
        }
        let fd = raw[10] & GS_CAN_FLAG_FD != 0;
        let need = wire_size(fd, hw_timestamp);
        if raw.len() < need {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
        let can_id = u32_at(4);
        let dlc = raw[8];
        let len = if fd {
            FD_DLC2LEN[dlc.min(15) as usize]
        } else if can_id & CAN_RTR_FLAG != 0 {
            0
        } else {
            dlc.min(8)
        };
        let mut data = [0u8; 64];
        let area = if fd { 64 } else { 8 };
        data[..area].copy_from_slice(&raw[12..12 + area]);
        Some(Self {
            echo_id: u32_at(0),
            can_id,
            dlc,
            channel: raw[9],
            flags: raw[10],
            data,
            len,
            timestamp_us: hw_timestamp.then(|| u32_at(need - 4)),
        })
    }

    pub fn is_fd(&self) -> bool {
        self.flags & GS_CAN_FLAG_FD != 0
    }

    /// Bytes this frame occupies on the wire.
    pub fn wire_size(&self) -> usize {
        wire_size(self.is_fd(), self.timestamp_us.is_some())
    }

    pub fn is_rx(&self) -> bool {
        self.echo_id == GS_ECHO_ID_RX
    }

    pub fn is_error(&self) -> bool {
        self.can_id & CAN_ERR_FLAG != 0
    }

    pub fn is_rtr(&self) -> bool {
        self.can_id & CAN_RTR_FLAG != 0
    }

    pub fn is_overflow(&self) -> bool {
        self.flags & GS_CAN_FLAG_OVERFLOW != 0
    }

    pub fn to_can_frame(&self, timestamp_us: u64) -> CanFrame {
        let ext = self.can_id & CAN_EFF_FLAG != 0;
        let id = if ext {
            self.can_id & 0x1FFF_FFFF
        } else {
            self.can_id & 0x7FF
        };
        let dlc = self.len.min(8) as usize;
        let mut payload = [0u8; 8];
        payload[..dlc].copy_from_slice(&self.data[..dlc]);
        CanFrame {
            timestamp_us,
            id,
            is_extended: ext,
            dlc: dlc as u8,
            payload,
            channel: self.channel.min(crate::frame::CHANNEL_MAX),
        }
    }

    /// The meaningful payload bytes (up to 64 for CAN-FD).
    pub fn payload(&self) -> &[u8] {
        &self.data[..self.len.min(64) as usize]
    }

    /// Serialises back to the wire format (used by the simulator and tests).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(GS_HOST_FRAME_SIZE_TS);
        out.extend_from_slice(&self.echo_id.to_le_bytes());
        out.extend_from_slice(&self.can_id.to_le_bytes());
        out.extend_from_slice(&[self.dlc, self.channel, self.flags, 0]);
        out.extend_from_slice(&self.data[..if self.is_fd() { 64 } else { 8 }]);
        if let Some(ts) = self.timestamp_us {
            out.extend_from_slice(&ts.to_le_bytes());
        }
        out
    }

    pub fn from_can_frame(f: &CanFrame, hw_timestamp: bool) -> Self {
        let can_id = if f.is_extended {
            f.id | CAN_EFF_FLAG
        } else {
            f.id
        };
        let mut data = [0u8; 64];
        data[..8].copy_from_slice(&f.payload);
        Self {
            echo_id: GS_ECHO_ID_RX,
            can_id,
            dlc: f.dlc,
            channel: f.channel,
            flags: 0,
            data,
            len: f.dlc,
            timestamp_us: hw_timestamp.then_some(f.timestamp_us as u32),
        }
    }
}

pub fn wire_size(fd: bool, hw_timestamp: bool) -> usize {
    GS_HOST_FRAME_HDR_SIZE + if fd { 64 } else { 8 } + if hw_timestamp { 4 } else { 0 }
}

/// Extends the adapter's 32-bit microsecond counter (wraps every ~71.6 min) to 64 bits.
#[derive(Debug, Default, Clone)]
pub struct TimestampExtender {
    last: Option<u32>,
    high: u64,
}

impl TimestampExtender {
    pub fn extend(&mut self, ts: u32) -> u64 {
        if let Some(last) = self.last {
            if ts < last && last - ts > u32::MAX / 2 {
                self.high += 1u64 << 32;
            }
        }
        self.last = Some(ts);
        self.high | ts as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_with_timestamp() {
        let f = CanFrame::new(123_456, 0x18FE_F100, true, &[1, 2, 3, 4, 5, 6, 7, 8]);
        let raw = GsHostFrame::from_can_frame(&f, true).encode();
        assert_eq!(raw.len(), 24);
        let g = GsHostFrame::parse(&raw, true).unwrap();
        assert!(g.is_rx());
        assert_eq!(g.timestamp_us, Some(123_456));
        assert_eq!(g.to_can_frame(123_456), f);
    }

    #[test]
    fn parses_fd_layout() {
        let mut raw = vec![0u8; 80];
        raw[0..4].copy_from_slice(&GS_ECHO_ID_RX.to_le_bytes());
        raw[4..8].copy_from_slice(&0x123u32.to_le_bytes());
        raw[8] = 9; // 12 bytes
        raw[10] = GS_CAN_FLAG_FD;
        raw[12] = 0xAB;
        raw[76..80].copy_from_slice(&777u32.to_le_bytes());
        let g = GsHostFrame::parse(&raw, true).unwrap();
        assert!(g.is_fd());
        assert_eq!((g.len, g.wire_size(), g.timestamp_us), (12, 80, Some(777)));
        assert!(GsHostFrame::parse(&raw[..79], true).is_none());
    }

    #[test]
    fn short_buffer_rejected() {
        assert!(GsHostFrame::parse(&[0u8; 20], true).is_none());
        assert!(GsHostFrame::parse(&[0u8; 19], false).is_none());
    }

    #[test]
    fn timestamp_wrap() {
        let mut e = TimestampExtender::default();
        assert_eq!(e.extend(u32::MAX - 10), (u32::MAX - 10) as u64);
        assert_eq!(e.extend(5), (1u64 << 32) | 5);
    }
}
