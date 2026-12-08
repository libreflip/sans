//! Vacuum calibration, the second half of Machine preparation, as a sans-I/O
//! core.
//!
//! With the suction box at the Home position: `ALL OFF`, `PRESS START`, one
//! second of vacuum-off readings, `VACUUM ON`, two seconds to settle, two
//! seconds of vacuum-on readings, then `VACUUM OFF`. The controller feeds
//! each board reply straight back, every streamed reading, and a Tick at
//! [`Calibrator::next_wakeup`]. A failure switches `ALL OFF` and reports only
//! once that reply is in, whatever it is.

use std::time::{Duration, Instant};

use serde::Serialize;

use super::cycle::BoardCommand;
use super::Relay;

/// How long vacuum-off readings are collected.
pub(super) const OFF_WINDOW: Duration = Duration::from_secs(1);
/// How long the vacuum runs before its readings count.
pub(super) const SETTLE: Duration = Duration::from_secs(2);
/// How long vacuum-on readings are collected.
pub(super) const ON_WINDOW: Duration = Duration::from_secs(2);
/// The pressure sensor's resolution: σ is never below it.
pub(super) const SIGMA_FLOOR_MBAR: f32 = 0.01;
/// The least Unsealed drop, in σ, that calibrates.
const MIN_UNSEALED_SIGMAS: f32 = 10.0;
/// How far above the Unsealed drop, in σ, the Pickup threshold sits.
const PICKUP_SIGMAS: f32 = 5.0;
/// Where the Seal-lost threshold sits between the Unsealed and Sealed drops.
const SEAL_LOST_FRACTION: f32 = 0.5;
/// The Vacuum-working threshold as a fraction of the Unsealed drop.
const VACUUM_WORKING_FRACTION: f32 = 0.5;

/// What Vacuum calibration measured, and the pickup thresholds it gives.
/// Serialized as the `scan.jsonl` calibration entry.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename = "calibration")]
pub struct VacuumCalibration {
    /// Mean pressure with the vacuum off, in millibar.
    pub vacuum_off_mbar: f32,
    /// Mean pressure with the vacuum on and nothing sealed, in millibar.
    pub vacuum_on_mbar: f32,
    /// The vacuum-off mean minus the vacuum-on mean.
    pub unsealed_drop_mbar: f32,
    /// Standard deviation of the vacuum-on readings, at least 0.01 mbar.
    pub sigma_mbar: f32,
}

impl VacuumCalibration {
    /// The Pressure drop a page must reach to count as sealed.
    pub fn pickup_threshold_mbar(&self) -> f32 {
        self.unsealed_drop_mbar + PICKUP_SIGMAS * self.sigma_mbar
    }

    /// Below this Pressure drop the vacuum is not working.
    pub fn vacuum_working_threshold_mbar(&self) -> f32 {
        VACUUM_WORKING_FRACTION * self.unsealed_drop_mbar
    }

    /// Below this Pressure drop an acquired page has lost its seal.
    pub fn seal_lost_threshold_mbar(&self, sealed_drop_mbar: f32) -> f32 {
        self.unsealed_drop_mbar + SEAL_LOST_FRACTION * (sealed_drop_mbar - self.unsealed_drop_mbar)
    }

    /// Measure from the two windows' readings.
    fn measure(off: &[f32], on: &[f32]) -> Result<Self, String> {
        let mean = |values: &[f32]| values.iter().sum::<f32>() / values.len() as f32;
        let vacuum_off_mbar = mean(off);
        let vacuum_on_mbar = mean(on);
        let variance = if on.len() < 2 {
            0.0
        } else {
            let squares: f32 = on.iter().map(|x| (x - vacuum_on_mbar).powi(2)).sum();
            squares / (on.len() - 1) as f32
        };
        let calibration = Self {
            vacuum_off_mbar,
            vacuum_on_mbar,
            unsealed_drop_mbar: vacuum_off_mbar - vacuum_on_mbar,
            sigma_mbar: variance.sqrt().max(SIGMA_FLOOR_MBAR),
        };
        if calibration.unsealed_drop_mbar < MIN_UNSEALED_SIGMAS * calibration.sigma_mbar {
            return Err(format!(
                "the Unsealed drop of {:.3} mbar is below {MIN_UNSEALED_SIGMAS}σ (σ = {:.3} mbar)",
                calibration.unsealed_drop_mbar, calibration.sigma_mbar
            ));
        }
        Ok(calibration)
    }
}

/// Something that happened to a running calibration.
#[derive(Debug)]
pub(super) enum Input {
    Begin,
    /// The reply to the last board command.
    Board(BoardCommand, Result<Option<f32>, String>),
    /// A streamed pressure reading in millibar.
    Pressure(f32),
    /// A deadline from [`Calibrator::next_wakeup`] may have passed.
    Tick,
}

/// What the controller must do next.
#[derive(Debug, PartialEq)]
pub(super) enum Effect {
    Board(BoardCommand),
    /// The calibration ended, with the relays off.
    Done(Result<VacuumCalibration, String>),
}

#[derive(Debug)]
enum Step {
    Starting,
    AllOff,
    StreamOn,
    Off {
        until: Instant,
    },
    VacuumOn,
    Settling {
        until: Instant,
    },
    On {
        until: Instant,
    },
    VacuumOff(VacuumCalibration),
    /// Waiting for `ALL OFF` before reporting the failure.
    Failing(String),
    Finished,
}

/// One Vacuum calibration in progress.
#[derive(Debug)]
pub(super) struct Calibrator {
    step: Step,
    off: Vec<f32>,
    on: Vec<f32>,
}

impl Calibrator {
    pub(super) fn new() -> Self {
        Self {
            step: Step::Starting,
            off: Vec::new(),
            on: Vec::new(),
        }
    }

    /// The next deadline the controller must report as [`Input::Tick`].
    pub(super) fn next_wakeup(&self) -> Option<Instant> {
        match self.step {
            Step::Off { until } | Step::Settling { until } | Step::On { until } => Some(until),
            _ => None,
        }
    }

    /// Fold in one input and return the effects to run, in order.
    pub(super) fn on(&mut self, now: Instant, input: Input) -> Vec<Effect> {
        let mut out = Vec::new();
        match (&self.step, input) {
            (Step::Starting, Input::Begin) => {
                self.step = Step::AllOff;
                out.push(Effect::Board(BoardCommand::AllOff));
            }
            (Step::Failing(reason), Input::Board(BoardCommand::AllOff, reply)) => {
                let reason = match reply {
                    Ok(_) => reason.clone(),
                    Err(error) => format!("{reason}; then ALL OFF failed: {error}"),
                };
                self.step = Step::Finished;
                out.push(Effect::Done(Err(reason)));
            }
            (Step::Finished, _) => {}
            (_, Input::Board(command, Err(error))) => {
                self.fail(format!("{command:?} failed: {error}"), &mut out);
            }
            (Step::AllOff, Input::Board(BoardCommand::AllOff, Ok(_))) => {
                self.step = Step::StreamOn;
                out.push(Effect::Board(BoardCommand::PressureStream(true)));
            }
            (Step::StreamOn, Input::Board(BoardCommand::PressureStream(true), Ok(_))) => {
                self.step = Step::Off {
                    until: now + OFF_WINDOW,
                };
            }
            (Step::Off { .. }, Input::Pressure(mbar)) if mbar.is_finite() => self.off.push(mbar),
            (Step::On { .. }, Input::Pressure(mbar)) if mbar.is_finite() => self.on.push(mbar),
            (Step::Off { until }, Input::Tick) if now >= *until => {
                if self.off.is_empty() {
                    self.fail("no pressure readings with the vacuum off".into(), &mut out);
                } else {
                    self.step = Step::VacuumOn;
                    out.push(Effect::Board(BoardCommand::Relay(Relay::Vacuum, true)));
                }
            }
            (Step::VacuumOn, Input::Board(BoardCommand::Relay(Relay::Vacuum, true), Ok(_))) => {
                self.step = Step::Settling {
                    until: now + SETTLE,
                };
            }
            (Step::Settling { until }, Input::Tick) if now >= *until => {
                self.step = Step::On {
                    until: now + ON_WINDOW,
                };
            }
            (Step::On { until }, Input::Tick) if now >= *until => {
                if self.on.is_empty() {
                    self.fail("no pressure readings with the vacuum on".into(), &mut out);
                    return out;
                }
                match VacuumCalibration::measure(&self.off, &self.on) {
                    Ok(calibration) => {
                        self.step = Step::VacuumOff(calibration);
                        out.push(Effect::Board(BoardCommand::Relay(Relay::Vacuum, false)));
                    }
                    Err(reason) => self.fail(reason, &mut out),
                }
            }
            (
                Step::VacuumOff(calibration),
                Input::Board(BoardCommand::Relay(Relay::Vacuum, false), Ok(_)),
            ) => {
                let calibration = *calibration;
                self.step = Step::Finished;
                out.push(Effect::Done(Ok(calibration)));
            }
            (step, input) => log::debug!("Vacuum calibration in {step:?} ignored {input:?}"),
        }
        out
    }

    fn fail(&mut self, reason: String, out: &mut Vec<Effect>) {
        log::error!("Vacuum calibration failed: {reason}");
        self.step = Step::Failing(reason);
        out.push(Effect::Board(BoardCommand::AllOff));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFF: f32 = 1000.0;

    /// Plays the controller: answers board commands with `replies` (default
    /// `OK`), streams `off`/`on` readings in each window, and ticks the clock.
    struct Driver {
        calibrator: Calibrator,
        now: Instant,
        log: Vec<String>,
        done: Option<Result<VacuumCalibration, String>>,
        fail: Option<BoardCommand>,
    }

    impl Driver {
        fn new() -> Self {
            Self {
                calibrator: Calibrator::new(),
                now: Instant::now(),
                log: Vec::new(),
                done: None,
                fail: None,
            }
        }

        fn feed(&mut self, input: Input) {
            let mut inputs = vec![input];
            while let Some(input) = inputs.pop() {
                for effect in self.calibrator.on(self.now, input) {
                    match effect {
                        Effect::Board(command) => {
                            self.log.push(format!("{command:?}"));
                            let reply = if self.fail == Some(command) {
                                Err("timeout".into())
                            } else {
                                Ok(None)
                            };
                            inputs.push(Input::Board(command, reply));
                        }
                        Effect::Done(result) => self.done = Some(result),
                    }
                }
            }
        }

        fn advance(&mut self, by: Duration) {
            self.now += by;
            self.feed(Input::Tick);
        }

        fn readings(&mut self, values: &[f32]) {
            for value in values {
                self.feed(Input::Pressure(*value));
            }
        }

        /// Run a whole calibration with these window readings.
        fn run(mut self, off: &[f32], on: &[f32]) -> Self {
            self.feed(Input::Begin);
            self.readings(off);
            self.advance(OFF_WINDOW);
            self.advance(SETTLE);
            self.readings(on);
            self.advance(ON_WINDOW);
            self
        }
    }

    #[test]
    fn measures_the_unsealed_drop_and_sigma_and_switches_the_vacuum_off() {
        let driver = Driver::new().run(&[OFF, OFF], &[999.0, 998.9, 999.1, 999.0]);

        assert_eq!(
            driver.log,
            [
                "AllOff",
                "PressureStream(true)",
                "Relay(Vacuum, true)",
                "Relay(Vacuum, false)"
            ]
        );
        let calibration = driver.done.unwrap().unwrap();
        assert_eq!(calibration.vacuum_off_mbar, OFF);
        assert!((calibration.vacuum_on_mbar - 999.0).abs() < 1e-3);
        assert!((calibration.unsealed_drop_mbar - 1.0).abs() < 1e-3);
        // Sample standard deviation of 0, -0.1, 0.1, 0: sqrt(0.02 / 3).
        assert!((calibration.sigma_mbar - (0.02f32 / 3.0).sqrt()).abs() < 1e-3);
    }

    #[test]
    fn readings_while_the_vacuum_settles_do_not_count() {
        let mut driver = Driver::new();
        driver.feed(Input::Begin);
        driver.readings(&[OFF]);
        driver.advance(OFF_WINDOW);
        driver.readings(&[900.0]);
        driver.advance(SETTLE);
        driver.readings(&[999.0]);
        driver.advance(ON_WINDOW);

        let calibration = driver.done.unwrap().unwrap();
        assert_eq!(calibration.unsealed_drop_mbar, 1.0);
    }

    #[test]
    fn sigma_never_drops_below_the_sensor_resolution() {
        let driver = Driver::new().run(&[OFF], &[999.0, 999.0, 999.0]);

        let calibration = driver.done.unwrap().unwrap();
        assert_eq!(calibration.sigma_mbar, SIGMA_FLOOR_MBAR);
        assert_eq!(
            calibration.pickup_threshold_mbar(),
            1.0 + 5.0 * SIGMA_FLOOR_MBAR
        );
        assert_eq!(calibration.vacuum_working_threshold_mbar(), 0.5);
        assert_eq!(calibration.seal_lost_threshold_mbar(2.0), 1.5);
    }

    #[test]
    fn an_unsealed_drop_below_ten_sigma_fails_after_all_off() {
        // A 0.05 mbar drop against the 0.01 mbar floor is only 5σ.
        let driver = Driver::new().run(&[OFF], &[999.95, 999.95]);

        assert_eq!(driver.log.last().unwrap(), "AllOff");
        let reason = driver.done.unwrap().unwrap_err();
        assert!(reason.contains("below 10σ"), "{reason}");
    }

    #[test]
    fn no_readings_in_either_window_fails_after_all_off() {
        let driver = Driver::new().run(&[], &[999.0]);
        assert_eq!(
            driver.log,
            ["AllOff", "PressureStream(true)", "AllOff"],
            "the vacuum never went on"
        );
        assert_eq!(
            driver.done.unwrap(),
            Err("no pressure readings with the vacuum off".into())
        );

        let driver = Driver::new().run(&[OFF], &[]);
        assert_eq!(driver.log.last().unwrap(), "AllOff");
        assert_eq!(
            driver.done.unwrap(),
            Err("no pressure readings with the vacuum on".into())
        );
    }

    #[test]
    fn a_failed_relay_command_fails_after_all_off() {
        let mut driver = Driver::new();
        driver.fail = Some(BoardCommand::Relay(Relay::Vacuum, true));
        let driver = driver.run(&[OFF], &[999.0]);

        assert_eq!(driver.log.last().unwrap(), "AllOff");
        assert_eq!(
            driver.done.unwrap(),
            Err("Relay(Vacuum, true) failed: timeout".into())
        );
    }

    #[test]
    fn a_failed_all_off_is_still_reported_once() {
        let mut driver = Driver::new();
        driver.fail = Some(BoardCommand::AllOff);
        driver.feed(Input::Begin);

        assert_eq!(driver.log, ["AllOff", "AllOff"]);
        assert_eq!(
            driver.done.unwrap(),
            Err("AllOff failed: timeout; then ALL OFF failed: timeout".into())
        );
    }
}
