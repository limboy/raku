//! iOS Simulator surface for the right panel.
//!
//! [`SimulatorView`] owns one device's tab: choosing and booting the device,
//! its toolbar, and turning clicks and keys into simulator input. The screen
//! itself is drawn by [`host::SimulatorHost`], outside GPUI.

#[macro_use]
extern crate raku_protocol;

pub mod chrome;
pub mod client;
pub mod host;
pub mod keys;
pub mod simctl;
mod view;
pub mod xcode;

pub use raku_simulator_service::{Orientation, SnapshotNode};
pub use view::{Gesture, Opened, SendEscape, SimulatorEvent, SimulatorView};
