//! The one place that maps the validated Machine profile into the plain values
//! each device crate takes.
//!
//! Device crates never see the Machine profile (ADR 0002). `config.rs` keeps
//! every operator-facing rule, ceiling and message; this module only copies
//! fields, so it assumes a profile that already passed validation.

use std::time::Duration;

use sans_camera::{CameraRole, CameraSettings, CropGeometry};
use sans_lift::{AxisSettings, LiftSettings, MotionSettings};
use sans_odrive::{AxisDirection, AxisGeometry, LinkSettings};

use crate::config::{LiftAxisProfile, LiftDirection, MachineProfile};

/// One Camera role's plain values from a validated profile.
pub fn camera_settings(profile: &MachineProfile, role: CameraRole) -> CameraSettings {
    let camera = match role {
        CameraRole::Left => &profile.cameras.left,
        CameraRole::Right => &profile.cameras.right,
    };
    let crop = camera.crop;
    CameraSettings {
        rotation_degrees: camera.rotation_degrees,
        crop: CropGeometry {
            x: crop.x,
            y: crop.y,
            width: crop.width,
            height: crop.height,
        },
        exposure_100us: camera.exposure_100us,
        white_balance_kelvin: camera.white_balance_kelvin,
        gain: camera.gain,
        capture_limit: Duration::from_millis(profile.timeouts.camera_capture_ms),
    }
}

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
        geometry: odrive.lift_axis.as_ref().map(axis_geometry),
    }
}

/// The lift axis's plain values from a validated profile. The lift axis
/// reuses the link's axis geometry.
pub fn lift_settings(profile: &MachineProfile) -> LiftSettings {
    let odrive = &profile.odrive;
    let motion = &profile.motion;
    let millis = Duration::from_millis;
    LiftSettings {
        board_axis: odrive.axis,
        telemetry_max_age: millis(odrive.telemetry_max_age_ms),
        urgent_deadline: millis(odrive.urgent_deadline_ms),
        stop_budget: millis(profile.timeouts.stop_terminal_ms),
        page_width_minimum_mm: profile.page_width.minimum_mm,
        page_width_maximum_mm: profile.page_width.maximum_mm,
        motion: MotionSettings {
            touchdown_press_current_a: motion.touchdown_press_current_a,
            touchdown_velocity_limit_mm_s: motion.touchdown_velocity_limit_mm_s,
            classification_start_percent: motion.classification_start_percent,
            wiggle_start_percent: motion.wiggle_start_percent,
            wiggle_retreat_percent: motion.wiggle_retreat_percent,
            blower_on_percent: motion.blower_on_percent,
            vacuum_off_percent: motion.vacuum_off_percent,
            final_lift_percent: motion.final_lift_percent,
            blower_off_descent_percent: motion.blower_off_descent_percent,
        },
        axis: odrive.lift_axis.as_ref().map(|lift_axis| AxisSettings {
            geometry: axis_geometry(lift_axis),
            position_tolerance_mm: lift_axis.position_tolerance_mm,
            move_timeout: millis(lift_axis.move_timeout_ms),
            home_timeout: millis(lift_axis.home_timeout_ms),
            cancel_timeout: millis(lift_axis.cancel_timeout_ms),
            touchdown_grace: millis(lift_axis.touchdown_grace_ms),
            touchdown_dwell: millis(lift_axis.touchdown_dwell_ms),
            touchdown_no_progress_mm: lift_axis.touchdown_no_progress_mm,
            touchdown_saturation_percent: lift_axis.touchdown_saturation_percent,
            touchdown_hold_depth_mm: lift_axis.touchdown_hold_depth_mm,
        }),
    }
}

/// The one axis geometry the link and the lift axis share.
fn axis_geometry(lift_axis: &LiftAxisProfile) -> AxisGeometry {
    AxisGeometry {
        direction: match lift_axis.direction {
            LiftDirection::Normal => AxisDirection::Normal,
            LiftDirection::Reversed => AxisDirection::Reversed,
        },
        mm_per_turn: lift_axis.mm_per_turn,
        travel_minimum_mm: lift_axis.travel_minimum_mm,
        travel_maximum_mm: lift_axis.travel_maximum_mm,
        stationary_velocity_mm_s: lift_axis.stationary_velocity_mm_s,
    }
}
