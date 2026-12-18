//! Core CAN analysis engine shared by the browser (Wasm) and the native MCP server.

pub mod bits;
pub mod dbc;
pub mod engine;
pub mod frame;
pub mod gs_usb;
#[cfg(feature = "wasm")]
pub mod wasm;

pub use bits::{BitClass, BitStateMatrix};
pub use dbc::{ByteOrder, DbcDatabase, DbcMessage, DbcSignal};
pub use engine::{ActionDiff, Baseline, BusSummary, Engine, Heatmap, IdMetrics, WindowId};
pub use frame::{format_can_id, parse_can_id, CanFrame};
