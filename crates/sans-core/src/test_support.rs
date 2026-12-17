//! Controller stand-ins and the valid profile fixture, behind the
//! `test-support` feature, for tests in this and other crates.
//!
//! Enable the feature only from dev-dependencies, so release builds contain
//! no stand-in.

use std::time::{Duration, Instant};

use crate::{ControllerHandle, ControllerSnapshot, MachineBoard, MachineEvent, Relay};

/// A complete Machine profile that passes validation. Its `[odrive]` section
/// has no commissioned lift axis; append [`LIFT_AXIS`] for one.
pub const VALID_PROFILE: &str = include_str!("../tests/fixtures/valid-sans.toml");

/// Receive snapshots until one satisfies `predicate`, within one second.
///
/// Link status changes publish snapshots of their own, so tests wait for the
/// projection they care about instead of counting snapshots.
pub fn recv_until(
    controller: &ControllerHandle,
    predicate: impl FnMut(&ControllerSnapshot) -> bool,
) -> ControllerSnapshot {
    recv_within(controller, Duration::from_secs(1), predicate)
}

/// Bound for waits that include a whole connection gate: about 1273 descriptor
/// round trips through real threads, which is slow under the emulated cross
/// test job. Natively it completes in well under a second.
pub const GATE_WAIT: Duration = Duration::from_secs(20);

/// Receive snapshots until one satisfies `predicate`, within `timeout`.
pub fn recv_within(
    controller: &ControllerHandle,
    timeout: Duration,
    mut predicate: impl FnMut(&ControllerSnapshot) -> bool,
) -> ControllerSnapshot {
    let deadline = Instant::now() + timeout;
    let mut last = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("no matching snapshot before the deadline; last was {last:#?}");
        }
        match controller.recv_snapshot_timeout(remaining) {
            Ok(snapshot) if predicate(&snapshot) => return snapshot,
            Ok(snapshot) => last = Some(snapshot),
            Err(error) => panic!("no matching snapshot ({error}); last was {last:#?}"),
        }
    }
}

/// A commissioned `[odrive.lift_axis]` table for the fake Fibre board.
pub const LIFT_AXIS: &str = r#"
[odrive.lift_axis]
direction = "normal"
mm_per_turn = 8.0
travel_minimum_mm = -300.0
travel_maximum_mm = 0.0
position_tolerance_mm = 0.5
stationary_velocity_mm_s = 0.2
move_timeout_ms = 2000
home_timeout_ms = 3000
cancel_timeout_ms = 1000
touchdown_grace_ms = 100
touchdown_dwell_ms = 100
touchdown_no_progress_mm = 1.0
touchdown_saturation_percent = 90.0
touchdown_hold_depth_mm = 2.0
"#;

/// Widest timing the profile bounds allow. These tests check behaviour through
/// real threads, including under the emulated aarch64 cross job, not timing.
pub fn with_relaxed_timing(profile: &str) -> String {
    let relaxed = [
        ("poll_interval_ms = 20", "poll_interval_ms = 100"),
        ("telemetry_max_age_ms = 100", "telemetry_max_age_ms = 250"),
        ("request_deadline_ms = 100", "request_deadline_ms = 250"),
        ("urgent_deadline_ms = 50", "urgent_deadline_ms = 100"),
        ("device_open_ms = 5000", "device_open_ms = 60000"),
    ];
    relaxed
        .iter()
        .fold(profile.to_string(), |profile, (from, to)| {
            let replaced = profile.replacen(from, to, 1);
            assert_ne!(replaced, profile, "{from}");
            replaced
        })
}

/// A Monospace that answers every command and reports only streamed
/// pressure: 1000 mbar, 1 mbar lower while the vacuum runs, so Vacuum
/// calibration succeeds.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuietBoard {
    vacuum: bool,
    streaming: bool,
    last_reading: Option<Instant>,
}

impl MachineBoard for QuietBoard {
    fn all_off(&mut self, _within: Duration) -> Result<(), String> {
        self.vacuum = false;
        Ok(())
    }

    fn poll(&mut self) -> Option<MachineEvent> {
        // A reading every 10 ms; always answering would starve the inbox.
        let due = self
            .last_reading
            .is_none_or(|last| last.elapsed() >= Duration::from_millis(10));
        if !(self.streaming && due) {
            return None;
        }
        self.last_reading = Some(Instant::now());
        Some(MachineEvent::Pressure(if self.vacuum {
            999.0
        } else {
            1_000.0
        }))
    }

    fn set_light(&mut self, _on: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_relay(&mut self, relay: Relay, on: bool) -> Result<(), String> {
        if relay == Relay::Vacuum {
            self.vacuum = on;
        }
        Ok(())
    }

    fn read_pressure(&mut self) -> Result<f32, String> {
        Ok(1_000.0)
    }

    fn set_pressure_stream(&mut self, on: bool) -> Result<(), String> {
        self.streaming = on;
        Ok(())
    }
}
