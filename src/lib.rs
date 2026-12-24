//! BlueBat 的核心库：Windows 蓝牙电量读取（PnP + WinRT）。
//!
//! 这一层不包含任何 UI，方便 `examples/battery_probe.rs` 独立验证。

pub mod app;
pub mod battery;
pub mod icon;
pub mod select;

pub use battery::{scan_snapshot, BatteryDevice, Snapshot};
