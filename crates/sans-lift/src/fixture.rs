//! The fixture lift axis, for tests in this and other crates.

use std::time::Duration;

use sans_odrive::{AxisDirection, AxisGeometry};

use crate::{AxisSettings, LiftSettings, MotionSettings};

/// The lift-axis values of `sans-core`'s valid fixture profile with its
/// commissioned lift axis. `sans-core`'s mapping test checks that the profile
/// maps to exactly these values, so tests here run against what production
/// builds from that profile.
pub const LIFT_AXIS: LiftSettings = LiftSettings {
    board_axis: 0,
    telemetry_max_age: Duration::from_millis(100),
    urgent_deadline: Duration::from_millis(50),
    stop_budget: Duration::from_millis(500),
    page_width_minimum_mm: 100.0,
    page_width_maximum_mm: 350.0,
    motion: MotionSettings {
        touchdown_press_current_a: 2.0,
        touchdown_velocity_limit_mm_s: None,
        classification_start_percent: 10.0,
        wiggle_start_percent: 65.0,
        wiggle_retreat_percent: 5.0,
        blower_on_percent: 80.0,
        vacuum_off_percent: 100.0,
        final_lift_percent: 105.0,
        blower_off_descent_percent: 80.0,
    },
    axis: Some(AxisSettings {
        geometry: AxisGeometry {
            direction: AxisDirection::Normal,
            mm_per_turn: 8.0,
            travel_minimum_mm: -300.0,
            travel_maximum_mm: 0.0,
            stationary_velocity_mm_s: 0.2,
        },
        position_tolerance_mm: 0.5,
        move_timeout: Duration::from_millis(2000),
        home_timeout: Duration::from_millis(3000),
        cancel_timeout: Duration::from_millis(1000),
        touchdown_grace: Duration::from_millis(100),
        touchdown_dwell: Duration::from_millis(100),
        touchdown_no_progress_mm: 1.0,
        touchdown_saturation_percent: 90.0,
        touchdown_hold_depth_mm: 2.0,
    }),
};
