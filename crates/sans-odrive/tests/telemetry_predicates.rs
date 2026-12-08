//! Named board-state predicates on telemetry values.
//!
//! Raw numbers come from upstream `odrive-interface.yaml` at `fw-v0.5.1`:
//! `ControlMode` torque 1 and position 3, `InputMode` passthrough 1 and
//! trapezoidal trajectory 5, and axis error `MinEndstopPressed` at bit 12.

use sans_odrive::{AxisState, TelemetryValues};

const MIN_ENDSTOP_PRESSED: u32 = 0x1000;
const MAX_ENDSTOP_PRESSED: u32 = 0x2000;

fn values() -> TelemetryValues {
    TelemetryValues {
        axis_state: AxisState::ClosedLoopControl,
        axis_error: 0,
        motor_error: 0,
        encoder_error: 0,
        controller_error: 0,
        position_mm: Some(-10.0),
        velocity_mm_s: Some(0.0),
        iq_measured_a: 0.0,
        iq_setpoint_a: 0.0,
        trajectory_done: true,
        is_homed: true,
        min_endstop_pressed: false,
        motor_calibrated: true,
        encoder_ready: true,
        control_mode: 3,
        input_mode: 5,
    }
}

fn with(change: impl FnOnce(&mut TelemetryValues)) -> TelemetryValues {
    let mut values = values();
    change(&mut values);
    values
}

#[test]
fn errors_are_clear_only_when_every_error_word_is_zero() {
    assert!(values().errors_clear());
    assert!(!with(|v| v.axis_error = 0x200).errors_clear());
    assert!(!with(|v| v.motor_error = 0x10).errors_clear());
    assert!(!with(|v| v.encoder_error = 0x1).errors_clear());
    assert!(!with(|v| v.controller_error = 0x1).errors_clear());
    // A pressed minimum endstop does not clear its bit for this predicate.
    assert!(!with(|v| {
        v.axis_error = MIN_ENDSTOP_PRESSED;
        v.min_endstop_pressed = true;
    })
    .errors_clear());
}

#[test]
fn a_pressed_minimum_endstop_alone_counts_as_clear() {
    assert!(values().errors_clear_allowing_min_endstop());
    assert!(with(|v| {
        v.axis_error = MIN_ENDSTOP_PRESSED;
        v.min_endstop_pressed = true;
    })
    .errors_clear_allowing_min_endstop());
}

#[test]
fn the_minimum_endstop_bit_needs_the_endstop_pressed_and_no_other_error() {
    // The bit without the endstop reading pressed.
    assert!(!with(|v| v.axis_error = MIN_ENDSTOP_PRESSED).errors_clear_allowing_min_endstop());
    // The bit beside another axis error.
    assert!(!with(|v| {
        v.axis_error = MIN_ENDSTOP_PRESSED | MAX_ENDSTOP_PRESSED;
        v.min_endstop_pressed = true;
    })
    .errors_clear_allowing_min_endstop());
    // The bit beside another error word.
    for change in [
        (|v: &mut TelemetryValues| v.motor_error = 0x10) as fn(&mut TelemetryValues),
        |v| v.encoder_error = 0x1,
        |v| v.controller_error = 0x1,
    ] {
        assert!(!with(|v| {
            v.axis_error = MIN_ENDSTOP_PRESSED;
            v.min_endstop_pressed = true;
            change(v);
        })
        .errors_clear_allowing_min_endstop());
    }
    // A different axis error on a pressed endstop.
    assert!(!with(|v| {
        v.axis_error = MAX_ENDSTOP_PRESSED;
        v.min_endstop_pressed = true;
    })
    .errors_clear_allowing_min_endstop());
}

#[test]
fn position_control_means_position_mode_with_trapezoidal_input() {
    assert!(values().in_position_control());
    assert!(!values().in_torque_control());
    assert!(!with(|v| v.input_mode = 1).in_position_control());
    assert!(!with(|v| v.control_mode = 1).in_position_control());
}

#[test]
fn torque_control_means_torque_mode_with_passthrough_input() {
    let torque = with(|v| {
        v.control_mode = 1;
        v.input_mode = 1;
    });
    assert!(torque.in_torque_control());
    assert!(!torque.in_position_control());
    assert!(!with(|v| v.control_mode = 1).in_torque_control());
    assert!(!with(|v| v.input_mode = 1).in_torque_control());
}
