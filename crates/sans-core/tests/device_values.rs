//! The validated Machine profile maps to plain values the device crates accept.
//!
//! The first-start template is uncommissioned on purpose and fails profile
//! validation before any mapping, so it is not part of these tests.

use std::fs;
use std::time::Duration;

use sans_camera::{CameraOpenError, CameraRole, CameraSettings, CropGeometry};
use sans_core::test_support::{LIFT_AXIS, VALID_PROFILE};
use sans_core::{
    camera_settings, lift_settings, link_settings, prepare_machine_profile, PreparedMachineProfile,
    SetupBlocker,
};
use sans_lift::{fixture, LiftConfig};
use sans_odrive::{AxisDirection, AxisGeometry, LinkConfig, LinkSettings};

fn prepared(text: &str) -> PreparedMachineProfile {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sans.toml");
    fs::write(&path, text).unwrap();
    prepare_machine_profile(Some(&path)).unwrap()
}

#[test]
fn commissioned_fixture_profile_maps_to_link_values_the_link_accepts() {
    let profile = prepared(&format!("{VALID_PROFILE}{LIFT_AXIS}"));
    let settings = link_settings(profile.profile());

    assert_eq!(
        settings,
        LinkSettings {
            usb_serial: "316536713335".into(),
            axis: 0,
            poll_interval: Duration::from_millis(20),
            telemetry_max_age: Duration::from_millis(100),
            request_deadline: Duration::from_millis(100),
            urgent_deadline: Duration::from_millis(50),
            gate_deadline: Duration::from_millis(5000),
            geometry: Some(AxisGeometry {
                direction: AxisDirection::Normal,
                mm_per_turn: 8.0,
                travel_minimum_mm: -300.0,
                travel_maximum_mm: 0.0,
                stationary_velocity_mm_s: 0.2,
            }),
        }
    );
    let config = LinkConfig::new(settings).unwrap();
    assert_eq!(config.usb_serial(), "316536713335");
}

#[test]
fn profile_without_a_commissioned_lift_axis_maps_to_no_axis_geometry() {
    let profile = prepared(VALID_PROFILE);
    let settings = link_settings(profile.profile());

    assert_eq!(settings.geometry, None);
    assert!(LinkConfig::new(settings).is_ok());
}

#[test]
fn reversed_lift_axis_maps_to_reversed_geometry() {
    let profile = prepared(&format!(
        "{VALID_PROFILE}{}",
        LIFT_AXIS.replace("direction = \"normal\"", "direction = \"reversed\"")
    ));

    let geometry = link_settings(profile.profile()).geometry.unwrap();
    assert_eq!(geometry.direction, AxisDirection::Reversed);
}

#[test]
fn commissioned_fixture_profile_maps_to_lift_values_the_lift_axis_accepts() {
    let profile = prepared(&format!("{VALID_PROFILE}{LIFT_AXIS}"));
    let settings = lift_settings(profile.profile());

    // The lift-axis tests run against this fixture, so they test what
    // production builds from the fixture profile.
    assert_eq!(settings, fixture::LIFT_AXIS);
    assert!(LiftConfig::new(settings).is_ok());
}

#[test]
fn the_lift_axis_reuses_the_links_axis_geometry() {
    let profile = prepared(&format!(
        "{VALID_PROFILE}{}",
        LIFT_AXIS.replace("direction = \"normal\"", "direction = \"reversed\"")
    ));

    let lift = lift_settings(profile.profile()).axis.unwrap().geometry;
    assert_eq!(Some(lift), link_settings(profile.profile()).geometry);
}

#[test]
fn profile_without_a_commissioned_lift_axis_maps_to_no_lift_axis() {
    let profile = prepared(VALID_PROFILE);
    let settings = lift_settings(profile.profile());

    assert_eq!(settings.axis, None);
    assert!(LiftConfig::new(settings).is_ok());
}

#[test]
fn fixture_profile_maps_each_camera_role_to_settings_the_camera_accepts() {
    let profile = prepared(VALID_PROFILE);

    let left = camera_settings(profile.profile(), CameraRole::Left);
    let right = camera_settings(profile.profile(), CameraRole::Right);

    assert_eq!(
        left,
        CameraSettings {
            rotation_degrees: 90,
            crop: CropGeometry {
                x: 10,
                y: 20,
                width: 2000,
                height: 3600,
            },
            exposure_100us: Some(150),
            white_balance_kelvin: Some(4600),
            gain: Some(32),
            capture_limit: Duration::from_millis(5000),
        }
    );
    assert_eq!(
        right,
        CameraSettings {
            rotation_degrees: 270,
            crop: CropGeometry {
                x: 30,
                y: 40,
                width: 1900,
                height: 3500,
            },
            exposure_100us: None,
            white_balance_kelvin: None,
            gain: None,
            capture_limit: Duration::from_millis(5000),
        }
    );
    assert_eq!(left.check(), Ok(()));
    assert_eq!(right.check(), Ok(()));
}

#[test]
fn camera_open_error_becomes_a_setup_blocker_with_the_same_message() {
    let error = CameraOpenError::Device {
        role: CameraRole::Right,
        path: "/dev/video2".into(),
        detail: "does not expose MJPEG".into(),
    };

    let blocker = SetupBlocker::from(error);

    assert_eq!(
        blocker.summary,
        "Right Camera device /dev/video2 does not expose MJPEG"
    );
}
