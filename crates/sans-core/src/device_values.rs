//! The one place that maps the validated Machine profile into the plain values
//! each device crate takes.
//!
//! Device crates never see the Machine profile (ADR 0002). `config.rs` keeps
//! every operator-facing rule, ceiling and message; this module only copies
//! fields, so it assumes a profile that already passed validation.

use std::time::Duration;

use sans_odrive::{AxisDirection, AxisGeometry, LinkSettings};

use crate::config::{LiftDirection, MachineProfile};

/// The ODrive link's plain values from a validated profile.
pub fn link_settings(profile: &MachineProfile) -> LinkSettings {
    let odrive = &profile.odrive;
    LinkSettings {
        usb_serial: odrive.usb_serial.clone(),
        axis: odrive.axis,
        poll_interval: Duration::from_millis(odrive.poll_interval_ms),
        telemetry_max_age: Duration::from_millis(odrive.telemetry_max_age_ms),
        request_deadline: Duration::from_millis(odrive.request_deadline_ms),
        urgent_deadline: Duration::from_millis(odrive.urgent_deadline_ms),
        gate_deadline: Duration::from_millis(profile.timeouts.device_open_ms),
        geometry: odrive.lift_axis.as_ref().map(|lift_axis| AxisGeometry {
            direction: match lift_axis.direction {
                LiftDirection::Normal => AxisDirection::Normal,
                LiftDirection::Reversed => AxisDirection::Reversed,
            },
            mm_per_turn: lift_axis.mm_per_turn,
            travel_minimum_mm: lift_axis.travel_minimum_mm,
            travel_maximum_mm: lift_axis.travel_maximum_mm,
            stationary_velocity_mm_s: lift_axis.stationary_velocity_mm_s,
        }),
    }
}
