//! The link configuration's structural checks on plain values.

use std::time::Duration;

use sans_odrive::{AxisDirection, AxisGeometry, LinkConfig, LinkConfigError, LinkSettings};

fn settings() -> LinkSettings {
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
}

fn rejection(change: impl FnOnce(&mut LinkSettings)) -> LinkConfigError {
    let mut settings = settings();
    change(&mut settings);
    LinkConfig::new(settings).expect_err("structurally invalid settings")
}

fn with_geometry(change: impl FnOnce(&mut AxisGeometry)) -> LinkConfigError {
    rejection(|settings| change(settings.geometry.as_mut().unwrap()))
}

#[test]
fn accepts_commissioned_and_uncommissioned_settings() {
    let config = LinkConfig::new(settings()).unwrap();
    assert_eq!(config.usb_serial(), "316536713335");
    assert_eq!(config.gate_deadline(), Duration::from_millis(5000));
    assert_eq!(config.request_deadline(), Duration::from_millis(100));
    assert_eq!(config.urgent_deadline(), Duration::from_millis(50));

    let mut uncommissioned = settings();
    uncommissioned.geometry = None;
    assert!(LinkConfig::new(uncommissioned).is_ok());
}

#[test]
fn rejects_a_serial_that_does_not_parse() {
    for serial in ["", "31653671333G", "+316536713335", "1_0000_0000_0000_0000"] {
        assert_eq!(
            rejection(|settings| settings.usb_serial = serial.into()),
            LinkConfigError::UsbSerial(serial.into()),
            "{serial:?}"
        );
    }
    // Seventeen hex digits overflow the 64-bit serial number.
    assert_eq!(
        rejection(|settings| settings.usb_serial = "10000000000000000".into()),
        LinkConfigError::UsbSerial("10000000000000000".into())
    );
}

#[test]
fn rejects_an_axis_other_than_0_or_1() {
    let mut second = settings();
    second.axis = 1;
    assert!(LinkConfig::new(second).is_ok());
    assert_eq!(
        rejection(|settings| settings.axis = 2),
        LinkConfigError::Axis(2)
    );
}

/// One change to the settings, named as the error names it.
type NamedChange = (&'static str, fn(&mut LinkSettings));

#[test]
fn rejects_each_zero_duration_by_name() {
    let cases: [NamedChange; 5] = [
        ("poll interval", |s| s.poll_interval = Duration::ZERO),
        ("telemetry max age", |s| {
            s.telemetry_max_age = Duration::ZERO
        }),
        ("request deadline", |s| s.request_deadline = Duration::ZERO),
        ("urgent deadline", |s| s.urgent_deadline = Duration::ZERO),
        ("gate deadline", |s| s.gate_deadline = Duration::ZERO),
    ];
    for (name, change) in cases {
        assert_eq!(rejection(change), LinkConfigError::ZeroDuration(name));
    }
}

#[test]
fn rejects_a_scale_that_is_not_positive_and_finite() {
    for scale in [0.0, -8.0, f32::NAN, f32::INFINITY] {
        match with_geometry(|geometry| geometry.mm_per_turn = scale) {
            LinkConfigError::Scale(rejected) => {
                assert_eq!(rejected.to_bits(), scale.to_bits(), "{scale}")
            }
            other => panic!("{scale}: {other:?}"),
        }
    }
}

#[test]
fn rejects_travel_bounds_that_are_not_finite_and_ordered() {
    for (minimum, maximum) in [
        (0.0, -300.0),
        (-300.0, -300.0),
        (f32::NEG_INFINITY, 0.0),
        (-300.0, f32::NAN),
    ] {
        let error = with_geometry(|geometry| {
            geometry.travel_minimum_mm = minimum;
            geometry.travel_maximum_mm = maximum;
        });
        assert!(
            matches!(error, LinkConfigError::Travel { .. }),
            "{minimum}..{maximum}: {error:?}"
        );
    }
}

#[test]
fn rejects_a_stationary_velocity_that_is_not_positive_and_finite() {
    for velocity in [0.0, -0.2, f32::NAN, f32::INFINITY] {
        match with_geometry(|geometry| geometry.stationary_velocity_mm_s = velocity) {
            LinkConfigError::StationaryVelocity(rejected) => {
                assert_eq!(rejected.to_bits(), velocity.to_bits(), "{velocity}")
            }
            other => panic!("{velocity}: {other:?}"),
        }
    }
}

#[test]
fn errors_name_the_rejected_value() {
    assert_eq!(
        LinkConfigError::Axis(2).to_string(),
        "ODrive axis must be 0 or 1, not 2"
    );
    assert_eq!(
        LinkConfigError::UsbSerial("xyz".into()).to_string(),
        "ODrive USB serial \"xyz\" is not 1 to 16 hex digits"
    );
}
