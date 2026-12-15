//! `LiftConfig::new` checks only the structural rules the lift axis relies on.

use std::time::Duration;

use sans_lift::fixture::LIFT_AXIS;
use sans_lift::{AxisSettings, LiftConfig, LiftConfigError, LiftSettings};
use sans_odrive::LinkConfigError;

/// One change to the settings.
type Edit = fn(&mut LiftSettings);
/// Sets one value in the settings.
type SetValue = fn(&mut LiftSettings, f32);

fn settings() -> LiftSettings {
    let mut settings = LIFT_AXIS;
    settings.motion.touchdown_velocity_limit_mm_s = Some(4.0);
    settings
}

fn refused(edit: impl FnOnce(&mut LiftSettings)) -> LiftConfigError {
    let mut settings = settings();
    edit(&mut settings);
    LiftConfig::new(settings).unwrap_err()
}

fn axis(settings: &mut LiftSettings) -> &mut AxisSettings {
    settings.axis.as_mut().unwrap()
}

#[test]
fn accepts_commissioned_and_uncommissioned_settings() {
    assert!(LiftConfig::new(settings()).is_ok());
    let mut uncommissioned = settings();
    uncommissioned.axis = None;
    assert!(LiftConfig::new(uncommissioned).is_ok());
}

#[test]
fn refuses_a_board_axis_other_than_0_or_1() {
    assert_eq!(refused(|s| s.board_axis = 2), LiftConfigError::BoardAxis(2));
}

#[test]
fn refuses_zero_deadlines() {
    let cases: [(&str, Edit); 8] = [
        ("telemetry max age", |s| {
            s.telemetry_max_age = Duration::ZERO
        }),
        ("urgent deadline", |s| s.urgent_deadline = Duration::ZERO),
        ("Stop budget", |s| s.stop_budget = Duration::ZERO),
        ("move timeout", |s| axis(s).move_timeout = Duration::ZERO),
        ("Home timeout", |s| axis(s).home_timeout = Duration::ZERO),
        ("cancel timeout", |s| {
            axis(s).cancel_timeout = Duration::ZERO
        }),
        ("Touchdown grace", |s| {
            axis(s).touchdown_grace = Duration::ZERO
        }),
        ("Touchdown dwell", |s| {
            axis(s).touchdown_dwell = Duration::ZERO
        }),
    ];
    for (name, edit) in cases {
        assert_eq!(refused(edit), LiftConfigError::ZeroDuration(name));
    }
}

#[test]
fn refuses_unordered_or_non_finite_page_width_bounds() {
    assert_eq!(
        refused(|s| s.page_width_minimum_mm = 400.0),
        LiftConfigError::PageWidth {
            minimum_mm: 400.0,
            maximum_mm: 350.0
        }
    );
    assert!(matches!(
        refused(|s| s.page_width_maximum_mm = f32::NAN),
        LiftConfigError::PageWidth { .. }
    ));
}

#[test]
fn refuses_geometry_the_link_would_refuse() {
    assert_eq!(
        refused(|s| axis(s).geometry.mm_per_turn = 0.0),
        LiftConfigError::Geometry(LinkConfigError::Scale(0.0))
    );
    assert!(matches!(
        refused(|s| axis(s).geometry.travel_minimum_mm = f32::NAN),
        LiftConfigError::Geometry(LinkConfigError::Travel { .. })
    ));
    assert_eq!(
        refused(|s| axis(s).geometry.stationary_velocity_mm_s = 0.0),
        LiftConfigError::Geometry(LinkConfigError::StationaryVelocity(0.0))
    );
}

#[test]
fn refuses_non_finite_or_out_of_range_values() {
    assert!(matches!(
        refused(|s| s.motion.wiggle_start_percent = f32::INFINITY),
        LiftConfigError::NotFinite {
            name: "wiggle start percent",
            ..
        }
    ));
    let positive: [(&str, f32, SetValue); 4] = [
        ("Touchdown press current", 0.0, |s, v| {
            s.motion.touchdown_press_current_a = v
        }),
        ("Touchdown velocity limit", 0.0, |s, v| {
            s.motion.touchdown_velocity_limit_mm_s = Some(v)
        }),
        ("Touchdown velocity limit", -1.0, |s, v| {
            s.motion.touchdown_velocity_limit_mm_s = Some(v)
        }),
        ("Touchdown saturation percent", 0.0, |s, v| {
            axis(s).touchdown_saturation_percent = v
        }),
    ];
    let not_negative: [(&str, f32, SetValue); 3] = [
        ("position tolerance", -0.1, |s, v| {
            axis(s).position_tolerance_mm = v
        }),
        ("Touchdown no-progress distance", -0.1, |s, v| {
            axis(s).touchdown_no_progress_mm = v
        }),
        ("Touchdown hold depth", -0.1, |s, v| {
            axis(s).touchdown_hold_depth_mm = v
        }),
    ];
    let cases = positive
        .into_iter()
        .map(|case| (case, true))
        .chain(not_negative.into_iter().map(|case| (case, false)));
    for ((name, value, edit), positive) in cases {
        assert_eq!(
            refused(|s| edit(s, value)),
            LiftConfigError::Value {
                name,
                value,
                positive
            }
        );
    }
}
