//! The automatic Capture cycle of a Scan session, as a sans-I/O core.
//!
//! [`ScanSession::on`] takes one input and the current time and returns the
//! effects the controller runs: board commands, lift requests, captures,
//! saves and Stop. It reads no clock and touches no device. The controller
//! feeds each board reply straight back before anything else, so a step that
//! awaits a reply always ends its effects with that one command.
//!
//! The session arms the lift axis once. Then one successful Capture cycle:
//!
//! 1. `VACUUM OFF`, then at least one second from its `OK`, then `PRESS?` for
//!    the Pressure baseline, then Touchdown with nothing in between. After a
//!    turn the Turn blower stays on until the Touchdown's descent cutoff.
//! 2. While the Touchdown hold presses the book flat, the Capture pair. The
//!    attempt's first valid pair is canonical.
//! 3. Vacuum and Flutter fan on, then a half-second dwell in the Touchdown
//!    hold. The page is acquired once `confirmation_samples` consecutive
//!    Pressure drops reach the Pickup threshold (the Unsealed drop + 5σ), and
//!    the rest of the dwell gives the attempt's Sealed drop. A dwell that ends
//!    first is `never_sealed`, before any lift.
//! 4. A lift to the classification anchor. From there the classifier watches
//!    for a lost seal, halfway between the Unsealed and Sealed drops. Up to
//!    the wiggle start, the vacuum-on wiggle down, Flutter fan off, up to the
//!    blower-on anchor, and Turn blower on. Classification ends there: the
//!    blower takes the page off the suction box, so a lost seal is expected.
//!    Then up to the vacuum-off anchor, vacuum off, and up to the final lift.
//!    The suction box stays there with the Turn blower on.
//! 5. Both Page records and the attempt record are saved. Only then does the
//!    next Sequence pair begin, back at step 1.
//!
//! `confirmation_samples` consecutive drops below half the Unsealed drop
//! mean a vacuum fault: at once from the end of the dwell until Turn blower
//! on, and as the dwell's verdict if it ends with them. Earlier in the dwell
//! the vacuum is still spinning up, so they do not count yet.
//!
//! A pickup failure cancels any running lift, switches the relays `ALL OFF`,
//! logs the attempt and blocks the session. A failed dwell, or a Camera
//! failure during the hold, lifts the suction box clear of the book once
//! `ALL OFF` is acknowledged; the Camera failure blocks as Capture blocked.
//! A failed save after the turn switches `ALL OFF` and blocks as Save
//! blocked, keeping the canonical pair. A session blocks only once the
//! lift operation completed or was cancelled and `ALL OFF` was acknowledged;
//! a lift fault during that cleanup, a failed board command or a refused
//! lift request latches Stop instead.
//!
//! Retry Capture runs the same attempt of the same Capture cycle again,
//! since a Camera failure before a valid pair does not establish it. Retry Save
//! switches the Turn blower back on, writes the same Page records to the
//! same paths and goes on only once they and the attempt record are saved.
//! Abort Book discards the uncommitted Capture cycle; with the relays
//! confirmed off and a park position it parks and disarms first.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};

use super::calibration::VacuumCalibration;
use super::persist::{AttemptRecord, AttemptResult, SaveRequest};
use super::workflow::ScanSession;
use super::{CaptureStatus, Relay, ScanBlock};
use crate::config::PickupProfile;
use sans_camera::CapturePair;
use sans_lift::{LiftFault, LiftOutcome, LiftRequest, PageTurnLeg, VacuumEvidence};

/// The least wait from the `VACUUM OFF` acknowledgement to the Pressure baseline.
pub(super) const BASELINE_WAIT: Duration = Duration::from_secs(1);

/// How long the Touchdown hold dwells with the vacuum on to decide the pickup.
pub(super) const DWELL: Duration = Duration::from_millis(500);

/// A Monospace command the cycle waits on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BoardCommand {
    Relay(Relay, bool),
    AllOff,
    /// `PRESS?`, answered with millibar.
    ReadPressure,
    /// `PRESS START` or `PRESS STOP`.
    PressureStream(bool),
}

/// Something that happened to the Scan session.
#[derive(Debug)]
pub(super) enum Input {
    /// The Scan session started.
    Begin,
    Captured(Result<Arc<CapturePair>, String>),
    /// The reply to the last board command; `Some` carries a `PRESS?` reading.
    Board(BoardCommand, Result<Option<f32>, String>),
    LiftRefused(String),
    /// The cycle's own lift operation finished.
    LiftFinished(LiftOutcome),
    /// The cycle's Touchdown passed the Turn-blower cutoff.
    TurnBlowerCutoff,
    /// A streamed pressure reading in millibar.
    Pressure(f32),
    Saved(Result<(), String>),
    /// The operator asked for Retry Capture.
    RetryCapture,
    /// The operator asked for Retry Save.
    RetrySave,
    /// The operator asked for Abort Book. `park_mm` is where to park, given
    /// only while Position trust is held.
    Abort {
        park_mm: Option<f32>,
    },
    /// A deadline from [`ScanSession::next_wakeup`] may have passed.
    Tick,
}

/// What the controller must do next.
#[derive(Debug)]
pub(super) enum Effect {
    Board(BoardCommand),
    Lift(LiftRequest, VacuumEvidence),
    /// Routinely cancel the cycle's running lift operation.
    CancelLift,
    Capture,
    Save(Box<SaveRequest>),
    Stop(String),
}

/// Where the Capture cycle is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Step {
    /// Waiting for [`Input::Begin`].
    Starting,
    Arming,
    /// Waiting for `VACUUM OFF` before the Pressure baseline.
    VacuumOff,
    BaselineWait {
        until: Instant,
    },
    /// Waiting for `PRESS?`.
    Baseline,
    Touchdown,
    /// The Touchdown hold presses the book while the Capture pair is taken.
    Capturing,
    /// Touchdown is done; switching the Turn blower off, vacuum and Flutter fan on.
    Pickup,
    /// The Touchdown hold dwells with the vacuum on to decide the pickup.
    Dwell {
        until: Instant,
    },
    /// A page-turn leg is running.
    Leg(PageTurnLeg),
    /// A leg finished and its relay command is out.
    AfterLeg(PageTurnLeg),
    Saving,
    /// Waiting for a lift operation to finish and `ALL OFF` after a
    /// failure, then blocking as `then`. With `lift_away`, the suction box
    /// lifts clear of the book once `ALL OFF` is acknowledged.
    CleaningUp {
        lift: bool,
        relays: bool,
        then: ScanBlock,
        lift_away: bool,
    },
    Blocked(ScanBlock),
    /// Retry Save is switching the Turn blower back on.
    RetryingSave,
    /// Abort Book is parking the suction box.
    Parking,
    /// Abort Book is disarming the lift axis.
    Disarming,
    /// Abort Book ended the session.
    Aborted,
}

/// How a failure leaves the lift axis before the session blocks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cleanup {
    /// No lift operation is running.
    None,
    /// Routinely cancel the running page-turn leg or Touchdown.
    Cancel,
    /// Lift the suction box from the Touchdown hold to the classification anchor.
    LiftAway,
}

/// The Capture-cycle state a [`ScanSession`] carries.
#[derive(Clone, Debug)]
pub(super) struct Cycle {
    pub(super) step: Step,
    /// Consecutive samples a pickup verdict needs.
    needed: u32,
    calibration: VacuumCalibration,
    record: AttemptRecord,
    /// An attempt started and its record is not yet saved.
    unlogged: bool,
    /// An exact `OK` to `VACUUM OFF` or `ALL OFF`, with no `VACUUM ON` since.
    vacuum_off: bool,
    /// The Turn blower was switched on after the last turn.
    turn_blower_on: bool,
    classifier: Option<Classifier>,
}

impl Cycle {
    pub(super) fn new(pickup: &PickupProfile, calibration: VacuumCalibration) -> Self {
        Self {
            step: Step::Starting,
            needed: pickup.confirmation_samples,
            calibration,
            record: AttemptRecord::default(),
            unlogged: false,
            vacuum_off: false,
            turn_blower_on: false,
            classifier: None,
        }
    }

    fn vacuum(&self) -> VacuumEvidence {
        if self.vacuum_off {
            VacuumEvidence::ConfirmedOff
        } else {
            VacuumEvidence::NotConfirmedOff
        }
    }
}

impl ScanSession {
    /// The next deadline the controller must report as [`Input::Tick`].
    pub(super) fn next_wakeup(&self) -> Option<Instant> {
        match self.cycle.step {
            Step::BaselineWait { until } | Step::Dwell { until } => Some(until),
            _ => None,
        }
    }

    /// Why the session is blocked, while its capture status is blocked.
    pub(super) fn blocked(&self) -> Option<ScanBlock> {
        if !matches!(self.capture, CaptureStatus::Blocked { .. }) {
            return None;
        }
        Some(match self.cycle.step {
            Step::Blocked(block) => block,
            _ => ScanBlock::Other,
        })
    }

    /// The attempt a Stop ended before its record was saved. Its result is
    /// `stopped` unless a pickup outcome was already decided.
    pub(super) fn take_unlogged(&mut self) -> Option<SaveRequest> {
        if !std::mem::take(&mut self.cycle.unlogged) {
            return None;
        }
        Some(SaveRequest {
            directory: self.directory.clone(),
            record: self.cycle.record.clone(),
            pages: None,
        })
    }

    /// Fold in one input and return the effects to run, in order.
    pub(super) fn on(&mut self, now: Instant, wall: SystemTime, input: Input) -> Vec<Effect> {
        let mut out = Vec::new();
        let step = self.cycle.step;
        match (step, input) {
            (Step::Starting, Input::Begin) => {
                // Arm belongs to attempt 1, so an Arm failure is logged too.
                self.new_record();
                self.cycle.step = Step::Arming;
                out.push(Effect::Lift(LiftRequest::Arm, self.cycle.vacuum()));
            }
            (Step::Capturing, Input::Captured(Ok(pair))) => {
                self.canonical.get_or_insert(pair);
                self.capture = CaptureStatus::Ready;
                self.cycle.step = Step::Pickup;
                self.vacuum_on(&mut out);
            }
            // The suction box leaves the book before the session blocks.
            (Step::Capturing, Input::Captured(Err(error))) => self.fail(
                AttemptResult::Failed,
                format!("Capture pair failed: {error}"),
                Cleanup::LiftAway,
                ScanBlock::Capture,
                &mut out,
            ),
            (_, Input::Board(command, Err(error))) => {
                self.stop(format!("{command:?} failed: {error}"), &mut out);
            }
            (_, Input::LiftRefused(reason)) => self.stop(reason, &mut out),
            (_, Input::LiftFinished(LiftOutcome::Fault(LiftFault::Stopped(_)))) => {
                // Stop already latched; the controller ends the session.
                self.cycle.step = Step::Blocked(ScanBlock::Other);
            }
            (Step::Arming, Input::LiftFinished(LiftOutcome::Completed(_))) => {
                self.vacuum_off_for_baseline(&mut out);
            }
            (Step::VacuumOff, Input::Board(BoardCommand::Relay(Relay::Vacuum, false), Ok(_))) => {
                self.cycle.vacuum_off = true;
                self.cycle.record.vacuum_off_at = Some(stamp(wall));
                self.cycle.step = Step::BaselineWait {
                    until: now + BASELINE_WAIT,
                };
            }
            (Step::BaselineWait { until }, Input::Tick) if now >= until => {
                self.cycle.step = Step::Baseline;
                out.push(Effect::Board(BoardCommand::ReadPressure));
            }
            (Step::Baseline, Input::Board(BoardCommand::ReadPressure, Ok(Some(mbar)))) => {
                self.cycle.record.baseline_mbar = Some(mbar);
                self.cycle.record.baseline_at = Some(stamp(wall));
                self.cycle.step = Step::Touchdown;
                let request = LiftRequest::Touchdown {
                    press_current_a: None,
                    velocity_limit_mm_s: None,
                    post_turn_page_width_mm: self
                        .cycle
                        .turn_blower_on
                        .then_some(f32::from(self.page_width_mm)),
                };
                out.push(Effect::Lift(request, self.cycle.vacuum()));
            }
            (Step::Touchdown, Input::TurnBlowerCutoff) if self.cycle.turn_blower_on => {
                out.push(turn_blower(false));
            }
            (
                Step::Touchdown | Step::Pickup,
                Input::Board(BoardCommand::Relay(Relay::TurnBlower, false), Ok(_)),
            ) => {
                self.cycle.turn_blower_on = false;
                if step == Step::Pickup {
                    self.capture_pair(&mut out);
                }
            }
            (Step::Touchdown, Input::LiftFinished(LiftOutcome::Completed(Some(hold)))) => {
                self.cycle.record.touchdown_mm = Some(hold.position_mm);
                self.cycle.record.press_current_a = Some(hold.press_current_a);
                self.cycle.step = Step::Pickup;
                if self.cycle.turn_blower_on {
                    out.push(turn_blower(false));
                } else {
                    self.capture_pair(&mut out);
                }
            }
            (Step::Pickup, Input::Board(BoardCommand::Relay(Relay::Vacuum, true), Ok(_))) => {
                out.push(Effect::Board(BoardCommand::Relay(Relay::FlutterFan, true)));
            }
            (Step::Pickup, Input::Board(BoardCommand::Relay(Relay::FlutterFan, true), Ok(_))) => {
                self.cycle.record.dwell_started_at = Some(stamp(wall));
                self.cycle.classifier =
                    Some(Classifier::new(&self.cycle.calibration, self.cycle.needed));
                self.cycle.step = Step::Dwell { until: now + DWELL };
            }
            (Step::Dwell { until }, Input::Tick) if now >= until => self.end_dwell(&mut out),
            (Step::Leg(leg), Input::LiftFinished(LiftOutcome::Completed(_))) => match leg {
                PageTurnLeg::ToClassificationStart => {
                    // A lost seal counts from the anchor on.
                    self.cycle.record.classification_started_at = Some(stamp(wall));
                    if let (Some(classifier), Some(threshold)) = (
                        self.cycle.classifier.as_mut(),
                        self.cycle.record.seal_lost_threshold_mbar,
                    ) {
                        classifier.watch_seal(threshold);
                    }
                    self.leg(PageTurnLeg::ToWiggleStart, &mut out);
                }
                PageTurnLeg::ToFinalLift => {
                    self.cycle.record.result = AttemptResult::Turned;
                    self.cycle.unlogged = false;
                    self.cycle.step = Step::Saving;
                    out.push(save(SaveRequest {
                        directory: self.directory.clone(),
                        record: self.cycle.record.clone(),
                        pages: self.canonical.clone(),
                    }));
                }
                _ => match relay_after(leg) {
                    Some((relay, on)) => {
                        self.cycle.step = Step::AfterLeg(leg);
                        out.push(Effect::Board(BoardCommand::Relay(relay, on)));
                    }
                    None => self.leg(next_leg(leg), &mut out),
                },
            },
            (Step::AfterLeg(leg), Input::Board(BoardCommand::Relay(relay, on), Ok(_))) => {
                match (relay, on) {
                    (Relay::Vacuum, false) => self.cycle.vacuum_off = true,
                    (Relay::TurnBlower, true) => {
                        // Classification ends once the blower is on: it takes
                        // the page off the suction box, so the seal goes.
                        self.cycle.turn_blower_on = true;
                        self.cycle.classifier = None;
                    }
                    _ => {}
                }
                self.leg(next_leg(leg), &mut out);
            }
            (_, Input::Pressure(mbar)) => self.classify(wall, mbar, &mut out),
            (Step::Saving, Input::Saved(Ok(()))) => {
                self.left_sequence += 2;
                self.attempt = 1;
                self.previous = self.canonical.take();
                self.new_record();
                self.vacuum_off_for_baseline(&mut out);
            }
            // The page turned: the canonical pair stays for Retry Save.
            (Step::Saving, Input::Saved(Err(error))) => self.fail(
                AttemptResult::Failed,
                format!("cannot save the Page records: {error}"),
                Cleanup::None,
                ScanBlock::Save,
                &mut out,
            ),
            (Step::CleaningUp { relays, then, .. }, Input::LiftFinished(outcome)) => {
                match outcome {
                    LiftOutcome::Fault(fault) => {
                        self.stop(format!("cleanup ended in {fault:?}"), &mut out);
                    }
                    LiftOutcome::Cancelled { position_mm } => {
                        self.cycle.record.stop_position_mm = Some(position_mm);
                        self.cleaned_up(false, relays, then, &mut out);
                    }
                    LiftOutcome::Completed(_) => self.cleaned_up(false, relays, then, &mut out),
                }
            }
            (
                Step::CleaningUp {
                    lift,
                    lift_away,
                    then,
                    ..
                },
                Input::Board(BoardCommand::AllOff, Ok(_)),
            ) => {
                self.cycle.vacuum_off = true;
                self.cycle.turn_blower_on = false;
                if lift_away {
                    // The hold still presses the book: lift off it, vacuum off.
                    self.cycle.step = Step::CleaningUp {
                        lift: true,
                        relays: true,
                        lift_away: false,
                        then,
                    };
                    let request = self.leg_request(PageTurnLeg::ToClassificationStart);
                    out.push(Effect::Lift(request, self.cycle.vacuum()));
                } else {
                    self.cleaned_up(lift, true, then, &mut out);
                }
            }
            // A Camera failure before a valid pair does not use up the attempt.
            (Step::Blocked(ScanBlock::Capture), Input::RetryCapture) => {
                self.capture = CaptureStatus::Ready;
                self.new_record();
                self.vacuum_off_for_baseline(&mut out);
            }
            (Step::Blocked(ScanBlock::Save), Input::RetrySave) => {
                // The turned page needs the Turn blower again for the next Touchdown.
                self.capture = CaptureStatus::Ready;
                self.cycle.step = Step::RetryingSave;
                out.push(turn_blower(true));
            }
            (
                Step::RetryingSave,
                Input::Board(BoardCommand::Relay(Relay::TurnBlower, true), Ok(_)),
            ) => {
                self.cycle.turn_blower_on = true;
                self.cycle.record.result = AttemptResult::Turned;
                self.cycle.record.detail = None;
                self.cycle.step = Step::Saving;
                out.push(save(SaveRequest {
                    directory: self.directory.clone(),
                    record: self.cycle.record.clone(),
                    pages: self.canonical.clone(),
                }));
            }
            (Step::Blocked(_) | Step::Starting, Input::Abort { park_mm }) => {
                self.canonical = None;
                let armed = step != Step::Starting;
                let off = self.cycle.vacuum_off && !self.cycle.turn_blower_on;
                match park_mm.filter(|_| armed && off) {
                    Some(position_mm) => {
                        self.cycle.step = Step::Parking;
                        let request = LiftRequest::MoveTo { position_mm };
                        out.push(Effect::Lift(request, self.cycle.vacuum()));
                    }
                    None => self.cycle.step = Step::Aborted,
                }
            }
            (Step::Parking, Input::LiftFinished(LiftOutcome::Completed(_))) => {
                self.cycle.step = Step::Disarming;
                out.push(Effect::Lift(LiftRequest::Disarm, self.cycle.vacuum()));
            }
            (Step::Disarming, Input::LiftFinished(LiftOutcome::Completed(_))) => {
                self.cycle.step = Step::Aborted;
            }
            (Step::Parking | Step::Disarming, Input::LiftFinished(outcome)) => {
                self.stop(format!("Abort Book {step:?} ended: {outcome:?}"), &mut out);
            }
            (Step::Touchdown | Step::Leg(_) | Step::Arming, Input::LiftFinished(outcome)) => {
                if let LiftOutcome::Cancelled { position_mm } = outcome {
                    self.cycle.record.stop_position_mm = Some(position_mm);
                }
                // The operation already finished, so there is nothing to cancel.
                self.fail(
                    AttemptResult::Failed,
                    format!("{step:?} ended: {outcome:?}"),
                    Cleanup::None,
                    ScanBlock::Other,
                    &mut out,
                );
            }
            (_, input) => log::debug!("Capture cycle in {step:?} ignored {input:?}"),
        }
        out
    }

    /// Start a Capture attempt's record; it is logged however the attempt ends.
    fn new_record(&mut self) {
        self.cycle.record = AttemptRecord {
            left_sequence: self.left_sequence,
            attempt: self.attempt,
            vacuum_working_threshold_mbar: self.cycle.calibration.vacuum_working_threshold_mbar(),
            pickup_threshold_mbar: self.cycle.calibration.pickup_threshold_mbar(),
            ..AttemptRecord::default()
        };
        self.cycle.unlogged = true;
    }

    /// The Pressure-baseline gate: `VACUUM OFF` first.
    fn vacuum_off_for_baseline(&mut self, out: &mut Vec<Effect>) {
        self.cycle.step = Step::VacuumOff;
        out.push(Effect::Board(BoardCommand::Relay(Relay::Vacuum, false)));
    }

    fn capture_pair(&mut self, out: &mut Vec<Effect>) {
        self.capture = CaptureStatus::Capturing;
        self.cycle.step = Step::Capturing;
        out.push(Effect::Capture);
    }

    fn vacuum_on(&mut self, out: &mut Vec<Effect>) {
        self.cycle.vacuum_off = false;
        out.push(Effect::Board(BoardCommand::Relay(Relay::Vacuum, true)));
    }

    fn leg(&mut self, leg: PageTurnLeg, out: &mut Vec<Effect>) {
        self.cycle.step = Step::Leg(leg);
        out.push(Effect::Lift(self.leg_request(leg), self.cycle.vacuum()));
    }

    fn leg_request(&self, leg: PageTurnLeg) -> LiftRequest {
        LiftRequest::PageTurnLeg {
            leg,
            page_width_mm: f32::from(self.page_width_mm),
        }
    }

    /// Decide the pickup at the end of the dwell.
    fn end_dwell(&mut self, out: &mut Vec<Effect>) {
        let Some(classifier) = self.cycle.classifier.as_mut() else {
            return;
        };
        let (result, detail) = match classifier.end_dwell() {
            DwellEnd::Sealed(sealed) => {
                let record = &mut self.cycle.record;
                record.sealed_drop_mbar = Some(sealed);
                record.seal_lost_threshold_mbar =
                    Some(self.cycle.calibration.seal_lost_threshold_mbar(sealed));
                self.leg(PageTurnLeg::ToClassificationStart, out);
                return;
            }
            DwellEnd::NeverSealed => (
                AttemptResult::NeverSealed,
                "pickup failed: the page did not seal",
            ),
            DwellEnd::VacuumFault => (
                AttemptResult::VacuumFault,
                "pickup failed: the vacuum is not working",
            ),
            DwellEnd::NoReadings => (
                AttemptResult::NoVerdict,
                "no pressure readings during the dwell",
            ),
        };
        self.fail(
            result,
            detail.into(),
            Cleanup::LiftAway,
            ScanBlock::Other,
            out,
        );
    }

    fn classify(&mut self, wall: SystemTime, mbar: f32, out: &mut Vec<Effect>) {
        let (Some(classifier), Some(baseline)) = (
            self.cycle.classifier.as_mut(),
            self.cycle.record.baseline_mbar,
        ) else {
            return;
        };
        if !mbar.is_finite() {
            return;
        }
        let record = &mut self.cycle.record;
        record.lowest_mbar = Some(record.lowest_mbar.map_or(mbar, |lowest| lowest.min(mbar)));
        let drop = baseline - mbar;
        let Some(verdict) = classifier.sample(drop) else {
            return;
        };
        record.trigger_drop_mbar = Some(drop);
        let (result, detail) = match verdict {
            Verdict::Acquired => {
                record.acquired_at = Some(stamp(wall));
                return;
            }
            Verdict::VacuumFault => (AttemptResult::VacuumFault, "the vacuum is not working"),
            Verdict::SealLost => (AttemptResult::SealLost, "the page lost its seal"),
        };
        // Only acquisition is decided during the dwell; the rest are in the legs.
        self.fail(
            result,
            format!("pickup failed: {detail}"),
            Cleanup::Cancel,
            ScanBlock::Other,
            out,
        );
    }

    /// End the attempt: leave the lift axis as `cleanup` says, switch the
    /// relays off, then log and block as `then` once both are confirmed.
    fn fail(
        &mut self,
        result: AttemptResult,
        detail: String,
        cleanup: Cleanup,
        then: ScanBlock,
        out: &mut Vec<Effect>,
    ) {
        log::error!("Capture cycle failed: {detail}");
        let record = &mut self.cycle.record;
        record.result = result;
        record.detail = Some(detail);
        if let Step::Leg(leg) = self.cycle.step {
            record.failed_leg = Some(format!("{leg:?}"));
        }
        let lift = matches!(cleanup, Cleanup::Cancel)
            && matches!(self.cycle.step, Step::Leg(_) | Step::Touchdown);
        if lift {
            out.push(Effect::CancelLift);
        }
        let lift_away = cleanup == Cleanup::LiftAway;
        self.cycle.classifier = None;
        self.cycle.step = Step::CleaningUp {
            lift,
            relays: false,
            then,
            lift_away,
        };
        out.push(Effect::Board(BoardCommand::AllOff));
    }

    fn cleaned_up(&mut self, lift: bool, relays: bool, then: ScanBlock, out: &mut Vec<Effect>) {
        if lift || !relays {
            self.cycle.step = Step::CleaningUp {
                lift,
                relays,
                lift_away: false,
                then,
            };
            return;
        }
        self.cycle.step = Step::Blocked(then);
        let reason = self.cycle.record.detail.clone().unwrap_or_default();
        self.capture = CaptureStatus::Blocked { reason };
        if std::mem::take(&mut self.cycle.unlogged) {
            out.push(save(SaveRequest {
                directory: self.directory.clone(),
                record: self.cycle.record.clone(),
                pages: None,
            }));
        }
    }

    fn stop(&mut self, reason: String, out: &mut Vec<Effect>) {
        log::error!("Capture cycle Stop: {reason}");
        // A pickup outcome already recorded stays; the Stop reason follows it.
        let detail = &mut self.cycle.record.detail;
        *detail = Some(match detail.take() {
            Some(earlier) => format!("{earlier}; then {reason}"),
            None => reason.clone(),
        });
        self.cycle.classifier = None;
        self.cycle.step = Step::Blocked(ScanBlock::Other);
        out.push(Effect::Stop(reason));
    }
}

fn save(request: SaveRequest) -> Effect {
    Effect::Save(Box::new(request))
}

fn turn_blower(on: bool) -> Effect {
    Effect::Board(BoardCommand::Relay(Relay::TurnBlower, on))
}

/// The relay switched after a leg completes, before the next leg.
fn relay_after(leg: PageTurnLeg) -> Option<(Relay, bool)> {
    match leg {
        PageTurnLeg::Wiggle => Some((Relay::FlutterFan, false)),
        PageTurnLeg::ToBlowerOn => Some((Relay::TurnBlower, true)),
        PageTurnLeg::ToVacuumOff => Some((Relay::Vacuum, false)),
        _ => None,
    }
}

fn next_leg(leg: PageTurnLeg) -> PageTurnLeg {
    match leg {
        PageTurnLeg::ToClassificationStart => PageTurnLeg::ToWiggleStart,
        PageTurnLeg::ToWiggleStart => PageTurnLeg::Wiggle,
        PageTurnLeg::Wiggle => PageTurnLeg::ToBlowerOn,
        PageTurnLeg::ToBlowerOn => PageTurnLeg::ToVacuumOff,
        PageTurnLeg::ToVacuumOff | PageTurnLeg::ToFinalLift => PageTurnLeg::ToFinalLift,
    }
}

/// RFC 3339 UTC with milliseconds.
fn stamp(wall: SystemTime) -> String {
    DateTime::<Utc>::from(wall).to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A pickup classification from consecutive raw Pressure-drop samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Verdict {
    VacuumFault,
    Acquired,
    SealLost,
}

/// How the dwell ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum DwellEnd {
    /// Acquired, with the attempt's Sealed drop.
    Sealed(f32),
    /// Readings arrived, but the page never sealed.
    NeverSealed,
    /// The dwell ended with drops still below the Vacuum-working threshold.
    VacuumFault,
    /// No reading arrived.
    NoReadings,
}

/// Counts consecutive raw Pressure drops against the calibrated thresholds,
/// with no smoothing. During the dwell, `needed` drops at the Pickup
/// threshold acquire the page; once [`Classifier::watch_seal`] sets the
/// Seal-lost threshold, `needed` drops below it lose the seal. `needed`
/// drops below the Vacuum-working threshold are a vacuum fault after the
/// dwell, and decide its end; during it the vacuum is still spinning up.
#[derive(Clone, Debug)]
pub(super) struct Classifier {
    working_mbar: f32,
    pickup_mbar: f32,
    seal_lost_mbar: Option<f32>,
    needed: u32,
    dwelling: bool,
    /// Whether any reading arrived during the dwell.
    dwell_readings: bool,
    /// Once acquired: the confirming drop, then the sum and count of the
    /// dwell's drops after it.
    sealed: Option<(f32, f32, u32)>,
    weak_run: u32,
    strong_run: u32,
    unsealed_run: u32,
}

impl Classifier {
    pub(super) fn new(calibration: &VacuumCalibration, needed: u32) -> Self {
        Self {
            working_mbar: calibration.vacuum_working_threshold_mbar(),
            pickup_mbar: calibration.pickup_threshold_mbar(),
            seal_lost_mbar: None,
            needed,
            dwelling: true,
            dwell_readings: false,
            sealed: None,
            weak_run: 0,
            strong_run: 0,
            unsealed_run: 0,
        }
    }

    /// Count one sample's Pressure drop; a verdict once one is reached.
    pub(super) fn sample(&mut self, drop_mbar: f32) -> Option<Verdict> {
        let run = |run: u32, counts: bool| if counts { run + 1 } else { 0 };
        self.weak_run = run(self.weak_run, drop_mbar < self.working_mbar);
        if self.weak_run >= self.needed && !self.dwelling {
            return Some(Verdict::VacuumFault);
        }
        if self.dwelling {
            self.dwell_readings = true;
            if let Some((_, sum, count)) = &mut self.sealed {
                *sum += drop_mbar;
                *count += 1;
                return None;
            }
            self.strong_run = run(self.strong_run, drop_mbar >= self.pickup_mbar);
            if self.strong_run >= self.needed {
                self.sealed = Some((drop_mbar, 0.0, 0));
                return Some(Verdict::Acquired);
            }
            return None;
        }
        let threshold = self.seal_lost_mbar?;
        self.unsealed_run = run(self.unsealed_run, drop_mbar < threshold);
        (self.unsealed_run >= self.needed).then_some(Verdict::SealLost)
    }

    /// End the dwell. A dwell ending on a weak run is a vacuum fault, even
    /// after acquisition. An acquired page's Sealed drop is the mean of the
    /// rest of the dwell, or the confirming drop if no reading followed it.
    pub(super) fn end_dwell(&mut self) -> DwellEnd {
        self.dwelling = false;
        if self.weak_run >= self.needed {
            return DwellEnd::VacuumFault;
        }
        match self.sealed {
            Some((confirming, _, 0)) => DwellEnd::Sealed(confirming),
            Some((_, sum, count)) => DwellEnd::Sealed(sum / count as f32),
            None if self.dwell_readings => DwellEnd::NeverSealed,
            None => DwellEnd::NoReadings,
        }
    }

    /// Watch for a lost seal from now on.
    pub(super) fn watch_seal(&mut self, seal_lost_mbar: f32) {
        self.seal_lost_mbar = Some(seal_lost_mbar);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use sans_camera::{CameraRole, CapturedFrame, CropGeometry};
    use sans_lift::TouchdownHold;

    const BASELINE: f32 = 1000.0;

    /// Unsealed drop 1.0 mbar, σ 0.05 mbar: the Pickup threshold is 1.25 and
    /// the Vacuum-working threshold 0.5. A 2.0 Sealed drop loses its seal below 1.5.
    fn calibration() -> VacuumCalibration {
        VacuumCalibration {
            vacuum_off_mbar: BASELINE,
            vacuum_on_mbar: BASELINE - 1.0,
            unsealed_drop_mbar: 1.0,
            sigma_mbar: 0.05,
        }
    }

    fn classifier() -> Classifier {
        Classifier::new(&calibration(), 3)
    }

    fn verdicts(classifier: &mut Classifier, drops: &[f32]) -> Vec<Verdict> {
        drops
            .iter()
            .filter_map(|drop| classifier.sample(*drop))
            .collect()
    }

    fn pair() -> CapturePair {
        let frame = |role| {
            CapturedFrame::from_rgb8(
                role,
                1,
                1,
                vec![9; 3],
                SystemTime::UNIX_EPOCH,
                CropGeometry {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
            )
            .unwrap()
        };
        CapturePair {
            left: frame(CameraRole::Left),
            right: frame(CameraRole::Right),
        }
    }

    fn hold() -> LiftOutcome {
        LiftOutcome::Completed(Some(TouchdownHold {
            position_mm: -250.0,
            press_current_a: 2.0,
            hold_limit_mm: -252.0,
        }))
    }

    /// One readable line per effect, for ordering assertions.
    fn describe(effect: &Effect) -> String {
        match effect {
            Effect::Board(BoardCommand::Relay(relay, on)) => {
                format!("{relay:?} {}", if *on { "on" } else { "off" })
            }
            Effect::Board(BoardCommand::AllOff) => "ALL OFF".into(),
            Effect::Board(BoardCommand::ReadPressure) => "PRESS?".into(),
            Effect::Board(command) => format!("{command:?}"),
            Effect::Lift(LiftRequest::Arm, _) => "Arm".into(),
            Effect::Lift(
                LiftRequest::Touchdown {
                    post_turn_page_width_mm,
                    ..
                },
                vacuum,
            ) => format!("Touchdown {post_turn_page_width_mm:?} {vacuum:?}"),
            Effect::Lift(LiftRequest::PageTurnLeg { leg, .. }, vacuum) => {
                format!("{leg:?} {vacuum:?}")
            }
            Effect::Lift(request, _) => format!("{request:?}"),
            Effect::CancelLift => "cancel".into(),
            Effect::Capture => "capture".into(),
            Effect::Save(request) => format!(
                "save {:?} {} pages={}",
                request.record.result,
                request.record.left_sequence,
                request.pages.is_some()
            ),
            Effect::Stop(reason) => format!("Stop {reason}"),
        }
    }

    /// Plays the controller: answers board commands at once, finishes lift
    /// operations on request and records every effect.
    struct Driver {
        session: ScanSession,
        now: Instant,
        wall: SystemTime,
        log: Vec<String>,
        /// The running lift request, if any.
        lift: Option<LiftRequest>,
        /// The `PRESS?` reply.
        baseline: f32,
    }

    impl Driver {
        fn new() -> Self {
            let pickup = PickupProfile {
                confirmation_samples: 3,
            };
            let session = ScanSession::new(PathBuf::from("/session"), 200, &pickup, calibration());
            Self {
                session,
                now: Instant::now(),
                wall: SystemTime::UNIX_EPOCH,
                log: Vec::new(),
                lift: None,
                baseline: BASELINE,
            }
        }

        fn feed(&mut self, input: Input) {
            let mut inputs = vec![input];
            while let Some(input) = inputs.pop() {
                for effect in self.session.on(self.now, self.wall, input) {
                    self.log.push(describe(&effect));
                    match effect {
                        Effect::Board(command) => {
                            let reply = match command {
                                BoardCommand::ReadPressure => Some(self.baseline),
                                _ => None,
                            };
                            inputs.push(Input::Board(command, Ok(reply)));
                        }
                        Effect::Lift(request, _) => self.lift = Some(request),
                        _ => {}
                    }
                }
            }
        }

        fn advance(&mut self, by: Duration) {
            self.now += by;
            self.wall += by;
            self.feed(Input::Tick);
        }

        /// Finish the running lift operation with `outcome`.
        fn finish(&mut self, outcome: LiftOutcome) {
            assert!(self.lift.take().is_some(), "no lift operation is running");
            self.feed(Input::LiftFinished(outcome));
        }

        fn pressure(&mut self, drop: f32, samples: usize) {
            for _ in 0..samples {
                self.feed(Input::Pressure(self.baseline - drop));
            }
        }

        fn take_log(&mut self) -> Vec<String> {
            std::mem::take(&mut self.log)
        }

        /// From the attempt's start to the dwell in the Touchdown hold.
        fn run_to_dwell(&mut self) {
            if self.session.cycle.step == Step::Starting {
                self.feed(Input::Begin);
                self.finish(LiftOutcome::Completed(None));
            }
            self.advance(BASELINE_WAIT);
            self.finish(hold());
            self.feed(Input::Captured(Ok(Arc::new(pair()))));
        }

        /// Acquire the page with a 2.0 mbar Sealed drop and end the dwell.
        fn acquire(&mut self) {
            self.pressure(2.0, 3);
            self.advance(DWELL);
        }

        /// From the dwell to the save request at the final lift.
        fn turn(&mut self) {
            self.acquire();
            for _ in 0..6 {
                self.finish(LiftOutcome::Completed(None));
            }
        }
    }

    #[test]
    fn the_dwell_acquires_from_consecutive_raw_drops_at_the_pickup_threshold() {
        assert_eq!(
            verdicts(&mut classifier(), &[1.25, 3.0, 1.25]),
            [Verdict::Acquired]
        );
        // A sample below the threshold restarts the run.
        assert_eq!(verdicts(&mut classifier(), &[1.3, 1.3, 1.2, 1.3, 1.3]), []);
        // The Unsealed drop alone never acquires; the dwell's end decides.
        let mut unsealed = classifier();
        assert_eq!(verdicts(&mut unsealed, &[1.0; 10]), []);
        assert_eq!(unsealed.end_dwell(), DwellEnd::NeverSealed);
        assert_eq!(classifier().end_dwell(), DwellEnd::NoReadings);
    }

    #[test]
    fn the_sealed_drop_is_the_mean_of_the_dwell_after_acquisition() {
        let mut classifier = classifier();
        // The confirming 1.3 is left out: the rest of the dwell averages 2.0.
        verdicts(&mut classifier, &[0.9, 2.0, 2.0, 1.3, 3.0, 1.0]);

        assert_eq!(classifier.end_dwell(), DwellEnd::Sealed(2.0));
        // After the dwell, readings no longer move the Sealed drop or acquire.
        assert_eq!(verdicts(&mut classifier, &[9.0; 3]), []);
        // Acquired on the dwell's last reading: the confirming drop stands in.
        let mut late = self::classifier();
        verdicts(&mut late, &[1.3, 1.3, 1.7]);
        assert_eq!(late.end_dwell(), DwellEnd::Sealed(1.7));
    }

    #[test]
    fn a_vacuum_fault_is_three_drops_below_half_the_unsealed_drop() {
        // The vacuum spins up during the dwell, so weak drops there decide
        // only how it ends.
        let mut spinning_up = classifier();
        assert_eq!(verdicts(&mut spinning_up, &[0.0, 0.1, 0.49, 1.0]), []);
        assert_eq!(spinning_up.end_dwell(), DwellEnd::NeverSealed);
        let mut weak = classifier();
        assert_eq!(verdicts(&mut weak, &[1.0, 0.49, 0.1, 0.0]), []);
        assert_eq!(weak.end_dwell(), DwellEnd::VacuumFault);
        // Also once acquired: the vacuum gave out before the dwell ended.
        let mut collapsed = classifier();
        assert_eq!(
            verdicts(&mut collapsed, &[2.0, 2.0, 2.0, 0.4, 0.4, 0.4]),
            [Verdict::Acquired]
        );
        assert_eq!(collapsed.end_dwell(), DwellEnd::VacuumFault);
        // After the dwell each run counts at once, during the legs.
        let mut acquired = classifier();
        verdicts(&mut acquired, &[2.0; 3]);
        acquired.end_dwell();
        assert_eq!(verdicts(&mut acquired, &[0.5; 3]), []);
        assert_eq!(
            verdicts(&mut acquired, &[0.49, 0.1, 0.0]),
            [Verdict::VacuumFault]
        );
    }

    #[test]
    fn the_seal_is_lost_below_halfway_between_the_unsealed_and_sealed_drops() {
        let mut classifier = classifier();
        verdicts(&mut classifier, &[2.0; 3]);
        let DwellEnd::Sealed(sealed) = classifier.end_dwell() else {
            panic!("not acquired");
        };
        // Before the anchor nothing but a vacuum fault counts.
        assert_eq!(verdicts(&mut classifier, &[1.0; 3]), []);

        classifier.watch_seal(calibration().seal_lost_threshold_mbar(sealed));
        assert_eq!(verdicts(&mut classifier, &[1.5; 5]), [], "at the threshold");
        assert_eq!(
            verdicts(&mut classifier, &[1.49, 1.49, 1.6, 1.49, 1.49, 1.49]),
            [Verdict::SealLost]
        );
    }

    #[test]
    fn first_cycle_arms_waits_a_second_for_the_baseline_and_captures_during_the_hold() {
        let mut driver = Driver::new();
        driver.feed(Input::Begin);
        assert_eq!(driver.take_log(), ["Arm"]);
        driver.finish(LiftOutcome::Completed(None));
        assert_eq!(driver.take_log(), ["Vacuum off"]);
        assert_eq!(
            driver.session.cycle.record.vacuum_off_at.as_deref(),
            Some("1970-01-01T00:00:00.000Z")
        );

        driver.advance(BASELINE_WAIT - Duration::from_millis(1));
        assert!(driver.take_log().is_empty(), "too early for the baseline");
        driver.advance(Duration::from_millis(1));

        // Touchdown follows the baseline reply with nothing in between.
        assert_eq!(driver.take_log(), ["PRESS?", "Touchdown None ConfirmedOff"]);
        let record = &driver.session.cycle.record;
        assert_eq!(record.baseline_mbar, Some(BASELINE));
        assert_eq!(
            record.baseline_at.as_deref(),
            Some("1970-01-01T00:00:01.000Z")
        );
        assert_eq!(record.pickup_threshold_mbar, 1.25);
        assert_eq!(record.vacuum_working_threshold_mbar, 0.5);

        // The pair is taken while the Touchdown hold presses the book.
        driver.finish(hold());
        assert_eq!(driver.take_log(), ["capture"]);
        assert_eq!(driver.session.capture, CaptureStatus::Capturing);
        assert!(driver.session.canonical.is_none());
        driver.feed(Input::Captured(Ok(Arc::new(pair()))));
        assert_eq!(
            driver.take_log(),
            ["Vacuum on", "FlutterFan on"],
            "the hold dwells before any lift"
        );
        assert!(driver.session.canonical.is_some());
        assert_eq!(driver.session.capture, CaptureStatus::Ready);
        assert_eq!(
            driver.session.next_wakeup(),
            Some(driver.now + DWELL),
            "half a second"
        );
    }

    #[test]
    fn an_arm_fault_is_logged_as_attempt_one() {
        let mut driver = Driver::new();
        driver.feed(Input::Begin);
        driver.take_log();
        driver.finish(LiftOutcome::Fault(LiftFault::CommandRejected(
            "busy".into(),
        )));

        assert_eq!(driver.take_log(), ["ALL OFF", "save Failed 0 pages=false"]);
        assert_eq!(driver.session.cycle.record.attempt, 1);
    }

    /// From Begin to a failed Capture pair during the Touchdown hold.
    fn fail_capture(driver: &mut Driver) {
        driver.feed(Input::Begin);
        driver.finish(LiftOutcome::Completed(None));
        driver.advance(BASELINE_WAIT);
        driver.finish(hold());
        driver.take_log();
        driver.feed(Input::Captured(Err("Right Camera timed out".into())));
    }

    #[test]
    fn a_failed_capture_lifts_clear_confirms_all_off_and_blocks_as_capture_blocked() {
        let mut driver = Driver::new();
        driver.session.previous = Some(Arc::new(pair()));
        fail_capture(&mut driver);

        assert_eq!(
            driver.take_log(),
            ["ALL OFF", "ToClassificationStart ConfirmedOff"],
            "the box leaves the book once the relays are off, before the session blocks"
        );
        assert_eq!(
            driver.session.blocked(),
            None,
            "not before the lift is done"
        );
        driver.finish(LiftOutcome::Completed(None));

        assert_eq!(driver.take_log(), ["save Failed 0 pages=false"]);
        assert_eq!(driver.session.blocked(), Some(ScanBlock::Capture));
        assert_eq!(
            driver.session.capture,
            CaptureStatus::Blocked {
                reason: "Capture pair failed: Right Camera timed out".into()
            }
        );
        assert!(driver.session.canonical.is_none());
        assert!(driver.session.previous.is_some(), "the last previews stay");
    }

    #[test]
    fn a_lift_fault_while_lifting_clear_stops_instead_of_blocking() {
        let mut driver = Driver::new();
        fail_capture(&mut driver);
        driver.take_log();
        driver.finish(LiftOutcome::Fault(LiftFault::TimedOut));

        let log = driver.take_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with("Stop cleanup ended in TimedOut"),
            "{log:?}"
        );
        assert_eq!(driver.session.blocked(), None);
        assert_eq!(
            driver.session.take_unlogged().unwrap().record.result,
            AttemptResult::Failed
        );
    }

    #[test]
    fn retry_capture_reruns_the_same_attempt_of_the_same_capture_cycle() {
        let mut driver = Driver::new();
        fail_capture(&mut driver);
        driver.finish(LiftOutcome::Completed(None));
        driver.take_log();
        // Only Capture blocked offers Retry Capture.
        driver.feed(Input::RetrySave);
        assert!(driver.take_log().is_empty());

        driver.feed(Input::RetryCapture);
        assert_eq!(driver.take_log(), ["Vacuum off"]);
        assert_eq!(
            (driver.session.left_sequence, driver.session.attempt),
            (0, 1)
        );
        assert_eq!(driver.session.capture, CaptureStatus::Ready);
        driver.advance(BASELINE_WAIT);
        driver.finish(hold());
        driver.feed(Input::Captured(Ok(Arc::new(pair()))));
        assert!(driver.session.canonical.is_some());
        assert_eq!(driver.session.cycle.record.attempt, 1);
    }

    #[test]
    fn retry_save_switches_the_turn_blower_on_and_saves_the_same_pages_again() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.turn();
        driver.feed(Input::Saved(Err("disk full".into())));
        assert_eq!(driver.session.blocked(), Some(ScanBlock::Save));
        driver.take_log();

        driver.feed(Input::RetrySave);
        assert_eq!(
            driver.take_log(),
            ["TurnBlower on", "save Turned 0 pages=true"]
        );
        assert_eq!(driver.session.cycle.record.detail, None);
        driver.feed(Input::Saved(Err("still full".into())));
        assert_eq!(driver.take_log(), ["ALL OFF"]);
        assert_eq!(driver.session.blocked(), Some(ScanBlock::Save));
        assert_eq!(
            driver.session.left_sequence, 0,
            "never advanced by a failure"
        );

        driver.feed(Input::RetrySave);
        driver.take_log();
        driver.feed(Input::Saved(Ok(())));
        assert_eq!(driver.session.left_sequence, 2);
        assert!(driver.session.canonical.is_none());
        assert!(driver.session.previous.is_some());
        driver.advance(BASELINE_WAIT);
        assert_eq!(
            driver.take_log(),
            ["Vacuum off", "PRESS?", "Touchdown Some(200.0) ConfirmedOff"],
            "the next Touchdown cuts the Turn blower as after any turn"
        );
    }

    #[test]
    fn abort_book_parks_and_disarms_when_off_is_confirmed_and_a_park_is_given() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.turn();
        driver.feed(Input::Saved(Err("disk full".into())));
        driver.take_log();

        driver.feed(Input::Abort {
            park_mm: Some(-5.0),
        });
        assert_eq!(driver.take_log(), ["MoveTo { position_mm: -5.0 }"]);
        assert!(
            driver.session.canonical.is_none(),
            "the uncommitted pair is discarded"
        );
        driver.finish(LiftOutcome::Completed(None));
        assert_eq!(driver.take_log(), ["Disarm"]);
        driver.finish(LiftOutcome::Completed(None));
        assert_eq!(driver.session.cycle.step, Step::Aborted);
        assert_eq!(driver.session.left_sequence, 0);
    }

    #[test]
    fn abort_book_without_a_park_ends_the_session_without_motion() {
        let mut driver = Driver::new();
        fail_capture(&mut driver);
        driver.finish(LiftOutcome::Completed(None));
        driver.take_log();

        driver.feed(Input::Abort { park_mm: None });
        assert!(driver.take_log().is_empty());
        assert_eq!(driver.session.cycle.step, Step::Aborted);
    }

    #[test]
    fn a_failed_park_stops() {
        let mut driver = Driver::new();
        fail_capture(&mut driver);
        driver.finish(LiftOutcome::Completed(None));
        driver.feed(Input::Abort {
            park_mm: Some(-5.0),
        });
        driver.take_log();
        driver.finish(LiftOutcome::Fault(LiftFault::TimedOut));

        let log = driver.take_log();
        assert!(
            log[0].starts_with("Stop Abort Book Parking ended"),
            "{log:?}"
        );
    }

    #[test]
    fn a_successful_turn_follows_the_anchors_and_saves_before_the_next_sequence_pair() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.take_log();
        driver.turn();

        assert_eq!(
            driver.take_log(),
            [
                "ToClassificationStart NotConfirmedOff",
                "ToWiggleStart NotConfirmedOff",
                "Wiggle NotConfirmedOff",
                "FlutterFan off",
                "ToBlowerOn NotConfirmedOff",
                "TurnBlower on",
                "ToVacuumOff NotConfirmedOff",
                "Vacuum off",
                "ToFinalLift ConfirmedOff",
                "save Turned 0 pages=true",
            ]
        );
        let record = &driver.session.cycle.record;
        assert_eq!(record.sealed_drop_mbar, Some(2.0));
        assert_eq!(record.seal_lost_threshold_mbar, Some(1.5));
        assert!(record.acquired_at.is_some() && record.classification_started_at.is_some());
        assert_eq!(
            driver.session.left_sequence, 0,
            "not advanced before the save"
        );
        // Classification ended at Turn blower on: a lost seal no longer counts.
        driver.pressure(0.0, 3);
        assert!(driver.take_log().is_empty());

        driver.feed(Input::Saved(Ok(())));
        assert_eq!(
            driver.take_log(),
            ["Vacuum off"],
            "the next attempt, no Arm"
        );
        assert_eq!(
            (driver.session.left_sequence, driver.session.attempt),
            (2, 1)
        );
        assert!(driver.session.canonical.is_none());
        assert!(driver.session.previous.is_some());
        assert_eq!(driver.session.preview_sequences(), Some([0, 1]));
    }

    #[test]
    fn the_next_touchdown_keeps_the_turn_blower_until_its_cutoff() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.turn();
        driver.take_log();
        driver.feed(Input::Saved(Ok(())));
        driver.advance(BASELINE_WAIT);
        assert_eq!(
            driver.take_log(),
            ["Vacuum off", "PRESS?", "Touchdown Some(200.0) ConfirmedOff"],
            "no Arm and no blower command before the cutoff"
        );
        driver.feed(Input::TurnBlowerCutoff);
        driver.feed(Input::TurnBlowerCutoff);
        assert_eq!(driver.take_log(), ["TurnBlower off"]);

        driver.finish(hold());
        assert_eq!(driver.take_log(), ["capture"]);
        driver.feed(Input::Captured(Ok(Arc::new(pair()))));
        assert_eq!(driver.take_log(), ["Vacuum on", "FlutterFan on"]);
        assert_eq!(driver.session.cycle.record.left_sequence, 2);
    }

    #[test]
    fn a_touchdown_without_a_cutoff_switches_the_turn_blower_off_before_the_capture() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.turn();
        driver.feed(Input::Saved(Ok(())));
        driver.advance(BASELINE_WAIT);
        driver.take_log();

        driver.finish(hold());
        assert_eq!(
            driver.take_log(),
            ["TurnBlower off", "capture"],
            "the blower is off before the pair is taken"
        );
    }

    #[test]
    fn the_vacuum_spinning_up_at_the_start_of_the_dwell_is_not_a_fault() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.take_log();
        // As logged on the machine: no drop yet, right after VACUUM ON.
        driver.pressure(0.0, 3);
        assert!(driver.take_log().is_empty());

        driver.acquire();
        assert_eq!(driver.take_log(), ["ToClassificationStart NotConfirmedOff"]);
    }

    #[test]
    fn dwell_failures_switch_all_off_lift_off_the_book_log_and_block() {
        for (drop, samples, result) in [
            (1.0, 5, AttemptResult::NeverSealed),
            (0.0, 3, AttemptResult::VacuumFault),
            (0.0, 0, AttemptResult::NoVerdict),
        ] {
            let mut driver = Driver::new();
            driver.run_to_dwell();
            driver.take_log();
            driver.pressure(drop, samples);
            driver.advance(DWELL);

            // Decided in the hold: nothing lifts before the relays are off.
            assert_eq!(
                driver.take_log(),
                ["ALL OFF", "ToClassificationStart ConfirmedOff"],
                "{result:?}"
            );
            assert_eq!(driver.session.capture, CaptureStatus::Ready);
            driver.finish(LiftOutcome::Completed(None));
            assert_eq!(
                driver.take_log(),
                [format!("save {result:?} 0 pages=false")]
            );
            assert!(matches!(
                driver.session.capture,
                CaptureStatus::Blocked { .. }
            ));
            let record = &driver.session.cycle.record;
            assert_eq!(record.sealed_drop_mbar, None);
            assert_eq!(record.failed_leg, None);
            assert_eq!(driver.session.left_sequence, 0);
        }
    }

    #[test]
    fn the_blower_taking_the_page_off_is_not_a_lost_seal() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.acquire();
        for _ in 0..4 {
            driver.finish(LiftOutcome::Completed(None));
        }
        assert_eq!(
            driver.take_log().last().map(String::as_str),
            Some("ToVacuumOff NotConfirmedOff")
        );

        driver.pressure(1.0, 3);
        driver.pressure(0.0, 3);
        assert!(driver.take_log().is_empty(), "the turn goes on");
        driver.finish(LiftOutcome::Completed(None));
        driver.finish(LiftOutcome::Completed(None));
        assert_eq!(
            driver.take_log(),
            [
                "Vacuum off",
                "ToFinalLift ConfirmedOff",
                "save Turned 0 pages=true"
            ]
        );
    }

    #[test]
    fn a_lost_seal_from_the_anchor_on_cancels_the_leg_and_logs_where_it_stopped() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.acquire();
        // On the way to the anchor a weak seal does not count yet.
        driver.pressure(1.0, 3);
        driver.finish(LiftOutcome::Completed(None));
        driver.take_log();
        driver.pressure(1.4, 3);
        assert_eq!(driver.take_log(), ["cancel", "ALL OFF"]);

        driver.finish(LiftOutcome::Cancelled {
            position_mm: -150.0,
        });
        let log = driver.take_log();
        assert_eq!(log, ["save SealLost 0 pages=false"]);
        let record = &driver.session.cycle.record;
        assert_eq!(record.stop_position_mm, Some(-150.0));
        assert_eq!(record.failed_leg.as_deref(), Some("ToWiggleStart"));
        assert_eq!(record.trigger_drop_mbar, Some(BASELINE - (BASELINE - 1.4)));
    }

    #[test]
    fn a_leg_that_faults_by_itself_is_not_cancelled_again_and_still_blocks() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.acquire();
        driver.take_log();
        driver.finish(LiftOutcome::Fault(LiftFault::TimedOut));

        assert_eq!(
            driver.take_log(),
            ["ALL OFF", "save Failed 0 pages=false"],
            "no cancel of an operation that already finished"
        );
        assert_eq!(driver.session.cycle.step, Step::Blocked(ScanBlock::Other));
        let record = &driver.session.cycle.record;
        assert_eq!(record.failed_leg.as_deref(), Some("ToClassificationStart"));
    }

    #[test]
    fn a_failed_relay_command_stops_and_starts_no_lift() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.take_log();
        // As if VACUUM ON had failed during the live Touchdown hold.
        driver.session.cycle.step = Step::Pickup;
        let effects = driver.session.on(
            driver.now,
            driver.wall,
            Input::Board(
                BoardCommand::Relay(Relay::Vacuum, true),
                Err("timeout".into()),
            ),
        );

        assert_eq!(
            effects.iter().map(describe).collect::<Vec<_>>(),
            ["Stop Relay(Vacuum, true) failed: timeout"]
        );
        let stopped = driver.session.take_unlogged().unwrap();
        assert_eq!(stopped.record.result, AttemptResult::Stopped);
        assert!(driver.session.take_unlogged().is_none(), "logged once");
    }

    #[test]
    fn a_failed_cleanup_stops_but_keeps_the_pickup_outcome() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        for _ in 0..3 {
            let effects = driver
                .session
                .on(driver.now, driver.wall, Input::Pressure(BASELINE));
            assert!(effects.is_empty());
        }
        let effects = driver
            .session
            .on(driver.now + DWELL, driver.wall + DWELL, Input::Tick);
        assert_eq!(
            effects.iter().map(describe).collect::<Vec<_>>(),
            ["ALL OFF"]
        );
        let effects = driver.session.on(
            driver.now,
            driver.wall,
            Input::Board(BoardCommand::AllOff, Err("timeout".into())),
        );

        assert!(matches!(effects.as_slice(), [Effect::Stop(_)]));
        let stopped = driver.session.take_unlogged().unwrap();
        assert_eq!(stopped.record.result, AttemptResult::VacuumFault);
        assert_eq!(
            stopped.record.detail.as_deref(),
            Some("pickup failed: the vacuum is not working; then AllOff failed: timeout")
        );
    }

    #[test]
    fn a_failed_save_blocks_without_advancing() {
        let mut driver = Driver::new();
        driver.run_to_dwell();
        driver.turn();
        driver.take_log();
        driver.feed(Input::Saved(Err("disk full".into())));

        assert_eq!(
            driver.take_log(),
            ["ALL OFF"],
            "the turned record was already sent"
        );
        assert_eq!(driver.session.left_sequence, 0);
        assert!(driver.session.canonical.is_some(), "kept for #29");
    }
}
