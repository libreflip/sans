//! Lift-axis seam: requests, link events, `ALL OFF` replies and time in;
//! link commands and one ordered event queue out.
//!
//! `LiftAxis` runs against the real link engine and the fake Fibre board.
//! Its writer queues each submission, and the rig forwards them to the
//! engine after every call. Time is a parameter, so there are no threads,
//! sleeps or clock fake. Tests script the board's position, velocity,
//! current, state and errors, and the Monospace `ALL OFF` replies. These are
//! fake-backed host results against upstream semantics, not hardware
//! evidence.

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use sans_lift::fixture::LIFT_AXIS;
use sans_lift::{
    AxisSettings, ClearRefused, LiftAxis, LiftConfig, LiftEvent, LiftFault, LiftOutcome,
    LiftRejection, LiftRequest, LiftSettings, LiftStatus, OperationId, PageTurnLeg, StopCause,
    StopEvidence, StopStatus, StopVerdict, TouchdownHold, VacuumEvidence,
};
use sans_odrive::fake_fibre::*;
use sans_odrive::{
    AxisDirection, LinkClosed, LinkCommand, LinkConfig, LinkEngine, LinkEvent, LinkSettings,
    LinkWriter, Priority, Submission, Ticket,
};

use LiftRequest::{Arm, Home, MoveTo, PageTurnLeg as Leg, Touchdown};
use VacuumEvidence::{ConfirmedOff as Off, NotConfirmedOff as Unknown};

/// Test press current, below the fake board's 4.8 A limit.
const PRESS_A: f32 = 2.0;

/// The fixture lift axis with one change to its commissioned axis.
fn with_axis(edit: impl FnOnce(&mut AxisSettings)) -> LiftSettings {
    let mut settings = LIFT_AXIS;
    edit(settings.axis.as_mut().unwrap());
    settings
}

fn touchdown(press_current_a: f32, velocity_limit_mm_s: Option<f32>) -> LiftRequest {
    Touchdown {
        press_current_a: Some(press_current_a),
        velocity_limit_mm_s,
        post_turn_page_width_mm: None,
    }
}

const LIFT_AWAY_WRITES: &[u16] = &[
    INPUT_VEL,
    INPUT_POS,
    CONTROL_MODE,
    INPUT_TORQUE,
    INPUT_MODE,
    CONTROLLER_VEL_LIMIT,
    CURRENT_MODE_VEL_LIMIT,
    INPUT_POS,
];

/// Tickets for link-only submissions that bypass the lift axis.
const LINK_ONLY_TICKETS: u64 = 1_000_000;

struct Rig {
    engine: LinkEngine,
    board: FakeFibre,
    lift: LiftAxis,
    /// What the lift axis's writer queued; `None` once the link is closed.
    submissions: Option<Receiver<Submission>>,
    /// The next `ALL OFF` replies; `Ok` once the script runs out.
    relay_replies: Vec<Result<(), String>>,
    /// The wait each `ALL OFF` was given.
    relay_calls: Vec<Duration>,
    now: Instant,
    /// The latest ticket the lift axis submitted.
    tickets: u64,
    link_only_tickets: u64,
    sign: f32,
    /// Every packet transmitted, with its urgent flag.
    wire: Vec<(bool, Received)>,
    link_events: Vec<(Instant, LinkEvent)>,
    events: Vec<LiftEvent>,
}

/// Call one `LiftAxis` entry with the scripted `ALL OFF` port, then forward
/// its submissions and collect its events.
macro_rules! call {
    ($rig:expr, |$lift:ident, $now:ident, $all_off:ident| $body:expr) => {{
        let rig: &mut Rig = $rig;
        let $now = rig.now;
        let result = {
            let mut port = relays(&mut rig.relay_calls, &mut rig.relay_replies);
            let $all_off: &mut sans_lift::AllOff<'_> = &mut port;
            let $lift = &mut rig.lift;
            $body
        };
        rig.forward();
        result
    }};
}

impl Rig {
    fn new(settings: LiftSettings) -> Self {
        let geometry = settings.axis.as_ref().map(|axis| axis.geometry.clone());
        let sign = match geometry.as_ref().map(|geometry| geometry.direction) {
            Some(AxisDirection::Reversed) => -1.0,
            _ => 1.0,
        };
        let link = LinkConfig::new(LinkSettings {
            usb_serial: "316536713335".into(),
            axis: settings.board_axis,
            poll_interval: Duration::from_millis(20),
            telemetry_max_age: settings.telemetry_max_age,
            request_deadline: Duration::from_millis(100),
            urgent_deadline: settings.urgent_deadline,
            gate_deadline: Duration::from_millis(5000),
            geometry,
        })
        .unwrap();
        let (sender, submissions) = mpsc::channel();
        let writer =
            LinkWriter::new(move |submission| sender.send(submission).map_err(|_| LinkClosed));
        let mut rig = Self {
            engine: LinkEngine::new(link, 0x1234),
            board: FakeFibre::compatible(),
            lift: LiftAxis::new(LiftConfig::new(settings).unwrap(), writer),
            submissions: Some(submissions),
            relay_replies: Vec::new(),
            relay_calls: Vec::new(),
            now: Instant::now(),
            tickets: 0,
            link_only_tickets: LINK_ONLY_TICKETS,
            sign,
            wire: Vec::new(),
            link_events: Vec::new(),
            events: Vec::new(),
        };
        rig.connect();
        rig
    }

    /// Start a connection attempt, as a reconnect does, and run its gate.
    fn connect(&mut self) {
        self.engine.begin_attempt(self.now);
        self.settle();
        self.engine.transport_opened(self.now, "316536713335");
        self.settle();
        self.run_for(5);
    }

    /// Close the lift axis's writer, as a stopped link runner does.
    fn close_writer(&mut self) {
        self.submissions = None;
    }

    /// Forward the lift axis's submissions to the engine and collect its events.
    fn forward(&mut self) {
        if let Some(submissions) = &self.submissions {
            while let Ok(submission) = submissions.try_recv() {
                self.tickets = submission.ticket.0;
                self.engine.submit(
                    self.now,
                    submission.ticket,
                    submission.command,
                    submission.priority,
                );
            }
        }
        while let Some(event) = self.lift.take_event() {
            self.events.push(event);
        }
    }

    /// Exchange packets with the board and feed link events until quiet.
    fn settle(&mut self) {
        for _ in 0..50_000 {
            let replies = self.exchange_packets();
            let mut fed = false;
            while let Some(event) = self.engine.take_event() {
                fed = true;
                call!(self, |lift, now, all_off| lift
                    .handle_link_event(now, &event, all_off));
                self.link_events.push((self.now, event));
            }
            if replies.is_empty() && !fed {
                return;
            }
            for reply in replies {
                self.engine.receive(self.now, &reply);
            }
        }
        panic!("the rig kept exchanging without time passing");
    }

    /// Exchange a batch of packets without feeding the lift axis.
    fn exchange_packets(&mut self) -> Vec<Vec<u8>> {
        let mut replies = Vec::new();
        while let Some(transmit) = self.engine.take_transmit() {
            if !transmit.claim_for_send(self.now) {
                continue;
            }
            self.wire
                .push((transmit.urgent, decode_request(&transmit.packet)));
            replies.extend(self.board.handle(&transmit.packet));
        }
        replies
    }

    /// Isolate adapter failure handling from the lift axis's automatic Stop response.
    fn settle_link_only(&mut self) {
        for _ in 0..50_000 {
            let replies = self.exchange_packets();
            if replies.is_empty() {
                return;
            }
            for reply in replies {
                self.engine.receive(self.now, &reply);
            }
        }
        panic!("the link kept exchanging without time passing");
    }

    /// Submit straight to the engine, bypassing the lift axis, to test the link alone.
    fn submit_link_only(&mut self, command: LinkCommand, priority: Priority) -> Ticket {
        self.link_only_tickets += 1;
        let ticket = Ticket(self.link_only_tickets);
        self.engine.submit(self.now, ticket, command, priority);
        ticket
    }

    fn link_results(&mut self, ticket: Ticket) -> Vec<sans_odrive::CommandResult> {
        let mut results = Vec::new();
        while let Some(event) = self.engine.take_event() {
            if let LinkEvent::CommandResult {
                ticket: got,
                result,
                ..
            } = event
            {
                if got == ticket {
                    results.push(result);
                }
            }
        }
        results
    }

    /// A cross-board Stop.
    fn stop(&mut self) {
        let cause = StopCause::Requested("touchscreen".into());
        call!(self, |lift, now, all_off| lift.stop(now, cause, all_off));
        self.settle();
    }

    fn clear_stop(&mut self) -> Result<OperationId, ClearRefused> {
        let result = call!(self, |lift, now, all_off| lift.clear_stop(now, all_off));
        self.settle();
        result
    }

    fn restore_board_limits(&mut self) -> bool {
        call!(self, |lift, now, all_off| lift
            .restore_board_limits(now, all_off))
    }

    fn status(&self) -> LiftStatus {
        self.lift.status(self.now)
    }

    fn verdict(&self) -> Option<StopVerdict> {
        self.lift.stop_status().map(|status| status.verdict)
    }

    fn run_for(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += Duration::from_millis(1);
            self.engine.poll(self.now);
            self.settle();
            call!(self, |lift, now, all_off| lift.poll(now, all_off));
            self.settle();
        }
    }

    /// Step 1 ms at a time until `done`, at most `ms`.
    fn run_until(&mut self, ms: u64, mut done: impl FnMut(&Self) -> bool) {
        for _ in 0..ms {
            if done(self) {
                return;
            }
            self.run_for(1);
        }
        assert!(done(self), "condition not met within {ms} ms");
    }

    fn start(
        &mut self,
        request: LiftRequest,
        vacuum: VacuumEvidence,
    ) -> Result<OperationId, LiftRejection> {
        let result = call!(self, |lift, now, all_off| lift
            .start(now, request, vacuum, all_off));
        self.settle();
        result
    }

    fn cancel(&mut self, id: OperationId) {
        call!(self, |lift, now, all_off| lift.cancel(now, id, all_off));
        self.settle();
    }

    fn feed(&mut self, event: LinkEvent) {
        call!(self, |lift, now, all_off| lift
            .handle_link_event(now, &event, all_off));
        self.settle();
    }

    /// Script the axis in Sans units.
    fn axis(&mut self, position_mm: f32, velocity_mm_s: f32, iq_a: f32) {
        self.board
            .set_f32(POS_ESTIMATE, self.sign * position_mm / 8.0);
        self.board
            .set_f32(VEL_ESTIMATE, self.sign * velocity_mm_s / 8.0);
        // Native current is signed with motor turns, like position.
        self.board.set_f32(IQ_MEASURED, self.sign * iq_a);
    }

    fn trajectory_done(&mut self) {
        self.board.set_bool(TRAJECTORY_DONE, true);
    }

    fn finishes(&self, id: OperationId) -> Vec<LiftOutcome> {
        self.events
            .iter()
            .filter_map(|event| match event {
                LiftEvent::Finished {
                    id: finished,
                    outcome,
                    ..
                } if *finished == id => Some(outcome.clone()),
                _ => None,
            })
            .collect()
    }

    fn outcome(&self, id: OperationId) -> Option<LiftOutcome> {
        let finishes = self.finishes(id);
        assert!(finishes.len() <= 1, "{finishes:?}");
        finishes.into_iter().next()
    }

    /// Every Stop change reported, as (previous, current) verdicts.
    fn stop_changes(&self) -> Vec<(Option<StopVerdict>, Option<StopVerdict>)> {
        let verdict = |status: &Option<StopStatus>| status.as_ref().map(|s| s.verdict.clone());
        self.events
            .iter()
            .filter_map(|event| match event {
                LiftEvent::StopChanged { previous, current } => {
                    Some((verdict(previous), verdict(current)))
                }
                _ => None,
            })
            .collect()
    }

    /// Every `input_pos` write, in millimetres.
    fn moves(&self) -> Vec<f32> {
        self.f32_writes(INPUT_POS)
            .into_iter()
            .map(|turns| self.sign * turns * 8.0)
            .collect()
    }

    fn i32_writes(&self, endpoint: u16) -> Vec<i32> {
        self.board
            .writes
            .iter()
            .filter(|(id, _)| *id == endpoint)
            .map(|(_, bytes)| i32::from_le_bytes(bytes.as_slice().try_into().unwrap()))
            .collect()
    }

    fn f32_writes(&self, endpoint: u16) -> Vec<f32> {
        self.board
            .writes_to(endpoint)
            .into_iter()
            .map(|payload| f32::from_le_bytes(payload.try_into().unwrap()))
            .collect()
    }

    fn write_order_since(&self, mark: usize) -> Vec<u16> {
        self.board.writes[mark..]
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    /// The latest write on the wire, with its urgent flag.
    fn last_write(&self) -> &(bool, Received) {
        self.wire
            .iter()
            .rev()
            .find(|(_, request)| !request.payload.is_empty())
            .unwrap()
    }
}

/// The scripted Monospace `ALL OFF` port.
fn relays<'a>(
    calls: &'a mut Vec<Duration>,
    replies: &'a mut Vec<Result<(), String>>,
) -> impl FnMut(Duration) -> Result<(), String> + 'a {
    move |within| {
        calls.push(within);
        if replies.is_empty() {
            Ok(())
        } else {
            replies.remove(0)
        }
    }
}

fn close(left: f32, right: f32) -> bool {
    (left - right).abs() < 1e-3
}

/// Home from idle: the run ends idle at 0 with clean evidence.
fn finish_home(rig: &mut Rig) {
    rig.board.set_i32(CURRENT_STATE, 1);
    rig.board.set_bool(IS_HOMED, true);
    rig.axis(0.0, 0.0, 0.0);
    rig.trajectory_done();
}

fn homed() -> Rig {
    homed_with(LIFT_AXIS)
}

fn homed_with(lift_axis: LiftSettings) -> Rig {
    let mut rig = Rig::new(lift_axis);
    home(&mut rig);
    rig
}

/// Run a Home from idle to clean completion.
fn home(rig: &mut Rig) {
    let id = rig.start(Home, Unknown).unwrap();
    rig.run_for(5);
    finish_home(rig);
    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
}

fn arm(rig: &mut Rig) {
    let id = rig.start(Arm, Unknown).unwrap();
    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
}

fn armed() -> Rig {
    armed_with(LIFT_AXIS)
}

fn armed_with(lift_axis: LiftSettings) -> Rig {
    let mut rig = homed_with(lift_axis);
    arm(&mut rig);
    rig
}

/// Start a Touchdown, descend past the grace and stall at `contact_mm`
/// through the contact dwell, before the second hold dwell finishes.
fn descend_to_contact(rig: &mut Rig, request: LiftRequest, contact_mm: f32) -> OperationId {
    let id = rig.start(request, Off).unwrap();
    rig.axis(contact_mm + 50.0, -5.0, -PRESS_A);
    rig.run_for(150);
    rig.axis(contact_mm, 0.0, -PRESS_A);
    rig.run_for(120);
    id
}

fn touched_down() -> Rig {
    let mut rig = armed();
    let id = descend_to_contact(&mut rig, touchdown(PRESS_A, None), -200.0);
    rig.axis(-200.4, 0.0, -1.9);
    rig.run_for(150);
    assert!(
        matches!(rig.outcome(id), Some(LiftOutcome::Completed(Some(_)))),
        "{:?}",
        rig.outcome(id)
    );
    rig
}

/// A completed Touchdown followed by an upward move that ends the hold,
/// leaving the press limit applied.
fn lifted_away() -> Rig {
    let mut rig = touched_down();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Unknown,
        )
        .unwrap();
    arrive(&mut rig);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.status().live_hold_mm, None);
    rig
}

/// Complete the move just written by arriving at its target.
fn arrive(rig: &mut Rig) {
    let target = *rig.moves().last().unwrap();
    rig.axis(target, 0.0, 0.0);
    rig.trajectory_done();
    rig.run_for(25);
}

// ----- 1. Lifecycle -------------------------------------------------------------

#[test]
fn an_operation_finishes_once_and_a_second_request_is_busy() {
    let mut rig = homed();

    rig.board.fault_next(REQUESTED_STATE, ReplyFault::Hold);
    let arm = rig.start(Arm, Unknown).unwrap();
    assert_eq!(rig.start(Home, Unknown), Err(LiftRejection::Busy));
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.run_for(50);

    assert!(arm > OperationId(1));
    assert_eq!(rig.finishes(arm), vec![LiftOutcome::Completed(None)]);
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8]);
}

#[test]
fn stale_and_redelivered_results_and_samples_change_nothing() {
    let mut rig = armed();
    let arm_ticket = Ticket(rig.tickets);
    rig.board.fault_next(INPUT_POS, ReplyFault::Hold);
    let id = rig.start(MoveTo { position_mm: -50.0 }, Off).unwrap();
    let move_ticket = Ticket(rig.tickets);
    let epoch = rig.status().epoch;
    let refused = |ticket, epoch| LinkEvent::CommandResult {
        ticket,
        epoch,
        command: LinkCommand::Arm,
        result: sans_odrive::CommandResult::Rejected {
            reason: "stale".into(),
        },
    };

    rig.feed(refused(move_ticket, epoch - 1));
    rig.feed(refused(arm_ticket, epoch));
    assert_eq!(rig.outcome(id), None);

    let mark = rig.link_events.len();
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    arrive(&mut rig);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));

    let status = rig.status();
    let replay: Vec<_> = rig.link_events[mark..]
        .iter()
        .map(|(_, event)| event.clone())
        .collect();
    for event in replay {
        rig.feed(event);
    }
    assert_eq!(rig.finishes(id).len(), 1);
    assert_eq!(rig.status(), status);
}

// ----- 2. Home ------------------------------------------------------------------

#[test]
fn home_success_grants_trust_and_leaves_the_axis_idle() {
    let mut rig = Rig::new(LIFT_AXIS);
    assert!(!rig.status().position_trusted);

    let id = rig.start(Home, Unknown).unwrap();
    rig.run_for(5);
    // The gate's only write is the idle request; Home writes no current limit.
    assert_eq!(rig.write_order_since(1), vec![REQUESTED_STATE]);
    assert_eq!(rig.outcome(id), None, "entering homing is not completion");
    finish_home(&mut rig);
    rig.run_for(25);

    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert!(rig.status().position_trusted);
    assert_eq!(rig.board.requested_states(), vec![1, 11], "Home never arms");
}

#[test]
fn home_waits_for_the_axis_to_settle_wherever_it_comes_to_rest() {
    let mut rig = Rig::new(LIFT_AXIS);
    let id = rig.start(Home, Unknown).unwrap();
    rig.run_for(5);
    // Idle with clean evidence, still coasting after the firmware's final move.
    finish_home(&mut rig);
    rig.axis(0.8, 2.0, 0.0);
    rig.run_for(25);
    assert_eq!(rig.outcome(id), None, "a moving axis has not settled");

    // At rest off 0: the encoder reference Home set still tracks it.
    rig.axis(0.9, 0.0, 0.0);
    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert!(rig.status().position_trusted);
}

#[test]
fn idle_without_clean_evidence_is_home_failed() {
    type Spoil = fn(&mut Rig);
    let spoils: [(Spoil, bool); 4] = [
        (|rig| rig.board.set_i32(AXIS_ERROR, 0x800), true),
        (|rig| rig.board.set_bool(TRAJECTORY_DONE, false), true),
        (|rig| rig.board.set_bool(IS_HOMED, false), false),
        (|rig| rig.board.set_bool(ENCODER_IS_READY, false), false),
    ];
    for (spoil, expects_trust) in spoils {
        let mut rig = Rig::new(LIFT_AXIS);
        let id = rig.start(Home, Unknown).unwrap();
        rig.run_for(5);
        finish_home(&mut rig);
        spoil(&mut rig);
        rig.run_for(25);

        assert!(
            matches!(
                rig.outcome(id),
                Some(LiftOutcome::Fault(LiftFault::HomeFailed(_)))
            ),
            "{:?}",
            rig.outcome(id)
        );
        let status = rig.status();
        assert_eq!(status.latch, None);
        assert_eq!(
            status.position_trusted, expects_trust,
            "only invalid native reference flags revoke trust"
        );
    }
}

#[test]
fn cancelled_home_uses_the_boards_fresh_homed_report_after_stationary_idle() {
    let mut rig = Rig::new(LIFT_AXIS);
    let id = rig.start(Home, Unknown).unwrap();
    rig.run_for(5);
    rig.axis(0.0, -1.0, 0.0);

    rig.cancel(id);
    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, REQUESTED_STATE);
    assert_eq!(request.payload, 1_i32.to_le_bytes().to_vec());
    rig.run_for(50);
    assert_eq!(rig.outcome(id), None, "idle but still moving");

    rig.axis(-4.0, 0.0, 0.0);
    rig.board.set_bool(IS_HOMED, true);
    rig.run_for(25);
    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Cancelled { position_mm: -4.0 })
    );
    let status = rig.status();
    assert!(status.position_trusted);
    assert_eq!(status.latch, None);

    let retry = rig.start(Home, Unknown).unwrap();
    assert_ne!(retry, id);
}

#[test]
fn home_timeout_becomes_stop() {
    let mut rig = Rig::new(LIFT_AXIS);
    let id = rig.start(Home, Unknown).unwrap();
    rig.run_for(3100);

    assert!(
        matches!(
            rig.outcome(id),
            Some(LiftOutcome::Fault(LiftFault::Stopped(
                StopCause::Uncertain(_)
            )))
        ),
        "{:?}",
        rig.outcome(id)
    );
    assert!(rig.status().latch.is_some());
    assert_eq!(rig.board.requested_states().last(), Some(&1));
}

// ----- 3. Target rejection ------------------------------------------------------

#[test]
fn invalid_targets_are_rejected_before_anything_is_sent() {
    let leg = |leg, page_width_mm| Leg { leg, page_width_mm };
    let cases = [
        (
            MoveTo {
                position_mm: f32::NAN,
            },
            Off,
            "non-finite",
        ),
        (
            MoveTo {
                position_mm: -300.5,
            },
            Off,
            "past minimum",
        ),
        (MoveTo { position_mm: 0.5 }, Off, "past maximum"),
        (
            MoveTo {
                position_mm: -250.0,
            },
            Unknown,
            "descent with vacuum",
        ),
        (leg(PageTurnLeg::ToWiggleStart, f32::NAN), Off, "width"),
        (leg(PageTurnLeg::ToBlowerOn, 99.0), Off, "narrow"),
        (
            leg(PageTurnLeg::ToFinalLift, 350.0),
            Off,
            "leg past maximum",
        ),
        (
            leg(PageTurnLeg::Wiggle, 150.0),
            Unknown,
            "wiggle off anchor",
        ),
        (touchdown(PRESS_A, None), Unknown, "touchdown vacuum"),
        (
            Touchdown {
                press_current_a: Some(PRESS_A),
                velocity_limit_mm_s: None,
                post_turn_page_width_mm: Some(351.0),
            },
            Off,
            "touchdown width",
        ),
    ];
    let mut rig = touched_down();
    let writes = rig.board.writes.len();
    let mut rejections = Vec::new();
    for (request, vacuum, name) in cases {
        let result = rig.start(request, vacuum);
        assert!(result.is_err(), "{name}: {result:?}");
        rejections.push(result.unwrap_err());
    }
    use LiftRejection::*;
    assert!(matches!(
        rejections[..],
        [
            InvalidTarget(_),
            InvalidTarget(_),
            InvalidTarget(_),
            VacuumNotConfirmedOff,
            InvalidPageWidth(_),
            InvalidPageWidth(_),
            InvalidTarget(_),
            NotAtWiggleStart,
            VacuumNotConfirmedOff,
            InvalidPageWidth(_),
        ]
    ));
    rig.run_for(25);
    assert_eq!(rig.board.writes.len(), writes, "nothing reached the board");

    let mut untrusted = Rig::new(LIFT_AXIS);
    assert_eq!(
        untrusted.start(MoveTo { position_mm: -10.0 }, Off),
        Err(PositionUntrusted)
    );
    assert_eq!(
        untrusted.start(touchdown(PRESS_A, None), Off),
        Err(PositionUntrusted)
    );
    assert_eq!(
        untrusted.start(leg(PageTurnLeg::ToVacuumOff, 150.0), Off),
        Err(NoTouchdownPosition)
    );
    assert!(untrusted.moves().is_empty());
}

// ----- 4. Moves and cancel ------------------------------------------------------

#[test]
fn a_move_writes_no_current_limit_so_the_odrives_own_applies() {
    let mut rig = armed();
    let mark = rig.board.writes.len();
    let id = rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    rig.run_for(5);
    assert_eq!(rig.write_order_since(mark), vec![INPUT_POS]);
    arrive(&mut rig);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert!(rig.board.writes_to(CURRENT_LIM).is_empty());
}

#[test]
fn a_move_after_a_touchdown_restores_the_current_limit_and_needs_later_evidence() {
    let mut rig = lifted_away();
    let mark = rig.board.writes.len();
    // The board already reads at the target with its trajectory done, and a
    // telemetry cycle is in progress when the move is requested.
    rig.axis(-10.0, 0.0, 0.0);
    rig.board.readback_override.insert(TRAJECTORY_DONE, vec![1]);
    rig.board.fault_next(POS_ESTIMATE, ReplyFault::Hold);
    rig.run_until(25, |rig| {
        rig.board
            .requests
            .last()
            .is_some_and(|request| request.endpoint == POS_ESTIMATE)
    });

    let id = rig.start(MoveTo { position_mm: -10.0 }, Unknown).unwrap();
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    assert_eq!(rig.write_order_since(mark), vec![CURRENT_LIM, INPUT_POS]);
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
    assert_eq!(
        rig.outcome(id),
        None,
        "a sample whose cycle began before the readback is not evidence"
    );

    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
}

#[test]
fn routine_cancel_stops_armed_with_no_idle_write_and_accepts_a_retry() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.axis(-40.0, -3.0, -0.5);
    rig.run_for(25);

    rig.cancel(id);
    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, INPUT_POS);
    assert_eq!(rig.moves(), vec![-100.0, -40.0]);
    rig.axis(-41.5, 0.0, 0.0);
    rig.trajectory_done();
    rig.run_for(25);

    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Cancelled { position_mm: -41.5 })
    );
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8]);
    let status = rig.status();
    assert_eq!(status.latch, None);
    assert!(status.position_trusted);
    assert!(rig
        .start(
            MoveTo {
                position_mm: -100.0
            },
            Off
        )
        .is_ok());
}

#[test]
fn cancel_whose_braking_envelope_crosses_travel_becomes_urgent_stop() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -299.5,
            },
            Off,
        )
        .unwrap();
    // 2 mm/s: 0.3 mm over the 150 ms age and urgent deadline plus 1 mm braking.
    rig.axis(-299.0, -2.0, -0.5);
    rig.run_for(25);

    rig.cancel(id);

    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert_eq!(rig.moves(), vec![-299.5], "no cancel move");
    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, REQUESTED_STATE);
}

#[test]
fn cancel_without_stationary_evidence_by_its_timeout_becomes_stop() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.axis(-40.0, -3.0, -0.5);
    rig.run_for(25);
    rig.cancel(id);

    rig.run_for(990);
    assert_eq!(rig.outcome(id), None);
    rig.run_for(20);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(
            StopCause::Uncertain(_)
        )))
    ));
}

// ----- 5. Stop and recovery -----------------------------------------------------

#[test]
fn explicit_disarm_during_motion_is_busy_and_stop_still_preempts() {
    let mut rig = armed();
    let move_id = rig.start(MoveTo { position_mm: -50.0 }, Off).unwrap();
    let mark = rig.board.writes.len();
    assert_eq!(
        rig.start(LiftRequest::Disarm, Unknown),
        Err(LiftRejection::Busy)
    );
    assert_eq!(rig.board.writes.len(), mark);
    rig.stop();
    rig.run_for(25);
    assert!(matches!(
        rig.outcome(move_id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
}

#[test]
fn explicit_disarm_keeps_native_position_trust_and_waits_for_stationary_evidence() {
    let mut rig = armed();
    rig.board.fault_next(CURRENT_STATE, ReplyFault::Hold);
    let id = rig.start(LiftRequest::Disarm, Unknown).unwrap();
    assert!(rig.status().position_trusted);
    assert_eq!(rig.status().latch, None);
    rig.run_for(25);
    assert_eq!(
        rig.outcome(id),
        None,
        "samples before acknowledgement cannot complete Disarm"
    );
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    assert_eq!(
        rig.outcome(id),
        None,
        "acknowledgement alone is not stationary evidence"
    );
    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8, 1]);
    assert_eq!(rig.status().latch, None, "Disarm does not latch Stop");
    arm(&mut rig);
    rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8, 1, 8]);
}

#[test]
fn stop_latches_but_native_homed_recovery_is_clear_then_arm() {
    let mut rig = touched_down();

    rig.stop();
    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, REQUESTED_STATE);
    let status = rig.status();
    assert!(status.latch.is_some());
    assert!(status.position_trusted);
    assert_eq!(status.touchdown_mm, None);
    assert_eq!(status.stop_evidence, Some(StopEvidence::Pending));
    rig.run_for(25);
    assert_eq!(rig.status().stop_evidence, Some(StopEvidence::Stationary));
    assert_eq!(rig.start(Arm, Off), Err(LiftRejection::Latched));
    assert_eq!(rig.start(Home, Off), Err(LiftRejection::Latched));

    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    let states = rig.board.requested_states().len();
    let clear = rig.clear_stop().unwrap();
    rig.run_for(50);
    assert_eq!(rig.outcome(clear), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.board.writes_to(CLEAR_ERRORS).len(), 1);
    assert_eq!(
        rig.board.requested_states().len(),
        states,
        "clear never arms"
    );
    let status = rig.status();
    assert_eq!(status.latch, None);
    assert!(status.position_trusted);
    let idle_move = rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    assert!(matches!(
        rig.outcome(idle_move),
        Some(LiftOutcome::Fault(LiftFault::CommandRejected(_)))
    ));
    arm(&mut rig);
    rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8, 1, 8]);
}

#[test]
fn reconnect_mid_operation_gives_one_fault_and_no_writes_beyond_the_gate() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.axis(-40.0, -3.0, -0.5);
    rig.run_for(25);
    let mark = rig.board.writes.len();

    rig.connect();
    rig.run_for(100);

    assert_eq!(rig.finishes(id).len(), 1);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert_eq!(rig.write_order_since(mark), vec![REQUESTED_STATE]);
    let status = rig.status();
    assert_eq!(status.epoch, 2);
    assert!(status.position_trusted);
    assert_eq!(status.stop_evidence, Some(StopEvidence::Unconfirmed));
}

#[test]
fn stop_leaves_urgently_while_a_telemetry_read_is_held() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.board.fault_next(POS_ESTIMATE, ReplyFault::Hold);
    rig.run_for(25);
    let held = rig.board.take_held();
    assert_eq!(held.len(), 1);

    rig.stop();

    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, REQUESTED_STATE);
    assert_eq!(request.payload, 1_i32.to_le_bytes().to_vec());
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(
            StopCause::Requested(_)
        )))
    ));
}

// ----- 6. Touchdown contact and hold --------------------------------------------

#[test]
fn touchdown_descends_negative_and_lift_away_returns_toward_zero() {
    let mut rig = armed();
    let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    assert_eq!(rig.moves(), vec![0.0]);
    rig.axis(-150.0, -5.0, -PRESS_A);
    rig.run_for(150);
    rig.axis(-200.0, 0.0, -PRESS_A);
    rig.run_for(150);
    assert_eq!(rig.moves(), vec![0.0]);
    rig.axis(-200.4, 0.0, -1.9);
    rig.run_for(150);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Completed(Some(_)))
    ));
    let lift = rig
        .start(
            MoveTo {
                position_mm: -180.0,
            },
            Unknown,
        )
        .unwrap();
    rig.axis(-180.0, 0.0, 0.0);
    rig.trajectory_done();
    rig.run_for(25);
    assert_eq!(rig.outcome(lift), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.status().live_hold_mm, None);
}

#[test]
fn touchdown_uses_requested_current_for_contact_hold_and_lift_away() {
    let mut rig = armed();
    let id = rig.start(touchdown(1.0, None), Off).unwrap();
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&1.0));
    rig.axis(-150.0, -5.0, -0.95);
    rig.run_for(150);
    rig.axis(-200.0, 0.0, -0.95);
    rig.run_for(120);
    assert_eq!(rig.moves(), vec![0.0]);
    rig.axis(-200.4, 0.0, -0.95);
    rig.run_for(150);
    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Completed(Some(TouchdownHold {
            position_mm: -200.4,
            press_current_a: 1.0,
            hold_limit_mm: -202.0,
        })))
    );
    let mark = rig.board.writes.len();
    rig.start(
        MoveTo {
            position_mm: -100.0,
        },
        Unknown,
    )
    .unwrap();
    assert_eq!(rig.write_order_since(mark), LIFT_AWAY_WRITES);
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&1.0));
    arrive(&mut rig);
    rig.start(MoveTo { position_mm: -50.0 }, Unknown).unwrap();
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
}

#[test]
fn touchdown_rejects_invalid_or_excessive_requested_current_without_writes() {
    let mut rig = armed();
    let writes = rig.board.writes.len();
    for current_a in [0.0, -1.0, f32::NAN, f32::INFINITY, 4.81, 5.0] {
        assert!(matches!(
            rig.start(touchdown(current_a, None), Off),
            Err(LiftRejection::InvalidPressCurrent { maximum_a: 4.8, .. }
                | LiftRejection::PressAboveBoardLimit { .. })
        ));
        assert_eq!(rig.board.writes.len(), writes);
        assert!(rig.status().active.is_none());
    }
}

#[test]
fn touchdown_detects_contact_after_grace_and_records_only_once_settled() {
    let mut rig = armed();
    let mark = rig.board.writes.len();
    let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    assert_eq!(
        rig.write_order_since(mark),
        vec![
            CURRENT_LIM,
            INPUT_POS,
            INPUT_VEL,
            INPUT_TORQUE,
            CONTROLLER_VEL_LIMIT,
            CURRENT_MODE_VEL_LIMIT,
            INPUT_MODE,
            CONTROL_MODE,
            INPUT_TORQUE
        ]
    );
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    assert_eq!(rig.moves(), vec![0.0], "travel minimum plus the hold depth");

    // Saturated and stationary during the 100 ms grace is not contact: a
    // window may open only when it ends, so 140 ms is short of its dwell.
    rig.axis(-5.0, 0.0, -PRESS_A);
    rig.run_for(140);
    // Saturated while descending is not contact.
    rig.axis(-60.0, -5.0, -PRESS_A);
    rig.run_for(200);
    assert_eq!(rig.moves().len(), 1);

    rig.axis(-200.0, 0.0, -PRESS_A);
    let set_at = rig.now;
    rig.run_for(120);
    let first_stalled = rig
        .link_events
        .iter()
        .find_map(|(_, event)| match event {
            LinkEvent::Telemetry(sample) if sample.taken_at() > set_at => Some(sample.taken_at()),
            _ => None,
        })
        .unwrap();
    assert!(rig.now - first_stalled >= Duration::from_millis(100));
    assert_eq!(
        rig.moves(),
        vec![0.0],
        "contact keeps torque without a deeper position target"
    );
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    assert_eq!(rig.write_order_since(mark).last(), Some(&INPUT_TORQUE));

    rig.axis(-200.4, 0.0, -1.9);
    rig.run_for(90);
    assert_eq!(rig.outcome(id), None);
    assert_eq!(rig.status().touchdown_mm, None);
    rig.run_for(30);
    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Completed(Some(TouchdownHold {
            position_mm: -200.4,
            press_current_a: PRESS_A,
            hold_limit_mm: -202.0,
        })))
    );
    assert_eq!(rig.status().touchdown_mm, Some(-200.4));
}

#[test]
fn hold_that_reaches_its_target_unresisted_is_contact_not_held() {
    let mut rig = armed();
    let id = descend_to_contact(&mut rig, touchdown(PRESS_A, None), -200.0);

    rig.axis(-202.0, 0.0, -0.3);
    rig.trajectory_done();
    rig.run_for(25);
    // The routine cancel moves to the sampled position and settles.
    assert_eq!(rig.moves(), vec![0.0, -202.0, -202.0]);
    rig.trajectory_done();
    rig.run_for(25);

    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::ContactNotHeld))
    );
    let status = rig.status();
    assert_eq!(status.touchdown_mm, None);
    assert_eq!(status.latch, None);
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8], "still armed");
}

// ----- 7. Touchdown bounds -------------------------------------------------------

/// Start a Touchdown, script the axis after the grace, and run the routine
/// cancel it ends with to a stationary finish.
fn touchdown_ending(
    rig: &mut Rig,
    position_mm: f32,
    velocity_mm_s: f32,
    iq_a: f32,
    ms: u64,
) -> OperationId {
    let request = touchdown(PRESS_A, None);
    let id = rig.start(request, Off).unwrap();
    rig.axis(position_mm, velocity_mm_s, iq_a);
    rig.run_until(ms, |rig| rig.moves().len() >= 3);
    rig.axis(position_mm, 0.0, iq_a);
    rig.trajectory_done();
    rig.run_for(25);
    id
}

#[test]
fn touchdown_ends_in_typed_faults_at_its_bounds() {
    use LiftFault::*;
    // Arrival at the descent limit, even saturated.
    let mut rig = armed();
    let exhausted = touchdown_ending(&mut rig, -300.0, 0.0, -PRESS_A, 100);
    assert_eq!(rig.moves(), vec![0.0, -300.0, -300.0]);
    // Permanent stiction at the start.
    let mut stuck = armed();
    let no_progress = touchdown_ending(&mut stuck, -0.3, 0.0, -PRESS_A, 400);
    // Descending forever.
    let mut slow = armed();
    let timed_out = touchdown_ending(&mut slow, -50.0, -5.0, -0.5, 2100);

    for (rig, id, fault) in [
        (rig, exhausted, TravelExhausted),
        (stuck, no_progress, NoProgress),
        (slow, timed_out, TimedOut),
    ] {
        assert_eq!(rig.outcome(id), Some(LiftOutcome::Fault(fault)));
        assert_eq!(rig.status().latch, None);
        assert_eq!(rig.board.requested_states(), vec![1, 11, 8]);
    }
}

#[test]
fn contact_too_close_to_travel_for_a_hold_target_is_never_clamped() {
    let lift_axis = with_axis(|axis| axis.geometry.travel_maximum_mm = -20.0);
    let mut rig = armed_with(lift_axis.clone());

    let request = touchdown(PRESS_A, None);
    let id = rig.start(request, Off).unwrap();
    rig.axis(-10.0, 0.0, -PRESS_A);
    rig.run_for(300);

    // -12 mm is above the -20 mm travel maximum: no hold write, and with the
    // axis outside travel the cancel cannot run either.
    assert_eq!(rig.moves(), vec![0.0]);
    assert!(
        matches!(rig.outcome(id), Some(LiftOutcome::Fault(_))),
        "{:?}",
        rig.outcome(id)
    );
}

#[test]
fn a_touchdown_may_start_above_the_travel_maximum_but_never_rises_past_its_start() {
    // Home is 0 mm, above this profile's -20 mm travel maximum.
    let lift_axis = with_axis(|axis| axis.geometry.travel_maximum_mm = -20.0);
    let mut rig = armed_with(lift_axis.clone());
    let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    rig.axis(-5.0, -5.0, -PRESS_A);
    rig.run_for(150);
    assert_eq!(rig.status().latch, None);
    rig.axis(-200.0, 0.0, -PRESS_A);
    rig.run_for(150);
    rig.axis(-200.4, 0.0, -1.9);
    rig.run_for(150);
    assert!(
        matches!(rig.outcome(id), Some(LiftOutcome::Completed(Some(_)))),
        "{:?}",
        rig.outcome(id)
    );

    let mut runaway = armed_with(lift_axis);
    let id = runaway.start(touchdown(PRESS_A, None), Off).unwrap();
    runaway.axis(1.0, 5.0, -PRESS_A);
    runaway.run_for(50);
    assert!(
        matches!(
            runaway.outcome(id),
            Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
        ),
        "{:?}",
        runaway.outcome(id)
    );
}

#[test]
fn dropped_telemetry_during_touchdown_ends_in_stop_never_contact() {
    let mut rig = armed();
    let request = touchdown(PRESS_A, None);
    let id = rig.start(request, Off).unwrap();
    rig.run_for(150);
    rig.board.fault_next(POS_ESTIMATE, ReplyFault::Drop);
    rig.axis(-200.0, 0.0, -PRESS_A);
    rig.run_for(300);

    assert_eq!(rig.moves(), vec![0.0]);
    assert!(
        matches!(
            rig.outcome(id),
            Some(LiftOutcome::Fault(LiftFault::Stopped(StopCause::LinkLost(
                _
            ))))
        ),
        "{:?}",
        rig.outcome(id)
    );
    assert!(rig.status().latch.is_some());
}

// ----- 8. Page-turn legs --------------------------------------------------------

#[test]
fn page_turn_legs_follow_the_anchors_and_the_blower_cutoff_fires_once() {
    let mut rig = touched_down();
    let leg = |leg| Leg {
        leg,
        page_width_mm: 150.0,
    };
    assert_eq!(
        rig.start(leg(PageTurnLeg::Wiggle), Unknown),
        Err(LiftRejection::NotAtWiggleStart)
    );

    for (next, vacuum) in [
        (PageTurnLeg::ToClassificationStart, Unknown),
        (PageTurnLeg::ToWiggleStart, Unknown),
        (PageTurnLeg::Wiggle, Unknown),
        (PageTurnLeg::ToBlowerOn, Unknown),
        (PageTurnLeg::ToVacuumOff, Unknown),
        (PageTurnLeg::ToFinalLift, Unknown),
    ] {
        let id = rig.start(leg(next), vacuum).unwrap();
        arrive(&mut rig);
        assert_eq!(
            rig.outcome(id),
            Some(LiftOutcome::Completed(None)),
            "{next:?}"
        );
    }
    // -200.4 mm plus 10, 65, 60, 80, 100 and 105% of 150 mm.
    let legs = &rig.moves()[rig.moves().len() - 6..];
    for (written, expected) in legs
        .iter()
        .zip([-185.4, -102.9, -110.4, -80.4, -50.4, -42.9])
    {
        assert!(close(*written, expected), "{legs:?}");
    }

    // The cutoff is 80% of 150 mm above the previous Touchdown: -80.4 mm.
    let id = rig
        .start(
            Touchdown {
                press_current_a: Some(PRESS_A),
                velocity_limit_mm_s: None,
                post_turn_page_width_mm: Some(150.0),
            },
            Off,
        )
        .unwrap();
    for position in [-60.0, -85.0, -100.0] {
        rig.axis(position, -5.0, -0.5);
        rig.run_for(25);
    }
    let cutoffs: Vec<_> = rig
        .events
        .iter()
        .filter(|event| matches!(event, LiftEvent::TurnBlowerCutoff { .. }))
        .collect();
    assert_eq!(cutoffs, vec![&LiftEvent::TurnBlowerCutoff { id }]);
    assert_eq!(
        rig.status().touchdown_mm,
        Some(-200.4),
        "replaced only on completion"
    );
}

#[test]
fn reversed_direction_negates_the_native_target() {
    let mut rig = armed_with(reversed());

    rig.start(MoveTo { position_mm: -80.0 }, Off).unwrap();

    assert_eq!(rig.f32_writes(INPUT_POS), vec![10.0]);
}

fn reversed() -> LiftSettings {
    with_axis(|axis| axis.geometry.direction = AxisDirection::Reversed)
}

#[test]
fn touchdown_detects_contact_from_descent_current_only_in_both_directions() {
    for (profile, torque) in [(LIFT_AXIS, -0.2), (reversed(), 0.2)] {
        let mut rig = armed_with(profile);
        let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
        rig.run_for(150);
        // Saturated torque opposing the descent is never contact.
        rig.axis(-100.0, 0.0, PRESS_A);
        rig.run_for(200);
        assert_eq!(rig.moves(), vec![0.0]);
        assert_eq!(rig.outcome(id), None);

        rig.axis(-200.0, 0.0, -PRESS_A);
        rig.run_for(120);
        assert_eq!(rig.moves(), vec![0.0]);
        assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&torque));
        rig.axis(-200.4, 0.0, -1.9);
        rig.run_for(150);
        assert_eq!(
            rig.outcome(id),
            Some(LiftOutcome::Completed(Some(TouchdownHold {
                position_mm: -200.4,
                press_current_a: PRESS_A,
                hold_limit_mm: -202.0,
            })))
        );
    }
}

#[test]
fn stationary_stop_evidence_is_withdrawn_by_contradiction_or_link_loss() {
    let mut contradicted = armed();
    contradicted.stop();
    contradicted.run_for(25);
    assert_eq!(
        contradicted.status().stop_evidence,
        Some(StopEvidence::Stationary)
    );
    contradicted.axis(0.0, -1.0, 0.0);
    contradicted.run_for(25);
    assert_eq!(
        contradicted.status().stop_evidence,
        Some(StopEvidence::Unconfirmed)
    );

    let mut reconnected = armed();
    reconnected.stop();
    reconnected.run_for(25);
    assert_eq!(
        reconnected.status().stop_evidence,
        Some(StopEvidence::Stationary)
    );
    reconnected.connect();
    // Idle stationary samples in the new epoch reuse no earlier confirmation.
    reconnected.run_for(100);
    assert_eq!(
        reconnected.status().stop_evidence,
        Some(StopEvidence::Unconfirmed)
    );
}

#[test]
fn losing_position_trust_stops_pending_and_active_motion_once() {
    // A sample reporting is_homed false arrives while the move's current
    // limit is still being written and read back.
    let mut rig = lifted_away();
    rig.board.set_bool(IS_HOMED, false);
    rig.board.fault_next(INPUT_MODE, ReplyFault::Hold);
    let mark = rig.board.requests.len();
    rig.run_until(25, |rig| {
        rig.board.requests[mark..]
            .iter()
            .any(|request| request.endpoint == INPUT_MODE)
    });
    let moves = rig.moves();
    let id = rig.start(MoveTo { position_mm: -10.0 }, Unknown).unwrap();
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    rig.run_for(50);
    assert_eq!(rig.moves(), moves, "no deferred motion");
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
    assert_eq!(rig.finishes(id).len(), 1);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));

    // The same loss during a confirmed move.
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.axis(-40.0, -3.0, -0.5);
    rig.run_for(25);
    rig.board.set_bool(IS_HOMED, false);
    rig.run_for(50);
    assert_eq!(rig.moves(), vec![-100.0]);
    assert_eq!(rig.finishes(id).len(), 1);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert!(!rig.status().position_trusted);
}

// ----- 9. Leaving the hold ------------------------------------------------------

#[test]
fn a_live_hold_rejects_home_and_descents_and_lifts_away_at_the_press_limit() {
    let mut rig = touched_down();
    assert_eq!(rig.status().live_hold_mm, Some(-200.4));
    let writes = rig.board.writes.len();
    let wire = rig.wire.len();

    assert_eq!(rig.start(Home, Off), Err(LiftRejection::InHold));
    assert_eq!(
        rig.start(
            MoveTo {
                position_mm: -250.0
            },
            Off
        ),
        Err(LiftRejection::InHold)
    );
    let touchdown = touchdown(PRESS_A, None);
    assert_eq!(rig.start(touchdown, Off), Err(LiftRejection::InHold));
    rig.settle();
    assert_eq!(rig.board.writes.len(), writes);
    assert!(
        rig.wire[wire..]
            .iter()
            .all(|(_, request)| request.payload.is_empty()),
        "only telemetry reads"
    );

    let leg = rig
        .start(
            Leg {
                leg: PageTurnLeg::ToWiggleStart,
                page_width_mm: 150.0,
            },
            Unknown,
        )
        .unwrap();
    assert_eq!(rig.write_order_since(writes), LIFT_AWAY_WRITES);
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    arrive(&mut rig);
    assert_eq!(rig.outcome(leg), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.status().live_hold_mm, None);

    let mark = rig.board.writes.len();
    let park = rig.start(MoveTo { position_mm: -50.0 }, Unknown).unwrap();
    assert_eq!(rig.write_order_since(mark), vec![CURRENT_LIM, INPUT_POS]);
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
    arrive(&mut rig);
    assert_eq!(rig.outcome(park), Some(LiftOutcome::Completed(None)));
}

#[test]
fn clear_stop_keeps_the_latch_while_errors_other_than_a_pressed_endstop_remain() {
    let mut stuck = armed();
    stuck.stop();
    stuck.run_for(25);
    assert_eq!(stuck.verdict(), Some(StopVerdict::Confirmed));
    stuck.board.set_i32(MOTOR_ERROR, 0x40);
    let clear = stuck.clear_stop().unwrap();
    stuck.run_for(50);
    assert!(
        matches!(
            stuck.outcome(clear),
            Some(LiftOutcome::Fault(LiftFault::ClearFailed(_)))
        ),
        "{:?}",
        stuck.outcome(clear)
    );
    assert!(stuck.status().latch.is_some());

    // Parked on a pressed endstop, upstream re-sets only the endstop bit.
    let mut parked = armed();
    parked.stop();
    parked.run_for(25);
    parked.board.set_i32(AXIS_ERROR, 1 << 12);
    parked.board.set_bool(MIN_ENDSTOP_STATE, true);
    assert_eq!(parked.verdict(), Some(StopVerdict::Confirmed));
    let clear = parked.clear_stop().unwrap();
    parked.run_for(50);
    assert_eq!(parked.outcome(clear), Some(LiftOutcome::Completed(None)));
    assert_eq!(parked.status().latch, None);
}

#[test]
fn an_odrive_error_latches_stop_and_clear_stop_clears_it() {
    let mut rig = homed();
    rig.board.set_i32(MOTOR_ERROR, 0x40);
    rig.run_for(25);
    let status = rig.status();
    assert!(
        matches!(&status.latch, Some(StopCause::AxisError(errors)) if errors.contains("motor BrakeCurrentOutOfRange (0x40)")),
        "{:?}",
        status.latch
    );
    assert!(status.position_trusted);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    let clear = rig.clear_stop().unwrap();
    assert_eq!(rig.board.writes_to(CLEAR_ERRORS).len(), 1);
    // The fake keeps its error words until a test resets them, as upstream
    // `clear_errors` does.
    rig.board.set_i32(MOTOR_ERROR, 0);
    rig.run_for(50);
    assert_eq!(rig.outcome(clear), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.status().latch, None);
}

#[test]
fn resting_on_the_pressed_minimum_endstop_is_not_an_odrive_error() {
    let mut rig = Rig::new(LIFT_AXIS);
    rig.board.set_i32(AXIS_ERROR, 1 << 12);
    rig.board.set_bool(MIN_ENDSTOP_STATE, true);
    rig.run_for(50);
    assert_eq!(rig.status().latch, None);

    // The bit without the pressed endstop is an error.
    rig.board.set_bool(MIN_ENDSTOP_STATE, false);
    rig.run_for(25);
    assert!(matches!(rig.status().latch, Some(StopCause::AxisError(_))));
}

#[test]
fn a_touchdown_press_above_the_odrives_own_current_limit_is_rejected() {
    let mut rig = Rig::new(LIFT_AXIS);
    rig.board.set_f32(CURRENT_LIM, 1.5);
    rig.connect();
    home(&mut rig);
    arm(&mut rig);

    let request = touchdown(PRESS_A, None);
    assert_eq!(
        rig.start(request, Off),
        Err(LiftRejection::PressAboveBoardLimit {
            press_a: PRESS_A,
            board_a: Some(1.5),
        })
    );
    assert!(rig.board.writes_to(CURRENT_LIM).is_empty());
}

#[test]
fn after_a_reconnect_under_the_press_limit_the_odrives_own_limit_is_restored() {
    let mut rig = lifted_away();
    assert_eq!(rig.board.f32_value(CURRENT_LIM), PRESS_A);

    // The new connection reads the press current back as the board's limit.
    rig.connect();
    rig.run_for(25);
    assert!(
        rig.status().latch.is_some(),
        "a reconnect while armed stops"
    );
    // That Stop is unconfirmed: a new one in this epoch confirms before the clear.
    assert!(matches!(
        rig.verdict(),
        Some(StopVerdict::Unconfirmed { .. })
    ));
    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
    let clear = rig.clear_stop().unwrap();
    rig.run_for(50);
    assert_eq!(rig.outcome(clear), Some(LiftOutcome::Completed(None)));
    home(&mut rig);

    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
}

// ----- 10. Cross-board Stop -----------------------------------------------------

fn unconfirmed(verdict: Option<StopVerdict>) -> bool {
    matches!(verdict, Some(StopVerdict::Unconfirmed { .. }))
}

#[test]
fn stop_fans_out_disarm_and_all_off_and_confirms_on_stationary_evidence() {
    let mut rig = armed();

    rig.stop();

    let (urgent, request) = rig.last_write();
    assert!(*urgent);
    assert_eq!(request.endpoint, REQUESTED_STATE);
    assert_eq!(rig.relay_calls, vec![Duration::from_millis(500)]);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirming));
    assert_eq!(
        rig.lift.next_wakeup(),
        Some(rig.now + Duration::from_millis(500))
    );
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
    assert_eq!(rig.lift.next_wakeup(), None);
    assert_eq!(rig.relay_calls.len(), 1);
}

#[test]
fn relay_failure_is_unconfirmed_even_with_a_stationary_axis() {
    let mut rig = armed();
    rig.relay_replies = vec![Err("reply timeout".into())];

    rig.stop();
    rig.run_for(25);

    assert_eq!(rig.status().stop_evidence, Some(StopEvidence::Stationary));
    assert!(unconfirmed(rig.verdict()), "{:?}", rig.verdict());
}

#[test]
fn missing_evidence_is_unconfirmed_at_the_deadline_and_late_evidence_never_upgrades() {
    let mut rig = armed();
    // The axis keeps moving after Disarm, so no stationary sample arrives.
    rig.axis(-50.0, -3.0, 0.0);

    rig.stop();
    rig.run_for(499);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirming));
    rig.run_for(1);
    assert!(unconfirmed(rig.verdict()), "{:?}", rig.verdict());

    rig.axis(-50.0, 0.0, 0.0);
    rig.run_for(50);
    assert_eq!(rig.status().stop_evidence, Some(StopEvidence::Stationary));
    assert!(unconfirmed(rig.verdict()));
}

#[test]
fn a_lift_fault_latch_is_adopted_and_sends_all_off_once() {
    let mut rig = Rig::new(LIFT_AXIS);
    rig.start(Home, Unknown).unwrap();
    // Home never finishes, so its timeout latches Stop inside the lift axis.
    rig.run_for(3_000);

    assert!(rig.status().latch.is_some());
    assert_eq!(rig.relay_calls.len(), 1);
    rig.run_for(100);
    assert_eq!(rig.relay_calls.len(), 1);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
}

#[test]
fn confirmed_stop_is_withdrawn_by_a_moving_sample() {
    let mut rig = armed();
    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    rig.axis(0.0, -1.0, 0.0);
    rig.run_for(25);

    assert!(unconfirmed(rig.verdict()), "{:?}", rig.verdict());
}

#[test]
fn stopping_again_starts_a_new_attempt_that_can_confirm() {
    let mut rig = armed();
    rig.relay_replies = vec![Err("Monospace disconnected".into())];
    rig.stop();
    rig.run_for(25);
    assert!(unconfirmed(rig.verdict()));
    assert!(
        rig.clear_stop().is_err(),
        "Unconfirmed Stop cannot be cleared"
    );

    rig.stop();
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirming));
    rig.run_for(25);

    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
    assert_eq!(rig.relay_calls.len(), 2);
}

#[test]
fn a_repeated_stop_while_confirming_keeps_the_deadline() {
    let mut rig = armed();
    rig.axis(-50.0, -3.0, 0.0);
    rig.stop();
    let deadline = rig.lift.next_wakeup().unwrap();
    rig.run_for(100);

    rig.stop();

    assert_eq!(rig.lift.next_wakeup(), Some(deadline));
    assert_eq!(rig.relay_calls.len(), 1, "ALL OFF was already processed");
    assert_eq!(
        rig.board
            .requested_states()
            .iter()
            // One idle write from the Home fixture plus one disarm write per Stop.
            .filter(|s| **s == 1)
            .count(),
        3
    );
}

#[test]
fn clear_stop_needs_a_confirmed_stop_and_never_arms() {
    let mut rig = armed();
    rig.axis(-50.0, -3.0, 0.0);
    rig.stop();
    assert_eq!(rig.clear_stop(), Err(ClearRefused::NotConfirmed));
    rig.axis(-50.0, 0.0, 0.0);
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    let states = rig.board.requested_states().len();
    let clear = rig.clear_stop().unwrap();
    rig.run_for(50);

    assert_eq!(rig.outcome(clear), Some(LiftOutcome::Completed(None)));
    assert_eq!(
        rig.board.requested_states().len(),
        states,
        "clear never arms"
    );
    assert_eq!(rig.status().latch, None);
    assert_eq!(rig.lift.stop_status(), None);
    assert!(rig.status().position_trusted);
}

#[test]
fn reconnect_unconfirms_and_a_new_stop_confirms_in_the_new_epoch() {
    let mut rig = armed();
    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    rig.connect();
    rig.run_for(25);
    assert!(rig.status().latch.is_some(), "a reconnect keeps the latch");
    assert!(unconfirmed(rig.verdict()));

    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
}

#[test]
fn clear_stop_fails_and_keeps_the_latch_while_the_axis_moves() {
    let mut rig = armed();
    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    let clear = rig.clear_stop().unwrap();
    // The disarmed axis drifts while it stays idle.
    rig.axis(-10.0, -1.0, 0.0);
    rig.run_for(50);

    assert!(matches!(
        rig.outcome(clear),
        Some(LiftOutcome::Fault(LiftFault::ClearFailed(_)))
    ));
    assert!(rig.status().latch.is_some());
    assert!(unconfirmed(rig.verdict()), "{:?}", rig.verdict());
}

#[test]
fn a_stop_the_lift_module_repeats_on_its_own_is_a_new_attempt() {
    let mut rig = armed();
    rig.stop();
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));

    // The clear never answers, so its timeout stops the axis again.
    rig.board.fault_next(CLEAR_ERRORS, ReplyFault::Hold);
    rig.clear_stop().unwrap();
    rig.run_for(2_100);

    assert_eq!(rig.relay_calls.len(), 2);
    assert!(rig.status().latch.is_some());
}

// ----- 11. Torque Touchdown and native-reference trust --------------------------

#[test]
fn torque_touchdown_limits_speed_and_restores_position_control_on_cancel() {
    let mut rig = armed();
    let id = rig.start(touchdown(1.0, Some(4.0)), Off).unwrap();
    rig.run_for(25);
    assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&-0.1));
    assert_eq!(rig.f32_writes(CONTROLLER_VEL_LIMIT).last(), Some(&0.5));
    assert_eq!(rig.i32_writes(CONTROL_MODE).last(), Some(&1));
    rig.axis(-20.0, 0.0, -1.0);
    rig.run_for(25);
    rig.cancel(id);
    rig.trajectory_done();
    rig.run_for(25);
    assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&0.0));
    assert_eq!(rig.i32_writes(CONTROL_MODE).last(), Some(&3));
    assert_eq!(rig.f32_writes(CONTROLLER_VEL_LIMIT).last(), Some(&1.0));
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Cancelled { .. })
    ));
}

#[test]
fn cancel_during_torque_entry_retires_the_remaining_press_writes() {
    let mut rig = armed();
    rig.board.fault_next(INPUT_TORQUE, ReplyFault::Hold);
    let id = rig.start(touchdown(PRESS_A, Some(4.0)), Off).unwrap();
    assert_eq!(rig.f32_writes(INPUT_TORQUE), vec![0.0]);
    rig.cancel(id);
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    rig.trajectory_done();
    rig.run_for(25);
    assert!(rig
        .f32_writes(INPUT_TORQUE)
        .iter()
        .all(|torque| *torque == 0.0));
    assert_eq!(rig.i32_writes(CONTROL_MODE).last(), Some(&3));
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Cancelled { .. })
    ));
    assert!(rig.status().latch.is_none());
}

#[test]
fn stop_during_torque_entry_discards_stages_even_after_the_late_reply() {
    let mut rig = armed();
    rig.board.fault_next(CONTROLLER_VEL_LIMIT, ReplyFault::Hold);
    let id = rig.start(touchdown(PRESS_A, Some(4.0)), Off).unwrap();
    rig.stop();
    let mark = rig.board.writes.len();
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    rig.run_for(25);
    // No press stage follows the idle write; only, once idle, the restore
    // of the board's own limits.
    assert_eq!(
        rig.write_order_since(mark),
        vec![CONTROLLER_VEL_LIMIT, CURRENT_MODE_VEL_LIMIT, CURRENT_LIM]
    );
    assert_eq!(rig.board.requested_states().last(), Some(&1));
    assert!(rig
        .f32_writes(INPUT_TORQUE)
        .iter()
        .all(|torque| *torque == 0.0));
    assert_eq!(rig.finishes(id).len(), 1);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
}

#[test]
fn torque_touchdown_rejects_speed_outside_native_limits_without_writes() {
    let mut rig = armed();
    let mark = rig.board.writes.len();
    for speed in [0.0, -1.0, f32::NAN, f32::INFINITY, 8.1] {
        assert!(matches!(
            rig.start(touchdown(PRESS_A, Some(speed)), Off),
            Err(LiftRejection::TorqueSettings(_))
        ));
        assert_eq!(rig.board.writes.len(), mark);
    }
}

#[test]
fn torque_touchdown_defaults_to_the_lower_native_speed_limit() {
    let mut rig = Rig::new(LIFT_AXIS);
    rig.board.set_f32(TRAP_VEL_LIMIT, 0.5);
    rig.connect();
    home(&mut rig);
    arm(&mut rig);
    rig.start(touchdown(PRESS_A, None), Off).unwrap();
    assert_eq!(rig.f32_writes(CONTROLLER_VEL_LIMIT).last(), Some(&0.5));
    assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&-0.2));
}

#[test]
fn the_profile_touchdown_speed_applies_unless_the_request_names_one() {
    let mut settings = LIFT_AXIS;
    settings.motion.touchdown_velocity_limit_mm_s = Some(4.0);
    for (requested, turns_s) in [(None, 0.5), (Some(6.0), 0.75)] {
        let mut rig = Rig::new(settings.clone());
        home(&mut rig);
        arm(&mut rig);
        rig.start(touchdown(PRESS_A, requested), Off).unwrap();
        // 8 mm per motor turn.
        assert_eq!(
            rig.f32_writes(CONTROLLER_VEL_LIMIT).last(),
            Some(&turns_s),
            "{requested:?}"
        );
    }
}

#[test]
fn a_stop_during_a_touchdown_restores_the_boards_own_limits_once_idle() {
    let mut rig = armed();
    let limiter = rig.board.writes_to(CURRENT_MODE_VEL_LIMIT).len();
    rig.start(touchdown(PRESS_A, Some(4.0)), Off).unwrap();
    rig.run_for(25);
    assert_eq!(rig.f32_writes(CONTROLLER_VEL_LIMIT).last(), Some(&0.5));
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));

    rig.stop();
    rig.run_for(50);

    assert_eq!(rig.board.requested_states().last(), Some(&1), "idle first");
    assert_eq!(rig.f32_writes(CONTROLLER_VEL_LIMIT).last(), Some(&1.0));
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
    let limiter_writes = rig.board.writes_to(CURRENT_MODE_VEL_LIMIT);
    assert_eq!(
        limiter_writes.len(),
        limiter + 2,
        "set for the press, then restored"
    );
    assert_eq!(limiter_writes.last(), Some(&vec![0]));
    // Once: a quiet idle axis gets no more writes.
    let writes = rig.board.writes.len();
    rig.run_for(100);
    assert_eq!(rig.board.writes.len(), writes);
}

#[test]
fn restoring_the_boards_limits_on_request_waits_out_a_live_hold() {
    let mut rig = touched_down();
    let writes = rig.board.writes.len();
    // The hold still presses in torque mode.
    assert!(!rig.restore_board_limits());
    rig.run_for(25);
    assert_eq!(rig.board.writes.len(), writes);

    // Lift-away returns to position control but keeps the press current.
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Unknown,
        )
        .unwrap();
    arrive(&mut rig);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    assert!(rig.restore_board_limits());
    // No operation overlaps the restore.
    assert_eq!(
        rig.start(touchdown(PRESS_A, None), Off),
        Err(LiftRejection::Busy)
    );
    rig.run_until(50, |rig| !rig.status().restoring_board_limits);
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
}

#[test]
fn torque_speed_readback_failure_stops_before_pressing() {
    let mut rig = armed();
    rig.board
        .readback_override
        .insert(CONTROLLER_VEL_LIMIT, 1.0_f32.to_le_bytes().to_vec());
    let id = rig.start(touchdown(PRESS_A, Some(4.0)), Off).unwrap();
    rig.run_for(25);
    assert!(rig
        .f32_writes(INPUT_TORQUE)
        .iter()
        .all(|torque| *torque == 0.0));
    assert!(rig.i32_writes(CONTROL_MODE).is_empty());
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
}

#[test]
fn a_completed_torque_hold_still_stops_if_contact_gives_way() {
    let mut rig = touched_down();
    rig.axis(-203.0, -1.0, -PRESS_A);
    rig.run_for(25);
    assert!(rig.status().latch.is_some());
    assert_eq!(rig.board.requested_states().last(), Some(&1));
    assert_eq!(rig.relay_calls.len(), 1);
}

#[test]
fn home_after_a_torque_stop_recovers_even_outside_normal_travel() {
    let mut rig = touched_down();
    rig.axis(-301.0, 0.0, 0.0);
    rig.run_for(50);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
    rig.clear_stop().unwrap();
    rig.run_until(100, |rig| rig.status().latch.is_none());
    let mark = rig.board.writes.len();
    let id = rig.start(Home, Unknown).unwrap();
    assert!(!rig.write_order_since(mark).contains(&INPUT_POS));
    assert_eq!(rig.board.requested_states().last(), Some(&11));
    assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&0.0));
    finish_home(&mut rig);
    rig.run_for(25);
    assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
}

#[test]
fn reversed_motor_current_direction_does_not_reverse_the_torque_command() {
    for (profile, torque) in [(LIFT_AXIS, -0.1), (reversed(), 0.1)] {
        let mut rig = Rig::new(profile);
        rig.board.set_i32(MOTOR_DIRECTION, -1);
        rig.board.set_f32(TORQUE_CONSTANT, 0.05); // commissioned Nm/A
        rig.connect();
        home(&mut rig);
        arm(&mut rig);
        let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
        assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&torque));
        rig.axis(-200.0, 0.0, PRESS_A); // motor direction -1 reverses native Iq
        rig.run_until(500, |rig| rig.outcome(id).is_some());
        assert!(matches!(
            rig.outcome(id),
            Some(LiftOutcome::Completed(Some(_)))
        ));
        assert!(rig.status().latch.is_none());
    }
}

#[test]
fn cancelling_lift_away_ends_torque_hold_without_latching_stop() {
    let mut rig = touched_down();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Unknown,
        )
        .unwrap();
    rig.cancel(id);
    rig.trajectory_done();
    rig.run_for(50);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Cancelled { .. })
    ));
    assert_eq!(rig.status().live_hold_mm, None);
    assert!(rig.status().latch.is_none());
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    rig.start(
        MoveTo {
            position_mm: -150.0,
        },
        Off,
    )
    .unwrap();
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&4.8));
}

#[test]
fn torque_hold_depth_smaller_than_position_tolerance_still_holds_contact() {
    let profile = with_axis(|axis| axis.touchdown_hold_depth_mm = 0.1);
    for complete_first in [false, true] {
        let mut rig = armed_with(profile.clone());
        let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
        rig.axis(-200.0, 0.0, -PRESS_A);
        rig.run_for(if complete_first { 500 } else { 220 });
        if complete_first {
            assert!(matches!(
                rig.outcome(id),
                Some(LiftOutcome::Completed(Some(_)))
            ));
            assert!(rig.status().latch.is_none());
        }
        rig.axis(-200.2, 0.0, -PRESS_A);
        rig.run_for(50);
        if complete_first {
            assert!(rig.status().latch.is_some());
        } else {
            rig.trajectory_done();
            rig.run_for(25);
            assert_eq!(
                rig.outcome(id),
                Some(LiftOutcome::Fault(LiftFault::ContactNotHeld))
            );
        }
    }
}

#[test]
fn malformed_telemetry_between_torque_stages_sends_no_further_setup_writes() {
    let mut rig = armed();
    rig.board.fault_next(INPUT_VEL, ReplyFault::Hold);
    let id = rig.start(touchdown(PRESS_A, Some(4.0)), Off).unwrap();
    assert_eq!(rig.f32_writes(INPUT_VEL), vec![0.0]);
    rig.run_for(20); // telemetry is due when this stage finishes
    rig.board.fault_next(POS_ESTIMATE, ReplyFault::Truncate);
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle();
    rig.run_for(25);
    assert!(rig.f32_writes(INPUT_TORQUE).is_empty());
    assert!(rig.i32_writes(CONTROL_MODE).is_empty());
    assert_eq!(rig.board.requested_states().last(), Some(&1));
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
}

#[test]
fn torque_touchdown_allows_the_firmware_limiter_to_reduce_press_current() {
    let profile = with_axis(|axis| axis.geometry.mm_per_turn = 5.0);
    let mut rig = Rig::new(profile);
    rig.board.set_f32(VEL_GAIN, 0.01);
    rig.connect();
    home(&mut rig);
    arm(&mut rig);
    // Both combinations will clip current in firmware. They remain explicit
    // operator choices within the board's current and velocity ceilings.
    for speed in [5.0, 0.1] {
        let id = rig.start(touchdown(1.0, Some(speed)), Off).unwrap();
        assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&1.0));
        assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&-0.1));
        assert_eq!(
            rig.f32_writes(CONTROLLER_VEL_LIMIT).last(),
            Some(&(speed / 5.0))
        );
        assert_eq!(rig.outcome(id), None);
        assert!(rig.status().latch.is_none());
        rig.cancel(id);
        rig.trajectory_done();
        rig.run_for(25);
        assert!(matches!(
            rig.outcome(id),
            Some(LiftOutcome::Cancelled { .. })
        ));
    }
}

#[test]
fn touchdown_at_travel_limit_cancels_without_a_projected_stop() {
    let mut rig = armed();
    let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    // Position is inside travel. A trajectory braking projection from this
    // sample would extend past -300 mm, but Touchdown is stopped by the book.
    rig.axis(-300.0, -3.0, -PRESS_A);
    rig.run_for(25);
    assert!(rig.status().latch.is_none());
    assert_eq!(rig.board.requested_states(), vec![1, 11, 8]);
    rig.axis(-300.0, 0.0, -PRESS_A);
    rig.trajectory_done();
    rig.run_for(25);
    assert_eq!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::TravelExhausted))
    );
    assert!(rig.status().position_trusted);
}

#[test]
fn touchdown_cancel_still_stops_on_measured_overtravel() {
    let mut rig = armed();
    let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    rig.axis(-300.0, -3.0, -PRESS_A);
    rig.run_for(25);
    assert!(rig.status().latch.is_none());
    rig.axis(-300.25, 0.0, -PRESS_A);
    rig.trajectory_done();
    rig.run_for(25);
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
    ));
    assert_eq!(rig.board.requested_states().last(), Some(&1));
}

#[test]
fn touchdown_can_record_contact_inside_the_old_hold_depth_margin() {
    for contact_mm in [-298.5, -299.75] {
        let mut rig = armed();
        let id = rig.start(touchdown(PRESS_A, None), Off).unwrap();
        // Both contacts are inside the old hold-depth margin. The second is
        // also within position tolerance of the actual travel minimum.
        rig.axis(contact_mm, 0.0, -PRESS_A);
        rig.run_until(500, |rig| rig.outcome(id).is_some());
        assert_eq!(
            rig.outcome(id),
            Some(LiftOutcome::Completed(Some(TouchdownHold {
                position_mm: contact_mm,
                press_current_a: PRESS_A,
                hold_limit_mm: -300.0,
            })))
        );
        assert!(rig.status().latch.is_none());
        assert_eq!(rig.moves(), vec![0.0]);
        rig.axis(-300.0, 0.0, -PRESS_A);
        rig.run_for(25);
        assert!(rig.status().latch.is_some());
        assert_eq!(rig.board.requested_states().last(), Some(&1));
    }
}

#[test]
fn native_homed_encoder_allows_motion_without_a_host_observed_home() {
    let mut rig = Rig::new(LIFT_AXIS);
    rig.board.set_bool(IS_HOMED, true);
    rig.run_for(25);
    assert!(rig.status().position_trusted);
    arm(&mut rig);
    rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    assert_eq!(rig.board.requested_states(), vec![1, 8]);
    assert_eq!(rig.moves(), vec![-10.0]);
}

#[test]
fn native_homed_trust_expires_without_fresh_samples_and_needs_a_verified_link() {
    let mut rig = homed();
    assert!(
        !rig.lift
            .status(rig.now + Duration::from_millis(101))
            .position_trusted
    );
    let sample = rig
        .link_events
        .iter()
        .rev()
        .find_map(|(_, e)| match e {
            LinkEvent::Telemetry(sample) => Some(sample.clone()),
            _ => None,
        })
        .unwrap();
    let mut status = rig.engine.status();
    status.phase = sans_odrive::LinkPhase::Faulted;
    rig.feed(LinkEvent::Status(status));
    rig.feed(LinkEvent::Telemetry(sample));
    assert!(!rig.status().position_trusted);
}

#[test]
fn reconnect_uses_only_the_new_epochs_native_reference() {
    let mut rig = homed();
    let old = rig
        .link_events
        .iter()
        .rev()
        .find_map(|(_, e)| match e {
            LinkEvent::Telemetry(sample) => Some(sample.clone()),
            _ => None,
        })
        .unwrap();
    rig.board.set_bool(IS_HOMED, false);
    rig.connect();
    rig.feed(LinkEvent::Telemetry(old));
    assert!(!rig.status().position_trusted);
    rig.board.set_bool(IS_HOMED, true);
    rig.run_for(25);
    assert!(rig.status().position_trusted);
    assert_eq!(rig.board.requested_states(), vec![1, 11, 1]);
}

#[test]
fn invalid_native_reference_stops_motion_and_a_fresh_valid_report_restores_trust() {
    let spoils: [fn(&mut FakeFibre); 3] = [
        |board| board.set_bool(IS_HOMED, false),
        |board| board.set_bool(ENCODER_IS_READY, false),
        |board| board.set_i32(ENCODER_ERROR, 1),
    ];
    for spoil in spoils {
        let mut rig = armed();
        let id = rig
            .start(
                MoveTo {
                    position_mm: -100.0,
                },
                Off,
            )
            .unwrap();
        spoil(&mut rig.board);
        rig.run_for(25);
        assert!(matches!(
            rig.outcome(id),
            Some(LiftOutcome::Fault(LiftFault::Stopped(_)))
        ));
        assert!(!rig.status().position_trusted);
        rig.board.set_bool(IS_HOMED, true);
        rig.board.set_bool(ENCODER_IS_READY, true);
        rig.board.set_i32(ENCODER_ERROR, 0);
        rig.run_for(25);
        assert!(rig.status().position_trusted);
        assert_eq!(
            rig.start(MoveTo { position_mm: -10.0 }, Off),
            Err(LiftRejection::Latched)
        );
    }
}

#[test]
fn completed_torque_hold_stops_when_native_position_reference_is_lost() {
    for endpoint in [IS_HOMED, ENCODER_IS_READY] {
        let mut rig = touched_down();
        assert!(rig.status().active.is_none());
        rig.board.set_bool(endpoint, false);
        rig.run_for(25);
        assert!(rig.status().latch.is_some());
        assert!(!rig.status().position_trusted);
        assert_eq!(rig.board.requested_states().last(), Some(&1));
        assert_eq!(rig.relay_calls.len(), 1);
    }
}

#[test]
fn link_fault_retires_a_press_between_stages_without_waiting_for_reconnect() {
    let mut rig = armed();
    rig.board.fault_next(INPUT_POS, ReplyFault::Hold);
    let ticket = rig.submit_link_only(
        LinkCommand::BeginTorquePress {
            amps: PRESS_A,
            velocity_mm_s: 4.0,
        },
        Priority::Ordinary,
    );
    rig.settle_link_only();
    rig.now += Duration::from_millis(21);
    rig.board.set_f32(POS_ESTIMATE, f32::NAN);
    for reply in rig.board.take_held() {
        rig.engine.receive(rig.now, &reply);
    }
    rig.settle_link_only();
    assert_eq!(rig.engine.status().phase, sans_odrive::LinkPhase::Faulted);
    assert_eq!(
        rig.link_results(ticket),
        vec![sans_odrive::CommandResult::Retired { transmitted: true }]
    );
}

#[test]
fn touchdown_uses_the_profile_current_when_the_request_omits_it() {
    let mut rig = armed();
    rig.start(
        Touchdown {
            press_current_a: None,
            velocity_limit_mm_s: None,
            post_turn_page_width_mm: None,
        },
        Off,
    )
    .unwrap();
    assert_eq!(rig.f32_writes(CURRENT_LIM).last(), Some(&PRESS_A));
    assert_eq!(rig.f32_writes(INPUT_TORQUE).last(), Some(&-0.2));
}

#[test]
fn moving_touchdown_entry_is_not_a_torque_settings_error() {
    let mut rig = armed();
    rig.axis(-10.0, -1.0, 0.0);
    rig.run_for(25);
    let mark = rig.board.writes.len();
    assert_eq!(
        rig.start(touchdown(PRESS_A, None), Off),
        Err(LiftRejection::NotStationary)
    );
    assert_eq!(rig.board.writes.len(), mark);
}

#[test]
fn malformed_urgent_press_reply_finishes_once_and_still_allows_disarm() {
    let mut rig = armed();
    rig.board.fault_next(INPUT_POS, ReplyFault::Hold);
    let ticket = rig.submit_link_only(
        LinkCommand::BeginTorquePress {
            amps: PRESS_A,
            velocity_mm_s: 4.0,
        },
        Priority::Urgent,
    );
    rig.settle_link_only();
    let mut replies = rig.board.take_held();
    assert_eq!(replies.len(), 1);
    let mut reply = replies.pop().unwrap();
    reply.push(0); // A write acknowledgement must have no payload.
    rig.engine.receive(rig.now, &reply);
    rig.settle_link_only();
    assert_eq!(rig.engine.status().phase, sans_odrive::LinkPhase::Faulted);
    let results = rig.link_results(ticket);
    assert!(matches!(
        results.as_slice(),
        [sans_odrive::CommandResult::OutcomeUnknown { .. }]
    ));
    let stop = rig.submit_link_only(LinkCommand::Disarm, Priority::Urgent);
    rig.settle_link_only();
    assert_eq!(
        rig.link_results(stop),
        vec![sans_odrive::CommandResult::Completed]
    );
    assert_eq!(rig.board.requested_states().last(), Some(&1));
}

// ----- 12. The lift axis's one interface ----------------------------------------

#[test]
fn a_stop_latched_inside_start_on_a_closed_link_sends_all_off_before_start_returns() {
    let mut rig = armed();
    rig.close_writer();

    let mut port = relays(&mut rig.relay_calls, &mut rig.relay_replies);
    let id = rig
        .lift
        .start(rig.now, MoveTo { position_mm: -10.0 }, Off, &mut port)
        .unwrap();
    drop(port);

    assert_eq!(rig.relay_calls, vec![Duration::from_millis(500)]);
    let stop = rig.lift.stop_status().unwrap();
    assert!(matches!(stop.cause, StopCause::LinkLost(_)), "{stop:?}");
    assert!(
        matches!(stop.verdict, StopVerdict::Unconfirmed { .. }),
        "no Disarm reached a closed link: {stop:?}"
    );
    rig.forward();
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(StopCause::LinkLost(
            _
        ))))
    ));
}

#[test]
fn a_stop_latched_inside_cancel_on_a_closed_link_sends_all_off_before_cancel_returns() {
    let mut rig = armed();
    let id = rig
        .start(
            MoveTo {
                position_mm: -100.0,
            },
            Off,
        )
        .unwrap();
    rig.axis(-40.0, -3.0, -0.5);
    rig.run_for(25);
    rig.close_writer();

    let mut port = relays(&mut rig.relay_calls, &mut rig.relay_replies);
    rig.lift.cancel(rig.now, id, &mut port);
    drop(port);

    assert_eq!(rig.relay_calls.len(), 1);
    assert!(rig.lift.stop_status().is_some());
    rig.forward();
    assert!(matches!(
        rig.outcome(id),
        Some(LiftOutcome::Fault(LiftFault::Stopped(StopCause::LinkLost(
            _
        ))))
    ));
}

#[test]
fn events_arrive_in_one_queue_cutoff_then_finish_then_stop_changed() {
    let mut rig = touched_down();
    for next in [
        PageTurnLeg::ToClassificationStart,
        PageTurnLeg::ToWiggleStart,
        PageTurnLeg::ToFinalLift,
    ] {
        let id = rig
            .start(
                Leg {
                    leg: next,
                    page_width_mm: 150.0,
                },
                Unknown,
            )
            .unwrap();
        arrive(&mut rig);
        assert_eq!(rig.outcome(id), Some(LiftOutcome::Completed(None)));
    }
    let mark = rig.events.len();
    let id = rig
        .start(
            Touchdown {
                press_current_a: Some(PRESS_A),
                velocity_limit_mm_s: None,
                post_turn_page_width_mm: Some(150.0),
            },
            Off,
        )
        .unwrap();
    rig.axis(-100.0, -5.0, -0.5);
    rig.run_for(25);
    rig.stop();

    let events = &rig.events[mark..];
    assert!(
        matches!(
            events,
            [
                LiftEvent::TurnBlowerCutoff { id: cutoff },
                LiftEvent::Finished {
                    id: finished,
                    outcome: LiftOutcome::Fault(LiftFault::Stopped(StopCause::Requested(_))),
                    ..
                },
                LiftEvent::StopChanged {
                    previous: None,
                    current: Some(StopStatus {
                        verdict: StopVerdict::Confirming,
                        ..
                    }),
                },
            ] if *cutoff == id && *finished == id
        ),
        "{events:#?}"
    );
}

#[test]
fn every_accepted_operation_finishes_exactly_once() {
    let mut rig = Rig::new(LIFT_AXIS);
    let home = rig.start(Home, Unknown).unwrap();
    rig.run_for(5);
    finish_home(&mut rig);
    rig.run_for(25);
    let arm = rig.start(Arm, Unknown).unwrap();
    rig.run_for(25);
    let moved = rig.start(MoveTo { position_mm: -10.0 }, Off).unwrap();
    arrive(&mut rig);
    let cancelled = rig.start(MoveTo { position_mm: -60.0 }, Off).unwrap();
    rig.axis(-20.0, -3.0, -0.5);
    rig.run_for(25);
    rig.cancel(cancelled);
    rig.axis(-21.0, 0.0, 0.0);
    rig.trajectory_done();
    rig.run_for(25);
    let stopped = rig.start(touchdown(PRESS_A, None), Off).unwrap();
    rig.run_for(25);
    rig.stop();
    rig.stop();
    rig.run_for(100);

    let ids = [home, arm, moved, cancelled, stopped];
    for id in ids {
        assert_eq!(rig.finishes(id).len(), 1, "{id:?}: {:#?}", rig.events);
    }
    let finishes = rig
        .events
        .iter()
        .filter(|event| matches!(event, LiftEvent::Finished { .. }))
        .count();
    assert_eq!(finishes, ids.len());
}

#[test]
fn stop_changes_are_reported_with_the_previous_and_new_status() {
    let mut rig = armed();
    rig.stop();
    rig.run_for(25);
    let clear = rig.clear_stop().unwrap();
    rig.run_for(50);
    assert_eq!(rig.outcome(clear), Some(LiftOutcome::Completed(None)));

    assert_eq!(
        rig.stop_changes(),
        vec![
            (None, Some(StopVerdict::Confirming)),
            (Some(StopVerdict::Confirming), Some(StopVerdict::Confirmed)),
            (Some(StopVerdict::Confirmed), None),
        ]
    );
    let first = rig
        .events
        .iter()
        .find_map(|event| match event {
            LiftEvent::StopChanged {
                current: Some(current),
                ..
            } => Some(current.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(first.cause, StopCause::Requested("touchscreen".into()));
}

#[test]
fn a_latched_stop_clears_only_through_clear_stop_from_confirmed() {
    let mut rig = armed();
    rig.axis(-50.0, -3.0, 0.0);
    rig.stop();
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirming));
    let clear_fault = call!(&mut rig, |lift, now, all_off| lift
        .clear_fault(now, all_off));
    assert_eq!(clear_fault, Err(LiftRejection::Latched));
    assert_eq!(rig.clear_stop(), Err(ClearRefused::NotConfirmed));
    assert!(rig.board.writes_to(CLEAR_ERRORS).is_empty());

    rig.axis(-50.0, 0.0, 0.0);
    rig.run_for(25);
    assert_eq!(rig.verdict(), Some(StopVerdict::Confirmed));
    assert!(rig.clear_stop().is_ok());
}
