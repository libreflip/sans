//! From startup through Prepare consent, Machine preparation, Idle, page
//! width and Ready to a Scan session's first Capture pair, through the
//! controller's intent and snapshot seam.
//!
//! Fake-backed host behaviour only: a fake Fibre board, a recording
//! Monospace, scripted cameras and a temporary storage root.

use std::collections::VecDeque;
use std::fs;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use sans_camera::{
    CameraCaptureError, CameraRole, CapturePair, CapturePairError, CapturedFrame, CropGeometry,
};
use sans_core::test_support::{
    recv_within, with_relaxed_timing, GATE_WAIT, LIFT_AXIS, VALID_PROFILE,
};
use sans_core::{
    bootstrap, CaptureStatus, ControllerHandle, ControllerIntent, ControllerMachine,
    ControllerSnapshot, Led, MachineBoard, MachineEvent, MachineFactory, MachineScreen,
    OpenedBoard, PreparedMachineProfile, Relay, ScanBlock, ScanReadiness, SetupBlocker,
    SetupDiagnostic, SetupState,
};
use sans_lift::{StopCause, StopVerdict};
use sans_odrive::fake_fibre::*;
use sans_odrive::{FibreOpener, LinkPhase};

/// Board commands and captures in the order they happened.
type Log = Arc<Mutex<Vec<String>>>;

/// The pressure every reading starts from, in millibar.
const AMBIENT_MBAR: f32 = 1_000.0;

/// The Pressure drop with the vacuum on and nothing sealed: what Vacuum
/// calibration measures. With σ at its 0.01 mbar floor, the Pickup
/// threshold is 1.05 mbar and the Vacuum-working threshold 0.5 mbar.
const UNSEALED_DROP: f32 = 1.0;

struct Board {
    log: Log,
    events: mpsc::Receiver<MachineEvent>,
    /// The Pressure drop streamed while the vacuum is on during a Scan
    /// session, with the light on; otherwise the vacuum gives [`UNSEALED_DROP`].
    vacuum_drop: Arc<Mutex<f32>>,
    /// How long each relay or `PRESS?` reply takes, like a real serial round trip.
    reply_delay: Arc<Mutex<Duration>>,
    vacuum: bool,
    light: bool,
    streaming: bool,
    last_reading: Option<Instant>,
}

impl Board {
    fn push(&self, command: &str) {
        self.log.lock().unwrap().push(command.into());
    }

    fn reply(&self, command: &str) {
        thread::sleep(*self.reply_delay.lock().unwrap());
        self.push(command);
    }

    fn pressure(&self) -> f32 {
        let drop = match (self.vacuum, self.light) {
            (false, _) => 0.0,
            (true, false) => UNSEALED_DROP,
            (true, true) => *self.vacuum_drop.lock().unwrap(),
        };
        AMBIENT_MBAR - drop
    }
}

impl MachineBoard for Board {
    fn all_off(&mut self, _within: Duration) -> Result<(), String> {
        self.vacuum = false;
        self.push("ALL OFF");
        Ok(())
    }

    fn poll(&mut self) -> Option<MachineEvent> {
        if let Ok(event) = self.events.try_recv() {
            return Some(event);
        }
        // Stream a reading every 10 ms; always answering would starve the inbox.
        let due = self
            .last_reading
            .is_none_or(|last| last.elapsed() >= Duration::from_millis(10));
        if !(self.streaming && due) {
            return None;
        }
        self.last_reading = Some(Instant::now());
        Some(MachineEvent::Pressure(self.pressure()))
    }

    fn set_relay(&mut self, relay: Relay, on: bool) -> Result<(), String> {
        let name = match relay {
            Relay::Vacuum => {
                self.vacuum = on;
                "VACUUM"
            }
            Relay::FlutterFan => "FAN",
            Relay::TurnBlower => "BLOWER",
        };
        self.reply(&format!("{name} {}", if on { "ON" } else { "OFF" }));
        Ok(())
    }

    fn read_pressure(&mut self) -> Result<f32, String> {
        self.reply("PRESS?");
        Ok(self.pressure())
    }

    fn set_pressure_stream(&mut self, on: bool) -> Result<(), String> {
        self.streaming = on;
        self.push(if on { "PRESS START" } else { "PRESS STOP" });
        Ok(())
    }

    fn set_light(&mut self, on: bool) -> Result<(), String> {
        self.light = on;
        let command = if on { "LIGHT ON" } else { "LIGHT OFF" };
        self.log.lock().unwrap().push(command.into());
        Ok(())
    }

    fn set_led(&mut self, led: Led) -> Result<(), String> {
        self.log.lock().unwrap().push(format!("LED {led:?}"));
        Ok(())
    }
}

struct Machine {
    log: Log,
    results: VecDeque<Result<CapturePair, CapturePairError>>,
    /// Holding this lock holds every capture.
    gate: Arc<Mutex<()>>,
    /// A blocker sent here reports the Cameras lost.
    lost: mpsc::Receiver<SetupBlocker>,
}

impl Machine {
    fn next(&mut self, kind: &str) -> Result<CapturePair, CapturePairError> {
        let _open = self.gate.lock().unwrap();
        self.log.lock().unwrap().push(kind.into());
        self.results.pop_front().expect("no scripted capture left")
    }
}

impl ControllerMachine for Machine {
    fn capture_pair(&mut self) -> Result<CapturePair, CapturePairError> {
        self.next("diagnostic capture")
    }

    fn capture_session_pair(&mut self) -> Result<CapturePair, CapturePairError> {
        self.next("session capture")
    }
}

struct Factory {
    opener: FakeOpener,
    board: Option<Board>,
    machine: Machine,
}

impl MachineFactory for Factory {
    type Machine = Machine;

    fn odrive_opener(&mut self) -> Box<dyn FibreOpener> {
        Box::new(self.opener.clone())
    }

    fn open_board(&mut self, _profile: &PreparedMachineProfile) -> Option<OpenedBoard> {
        let board: Box<dyn MachineBoard> = Box::new(self.board.take()?);
        Some(Ok((board, SetupDiagnostic::ready("Monospace", "scripted"))))
    }

    fn open(
        self,
        _profile: &PreparedMachineProfile,
    ) -> Result<(Self::Machine, Vec<SetupDiagnostic>), Vec<SetupBlocker>> {
        Ok((self.machine, Vec::new()))
    }

    fn poll_machine(machine: &mut Self::Machine) -> Option<MachineEvent> {
        machine.lost.try_recv().ok().map(MachineEvent::Lost)
    }
}

fn frame(role: CameraRole, value: u8) -> CapturedFrame {
    CapturedFrame::from_rgb8(
        role,
        4,
        3,
        vec![value; 4 * 3 * 3],
        SystemTime::UNIX_EPOCH,
        CropGeometry {
            x: 0,
            y: 0,
            width: 4,
            height: 3,
        },
    )
    .unwrap()
}

fn pair(value: u8) -> Result<CapturePair, CapturePairError> {
    Ok(CapturePair {
        left: frame(CameraRole::Left, value),
        right: frame(CameraRole::Right, value),
    })
}

fn failed() -> Result<CapturePair, CapturePairError> {
    Err(CameraCaptureError::acquisition(CameraRole::Right, "fixture camera").into())
}

/// A fake board whose native Home ends idle at 0 with clean evidence.
fn homing_board() -> FakeFibre {
    let mut board = FakeFibre::compatible();
    board.settle_after_one_read.insert(11, 1);
    board.set_bool(IS_HOMED, false);
    board.set_bool(TRAJECTORY_DONE, true);
    board
}

struct Started {
    controller: ControllerHandle,
    opener: FakeOpener,
    log: Log,
    button: mpsc::Sender<MachineEvent>,
    gate: Arc<Mutex<()>>,
    lose_cameras: mpsc::Sender<SetupBlocker>,
    vacuum_drop: Arc<Mutex<f32>>,
    reply_delay: Arc<Mutex<Duration>>,
    data_root: std::path::PathBuf,
    markers: std::cell::Cell<u16>,
    _temp: tempfile::TempDir,
}

impl Started {
    fn send(&self, intent: ControllerIntent) {
        self.controller.send(intent).unwrap();
    }

    fn until(&self, predicate: impl FnMut(&ControllerSnapshot) -> bool) -> ControllerSnapshot {
        recv_within(&self.controller, GATE_WAIT, predicate)
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn requested_states(&self) -> Vec<i32> {
        self.opener.board.lock().unwrap().requested_states()
    }

    fn press_button(&self) {
        self.button.send(MachineEvent::Button).unwrap();
    }

    /// Press the button and wait until the controller has handled it: board
    /// events arrive in order, so a pressure reading sent after it marks it done.
    fn press_button_and_settle(&self) {
        self.press_button();
        self.markers.set(self.markers.get() + 1);
        let marker = 900.0 + f32::from(self.markers.get());
        self.button.send(MachineEvent::Pressure(marker)).unwrap();
        self.until(|snapshot| snapshot.pressure_mbar == Some(marker));
    }

    fn sessions(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.data_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

/// Start with a commissioned profile and wait until Prepare may be given.
fn start(board: FakeFibre, captures: Vec<Result<CapturePair, CapturePairError>>) -> Started {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sans.toml");
    fs::write(
        &path,
        with_relaxed_timing(&format!("{VALID_PROFILE}{LIFT_AXIS}")),
    )
    .unwrap();
    let log = Log::default();
    let (button, events) = mpsc::channel();
    let gate = Arc::new(Mutex::new(()));
    let (lose_cameras, lost) = mpsc::channel();
    let opener = FakeOpener::new(board);
    let vacuum_drop = Arc::new(Mutex::new(0.0));
    let reply_delay = Arc::new(Mutex::new(Duration::ZERO));
    let controller = bootstrap(
        Some(&path),
        Factory {
            opener: opener.clone(),
            board: Some(Board {
                log: Arc::clone(&log),
                events,
                vacuum_drop: Arc::clone(&vacuum_drop),
                reply_delay: Arc::clone(&reply_delay),
                vacuum: false,
                light: false,
                streaming: false,
                last_reading: None,
            }),
            machine: Machine {
                log: Arc::clone(&log),
                results: captures.into(),
                gate: Arc::clone(&gate),
                lost,
            },
        },
    )
    .unwrap();
    let started = Started {
        controller,
        opener,
        log,
        button,
        gate,
        lose_cameras,
        vacuum_drop,
        reply_delay,
        // The fixture's relative data root resolves beside the profile.
        data_root: temp.path().join("scan-data"),
        markers: Default::default(),
        _temp: temp,
    };
    started.until(|snapshot| snapshot.scan_readiness == ScanReadiness::Enabled);
    started
}

/// Prepare the machine: Home, then the five-second Vacuum calibration.
fn prepare(started: &Started) {
    started.send(ControllerIntent::Prepare);
    started.until(|snapshot| snapshot.screen == MachineScreen::Idle);
}

fn ready(started: &Started, millimetres: u16) {
    started.send(ControllerIntent::NewBook);
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::PageWidth(_)));
    started.send(ControllerIntent::SetPageWidth { millimetres });
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::Ready { .. }));
}

fn scanning(snapshot: &ControllerSnapshot) -> Option<&sans_core::ScanView> {
    match &snapshot.screen {
        MachineScreen::Scanning(view) => Some(view),
        _ => None,
    }
}

#[test]
fn boot_waits_in_setup_for_prepare_consent_and_never_homes_by_itself() {
    let started = start(homing_board(), vec![]);

    let snapshot = started.until(|snapshot| snapshot.lift_axis.phase == LinkPhase::Verified);

    assert!(matches!(
        snapshot.screen,
        MachineScreen::Setup(SetupState::Ready { .. })
    ));
    assert_eq!(started.requested_states(), vec![1], "only the gate's idle");
    assert_eq!(started.log(), vec!["LED Blue"]);
}

#[test]
fn consented_prepare_homes_then_calibrates_and_new_book_does_not_prepare_again() {
    let started = start(homing_board(), vec![]);

    started.send(ControllerIntent::Prepare);
    started.until(|snapshot| snapshot.screen == MachineScreen::Homing);
    started.until(|snapshot| snapshot.screen == MachineScreen::CalibratingVacuum);
    let idle = started.until(|snapshot| snapshot.screen == MachineScreen::Idle);
    ready(&started, 200);
    started.send(ControllerIntent::NewBook);
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::PageWidth(_)));

    assert_eq!(started.requested_states(), vec![1, 11], "one Home, no Arm");
    assert_eq!(
        commands(&started),
        [
            "ALL OFF",
            "PRESS START",
            "VACUUM ON",
            "VACUUM OFF",
            "PRESS STOP"
        ],
        "calibrated at the Home position, once"
    );
    let calibration = idle.calibration.unwrap();
    assert_eq!(calibration.vacuum_off_mbar, AMBIENT_MBAR);
    assert!((calibration.unsealed_drop_mbar - UNSEALED_DROP).abs() < 1e-3);
    assert_eq!(
        calibration.sigma_mbar, 0.01,
        "the floor: the fake is noiseless"
    );
}

#[test]
fn clean_home_failure_returns_to_setup_blocked_without_stop_and_home_can_be_retried() {
    for endpoint in [IS_HOMED, TRAJECTORY_DONE] {
        let mut board = homing_board();
        board.readback_override.insert(endpoint, vec![0]);
        let started = start(board, vec![]);

        started.send(ControllerIntent::Prepare);
        let failed = started.until(|snapshot| {
            matches!(&snapshot.screen, MachineScreen::Setup(SetupState::Blocked { reasons })
            if reasons.iter().any(|reason| reason.summary.starts_with("Home failed")))
        });

        assert_eq!(failed.stop, None);
        assert_eq!(failed.scan_readiness, ScanReadiness::Enabled);
        started
            .opener
            .board
            .lock()
            .unwrap()
            .readback_override
            .remove(&endpoint);
        prepare(&started);
        assert_eq!(started.requested_states(), vec![1, 11, 11]);
    }
}

#[test]
fn ambiguous_home_evidence_enters_stop() {
    let mut board = homing_board();
    // The board never shows homing, so the Home's outcome is uncertain.
    board.ignore_state_requests.push(11);
    let started = start(board, vec![]);

    started.send(ControllerIntent::Prepare);
    let stopped = started.until(|snapshot| snapshot.stop.is_some());

    assert!(matches!(
        stopped.stop.unwrap().cause,
        StopCause::Uncertain(_)
    ));
    let setup = started.until(|snapshot| matches!(snapshot.screen, MachineScreen::Setup(_)));
    assert!(setup.stop.is_some());
}

#[test]
fn page_width_outside_the_profile_bounds_is_rejected_and_ready_is_separate() {
    let started = start(homing_board(), vec![]);
    prepare(&started);
    started.send(ControllerIntent::NewBook);
    let entry = started.until(|snapshot| matches!(snapshot.screen, MachineScreen::PageWidth(_)));
    let MachineScreen::PageWidth(entry) = entry.screen else {
        unreachable!()
    };
    assert_eq!((entry.minimum_mm, entry.maximum_mm), (100, 350));

    for rejected in [99, 351] {
        started.send(ControllerIntent::SetPageWidth {
            millimetres: rejected,
        });
        started.until(|snapshot| {
            matches!(&snapshot.screen, MachineScreen::PageWidth(entry)
                if entry.rejected_mm == Some(rejected))
        });
    }
    started.send(ControllerIntent::SetPageWidth { millimetres: 350 });
    let ready = started.until(|snapshot| matches!(snapshot.screen, MachineScreen::Ready { .. }));

    assert_eq!(
        ready.screen,
        MachineScreen::Ready {
            page_width_mm: 350,
            notice: None
        }
    );
    assert!(
        started.sessions().is_empty(),
        "Ready creates no Scan session"
    );
    assert!(!started.log().contains(&"LIGHT ON".to_string()));
}

#[test]
fn start_creates_a_utc_scan_session_and_captures_its_canonical_pair_during_the_hold() {
    let started = start(book_board(), vec![pair(7)]);
    prepare(&started);
    ready(&started, 210);

    // A second Start finds the workflow already Scanning.
    started.send(ControllerIntent::Start);
    started.send(ControllerIntent::Start);
    let snapshot = started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| view.capture.latest_complete_pair.is_some())
    });

    let view = scanning(&snapshot).unwrap();
    assert_eq!(
        (view.left_sequence, view.right_sequence, view.attempt),
        (0, 1, 1)
    );
    assert_eq!(view.page_width_mm, 210);
    let canonical = view.capture.latest_complete_pair.as_ref().unwrap();
    assert_eq!(**canonical, pair(7).unwrap());
    let sessions = started.sessions();
    assert_eq!(sessions.len(), 1);
    let name = &sessions[0];
    assert!(
        name.len() == 16 && name.ends_with('Z') && name.as_bytes()[8] == b'T',
        "{name}"
    );
    assert_eq!(view.directory, started.data_root.join(name));
    assert!(
        !view.directory.join("0000.jpg").exists(),
        "saved only after the turn"
    );
    // Lit, then the baseline and Touchdown, then the pair while the hold presses.
    let log = scan_commands(&started);
    assert_eq!(
        log[..5],
        [
            "LIGHT ON",
            "PRESS START",
            "VACUUM OFF",
            "PRESS?",
            "session capture"
        ]
    );
    assert_eq!(
        started.requested_states(),
        vec![1, 11, 8],
        "armed once, before the Touchdown"
    );
    assert!(!log.contains(&"diagnostic capture".to_string()));
}

#[test]
fn a_failed_capture_lifts_clear_blocks_and_retry_capture_keeps_the_sequence_pair() {
    // The retried attempt's vacuum never works, so it blocks again after capturing.
    let started = start(book_board(), vec![failed(), pair(7)]);
    prepare(&started);
    ready(&started, 200);

    started.send(ControllerIntent::Start);
    let blocked = started.until(|snapshot| {
        snapshot.stop.is_some() || scanning(snapshot).is_some_and(|view| view.blocked.is_some())
    });

    assert_eq!(blocked.stop, None, "a clean Camera failure is not a Stop");
    let view = scanning(&blocked).unwrap();
    assert_eq!(view.blocked, Some(ScanBlock::Capture));
    assert!(
        matches!(&view.capture.status, CaptureStatus::Blocked { reason }
            if reason.contains("Capture pair failed")),
        "{:?}",
        view.capture.status
    );
    assert_eq!((view.left_sequence, view.attempt), (0, 1));
    let directory = view.directory.clone();
    started.until(|_| commands(&started).contains(&"LIGHT OFF".to_string()));
    let log = scan_commands(&started);
    let position = |command: &str| log.iter().position(|entry| entry == command);
    assert!(position("ALL OFF") > position("session capture"), "{log:?}");
    // The box lifted 10% of 200 mm off the contact height.
    let lifted = started
        .opener
        .board
        .lock()
        .unwrap()
        .writes_to(INPUT_POS)
        .into_iter()
        .map(|payload| 8.0 * f32::from_le_bytes(payload.try_into().unwrap()))
        .any(|target| (target - (CONTACT_MM + 20.0)).abs() < 0.01);
    assert!(lifted);

    started.send(ControllerIntent::RetryCapture);
    let again = started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| view.blocked == Some(ScanBlock::Other))
    });
    let view = scanning(&again).unwrap();
    assert_eq!(view.blocked, Some(ScanBlock::Other), "now a vacuum fault");
    assert_eq!(view.left_sequence, 0);
    started.until(|_| attempt_log(&directory).len() == 2);
    let log = attempt_log(&directory);
    assert_eq!(
        (log[0]["result"].as_str(), log[0]["attempt"].as_u64()),
        (Some("failed"), Some(1))
    );
    assert_eq!(
        (log[1]["result"].as_str(), log[1]["attempt"].as_u64()),
        (Some("vacuum_fault"), Some(1)),
        "a Camera failure does not use up attempt 1"
    );
    let light_ons = commands(&started)
        .iter()
        .filter(|command| *command == "LIGHT ON")
        .count();
    assert_eq!(light_ons, 2, "Retry Capture switches the light back on");
}

#[test]
fn abort_book_parks_disarms_and_shows_book_aborted() {
    let started = start(book_board(), vec![pair(7)]);
    prepare(&started);
    ready(&started, 200);
    started.send(ControllerIntent::Start);
    let blocked =
        started.until(|snapshot| scanning(snapshot).is_some_and(|view| view.blocked.is_some()));
    let directory = scanning(&blocked).unwrap().directory.clone();

    started.send(ControllerIntent::AbortBook);
    let aborted =
        started.until(|snapshot| matches!(snapshot.screen, MachineScreen::BookAborted { .. }));

    assert_eq!(
        aborted.screen,
        MachineScreen::BookAborted {
            directory: directory.clone()
        }
    );
    assert_eq!(aborted.stop, None);
    let board = started.opener.board.lock().unwrap();
    assert_eq!(
        board.requested_states().last(),
        Some(&1),
        "disarmed after parking"
    );
    let parked = board
        .writes_to(INPUT_POS)
        .last()
        .map(|payload| f32::from_le_bytes(payload.clone().try_into().unwrap()));
    assert_eq!(parked, Some(0.0), "parked at the top of travel");
    drop(board);
    // Once disarmed, the board gets back the current limit and velocity
    // limiter the Touchdown press changed.
    let restored = || {
        let board = started.opener.board.lock().unwrap();
        let current = board.writes_to(CURRENT_LIM).last().cloned();
        let limiter = board.writes_to(CURRENT_MODE_VEL_LIMIT).last().cloned();
        current == Some(4.8f32.to_le_bytes().to_vec()) && limiter == Some(vec![0])
    };
    let deadline = Instant::now() + GATE_WAIT;
    while !restored() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(restored());
    assert!(!directory.join("0000.jpg").exists());

    // The green button starts the next book.
    started.press_button();
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::PageWidth(_)));
}

#[test]
fn a_failed_save_blocks_after_the_turn_and_retry_save_writes_the_same_pages() {
    let started = start(book_board(), vec![pair(7), pair(8), pair(9)]);
    *started.vacuum_drop.lock().unwrap() = 2.0;
    prepare(&started);
    ready(&started, 200);
    started.send(ControllerIntent::Start);
    let snapshot = started.until(|snapshot| scanning(snapshot).is_some());
    let directory = scanning(&snapshot).unwrap().directory.clone();
    // A directory at the Right page's final path fails the save.
    fs::create_dir(directory.join("0001.jpg")).unwrap();

    let blocked = started.until(|snapshot| {
        snapshot.stop.is_some() || scanning(snapshot).is_some_and(|view| view.blocked.is_some())
    });
    assert_eq!(blocked.stop, None);
    let view = scanning(&blocked).unwrap();
    assert_eq!(view.blocked, Some(ScanBlock::Save));
    assert_eq!(view.left_sequence, 0, "not advanced");
    assert_eq!(
        view.capture.latest_complete_pair.as_deref(),
        Some(&pair(7).unwrap()),
        "the canonical pair is kept"
    );

    fs::remove_dir(directory.join("0001.jpg")).unwrap();
    started.send(ControllerIntent::RetrySave);
    started.until(|snapshot| scanning(snapshot).is_some_and(|view| view.left_sequence == 2));

    for sequence in ["0000", "0001"] {
        let bytes = fs::read(directory.join(format!("{sequence}.jpg"))).unwrap();
        let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert!(i16::from(image.get_pixel(0, 0)[0]).abs_diff(7) <= 2);
    }
    let log = attempt_log(&directory);
    let results: Vec<_> = log.iter().map(|line| line["result"].clone()).collect();
    assert_eq!(results, ["failed", "turned"]);
    assert!(log.iter().all(|line| line["left_sequence"] == 0));
}

#[test]
fn the_green_button_is_new_book_in_idle_start_in_ready_and_stop_while_active() {
    let started = start(book_board(), vec![pair(1)]);
    let gate = started.gate.lock().unwrap();
    // Inert in Setup: nothing homes and nothing stops.
    started.press_button_and_settle();
    prepare(&started);
    assert_eq!(started.requested_states(), vec![1, 11]);

    started.press_button();
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::PageWidth(_)));
    // Inert during page-width entry.
    started.press_button_and_settle();
    started.send(ControllerIntent::SetPageWidth { millimetres: 200 });
    started.until(|snapshot| matches!(snapshot.screen, MachineScreen::Ready { .. }));

    started.press_button();
    started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| view.capture.status == CaptureStatus::Capturing)
    });
    started.press_button();
    let stopped = started.until(|snapshot| snapshot.stop.is_some());
    drop(gate);

    assert_eq!(
        stopped.stop.unwrap().cause,
        StopCause::Requested("physical button".into())
    );
    assert_eq!(started.sessions().len(), 1);
}

#[test]
fn losing_the_cameras_mid_home_keeps_homing_until_the_home_finishes() {
    let mut board = homing_board();
    // The board stays homing until the test ends the run.
    board.settle_after_one_read.clear();
    let started = start(board, vec![]);
    started.send(ControllerIntent::Prepare);
    started.until(|snapshot| snapshot.screen == MachineScreen::Homing);

    started
        .lose_cameras
        .send(SetupBlocker::new("Left Camera unplugged"))
        .unwrap();
    started.until(|snapshot| {
        snapshot.scan_readiness != ScanReadiness::Enabled
            && snapshot.screen == MachineScreen::Homing
    });
    started
        .opener
        .board
        .lock()
        .unwrap()
        .set_i32(CURRENT_STATE, 1);

    // Home ends with trust, then the lost Cameras send the workflow to Setup.
    let setup = started.until(|snapshot| {
        matches!(&snapshot.screen, MachineScreen::Setup(SetupState::Blocked { reasons })
            if reasons[0].summary == "Left Camera unplugged")
    });
    assert_eq!(setup.stop, None);
}

#[test]
fn the_led_follows_setup_idle_ready_scanning_and_stop() {
    let started = start(homing_board(), vec![pair(1)]);
    prepare(&started);
    ready(&started, 200);
    started.send(ControllerIntent::Start);
    started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| view.capture.status == CaptureStatus::Ready)
    });
    started.send(ControllerIntent::Stop);
    started.until(|snapshot| snapshot.stop.is_some());

    let leds: Vec<String> = started
        .log()
        .into_iter()
        .filter(|entry| entry.starts_with("LED"))
        .collect();
    assert_eq!(
        leds,
        [
            "LED Blue",
            "LED Amber",
            "LED Blue",
            "LED Green",
            "LED Amber",
            "LED Red"
        ]
    );
}

#[test]
fn stop_during_the_first_capture_switches_the_light_off_and_does_not_block_home() {
    let started = start(book_board(), vec![pair(1), pair(2)]);
    prepare(&started);
    ready(&started, 200);
    // The Cameras never answer while the test holds the gate.
    let gate = started.gate.lock().unwrap();
    started.send(ControllerIntent::Start);
    started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| view.capture.status == CaptureStatus::Capturing)
    });

    started.send(ControllerIntent::Stop);
    started.until(|snapshot| {
        snapshot.stop.as_ref().map(|stop| &stop.verdict) == Some(&StopVerdict::Confirmed)
    });
    let log = started.log();
    let on = log.iter().position(|entry| entry == "LIGHT ON").unwrap();
    assert!(log[on..].contains(&"LIGHT OFF".to_string()), "{log:?}");
    started.send(ControllerIntent::ClearStop);
    started.until(|snapshot| snapshot.stop.is_none());

    prepare(&started);
    drop(gate);
    // The late pair belongs to the ended session; the workflow carries on.
    ready(&started, 200);
    // Start is ignored until that capture's result reaches the controller,
    // which the test cannot observe, so retry it.
    let deadline = Instant::now() + GATE_WAIT;
    'started: loop {
        assert!(Instant::now() < deadline, "Start never began a session");
        started.send(ControllerIntent::Start);
        let retry = Instant::now() + Duration::from_millis(200);
        while let Ok(snapshot) = started
            .controller
            .recv_snapshot_timeout(retry.saturating_duration_since(Instant::now()))
        {
            if scanning(&snapshot).is_some() {
                break 'started;
            }
        }
    }
}

#[test]
fn stop_then_clear_stop_returns_to_idle_without_another_home() {
    let started = start(homing_board(), vec![pair(1)]);
    prepare(&started);
    ready(&started, 200);
    started.send(ControllerIntent::Start);
    started.until(|snapshot| scanning(snapshot).is_some());

    started.send(ControllerIntent::Stop);
    let confirmed = started.until(|snapshot| {
        snapshot.stop.as_ref().map(|stop| &stop.verdict) == Some(&StopVerdict::Confirmed)
    });
    assert!(matches!(confirmed.screen, MachineScreen::Setup(_)));
    // Start's Arm may or may not leave the host before Stop's urgent idle
    // retires it, so compare what Clear Stop adds.
    let stopped = started.requested_states();
    assert_eq!(stopped.last(), Some(&1), "Stop idles: {stopped:?}");
    started.send(ControllerIntent::ClearStop);
    let cleared = started.until(|snapshot| snapshot.stop.is_none());

    assert_eq!(
        cleared.screen,
        MachineScreen::Idle,
        "the calibration survives Stop"
    );
    assert!(cleared.calibration.is_some());
    assert_eq!(
        started.sessions().len(),
        1,
        "the stopped session is not resumed"
    );
    assert_eq!(
        started.requested_states(),
        stopped,
        "Clear Stop neither homes nor arms"
    );
}

#[test]
fn a_lift_axis_reconnect_accepts_the_new_epochs_native_homed_report() {
    let started = start(homing_board(), vec![]);
    prepare(&started);
    ready(&started, 200);

    started.send(ControllerIntent::ReconnectLiftAxis);
    let snapshot = started.until(|snapshot| matches!(snapshot.screen, MachineScreen::Setup(_)));
    assert_eq!(snapshot.stop, None, "an idle axis needs no Stop");

    started.until(|snapshot| {
        snapshot.lift_axis.epoch == 2 && snapshot.scan_readiness == ScanReadiness::Enabled
    });
    started.until(|snapshot| snapshot.screen == MachineScreen::Idle);
    assert_eq!(
        started.requested_states(),
        vec![1, 11, 1],
        "reconnect only idles the axis"
    );
}

#[test]
fn pressure_readings_reach_the_snapshot() {
    let started = start(homing_board(), vec![]);

    started
        .button
        .send(MachineEvent::Pressure(1_013.5))
        .unwrap();

    started.until(|snapshot| snapshot.pressure_mbar == Some(1_013.5));
}

#[test]
fn native_homed_evidence_still_needs_prepare_which_is_offered_again_from_idle() {
    let mut board = homing_board();
    board.set_bool(IS_HOMED, true);
    let started = start(board, vec![]);
    let trusted = started.until(|snapshot| {
        snapshot
            .lift_axis
            .telemetry
            .as_ref()
            .is_some_and(|telemetry| telemetry.fresh)
    });
    assert!(matches!(trusted.screen, MachineScreen::Setup(_)));
    assert_eq!(trusted.calibration, None);

    prepare(&started);
    assert_eq!(
        started.requested_states(),
        vec![1, 11],
        "Prepare homes even with a native reference"
    );
    prepare(&started);
    assert_eq!(
        started.requested_states(),
        vec![1, 11, 11],
        "Prepare again from Idle"
    );
    let vacuum_ons = commands(&started)
        .iter()
        .filter(|command| *command == "VACUUM ON")
        .count();
    assert_eq!(vacuum_ons, 2, "and calibrates again");
}

#[test]
fn losing_the_board_drops_the_calibration_and_start_is_refused_without_one() {
    let started = start(homing_board(), vec![pair(1)]);
    prepare(&started);
    ready(&started, 200);

    started
        .button
        .send(MachineEvent::Lost(SetupBlocker::new("Monospace unplugged")))
        .unwrap();
    let lost = started.until(|snapshot| snapshot.calibration.is_none());
    started.send(ControllerIntent::Start);
    // The board is gone, so nothing marks the Start handled: watch a while.
    let deadline = Instant::now() + Duration::from_millis(300);
    while let Ok(snapshot) = started
        .controller
        .recv_snapshot_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert!(scanning(&snapshot).is_none());
    }

    assert!(
        matches!(lost.screen, MachineScreen::Setup(_)),
        "{:?}",
        lost.screen
    );
    assert!(
        started.sessions().is_empty(),
        "no Scan session without a calibration"
    );
}

/// The fake axis contacts the book at this height, in millimetres.
const CONTACT_MM: f32 = -250.0;

/// A homing board whose axis moves at once and touches the book at `CONTACT_MM`.
fn book_board() -> FakeFibre {
    let mut board = homing_board();
    // The support profile has 8 mm per motor turn.
    board.contact_turns = Some(CONTACT_MM / 8.0);
    board
}

/// The complete entries in `scan.jsonl`; a line still being appended is skipped.
fn session_log(directory: &std::path::Path) -> Vec<serde_json::Value> {
    let log = fs::read_to_string(directory.join("scan.jsonl")).unwrap_or_default();
    log.split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The complete attempt records in `scan.jsonl`.
fn attempt_log(directory: &std::path::Path) -> Vec<serde_json::Value> {
    session_log(directory)
        .into_iter()
        .filter(|entry| entry["type"] == "attempt")
        .collect()
}

/// The board commands and captures, without LED projections.
fn commands(started: &Started) -> Vec<String> {
    started
        .log()
        .into_iter()
        .filter(|entry| !entry.starts_with("LED"))
        .collect()
}

/// The commands from the Scan session's `LIGHT ON` on, after Machine preparation.
fn scan_commands(started: &Started) -> Vec<String> {
    commands(started)
        .into_iter()
        .skip_while(|entry| entry != "LIGHT ON")
        .collect()
}

#[test]
fn a_slow_board_reply_does_not_leave_the_next_lift_request_without_a_fresh_sample() {
    let started = start(book_board(), vec![pair(7)]);
    prepare(&started);
    ready(&started, 200);
    // Longer than the profile's telemetry max age: lift samples queue up
    // while the controller waits for the reply.
    *started.reply_delay.lock().unwrap() = Duration::from_millis(400);

    started.send(ControllerIntent::Start);
    let snapshot = started.until(|snapshot| {
        snapshot.stop.is_some()
            || scanning(snapshot).is_some_and(|view| view.capture.latest_complete_pair.is_some())
    });

    assert_eq!(snapshot.stop, None);
    assert!(commands(&started).contains(&"session capture".to_string()));
}

#[test]
fn one_capture_cycle_turns_the_page_saves_both_page_records_and_starts_the_next() {
    let started = start(book_board(), vec![pair(7), pair(8), pair(9)]);
    *started.vacuum_drop.lock().unwrap() = 2.0;
    prepare(&started);
    ready(&started, 200);

    started.send(ControllerIntent::Start);
    let next = started.until(|snapshot| {
        scanning(snapshot).is_some_and(|view| {
            view.left_sequence == 2
                && view.capture.latest_complete_pair.as_deref() == Some(&pair(8).unwrap())
        })
    });
    let view = scanning(&next).unwrap();
    assert_eq!(view.preview_sequences, Some([2, 3]));
    assert_eq!(
        (view.capture_cycle, view.right_sequence, view.attempt),
        (2, 3, 1)
    );
    assert_eq!(
        **view.capture.latest_complete_pair.as_ref().unwrap(),
        pair(8).unwrap(),
        "the second cycle's own canonical pair"
    );
    // The second Touchdown switches the Turn blower off at its cutoff. The
    // cycle keeps going, so only the first two cycles' commands are compared.
    let expected = [
        "LIGHT ON",
        "PRESS START",
        "VACUUM OFF",
        "PRESS?",
        "session capture",
        "VACUUM ON",
        "FAN ON",
        "FAN OFF",
        "BLOWER ON",
        "VACUUM OFF",
        "VACUUM OFF",
        "PRESS?",
        "BLOWER OFF",
        "session capture",
        "VACUUM ON",
        "FAN ON",
    ];
    started.until(|_| scan_commands(&started).len() >= expected.len());
    assert_eq!(scan_commands(&started)[..expected.len()], expected);
    // Arm once, then the Touchdown and every leg from the same contact height:
    // 10, 65, 60, 80, 100 and 105% of 200 mm above it.
    let board = started.opener.board.lock().unwrap();
    assert_eq!(board.requested_states(), vec![1, 11, 8]);
    let targets: Vec<f32> = board
        .writes_to(INPUT_POS)
        .into_iter()
        .map(|payload| 8.0 * f32::from_le_bytes(payload.try_into().unwrap()))
        .collect();
    drop(board);
    for anchor in [-230.0, -120.0, -130.0, -90.0, -50.0, -40.0] {
        assert!(
            targets.iter().any(|target| (target - anchor).abs() < 0.01),
            "{anchor} not in {targets:?}"
        );
    }
    let directory = &view.directory;
    for (sequence, value) in [("0000", 7), ("0001", 7)] {
        let bytes = fs::read(directory.join(format!("{sequence}.jpg"))).unwrap();
        let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (4, 3));
        assert!(i16::from(image.get_pixel(0, 0)[0]).abs_diff(value) <= 2);
    }
    assert!(!directory.join("0002.jpg").exists());
    let log = session_log(directory);
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(
        log[0]["type"], "calibration",
        "written when the session starts"
    );
    assert_eq!(log[0]["vacuum_off_mbar"], 1000.0);
    let record = &log[1];
    assert_eq!(record["result"], "turned");
    assert_eq!(
        (record["left_sequence"].as_u64(), record["attempt"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(record["baseline_mbar"], 1000.0);
    assert_eq!(record["touchdown_mm"], f64::from(CONTACT_MM));
    let mbar = |key: &str| record[key].as_f64().unwrap();
    assert!((mbar("pickup_threshold_mbar") - 1.05).abs() < 1e-3);
    assert!((mbar("vacuum_working_threshold_mbar") - 0.5).abs() < 1e-3);
    assert!((mbar("sealed_drop_mbar") - 2.0).abs() < 1e-3);
    assert!((mbar("seal_lost_threshold_mbar") - 1.5).abs() < 1e-3);
    let at =
        |key: &str| chrono::DateTime::parse_from_rfc3339(record[key].as_str().unwrap()).unwrap();
    assert!(at("baseline_at") - at("vacuum_off_at") >= chrono::Duration::seconds(1));
}

#[test]
fn a_vacuum_fault_switches_all_off_logs_the_attempt_and_blocks_at_the_same_sequence_pair() {
    let started = start(book_board(), vec![pair(7)]);
    prepare(&started);
    ready(&started, 200);

    started.send(ControllerIntent::Start);
    let blocked = started.until(|snapshot| {
        scanning(snapshot)
            .is_some_and(|view| matches!(view.capture.status, CaptureStatus::Blocked { .. }))
    });

    let view = scanning(&blocked).unwrap();
    assert_eq!(
        view.capture.status,
        CaptureStatus::Blocked {
            reason: "pickup failed: the vacuum is not working".into()
        }
    );
    assert_eq!((view.left_sequence, view.attempt), (0, 1));
    assert!(scan_commands(&started).contains(&"ALL OFF".to_string()));
    assert_eq!(blocked.stop, None, "a pickup failure is not a Stop");
    let directory = view.directory.clone();
    started.until(|_| !attempt_log(&directory).is_empty());
    let log = attempt_log(&directory);
    assert_eq!(log[0]["result"], "vacuum_fault");
    assert!(log[0]["lowest_mbar"].as_f64().is_some());
    assert!(!directory.join("0000.jpg").exists());
}

/// Start a Scan session and return inside its first one-second
/// Pressure-baseline wait, with the session directory.
fn mid_baseline_wait() -> (Started, std::path::PathBuf) {
    let started = start(book_board(), vec![pair(7)]);
    prepare(&started);
    ready(&started, 200);
    started.send(ControllerIntent::Start);
    started.until(|_| scan_commands(&started).contains(&"VACUUM OFF".to_string()));
    let snapshot = started.until(|snapshot| scanning(snapshot).is_some());
    let directory = scanning(&snapshot).unwrap().directory.clone();
    (started, directory)
}

#[test]
fn stop_mid_attempt_logs_the_attempt_as_stopped() {
    let (started, directory) = mid_baseline_wait();

    started.send(ControllerIntent::Stop);
    started.until(|snapshot| snapshot.stop.is_some());
    started.until(|_| !attempt_log(&directory).is_empty());

    let log = attempt_log(&directory);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["result"], "stopped");
    assert!(log[0]["vacuum_off_at"].is_string());
    assert!(log[0]["baseline_mbar"].is_null());
    assert!(
        !scan_commands(&started).contains(&"PRESS?".to_string()),
        "no baseline after Stop"
    );
}

#[test]
fn exit_mid_attempt_still_logs_the_attempt() {
    let (started, directory) = mid_baseline_wait();

    started.send(ControllerIntent::Exit);
    started.until(|snapshot| snapshot.screen == MachineScreen::Exited);
    let deadline = Instant::now() + Duration::from_secs(2);
    while attempt_log(&directory).is_empty() && Instant::now() < deadline {
        std::thread::yield_now();
    }

    assert_eq!(attempt_log(&directory)[0]["result"], "stopped");
}
