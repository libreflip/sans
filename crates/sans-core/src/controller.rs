//! Controller-owned Machine state exposed as typed intents and snapshots.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use thiserror::Error;

use sans_camera::{CapturePair, CapturePairError};
use sans_lift::{
    AllOff, LiftAxis, LiftConfig, LiftEvent, LiftFault, LiftOutcome, LiftRejection, LiftRequest,
    OperationId, StopCause, StopStatus, StopVerdict, VacuumEvidence,
};
use sans_odrive::{
    spawn_link, DiscoveryRecord, FibreOpener, LinkConfig, LinkEvent, LinkHandle, LinkPhase,
    LinkRunner, LinkStatus, LinkWriter, TelemetrySample, TelemetryValues,
};

use crate::device_values::{lift_settings, link_settings};
use crate::{prepare_machine_profile, PreparedMachineProfile, StartupError};

mod calibration;
mod cycle;
mod machine;
mod persist;
mod workflow;

pub use calibration::VacuumCalibration;
use cycle::{BoardCommand, Effect, Input, Step};
use machine::{setup_state, spawn_machine, MachineRequest};
use persist::SaveRequest;
use workflow::{create_session_directory, ScanSession, Workflow};

/// Telemetry-only snapshot changes publish at most four times a second.
const TELEMETRY_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
/// How long Exit waits for the ODrive to get back the limits a Touchdown changed.
const EXIT_RESTORE_WAIT: Duration = Duration::from_millis(500);

/// The complete set of UI-to-controller actions.
///
/// `Prepare` moves the lift axis only with the operator's explicit consent.
/// Otherwise only a Scan session moves it: `Start`, `RetryCapture` and
/// `RetrySave` run its Capture cycle and `AbortBook` parks it. No intent
/// arms or moves it directly. Only `ClearStop` clears its errors, and only
/// after a Confirmed Stop. The physical button sends `NewBook`, `Start` or
/// `Stop` by state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllerIntent {
    /// Latch Stop: urgently disarm the lift axis and switch Monospace `ALL OFF`.
    Stop,
    /// Clear a Confirmed Stop's lift-axis errors and latch. Never arms.
    ClearStop,
    /// Acquire one complete stationary Capture pair for diagnostics, in Setup only.
    CapturePair,
    /// Consent to Machine preparation: native Home, then Vacuum calibration
    /// at the Home position. Accepted in Setup and Idle while the live gates pass.
    Prepare,
    /// Prepare a new book: go to page-width entry from Idle or Ready.
    NewBook,
    /// Enter the book's page width in whole millimetres.
    SetPageWidth {
        /// Page width in millimetres, checked against the Machine profile.
        millimetres: u16,
    },
    /// Create the Scan session from Ready and capture its first pair.
    Start,
    /// From Capture blocked: run the Capture cycle's attempt again.
    RetryCapture,
    /// From Save blocked: write the same Page records again, then go on.
    RetrySave,
    /// From a blocked Scan session: discard the uncommitted Capture cycle,
    /// park and disarm when that is safe, and end the session.
    AbortBook,
    /// End the current lift-axis connection and run the connection gate once more.
    ReconnectLiftAxis,
    /// Terminate the controller without starting more Machine work.
    Exit,
}

/// Lift-axis link state projected into every snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct LiftAxisStatus {
    /// Connection epoch; 0 before the first attempt.
    pub epoch: u64,
    /// Disconnected, connecting, blocked, verified or faulted.
    pub phase: LinkPhase,
    /// Every reason the lift axis is not verified.
    pub blockers: Vec<String>,
    /// What the current connection discovered, for commissioning notes.
    pub discovery: Option<DiscoveryRecord>,
    /// Latest current-epoch telemetry and its freshness.
    pub telemetry: Option<TelemetrySummary>,
    /// Replies that matched no pending request.
    pub unmatched_replies: u64,
}

impl LiftAxisStatus {
    fn starting() -> Self {
        Self {
            epoch: 0,
            phase: LinkPhase::Disconnected,
            blockers: vec!["the lift-axis link has not started".into()],
            discovery: None,
            telemetry: None,
            unmatched_replies: 0,
        }
    }

    fn unavailable(reason: String) -> Self {
        Self {
            blockers: vec![reason],
            ..Self::starting()
        }
    }
}

/// The latest telemetry sample as presented, with its age when published.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetrySummary {
    /// Decoded values. Display only; consumers needing evidence use the link handle.
    pub values: TelemetryValues,
    /// Sample age in milliseconds when this snapshot was published.
    pub age_ms: u64,
    /// Whether the sample was within the profile's maximum age when published.
    pub fresh: bool,
    /// Measured duration of the sample's telemetry cycle in milliseconds.
    pub cycle_ms: u64,
}

/// Whether the live gates allow Prepare and scanning. Position trust and
/// the Vacuum calibration are separate: the workflow screen shows whether
/// Prepare is still needed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScanReadiness {
    /// A live gate fails, so Prepare and Start are refused.
    Disabled {
        /// Why scanning is unavailable.
        reason: String,
    },
    /// Cameras and Monospace are live, the lift axis is verified and no Stop
    /// is latched.
    Enabled,
}

/// One operator-facing reason live Machine setup cannot proceed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupBlocker {
    /// A concise diagnostic suitable for the Setup screen.
    pub summary: String,
}

/// One live readiness result shown on the Setup screen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupDiagnostic {
    /// Hardware or adapter whose gate passed.
    pub component: String,
    /// Current-connection evidence suitable for an operator or maintainer.
    pub summary: String,
}

impl SetupDiagnostic {
    /// Record a successful live readiness gate.
    pub fn ready(component: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            component: component.into(),
            summary: summary.into(),
        }
    }
}

impl SetupBlocker {
    /// Create an operator-facing Setup blocker.
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
        }
    }
}

/// Live readiness shown by the non-actuating Setup screen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupState {
    /// Every adapter needed by this slice passed its live readiness gate.
    Ready {
        /// Current-connection evidence for each ready adapter.
        diagnostics: Vec<SetupDiagnostic>,
    },
    /// Live devices or commissioning are unavailable, so actuation remains disabled.
    Blocked {
        /// Diagnostics explaining what must be corrected.
        reasons: Vec<SetupBlocker>,
    },
}

/// Current state of complete-pair acquisition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureStatus {
    /// Camera roles are ready for a stationary acquisition.
    Ready,
    /// The controller is acquiring or retrying a pair.
    Capturing,
    /// The pair failed and scanning remains blocked until an explicit retry.
    Blocked {
        /// Operator-facing Camera diagnostic.
        reason: String,
    },
}

/// Why a Scan session is blocked, which picks its recovery. Abort Book is
/// always offered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanBlock {
    /// Nothing to retry, such as a pickup failure or a failed session start.
    Other,
    /// A Camera failed during the hold; the suction box lifted clear and
    /// the relays are confirmed off. Retry Capture is offered.
    Capture,
    /// The page turned but its Page records could not be saved. The
    /// canonical Capture pair is kept in memory; Retry Save is offered.
    Save,
}

/// Capture state and the latest complete pair suitable for presentation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturePreview {
    /// Current acquisition state.
    pub status: CaptureStatus,
    /// Latest complete pair. It remains unchanged during capture and retry.
    pub latest_complete_pair: Option<Arc<CapturePair>>,
    /// Prominent nonblocking warning for optional 100% preview degradation.
    pub preview_warning: Option<String>,
}

/// Page-width entry, with the Machine profile's bounds in whole millimetres.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageWidthEntry {
    /// Smallest accepted page width.
    pub minimum_mm: u16,
    /// Largest accepted page width.
    pub maximum_mm: u16,
    /// The last entry outside the bounds.
    pub rejected_mm: Option<u16>,
}

/// A running Scan session and its current Capture cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanView {
    /// The Scan session directory under the storage root.
    pub directory: PathBuf,
    /// The operator-entered page width.
    pub page_width_mm: u16,
    /// The one-based Capture cycle number.
    pub capture_cycle: u32,
    /// The Left Page record's reserved Sequence number (even).
    pub left_sequence: u32,
    /// The Right Page record's reserved Sequence number (odd).
    pub right_sequence: u32,
    /// The one-based Capture attempt within the Capture cycle.
    pub attempt: u32,
    /// Sequence numbers of the displayed pair, which can still be the last
    /// saved pair while the current Capture cycle waits for its first pair.
    pub preview_sequences: Option<[u32; 2]>,
    /// Capture state and the latest complete Capture pair.
    pub capture: CapturePreview,
    /// Why the session is blocked, when its capture status is blocked.
    pub blocked: Option<ScanBlock>,
}

/// The status LED colour, projected from the workflow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Led {
    /// Setup, Prepare consent, Idle and page-width entry.
    Blue,
    /// Ready.
    Green,
    /// Machine preparation or scanning in progress.
    Amber,
    /// Stop latched.
    Red,
}

/// Authoritative workflow projection rendered by the native UI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachineScreen {
    /// The non-actuating live-readiness screen. Prepare consent is given here.
    Setup(SetupState),
    /// Diagnostic complete-pair acquisition and its latest presentation-safe result.
    CapturePreview(CapturePreview),
    /// Machine preparation's native Home is running.
    Homing,
    /// Machine preparation's Vacuum calibration is running.
    CalibratingVacuum,
    /// Position trust and a Vacuum calibration are held; New Book is next.
    Idle,
    /// Page-width entry.
    PageWidth(PageWidthEntry),
    /// The page width is accepted; Start is next.
    Ready {
        /// The accepted page width.
        page_width_mm: u16,
        /// Why the last Start did not create a Scan session.
        notice: Option<String>,
    },
    /// A Scan session is running.
    Scanning(ScanView),
    /// Abort Book ended the Scan session; the book is incomplete.
    BookAborted {
        /// The Scan session directory, with whatever was saved before.
        directory: PathBuf,
    },
    /// The controller accepted `Exit` and has stopped processing intents.
    Exited,
}

/// A revisioned projection of controller-owned state.
#[derive(Clone, Debug, PartialEq)]
pub struct ControllerSnapshot {
    /// Monotonically increasing controller-state revision.
    pub revision: u64,
    /// The authoritative workflow projection for presentation.
    pub screen: MachineScreen,
    /// Lift-axis link status, independent of the Camera screen.
    pub lift_axis: LiftAxisStatus,
    /// Whether the live gates allow Home and scanning.
    pub scan_readiness: ScanReadiness,
    /// The latched Stop, if any.
    pub stop: Option<StopStatus>,
    /// The latest Monospace pressure reading in millibar, if any arrived.
    pub pressure_mbar: Option<f32>,
    /// The Vacuum calibration in effect, until the software exits or the
    /// Monospace board reconnects.
    pub calibration: Option<VacuumCalibration>,
}

/// Machine-thread-owned Camera behavior. Blocking work runs here, never on
/// the controller thread, so it cannot delay Stop.
pub trait ControllerMachine: 'static {
    /// Acquire one complete pair or reject it without publishing a partial pair.
    fn capture_pair(&mut self) -> Result<CapturePair, CapturePairError>;

    /// Acquire a Scan session's pair. The controller has already switched
    /// the light on and it stays on, so this must not switch it off.
    fn capture_session_pair(&mut self) -> Result<CapturePair, CapturePairError> {
        self.capture_pair()
    }
}

/// The relay board as the Stop path uses it. It is owned by the controller
/// thread, beside the lift axis, so no Camera work can delay it.
pub trait MachineBoard: Send + 'static {
    /// Send `ALL OFF` and wait at most `within` for its exact `OK`.
    fn all_off(&mut self, within: Duration) -> Result<(), String>;

    /// The next button press, pressure reading or failure, without blocking.
    fn poll(&mut self) -> Option<MachineEvent>;

    /// Send ordinary `LIGHT ON` or `LIGHT OFF` and wait for its `OK`.
    fn set_light(&mut self, _on: bool) -> Result<(), String> {
        Err("this board cannot switch the light".into())
    }

    /// Show `led` on the status LED. The LED is only a projection, so a
    /// board without one may ignore it.
    fn set_led(&mut self, _led: Led) -> Result<(), String> {
        Ok(())
    }

    /// Switch one Capture-cycle relay and wait for its `OK`.
    fn set_relay(&mut self, relay: Relay, _on: bool) -> Result<(), String> {
        Err(format!("this board cannot switch the {relay:?}"))
    }

    /// Send `PRESS?` and wait for one pressure reading in millibar.
    fn read_pressure(&mut self) -> Result<f32, String> {
        Err("this board cannot read pressure".into())
    }

    /// Send `PRESS START` or `PRESS STOP` and wait for its `OK`.
    fn set_pressure_stream(&mut self, _on: bool) -> Result<(), String> {
        Err("this board cannot stream pressure".into())
    }
}

/// A Monospace relay the Capture cycle switches. The light has its own method.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Relay {
    /// The suction-box vacuum pump.
    Vacuum,
    /// The Flutter fan.
    FlutterFan,
    /// The Turn blower.
    TurnBlower,
}

/// The board as the factory opened it, or why it did not open.
pub type OpenedBoard = Result<(Box<dyn MachineBoard>, SetupDiagnostic), SetupBlocker>;

/// Something a live board or Machine reported between intents.
#[derive(Clone, Debug, PartialEq)]
pub enum MachineEvent {
    /// The physical button was pressed. It means New Book, Start or Stop
    /// by workflow state, and nothing elsewhere.
    Button,
    /// A Monospace pressure reading in millibar.
    Pressure(f32),
    /// A live resource failed. A lost board also latches Stop.
    Lost(SetupBlocker),
}

/// A deferred constructor for live Machine resources.
pub trait MachineFactory: Send + 'static {
    /// Live Camera resources retained exclusively by the Machine thread.
    type Machine: ControllerMachine;

    /// Hand over the ODrive device opener. Called once on the controller
    /// thread, only after the profile passed validation; no USB device is
    /// touched before then. Production returns the USB opener.
    fn odrive_opener(&mut self) -> Box<dyn FibreOpener>;

    /// Open the relay board, on the Machine thread before [`Self::open`].
    /// The board then moves to the controller thread. `None` means there is
    /// no board, so every Stop is Unconfirmed.
    fn open_board(&mut self, _profile: &PreparedMachineProfile) -> Option<OpenedBoard> {
        None
    }

    /// Open live resources after structural startup checks and report
    /// nonfatal Setup blockers. Runs on the Machine thread.
    fn open(
        self,
        profile: &PreparedMachineProfile,
    ) -> Result<(Self::Machine, Vec<SetupDiagnostic>), Vec<SetupBlocker>>;

    /// Poll Machine-thread resources for a live failure.
    fn poll_machine(_machine: &mut Self::Machine) -> Option<MachineEvent> {
        None
    }
}

#[derive(Default)]
struct SnapshotState {
    pending: Option<ControllerSnapshot>,
    closed: bool,
}

/// A single pending projection. Publishing replaces and releases its predecessor.
#[derive(Default)]
struct LatestSnapshot {
    state: Mutex<SnapshotState>,
    changed: Condvar,
}

impl LatestSnapshot {
    fn send(&self, snapshot: ControllerSnapshot) -> Result<(), ControllerClosed> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return Err(ControllerClosed);
        }
        let previous = state.pending.replace(snapshot);
        drop(state);
        self.changed.notify_one();
        drop(previous);
        Ok(())
    }

    fn try_recv(&self) -> Result<ControllerSnapshot, TryRecvError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending.take().ok_or(if state.closed {
            TryRecvError::Disconnected
        } else {
            TryRecvError::Empty
        })
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<ControllerSnapshot, RecvTimeoutError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| {
                state.pending.is_none() && !state.closed
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending.take().ok_or(if state.closed {
            RecvTimeoutError::Disconnected
        } else {
            RecvTimeoutError::Timeout
        })
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        self.changed.notify_all();
    }
}

/// An intent channel that also exposes the latest controller projection.
pub struct ControllerHandle {
    intents: Sender<Inbox>,
    snapshots: Arc<LatestSnapshot>,
    accepting_intents: Arc<Mutex<bool>>,
    controller_thread: Option<JoinHandle<()>>,
}

impl ControllerHandle {
    /// Queue an intent without waiting for device or storage work.
    pub fn send(&self, intent: ControllerIntent) -> Result<(), ControllerClosed> {
        let mut accepting_intents = self
            .accepting_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*accepting_intents {
            return Err(ControllerClosed);
        }
        if intent == ControllerIntent::Exit {
            *accepting_intents = false;
        }
        self.intents.send(Inbox::Intent(intent)).map_err(|_| {
            *accepting_intents = false;
            ControllerClosed
        })
    }

    /// Take the latest pending snapshot without blocking a render loop.
    ///
    /// Intermediate projections are replaced when the consumer falls behind.
    pub fn try_snapshot(&self) -> Result<ControllerSnapshot, TryRecvError> {
        self.snapshots.try_recv()
    }

    /// Wait for the latest pending projection with a bounded deadline.
    ///
    /// This is intended for deterministic tests and non-rendering callers.
    pub fn recv_snapshot_timeout(
        &self,
        timeout: Duration,
    ) -> Result<ControllerSnapshot, RecvTimeoutError> {
        self.snapshots.recv_timeout(timeout)
    }
}

impl Drop for ControllerHandle {
    fn drop(&mut self) {
        let _ = self.send(ControllerIntent::Exit);
        self.snapshots.close();
        if self
            .controller_thread
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            if let Some(thread) = self.controller_thread.take() {
                let _ = thread.join();
            }
        }
    }
}

/// The controller is no longer accepting intents.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("the Machine controller is closed")]
pub struct ControllerClosed;

/// Validate startup completely, then transfer the Machine adapter to one controller thread.
pub fn bootstrap(
    explicit_profile_path: Option<&Path>,
    factory: impl MachineFactory,
) -> Result<ControllerHandle, StartupError> {
    let profile = prepare_machine_profile(explicit_profile_path)?;
    spawn_controller(profile, factory)
}

/// One controller inbox for intents, lift-axis link events and Machine-thread results.
pub(super) enum Inbox {
    Intent(ControllerIntent),
    Link(LinkEvent),
    Board(OpenedBoard),
    /// A button press or failure the controller polled from its own board.
    BoardEvent(MachineEvent),
    Cameras(Result<Vec<SetupDiagnostic>, Vec<SetupBlocker>>),
    Captured(Result<CapturePair, CapturePairError>),
    /// A Scan session save finished on the Machine thread.
    Saved(Result<(), String>),
    Machine(MachineEvent),
    MachinePanicked,
}

impl From<LinkEvent> for Inbox {
    fn from(event: LinkEvent) -> Self {
        Self::Link(event)
    }
}

/// How often the controller polls live Machine resources for Setup failures.
pub(super) const SETUP_POLL_INTERVAL: Duration = Duration::from_millis(16);

fn spawn_controller<Factory: MachineFactory>(
    profile: PreparedMachineProfile,
    mut factory: Factory,
) -> Result<ControllerHandle, StartupError> {
    // Built before the controller thread, so the thread always has a Stop path.
    let lift_config =
        LiftConfig::new(lift_settings(profile.profile())).map_err(StartupError::LiftAxisValues)?;
    let (intent_sender, inbox) = mpsc::channel();
    let link_events = intent_sender.clone();
    let machine_events = intent_sender.clone();
    let snapshots = Arc::new(LatestSnapshot::default());
    let snapshot_sender = Arc::clone(&snapshots);
    let accepting_intents = Arc::new(Mutex::new(true));
    let worker_accepting_intents = Arc::clone(&accepting_intents);
    let controller_thread = thread::Builder::new()
        .name("sans-controller".into())
        .spawn(move || {
            struct MarkControllerClosed(Arc<Mutex<bool>>, Arc<LatestSnapshot>);

            impl Drop for MarkControllerClosed {
                fn drop(&mut self) {
                    *self
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                    self.1.close();
                }
            }

            let _closed_on_return =
                MarkControllerClosed(worker_accepting_intents, Arc::clone(&snapshot_sender));
            let profile = Arc::new(profile);
            // The ODrive opener is requested only after the profile validated,
            // and before live Camera and board resources are opened.
            let mut lift =
                LiftLink::start(&profile, lift_config, factory.odrive_opener(), link_events);
            let machine = spawn_machine(Arc::clone(&profile), factory, machine_events);
            let mut board: Option<Box<dyn MachineBoard>> = None;
            let mut board_setup: Option<Result<SetupDiagnostic, SetupBlocker>> = None;
            let mut capturing: Option<CaptureFor> = None;
            // Messages a Capture cycle step received while it caught up on lift samples.
            let mut deferred: VecDeque<Inbox> = VecDeque::new();
            let page_width = &profile.profile().page_width;
            let command_ms = Duration::from_millis(profile.profile().timeouts.command_ms);
            let mut state = Projection {
                revision: 0,
                opened: false,
                screen: MachineScreen::Setup(SetupState::Blocked {
                    reasons: Vec::new(),
                }),
                setup: SetupState::Blocked {
                    reasons: Vec::new(),
                },
                latest_complete_pair: None,
                snapshots: snapshot_sender,
                workflow: Workflow::setup(),
                page_width_mm: (
                    page_width.minimum_mm.ceil() as u16,
                    page_width.maximum_mm.floor() as u16,
                ),
                cameras_live: false,
                pressure_mbar: None,
                shown_led: None,
                light_lit: false,
                streaming: false,
                calibration: None,
                orphans: Vec::new(),
            };
            // Without a Machine thread the lift axis and Stop still run.
            let machine = match machine {
                Ok(machine) => Some(machine),
                Err(error) => {
                    log::error!("cannot start the Machine thread: {error}");
                    state.opened = true;
                    state.set_setup(SetupState::Blocked {
                        reasons: vec![SetupBlocker::new(format!(
                            "cannot start the Machine thread: {error}"
                        ))],
                    });
                    if !state.publish(&mut lift, &mut board) {
                        return;
                    }
                    None
                }
            };

            loop {
                // Lift deadlines run on every pass: a busy inbox never times out.
                lift.axis.poll(Instant::now(), &mut relays(&mut board));
                // A Stop ended the session; its attempt is still logged.
                save_orphans(&mut state, &machine);
                let mut changed = false;
                let mut cycle = CycleDriver {
                    lift: &mut lift,
                    board: &mut board,
                    machine: &machine,
                    capturing: &mut capturing,
                    within: command_ms,
                    inbox: &inbox,
                    deferred: &mut deferred,
                };
                // One ordered queue: a cutoff precedes its Touchdown's finish.
                for event in cycle.lift.take_events() {
                    log_lift_event(&event);
                    match event {
                        LiftEvent::TurnBlowerCutoff { id } => {
                            if state.workflow.lift_op() == Some(id) {
                                changed |=
                                    cycle.drive(&mut state.workflow, Input::TurnBlowerCutoff);
                            }
                        }
                        LiftEvent::Finished { id, outcome, .. } => {
                            if state.workflow.home_finished(id, &outcome) {
                                changed = true;
                                drive_calibration(
                                    &mut state,
                                    cycle.board,
                                    command_ms,
                                    calibration::Input::Begin,
                                );
                            }
                            if let Workflow::Scanning(session) = &mut state.workflow {
                                if session.lift_op == Some(id) {
                                    session.lift_op = None;
                                    changed |= cycle
                                        .drive(&mut state.workflow, Input::LiftFinished(outcome));
                                }
                            }
                        }
                        LiftEvent::StopChanged { .. } => changed = true,
                    }
                }
                if state
                    .workflow
                    .cycle_wakeup()
                    .is_some_and(|at| at <= Instant::now())
                {
                    changed |= cycle.drive(&mut state.workflow, Input::Tick);
                    changed |= drive_calibration(
                        &mut state,
                        cycle.board,
                        command_ms,
                        calibration::Input::Tick,
                    );
                }
                if changed && !state.publish(&mut lift, &mut board) {
                    return;
                }
                // Wake for whichever comes first: the next poll of a live
                // board, a lift or Stop deadline, or the next refresh of a
                // shown sample, so its age keeps moving if the link is silent.
                let now = Instant::now();
                let board_poll = board.is_some().then_some(SETUP_POLL_INTERVAL);
                let wait = board_poll
                    .into_iter()
                    .chain(lift.refresh_wait(now))
                    .chain(
                        lift.axis
                            .next_wakeup()
                            .into_iter()
                            .chain(state.workflow.cycle_wakeup())
                            .map(|at| at.saturating_duration_since(now)),
                    )
                    .min();
                // A board event is handled before anything else is received.
                let board_event = board.as_mut().and_then(|board| board.poll());
                let message = match (board_event, deferred.pop_front(), wait) {
                    (Some(event), message, _) => {
                        if let Some(message) = message {
                            deferred.push_front(message);
                        }
                        Inbox::BoardEvent(event)
                    }
                    (None, Some(message), _) => message,
                    (None, None, None) => match inbox.recv() {
                        Ok(message) => message,
                        Err(_) => return,
                    },
                    (None, None, Some(wait)) => match inbox.recv_timeout(wait) {
                        Ok(message) => message,
                        Err(RecvTimeoutError::Timeout) => {
                            if lift.refresh_due(Instant::now())
                                && !state.publish(&mut lift, &mut board)
                            {
                                return;
                            }
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    },
                };
                if let Inbox::Intent(intent) = &message {
                    log::info!("operator requested {intent:?}");
                }
                // The physical button is the touchscreen intent the workflow
                // gives it, or nothing.
                let (message, stopped_by) = match message {
                    Inbox::BoardEvent(MachineEvent::Button)
                    | Inbox::Machine(MachineEvent::Button) => {
                        match state.workflow.button_intent() {
                            Some(intent) => {
                                log::info!("physical button pressed: {intent:?}");
                                (Inbox::Intent(intent), "physical button")
                            }
                            None => {
                                log::info!("physical button pressed: inert in this state");
                                continue;
                            }
                        }
                    }
                    message => (message, "touchscreen Stop"),
                };
                match message {
                    Inbox::Intent(ControllerIntent::Stop) => {
                        let cause = StopCause::Requested(stopped_by.into());
                        lift.axis
                            .stop(Instant::now(), cause, &mut relays(&mut board));
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::ClearStop) => {
                        lift.clear_stop(Instant::now(), &mut relays(&mut board));
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::CapturePair) => {
                        if !matches!(state.workflow, Workflow::Setup { .. }) {
                            log::warn!("ignored CapturePair: the capture preview is a Setup step");
                            continue;
                        }
                        if !state.cameras_live {
                            log::warn!("ignored CapturePair: the Cameras are not live");
                            continue;
                        }
                        if capturing.is_some() {
                            log::warn!("ignored CapturePair: a capture is already running");
                            continue;
                        }
                        let sent = machine.as_ref().is_some_and(|machine| {
                            machine.send(MachineRequest::CapturePair).is_ok()
                        });
                        if !sent {
                            log::error!("CapturePair failed: the Machine thread is gone");
                            state.cameras_live = false;
                            continue;
                        }
                        capturing = Some(CaptureFor::Preview);
                        state.screen = capture_preview(
                            CaptureStatus::Capturing,
                            state.latest_complete_pair.clone(),
                        );
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::Prepare) => {
                        let setup =
                            matches!(state.workflow, Workflow::Setup { .. } | Workflow::Idle);
                        let ready = state.readiness(&lift, board.is_some()).is_enabled();
                        // A Scan session's capture never blocks Prepare: Stop
                        // ended its session, so its late result is dropped.
                        let previewing = matches!(capturing, Some(CaptureFor::Preview));
                        if !setup || !ready || previewing {
                            continue;
                        }
                        // Preparing leaves the diagnostic preview behind, and
                        // replaces any earlier calibration.
                        state.screen = MachineScreen::Setup(state.setup.clone());
                        state.calibration = None;
                        state.workflow = match lift.home(Instant::now(), &mut relays(&mut board)) {
                            Ok(id) => {
                                log::info!("Home started as lift operation {id:?}");
                                Workflow::Homing(id)
                            }
                            Err(rejection) => {
                                log::error!("Home refused: {rejection:?}");
                                Workflow::Setup {
                                    failure: Some(format!("Home was refused: {rejection:?}")),
                                }
                            }
                        };
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::NewBook) => {
                        if !matches!(
                            state.workflow,
                            Workflow::Idle
                                | Workflow::PageWidth { .. }
                                | Workflow::Ready { .. }
                                | Workflow::BookAborted { .. }
                        ) {
                            continue;
                        }
                        state.workflow = Workflow::PageWidth { rejected_mm: None };
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::SetPageWidth { millimetres }) => {
                        if !matches!(state.workflow, Workflow::PageWidth { .. }) {
                            continue;
                        }
                        let bounds = &profile.profile().page_width;
                        let width = f32::from(millimetres);
                        state.workflow = if (bounds.minimum_mm..=bounds.maximum_mm).contains(&width)
                        {
                            Workflow::Ready {
                                page_width_mm: millimetres,
                                notice: None,
                            }
                        } else {
                            Workflow::PageWidth {
                                rejected_mm: Some(millimetres),
                            }
                        };
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::Start) => {
                        // Gates or Position trust lost since the last
                        // snapshot send the workflow back to Setup first.
                        state.reconcile(&lift, board.is_some());
                        let Workflow::Ready { page_width_mm, .. } = state.workflow else {
                            continue;
                        };
                        if capturing.is_some() {
                            log::warn!("ignored Start: an earlier capture is still running");
                            continue;
                        }
                        // Ready is only kept with a calibration.
                        let Some(calibration) = state.calibration else {
                            continue;
                        };
                        let created =
                            create_session_directory(profile.data_root(), SystemTime::now())
                                .and_then(|directory| {
                                    persist::append_calibration(&directory, &calibration)?;
                                    Ok(directory)
                                });
                        state.workflow = match created {
                            Err(error) => {
                                log::error!(
                                    "Start failed: cannot create the Scan session: {error}"
                                );
                                Workflow::Ready {
                                    page_width_mm,
                                    notice: Some(format!(
                                        "cannot create the Scan session: {error}"
                                    )),
                                }
                            }
                            Ok(directory) => {
                                log::info!("Scan session started in {}", directory.display());
                                let mut session = ScanSession::new(
                                    directory,
                                    page_width_mm,
                                    &profile.profile().pickup,
                                    calibration,
                                );
                                // The light and the pressure stream run for the whole session.
                                let lit = light_and_stream(
                                    &mut board,
                                    &mut state.light_lit,
                                    &mut state.streaming,
                                );
                                if let Err(error) = &lit {
                                    log::error!("Scan session start failed: {error}");
                                    session.capture = CaptureStatus::Blocked {
                                        reason: error.clone(),
                                    };
                                }
                                Workflow::Scanning(Box::new(session))
                            }
                        };
                        if matches!(&state.workflow, Workflow::Scanning(session)
                            if session.capture == CaptureStatus::Ready)
                        {
                            CycleDriver {
                                lift: &mut lift,
                                board: &mut board,
                                machine: &machine,
                                capturing: &mut capturing,
                                within: command_ms,
                                inbox: &inbox,
                                deferred: &mut deferred,
                            }
                            .drive(&mut state.workflow, Input::Begin);
                        }
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(
                        intent @ (ControllerIntent::RetryCapture | ControllerIntent::RetrySave),
                    ) => {
                        state.reconcile(&lift, board.is_some());
                        let (wanted, input) = match intent {
                            ControllerIntent::RetryCapture => {
                                (ScanBlock::Capture, Input::RetryCapture)
                            }
                            _ => (ScanBlock::Save, Input::RetrySave),
                        };
                        let Workflow::Scanning(session) = &mut state.workflow else {
                            continue;
                        };
                        if session.blocked() != Some(wanted) || capturing.is_some() {
                            log::warn!("ignored {intent:?}: the session is not blocked for it");
                            continue;
                        }
                        // The block switched the light and the pressure stream off.
                        match light_and_stream(
                            &mut board,
                            &mut state.light_lit,
                            &mut state.streaming,
                        ) {
                            Err(reason) => {
                                log::error!("{intent:?} failed: {reason}");
                                session.capture = CaptureStatus::Blocked { reason };
                            }
                            Ok(()) => {
                                CycleDriver {
                                    lift: &mut lift,
                                    board: &mut board,
                                    machine: &machine,
                                    capturing: &mut capturing,
                                    within: command_ms,
                                    inbox: &inbox,
                                    deferred: &mut deferred,
                                }
                                .drive(&mut state.workflow, input);
                            }
                        }
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::AbortBook) => {
                        state.reconcile(&lift, board.is_some());
                        let blocked = matches!(&state.workflow, Workflow::Scanning(session)
                            if session.blocked().is_some());
                        if !blocked || capturing.is_some() {
                            log::warn!("ignored AbortBook: the session is not blocked");
                            continue;
                        }
                        // Park only with Position trust; otherwise just end the session.
                        let trusted = lift.axis.status(Instant::now()).position_trusted;
                        let park_mm = profile
                            .profile()
                            .odrive
                            .lift_axis
                            .as_ref()
                            .filter(|_| trusted)
                            .map(|axis| axis.travel_maximum_mm);
                        CycleDriver {
                            lift: &mut lift,
                            board: &mut board,
                            machine: &machine,
                            capturing: &mut capturing,
                            within: command_ms,
                            inbox: &inbox,
                            deferred: &mut deferred,
                        }
                        .drive(&mut state.workflow, Input::Abort { park_mm });
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Intent(ControllerIntent::ReconnectLiftAxis) => lift.reconnect(),
                    Inbox::Intent(ControllerIntent::Exit) => {
                        lift.restore_before_exit(&inbox, &mut relays(&mut board));
                        // The Machine thread still serves this before it sees the controller gone.
                        if let Workflow::Scanning(session) = &mut state.workflow {
                            state.orphans.extend(session.take_unlogged());
                        }
                        save_orphans(&mut state, &machine);
                        state.screen = MachineScreen::Exited;
                        let _ = state.publish(&mut lift, &mut board);
                        return;
                    }
                    Inbox::Link(event) => {
                        let publish = lift.handle(Instant::now(), event, &mut relays(&mut board));
                        if publish && !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Board(opened) => {
                        match &opened {
                            Ok((_, diagnostic)) => log_ready(diagnostic),
                            Err(blocker) => log::error!("board setup: {}", blocker.summary),
                        }
                        // A board that (re)connects needs a fresh Vacuum calibration.
                        state.calibration = None;
                        board_setup = Some(opened.map(|(opened, diagnostic)| {
                            board = Some(opened);
                            diagnostic
                        }));
                    }
                    Inbox::Cameras(opened) => {
                        match &opened {
                            Ok(diagnostics) => diagnostics.iter().for_each(log_ready),
                            Err(blockers) => blockers.iter().for_each(|blocker| {
                                log::error!("Camera setup: {}", blocker.summary)
                            }),
                        }
                        state.cameras_live = opened.is_ok();
                        state.set_setup(setup_state(opened, &board_setup));
                        state.opened = true;
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Captured(result) => {
                        match capturing.take() {
                            Some(CaptureFor::Session) => {
                                // The cycle's first valid complete pair is
                                // canonical. A session Stop already ended
                                // drops its late result.
                                match &result {
                                    Ok(_) => log::info!("Scan session captured a pair"),
                                    Err(error) => {
                                        log::error!("Scan session capture failed: {error}")
                                    }
                                }
                                let result =
                                    result.map(Arc::new).map_err(|error| error.to_string());
                                CycleDriver {
                                    lift: &mut lift,
                                    board: &mut board,
                                    machine: &machine,
                                    capturing: &mut capturing,
                                    within: command_ms,
                                    inbox: &inbox,
                                    deferred: &mut deferred,
                                }
                                .drive(&mut state.workflow, Input::Captured(result));
                            }
                            _ => {
                                let status = match result {
                                    Ok(pair) => {
                                        log::info!("captured a complete pair");
                                        state.latest_complete_pair = Some(Arc::new(pair));
                                        CaptureStatus::Ready
                                    }
                                    Err(error) => {
                                        log::error!("CapturePair failed: {error}");
                                        CaptureStatus::Blocked {
                                            reason: error.to_string(),
                                        }
                                    }
                                };
                                // A Setup failure during the capture keeps its screen.
                                if matches!(state.screen, MachineScreen::CapturePreview(_)) {
                                    state.screen =
                                        capture_preview(status, state.latest_complete_pair.clone());
                                }
                            }
                        }
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Saved(result) => {
                        match &result {
                            Ok(()) => log::info!("Scan session save finished"),
                            Err(error) => log::error!("Scan session save failed: {error}"),
                        }
                        let changed = CycleDriver {
                            lift: &mut lift,
                            board: &mut board,
                            machine: &machine,
                            capturing: &mut capturing,
                            within: command_ms,
                            inbox: &inbox,
                            deferred: &mut deferred,
                        }
                        .drive(&mut state.workflow, Input::Saved(result));
                        if changed && !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::BoardEvent(MachineEvent::Pressure(mbar))
                    | Inbox::Machine(MachineEvent::Pressure(mbar)) => {
                        // Every reading is kept; snapshots for it publish at
                        // the telemetry rate, so the next one carries the latest.
                        log::debug!("pressure {mbar} mbar");
                        state.pressure_mbar = Some(mbar);
                        drive_calibration(
                            &mut state,
                            &mut board,
                            command_ms,
                            calibration::Input::Pressure(mbar),
                        );
                        let changed = CycleDriver {
                            lift: &mut lift,
                            board: &mut board,
                            machine: &machine,
                            capturing: &mut capturing,
                            within: command_ms,
                            inbox: &inbox,
                            deferred: &mut deferred,
                        }
                        .drive(&mut state.workflow, Input::Pressure(mbar));
                        let due = lift
                            .last_publish
                            .is_none_or(|last| last.elapsed() >= TELEMETRY_PUBLISH_INTERVAL);
                        if (changed || due) && !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::BoardEvent(MachineEvent::Lost(blocker)) => {
                        log::error!("board lost: {}", blocker.summary);
                        // Stop while the board may still switch its relays off.
                        let cause = StopCause::LinkLost(blocker.summary.clone());
                        lift.axis
                            .stop(Instant::now(), cause, &mut relays(&mut board));
                        board = None;
                        state.streaming = false;
                        state.calibration = None;
                        // Captures need the board's light, and the blocker stays shown.
                        state.cameras_live = false;
                        state.set_setup(SetupState::Blocked {
                            reasons: vec![blocker],
                        });
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    Inbox::Machine(MachineEvent::Lost(blocker)) => {
                        log::error!("Machine lost: {}", blocker.summary);
                        // A scan cannot finish its capture or save without it.
                        if matches!(state.workflow, Workflow::Scanning(_)) {
                            let cause =
                                StopCause::Uncertain(format!("Machine lost: {}", blocker.summary));
                            lift.axis
                                .stop(Instant::now(), cause, &mut relays(&mut board));
                        }
                        state.cameras_live = false;
                        state.set_setup(SetupState::Blocked {
                            reasons: vec![blocker],
                        });
                        if !state.publish(&mut lift, &mut board) {
                            return;
                        }
                    }
                    // Mapped to an intent above.
                    Inbox::BoardEvent(MachineEvent::Button)
                    | Inbox::Machine(MachineEvent::Button) => {}
                    Inbox::MachinePanicked => {
                        log::error!("the Machine thread panicked; the controller is stopping");
                        return;
                    }
                }
            }
        })
        .map_err(StartupError::ControllerThreadStart)?;

    Ok(ControllerHandle {
        intents: intent_sender,
        snapshots,
        accepting_intents,
        controller_thread: Some(controller_thread),
    })
}

/// Send the attempt records of ended Scan sessions to the Machine thread.
fn save_orphans(state: &mut Projection, machine: &Option<Sender<MachineRequest>>) {
    for request in state.orphans.drain(..) {
        let sent = machine.as_ref().is_some_and(|machine| {
            machine
                .send(MachineRequest::Save(Box::new(request)))
                .is_ok()
        });
        if !sent {
            log::error!("cannot log the stopped Capture attempt: the Machine thread has stopped");
        }
    }
}

/// Runs the Capture cycle's effects against the lift axis, the board and
/// the Machine thread, feeding each reply straight back.
struct CycleDriver<'a> {
    lift: &'a mut LiftLink,
    board: &'a mut Option<Box<dyn MachineBoard>>,
    machine: &'a Option<Sender<MachineRequest>>,
    capturing: &'a mut Option<CaptureFor>,
    /// The `ALL OFF` reply budget.
    within: Duration,
    inbox: &'a Receiver<Inbox>,
    /// Where [`CycleDriver::catch_up`] keeps the other messages, in order.
    deferred: &'a mut VecDeque<Inbox>,
}

impl CycleDriver<'_> {
    /// Fold `input` into a running Scan session; true when it did anything.
    fn drive(&mut self, workflow: &mut Workflow, input: Input) -> bool {
        let Workflow::Scanning(session) = workflow else {
            return false;
        };
        let mut changed = false;
        let mut inputs = VecDeque::from([input]);
        while let Some(input) = inputs.pop_front() {
            let now = Instant::now();
            for effect in session.on(now, SystemTime::now(), input) {
                changed = true;
                log::debug!("Capture cycle: {effect:?}");
                match effect {
                    Effect::Board(command) => {
                        let reply = self.board_command(command);
                        self.catch_up();
                        inputs.push_back(Input::Board(command, reply));
                    }
                    Effect::Lift(request, vacuum) => {
                        let now = self.catch_up();
                        match self
                            .lift
                            .axis
                            .start(now, request, vacuum, &mut relays(self.board))
                        {
                            Ok(id) => session.lift_op = Some(id),
                            Err(rejection) => inputs.push_back(Input::LiftRefused(format!(
                                "{request:?} was refused: {rejection:?}"
                            ))),
                        }
                    }
                    Effect::CancelLift => {
                        if let Some(id) = session.lift_op {
                            self.lift.axis.cancel(now, id, &mut relays(self.board));
                        }
                    }
                    Effect::Capture => {
                        let sent = self.machine.as_ref().is_some_and(|machine| {
                            machine.send(MachineRequest::SessionCapture).is_ok()
                        });
                        if sent {
                            *self.capturing = Some(CaptureFor::Session);
                        } else {
                            inputs.push_back(Input::Captured(Err(
                                "the Machine thread has stopped".into(),
                            )));
                        }
                    }
                    Effect::Save(request) => {
                        let sent = self.machine.as_ref().is_some_and(|machine| {
                            machine.send(MachineRequest::Save(request)).is_ok()
                        });
                        if !sent {
                            inputs.push_back(Input::Saved(Err(
                                "the Machine thread has stopped".into()
                            )));
                        }
                    }
                    Effect::Stop(reason) => {
                        let cause = StopCause::Uncertain(format!("Capture cycle: {reason}"));
                        self.lift.axis.stop(now, cause, &mut relays(self.board));
                    }
                }
            }
        }
        if session.cycle.step == Step::Aborted {
            log::info!("Book aborted in {}", session.directory.display());
            let directory = session.directory.clone();
            *workflow = Workflow::BookAborted { directory };
            return true;
        }
        changed
    }

    /// Feed the lift-axis samples that queued while this thread waited on a
    /// board reply, so the next lift request and readiness see a fresh one.
    /// A touchscreen Stop latches at once, so the rest of this step cannot
    /// start motion; it also waits first in `deferred`, where the main loop
    /// switches off again whatever relays the step went on to switch on.
    /// Other messages wait in `deferred`. Returns the time after catching up.
    fn catch_up(&mut self) -> Instant {
        while let Ok(message) = self.inbox.try_recv() {
            match message {
                Inbox::Link(event) => {
                    self.lift
                        .handle(Instant::now(), event, &mut relays(self.board));
                }
                Inbox::Intent(ControllerIntent::Stop) => {
                    let cause = StopCause::Requested("touchscreen Stop".into());
                    self.lift
                        .axis
                        .stop(Instant::now(), cause, &mut relays(self.board));
                    self.deferred.push_front(message);
                }
                other => self.deferred.push_back(other),
            }
        }
        Instant::now()
    }

    fn board_command(&mut self, command: BoardCommand) -> Result<Option<f32>, String> {
        board_command(self.board, self.within, command)
    }
}

/// Send one board command and wait for its reply; `Some` carries a reading.
/// `within` is the `ALL OFF` reply budget.
fn board_command(
    board: &mut Option<Box<dyn MachineBoard>>,
    within: Duration,
    command: BoardCommand,
) -> Result<Option<f32>, String> {
    let Some(board) = board.as_mut() else {
        return Err("no Monospace connection".into());
    };
    match command {
        BoardCommand::Relay(relay, on) => board.set_relay(relay, on).map(|()| None),
        BoardCommand::AllOff => board.all_off(within).map(|()| None),
        BoardCommand::ReadPressure => board.read_pressure().map(Some),
        BoardCommand::PressureStream(on) => board.set_pressure_stream(on).map(|()| None),
    }
}

/// Run a Vacuum calibration's effects against the board, feeding each reply
/// straight back; true when it did anything. Its outcome ends Machine
/// preparation: Idle with the calibration, or Setup with the reason.
fn drive_calibration(
    state: &mut Projection,
    board: &mut Option<Box<dyn MachineBoard>>,
    within: Duration,
    input: calibration::Input,
) -> bool {
    let Workflow::Calibrating(calibrator) = &mut state.workflow else {
        return false;
    };
    let mut changed = false;
    let mut inputs = VecDeque::from([input]);
    while let Some(input) = inputs.pop_front() {
        for effect in calibrator.on(Instant::now(), input) {
            changed = true;
            log::debug!("Vacuum calibration: {effect:?}");
            match effect {
                calibration::Effect::Board(command) => {
                    let reply = board_command(board, within, command);
                    if command == BoardCommand::PressureStream(true) && reply.is_ok() {
                        state.streaming = true;
                    }
                    inputs.push_back(calibration::Input::Board(command, reply));
                }
                calibration::Effect::Done(Ok(calibration)) => {
                    log::info!("Vacuum calibration finished: {calibration:?}");
                    state.calibration = Some(calibration);
                    state.workflow = Workflow::Idle;
                    return true;
                }
                calibration::Effect::Done(Err(reason)) => {
                    state.workflow = Workflow::Setup {
                        failure: Some(format!("Vacuum calibration failed: {reason}")),
                    };
                    return true;
                }
            }
        }
    }
    changed
}

/// Which request the one Capture pair in flight answers.
enum CaptureFor {
    /// A diagnostic capture from Setup.
    Preview,
    /// A Scan session's Capture pair.
    Session,
}

struct Projection {
    revision: u64,
    /// Nothing is published before the Machine thread reports its Cameras.
    opened: bool,
    /// Setup or the diagnostic preview; workflow screens replace it.
    screen: MachineScreen,
    /// The live Setup result, restored when Home leaves the preview.
    setup: SetupState,
    latest_complete_pair: Option<Arc<CapturePair>>,
    snapshots: Arc<LatestSnapshot>,
    workflow: Workflow,
    /// The Machine profile's page-width bounds in whole millimetres.
    page_width_mm: (u16, u16),
    cameras_live: bool,
    pressure_mbar: Option<f32>,
    /// The LED colour last sent to the board.
    shown_led: Option<Led>,
    /// The capture light this workflow switched on for a Scan session.
    light_lit: bool,
    /// The pressure stream this workflow started for calibration or scanning.
    streaming: bool,
    /// The Vacuum calibration Machine preparation measured.
    calibration: Option<VacuumCalibration>,
    /// Attempt records of Scan sessions a Stop or lost gate ended.
    orphans: Vec<SaveRequest>,
}

impl Projection {
    fn set_setup(&mut self, setup: SetupState) {
        self.screen = MachineScreen::Setup(setup.clone());
        self.setup = setup;
    }

    /// The live gates for Prepare and scanning.
    fn readiness(&self, lift: &LiftLink, board_live: bool) -> ScanReadiness {
        let reason = if !self.cameras_live {
            "the Cameras are not ready"
        } else if !board_live {
            "Monospace is not connected"
        } else if lift.status.phase != LinkPhase::Verified {
            "the lift axis is not verified"
        } else if lift.axis.stop_status().is_some() {
            "Stop is latched"
        } else {
            return ScanReadiness::Enabled;
        };
        ScanReadiness::Disabled {
            reason: reason.into(),
        }
    }

    /// Return to Setup, dropping any in-memory Scan session, when a live
    /// gate fails, native Position trust is lost or the Vacuum calibration
    /// is gone. With both still held, Setup returns to Idle, as after Clear
    /// Stop; interrupted work never resumes automatically. #30 will keep the
    /// interrupted Capture cycle instead.
    fn reconcile(&mut self, lift: &LiftLink, board_live: bool) {
        let enabled = self.readiness(lift, board_live).is_enabled();
        let trusted = lift.axis.status(Instant::now()).position_trusted;
        let prepared = trusted && self.calibration.is_some();
        let keep = match self.workflow {
            Workflow::Setup { .. } => {
                if enabled && prepared && matches!(self.workflow, Workflow::Setup { failure: None })
                {
                    self.workflow = Workflow::Idle;
                }
                true
            }
            // A running Home always ends in exactly one finish, Stop included,
            // so Homing waits for it and the button keeps meaning Stop.
            Workflow::Homing(_) => true,
            // A calibration ends by itself within seconds, but must not
            // switch the vacuum on again after a Stop.
            Workflow::Calibrating(_) => lift.axis.stop_status().is_none(),
            _ => enabled && prepared,
        };
        if !keep {
            if let Workflow::Scanning(session) = &mut self.workflow {
                self.orphans.extend(session.take_unlogged());
            }
            self.workflow = Workflow::setup();
        }
    }

    /// The screen the workflow shows.
    fn project(&self) -> MachineScreen {
        if self.screen == MachineScreen::Exited {
            return MachineScreen::Exited;
        }
        match &self.workflow {
            Workflow::Setup { failure: None } => self.screen.clone(),
            Workflow::Setup {
                failure: Some(failure),
            } => {
                let mut reasons = match &self.setup {
                    SetupState::Blocked { reasons } => reasons.clone(),
                    SetupState::Ready { .. } => Vec::new(),
                };
                reasons.push(SetupBlocker::new(failure.clone()));
                MachineScreen::Setup(SetupState::Blocked { reasons })
            }
            Workflow::Homing(_) => MachineScreen::Homing,
            Workflow::Calibrating(_) => MachineScreen::CalibratingVacuum,
            Workflow::Idle => MachineScreen::Idle,
            Workflow::PageWidth { rejected_mm } => MachineScreen::PageWidth(PageWidthEntry {
                minimum_mm: self.page_width_mm.0,
                maximum_mm: self.page_width_mm.1,
                rejected_mm: *rejected_mm,
            }),
            Workflow::Ready {
                page_width_mm,
                notice,
            } => MachineScreen::Ready {
                page_width_mm: *page_width_mm,
                notice: notice.clone(),
            },
            Workflow::BookAborted { directory } => MachineScreen::BookAborted {
                directory: directory.clone(),
            },
            Workflow::Scanning(session) => MachineScreen::Scanning(ScanView {
                directory: session.directory.clone(),
                page_width_mm: session.page_width_mm,
                capture_cycle: session.left_sequence / 2 + 1,
                left_sequence: session.left_sequence,
                right_sequence: session.left_sequence + 1,
                attempt: session.attempt,
                preview_sequences: session.preview_sequences(),
                blocked: session.blocked(),
                capture: capture_preview_state(
                    session.capture.clone(),
                    session
                        .canonical
                        .clone()
                        .or_else(|| session.previous.clone()),
                ),
            }),
        }
    }

    /// Reconcile the workflow, show its LED colour, and replace the pending
    /// snapshot with the current projection.
    fn publish(&mut self, lift: &mut LiftLink, board: &mut Option<Box<dyn MachineBoard>>) -> bool {
        self.reconcile(lift, board.is_some());
        // `ALL OFF` leaves the light alone, so a session that ends, blocks
        // or exits switches off the light it switched on.
        let keep_light = self.screen != MachineScreen::Exited
            && matches!(&self.workflow, Workflow::Scanning(session)
                if !matches!(session.capture, CaptureStatus::Blocked { .. }));
        let keep_stream = keep_light
            || (self.screen != MachineScreen::Exited
                && matches!(self.workflow, Workflow::Calibrating(_)));
        if self.streaming && !keep_stream {
            self.streaming = false;
            if let Some(Err(error)) = board.as_mut().map(|board| board.set_pressure_stream(false)) {
                log::error!("cannot stop the pressure stream: {error}");
            }
        }
        if self.light_lit && !keep_light {
            self.light_lit = false;
            if let Some(Err(error)) = board.as_mut().map(|board| board.set_light(false)) {
                log::error!("cannot switch the capture light off: {error}");
            }
        }
        let led = self.workflow.led(lift.axis.stop_status().is_some());
        if let Some(board) = board.as_mut().filter(|_| self.shown_led != Some(led)) {
            // A dead board surfaces as `Lost`; the LED is only a projection.
            if let Err(error) = board.set_led(led) {
                log::warn!("cannot set the status LED to {led:?}: {error}");
            }
            self.shown_led = Some(led);
        }
        if !self.opened {
            return true;
        }
        let snapshot = ControllerSnapshot {
            revision: self.revision,
            screen: self.project(),
            scan_readiness: self.readiness(lift, board.is_some()),
            lift_axis: lift.status(Instant::now()),
            stop: lift.axis.stop_status(),
            pressure_mbar: self.pressure_mbar,
            calibration: self.calibration,
        };
        self.revision += 1;
        self.snapshots.send(snapshot).is_ok()
    }
}

impl ScanReadiness {
    fn is_enabled(&self) -> bool {
        *self == Self::Enabled
    }
}

/// Switch the capture light and the pressure stream on for a Scan session.
fn light_and_stream(
    board: &mut Option<Box<dyn MachineBoard>>,
    lit: &mut bool,
    streaming: &mut bool,
) -> Result<(), String> {
    let Some(board) = board.as_mut() else {
        return Err("no Monospace connection".into());
    };
    board
        .set_light(true)
        .map_err(|error| format!("LIGHT ON failed: {error}"))?;
    *lit = true;
    board
        .set_pressure_stream(true)
        .map_err(|error| format!("PRESS START failed: {error}"))?;
    *streaming = true;
    Ok(())
}

/// The board's `ALL OFF` port, or a failure when no board is open.
fn relays(
    board: &mut Option<Box<dyn MachineBoard>>,
) -> impl FnMut(Duration) -> Result<(), String> + '_ {
    move |within| match board.as_mut() {
        Some(board) => board.all_off(within),
        None => Err("no Monospace connection".into()),
    }
}

/// The controller's lift axis and the link it owns. The link runs on its own
/// threads; this forwards its events to the lift axis and projects the link
/// into the next snapshot.
struct LiftLink {
    link: Option<(LinkHandle, LinkRunner)>,
    axis: LiftAxis,
    status: LiftAxisStatus,
    latest: Option<TelemetrySample>,
    /// When a snapshot last carried this projection.
    last_publish: Option<Instant>,
}

impl LiftLink {
    /// Start the link and give its writer to the lift axis. Without a link
    /// the lift axis still runs, with a closed writer, so Stop still works.
    fn start(
        profile: &PreparedMachineProfile,
        config: LiftConfig,
        opener: Box<dyn FibreOpener>,
        events: Sender<Inbox>,
    ) -> Self {
        let mut status = LiftAxisStatus::starting();
        let link = match LinkConfig::new(link_settings(profile.profile())) {
            Err(error) => {
                let reason = error.to_string();
                log::error!("lift axis unavailable: {reason}");
                status = LiftAxisStatus::unavailable(reason);
                None
            }
            Ok(link_config) => match spawn_link(link_config, opener, events) {
                Ok(link) => Some(link),
                Err(error) => {
                    let reason = format!("cannot start the lift-axis link: {error}");
                    log::error!("{reason}");
                    status = LiftAxisStatus::unavailable(reason);
                    None
                }
            },
        };
        let (link, writer) = match link {
            Some((handle, writer, runner)) => (Some((handle, runner)), writer),
            None => (None, LinkWriter::closed()),
        };
        Self {
            link,
            axis: LiftAxis::new(config, writer),
            status,
            latest: None,
            last_publish: None,
        }
    }

    /// Start native Home from idle. It never arms.
    fn home(
        &mut self,
        now: Instant,
        all_off: &mut AllOff<'_>,
    ) -> Result<OperationId, LiftRejection> {
        // Home commands no descent, so vacuum evidence is not needed.
        self.axis.start(
            now,
            LiftRequest::Home,
            VacuumEvidence::NotConfirmedOff,
            all_off,
        )
    }

    fn clear_stop(&mut self, now: Instant, all_off: &mut AllOff<'_>) {
        // A refusal is also recorded in the Stop status.
        if let Err(refused) = self.axis.clear_stop(now, all_off) {
            log::error!("Clear Stop refused: {refused:?}");
        }
    }

    /// Write back the ODrive limits a Touchdown changed and wait for the
    /// result, at most [`EXIT_RESTORE_WAIT`]. Other messages are dropped:
    /// the controller is exiting.
    fn restore_before_exit(&mut self, inbox: &Receiver<Inbox>, all_off: &mut AllOff<'_>) {
        let restoring = self.axis.restore_board_limits(Instant::now(), all_off);
        let deadline = Instant::now() + EXIT_RESTORE_WAIT;
        while restoring && self.axis.status(Instant::now()).restoring_board_limits {
            // Queued messages never extend the wait past its deadline.
            let left = deadline.saturating_duration_since(Instant::now());
            let message = match inbox.recv_timeout(left) {
                Ok(message) if !left.is_zero() => message,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {
                    log::warn!("Exit did not wait for the ODrive limits to be restored");
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if let Inbox::Link(event) = message {
                self.handle(Instant::now(), event, all_off);
            }
        }
        // Nothing acts on these any more, but they are still logged.
        for event in self.take_events() {
            log_lift_event(&event);
        }
    }

    /// Feed one link event to the lift axis and the projection; true when a
    /// snapshot should be published for the projection.
    fn handle(&mut self, now: Instant, event: LinkEvent, all_off: &mut AllOff<'_>) -> bool {
        self.axis.handle_link_event(now, &event, all_off);
        self.apply(event) || self.refresh_due(now)
    }

    /// The lift axis's events since the last call, in order.
    fn take_events(&mut self) -> Vec<LiftEvent> {
        std::iter::from_fn(|| self.axis.take_event()).collect()
    }

    fn reconnect(&self) {
        match &self.link {
            Some((handle, _)) => handle.reconnect(),
            None => log::error!("ReconnectLiftAxis failed: the lift-axis link is not running"),
        }
    }

    /// Fold one link event into the projection; true when a snapshot should be published.
    fn apply(&mut self, event: LinkEvent) -> bool {
        match event {
            LinkEvent::Status(LinkStatus {
                epoch,
                phase,
                blockers,
                discovery,
                unmatched_replies,
            }) => {
                // A sample never outlives its connection on screen.
                if epoch != self.status.epoch || phase == LinkPhase::Disconnected {
                    self.latest = None;
                }
                self.status = LiftAxisStatus {
                    epoch,
                    phase,
                    blockers,
                    discovery,
                    telemetry: None,
                    unmatched_replies,
                };
                true
            }
            LinkEvent::Telemetry(sample) => {
                // Published by `refresh_due` at most four times a second.
                self.latest = Some(sample);
                false
            }
            LinkEvent::CommandResult { .. } => false,
        }
    }

    /// How long the controller may wait before the next refresh, if a sample is shown.
    fn refresh_wait(&self, now: Instant) -> Option<Duration> {
        self.latest.as_ref()?;
        Some(self.last_publish.map_or(Duration::ZERO, |last| {
            TELEMETRY_PUBLISH_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        }))
    }

    /// A sample is shown and the last snapshot is at least 250 ms old.
    fn refresh_due(&self, now: Instant) -> bool {
        self.refresh_wait(now).is_some_and(|wait| wait.is_zero())
    }

    fn status(&mut self, now: Instant) -> LiftAxisStatus {
        self.last_publish = Some(now);
        let mut status = self.status.clone();
        status.telemetry = self
            .latest
            .as_ref()
            .filter(|sample| sample.epoch() == status.epoch)
            .map(|sample| TelemetrySummary {
                values: sample.display_values().clone(),
                age_ms: sample.age(now).as_millis() as u64,
                fresh: sample.fresh_values(now).is_some(),
                cycle_ms: sample.cycle_duration().as_millis() as u64,
            });
        status
    }
}

fn log_ready(diagnostic: &SetupDiagnostic) {
    log::info!("{} ready: {}", diagnostic.component, diagnostic.summary);
}

fn log_lift_event(event: &LiftEvent) {
    match event {
        LiftEvent::Finished {
            id,
            epoch,
            outcome: LiftOutcome::Fault(fault @ LiftFault::Stopped(StopCause::Requested(_))),
        } => log::warn!("lift operation {id:?} on epoch {epoch} ended: {fault:?}"),
        LiftEvent::Finished {
            id,
            epoch,
            outcome: LiftOutcome::Fault(fault),
        } => log::error!("lift operation {id:?} on epoch {epoch} failed: {fault:?}"),
        LiftEvent::Finished { id, epoch, outcome } => {
            log::info!("lift operation {id:?} on epoch {epoch} finished: {outcome:?}")
        }
        LiftEvent::TurnBlowerCutoff { id } => {
            log::debug!("lift operation {id:?} passed the Turn blower cutoff")
        }
        LiftEvent::StopChanged { previous, current } => {
            log_stop_change(previous.as_ref(), current.as_ref())
        }
    }
}

/// Log a Stop latch, verdict or clear. Clear refusals are logged where they happen.
fn log_stop_change(last: Option<&StopStatus>, stop: Option<&StopStatus>) {
    let Some(stop) = stop else {
        log::info!("Stop cleared");
        return;
    };
    if last.is_none_or(|last| last.cause != stop.cause) {
        match &stop.cause {
            StopCause::Requested(_) => log::warn!("Stop latched: {:?}", stop.cause),
            _ => log::error!("Stop latched: {:?}", stop.cause),
        }
    }
    if last.is_some_and(|last| last.verdict == stop.verdict) {
        return;
    }
    match &stop.verdict {
        StopVerdict::Confirming => {}
        StopVerdict::Confirmed => log::info!("Stop confirmed"),
        StopVerdict::Unconfirmed { reason } => log::error!("Stop unconfirmed: {reason}"),
    }
}

fn capture_preview(
    status: CaptureStatus,
    latest_complete_pair: Option<Arc<CapturePair>>,
) -> MachineScreen {
    MachineScreen::CapturePreview(capture_preview_state(status, latest_complete_pair))
}

fn capture_preview_state(
    status: CaptureStatus,
    latest_complete_pair: Option<Arc<CapturePair>>,
) -> CapturePreview {
    let preview_warning = latest_complete_pair
        .as_deref()
        .and_then(native_detail_preview_warning);
    CapturePreview {
        status,
        latest_complete_pair,
        preview_warning,
    }
}

fn native_detail_preview_warning(pair: &CapturePair) -> Option<String> {
    let mut failures = Vec::new();
    if let Err(error) = pair.left.native_detail_preview() {
        failures.push(format!("Left 100% preview is unavailable: {error}"));
    }
    if let Err(error) = pair.right.native_detail_preview() {
        failures.push(format!("Right 100% preview is unavailable: {error}"));
    }
    (!failures.is_empty()).then(|| failures.join("; "))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, SystemTime};

    use super::{
        capture_preview, CaptureStatus, ControllerClosed, ControllerSnapshot, LatestSnapshot,
        LiftAxisStatus, MachineScreen, RecvTimeoutError, ScanReadiness, TryRecvError,
    };
    use sans_camera::{CameraRole, CapturePair, CapturedFrame, CropGeometry};

    fn pair(value: u8) -> Arc<CapturePair> {
        let frame = |role| {
            CapturedFrame::from_rgb8(
                role,
                1,
                1,
                vec![value; 3],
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
        Arc::new(CapturePair {
            left: frame(CameraRole::Left),
            right: frame(CameraRole::Right),
        })
    }

    #[test]
    fn slow_snapshot_consumer_gets_latest_pair_and_releases_superseded_frames() {
        let snapshots = LatestSnapshot::default();
        let first = pair(1);
        let first_weak = Arc::downgrade(&first);
        snapshots
            .send(ControllerSnapshot {
                revision: 1,
                screen: capture_preview(CaptureStatus::Ready, Some(first)),
                lift_axis: LiftAxisStatus::starting(),
                scan_readiness: ScanReadiness::Enabled,
                stop: None,
                pressure_mbar: None,
                calibration: None,
            })
            .unwrap();
        let latest = pair(2);
        let expected = ControllerSnapshot {
            revision: 2,
            screen: capture_preview(CaptureStatus::Ready, Some(latest)),
            lift_axis: LiftAxisStatus::starting(),
            scan_readiness: ScanReadiness::Enabled,
            stop: None,
            pressure_mbar: None,
            calibration: None,
        };
        snapshots.send(expected.clone()).unwrap();

        assert!(first_weak.upgrade().is_none());
        assert_eq!(snapshots.try_recv(), Ok(expected));
        assert_eq!(snapshots.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(
            snapshots.recv_timeout(Duration::ZERO),
            Err(RecvTimeoutError::Timeout)
        );
    }

    #[test]
    fn closing_wakes_waiters_and_preserves_the_final_snapshot() {
        let snapshots = Arc::new(LatestSnapshot::default());
        let receiver = Arc::clone(&snapshots);
        let waiter = thread::spawn(move || receiver.recv_timeout(Duration::from_secs(1)));
        let exited = ControllerSnapshot {
            revision: 3,
            screen: MachineScreen::Exited,
            lift_axis: LiftAxisStatus::starting(),
            scan_readiness: ScanReadiness::Enabled,
            stop: None,
            pressure_mbar: None,
            calibration: None,
        };
        snapshots.send(exited.clone()).unwrap();
        snapshots.close();

        assert_eq!(waiter.join().unwrap(), Ok(exited.clone()));
        assert_eq!(snapshots.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(
            snapshots.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(snapshots.send(exited), Err(ControllerClosed));
    }
}
