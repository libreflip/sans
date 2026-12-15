//! The fixture link, for tests in this and other crates.

use std::time::Duration;

use crate::{AxisDirection, AxisGeometry, LinkSettings};

/// The fake Fibre board's USB serial, as hex text.
pub const USB_SERIAL: &str = "316536713335";

/// The lift-axis geometry of `sans-core`'s valid fixture profile with its
/// commissioned lift axis.
pub const GEOMETRY: AxisGeometry = AxisGeometry {
    direction: AxisDirection::Normal,
    mm_per_turn: 8.0,
    travel_minimum_mm: -300.0,
    travel_maximum_mm: 0.0,
    stationary_velocity_mm_s: 0.2,
};

/// The link values of `sans-core`'s valid fixture profile with its
/// commissioned lift axis. `sans-core`'s mapping test checks that the profile
/// maps to exactly these values, so tests here run against what production
/// builds from that profile.
pub fn link_settings() -> LinkSettings {
    LinkSettings {
        usb_serial: USB_SERIAL.into(),
        axis: 0,
        poll_interval: Duration::from_millis(20),
        telemetry_max_age: Duration::from_millis(100),
        request_deadline: Duration::from_millis(100),
        urgent_deadline: Duration::from_millis(50),
        gate_deadline: Duration::from_millis(5000),
        geometry: Some(GEOMETRY),
    }
}
