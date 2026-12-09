//! `LiftConfig::new` checks only the structural rules the lift axis relies on.

use std::time::Duration;

use sans_lift::fixture::LIFT_AXIS;
use sans_lift::{AxisSettings, LiftConfig, LiftConfigError, LiftSettings};
use sans_odrive::LinkConfigError;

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
    assert_eq!(
        refused(|s| s.stop_budget = Duration::ZERO),
        LiftConfigError::ZeroDuration("Stop budget")
    );
    assert_eq!(
        refused(|s| axis(s).move_timeout = Duration::ZERO),
        LiftConfigError::ZeroDuration("move timeout")
    );
}

#[test]
fn refuses_unordered_page_width_bounds() {
    assert!(matches!(
        refused(|s| s.page_width_minimum_mm = 400.0),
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
    assert!(matches!(
        refused(|s| s.motion.touchdown_press_current_a = 0.0),
        LiftConfigError::Value {
            name: "Touchdown press current",
            positive: true,
            ..
        }
    ));
    assert!(matches!(
        refused(|s| axis(s).position_tolerance_mm = -0.1),
        LiftConfigError::Value {
            name: "position tolerance",
            positive: false,
            ..
        }
    ));
}
