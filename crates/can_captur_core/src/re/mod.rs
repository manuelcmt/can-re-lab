//! Reference-based reverse engineering: recordings with a reference series, survey, correlation,
//! exhaustive bit search, scale/offset fitting, verification and DBC checking.
//!
//! The methodology and many heuristics are ported from CSS Electronics'
//! "CAN bus reverse engineering skills" (MIT License,
//! <https://github.com/CSS-Electronics/can-bus-reverse-engineering-skills>).

pub mod bitsearch;
pub mod check_dbc;
pub mod correlate;
pub mod field;
pub mod fit;
pub mod obd2;
pub mod scales;
pub mod stats;
pub mod survey;
pub mod trace;
pub mod verify;

pub use field::FieldSpec;
pub use trace::{RefKind, RefSample, Sampler, Trace, TraceInfo};
