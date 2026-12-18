use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BitClass {
    /// Never changed.
    Static,
    /// Toggles on a large share of frames: rolling counters, checksums/CRCs or noisy LSBs.
    CounterOrCrc,
    /// Rare changes: switches, buttons, gear/door states.
    EventTrigger,
    /// Regular but not per-frame changes: the upper bits of a physical value.
    ContinuousSignal,
}

impl BitClass {
    pub fn code(self) -> char {
        match self {
            BitClass::Static => '.',
            BitClass::CounterOrCrc => 'C',
            BitClass::EventTrigger => 'E',
            BitClass::ContinuousSignal => 'S',
        }
    }
}

/// Per-ID 64-bit mutation tracker. Bit `n` = byte `n / 8`, bit `n % 8` (LSB = 0).
#[derive(Debug, Clone)]
pub struct BitStateMatrix {
    pub change_count: [u32; 64],
    pub last_change_ts: [u64; 64],
    pub last_value: u64,
    pub samples: u64,
}

impl Default for BitStateMatrix {
    fn default() -> Self {
        Self {
            change_count: [0; 64],
            last_change_ts: [0; 64],
            last_value: 0,
            samples: 0,
        }
    }
}

/// Share of frame transitions on which a bit flipped above which it is treated as a counter/CRC.
pub const COUNTER_TOGGLE_RATIO: f64 = 0.25;
/// Share of frame transitions below which a bit is treated as an event.
pub const EVENT_TOGGLE_RATIO: f64 = 0.02;
/// Bits with at most this many changes are always events, regardless of rate.
pub const EVENT_MAX_CHANGES: u32 = 6;

impl BitStateMatrix {
    /// Returns the mask of bits that flipped relative to the previous sample.
    pub fn update(&mut self, value: u64, ts: u64) -> u64 {
        let changed = if self.samples == 0 {
            0
        } else {
            value ^ self.last_value
        };
        let mut m = changed;
        while m != 0 {
            let b = m.trailing_zeros() as usize;
            self.change_count[b] += 1;
            self.last_change_ts[b] = ts;
            m &= m - 1;
        }
        self.last_value = value;
        self.samples += 1;
        changed
    }

    pub fn toggle_ratio(&self, bit: usize) -> f64 {
        if self.samples < 2 {
            0.0
        } else {
            self.change_count[bit] as f64 / (self.samples - 1) as f64
        }
    }

    pub fn classify(&self, bit: usize) -> BitClass {
        let c = self.change_count[bit];
        if c == 0 {
            return BitClass::Static;
        }
        let r = self.toggle_ratio(bit);
        if r >= COUNTER_TOGGLE_RATIO && c > EVENT_MAX_CHANGES {
            BitClass::CounterOrCrc
        } else if c <= EVENT_MAX_CHANGES || r < EVENT_TOGGLE_RATIO {
            BitClass::EventTrigger
        } else {
            BitClass::ContinuousSignal
        }
    }

    pub fn classes(&self) -> [BitClass; 64] {
        std::array::from_fn(|b| self.classify(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_counter_event_static() {
        let mut m = BitStateMatrix::default();
        for i in 0..200u64 {
            // byte 0: counter; bit 8: flips once at i=100; bit 16+: static
            let event = if i >= 100 { 1u64 << 8 } else { 0 };
            m.update((i & 0xFF) | event, i * 1000);
        }
        assert_eq!(m.classify(0), BitClass::CounterOrCrc);
        assert_eq!(m.classify(1), BitClass::CounterOrCrc);
        assert_eq!(m.classify(8), BitClass::EventTrigger);
        assert_eq!(m.classify(20), BitClass::Static);
        assert_eq!(m.change_count[8], 1);
        assert_eq!(m.last_change_ts[8], 100_000);
    }
}
