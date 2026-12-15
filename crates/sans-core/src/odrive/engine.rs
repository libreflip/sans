//! The ODrive link engine: a deterministic protocol state machine.
//!
//! It has no threads, no USB and no clock of its own. Callers feed it received
//! packets, typed commands, open or loss notifications and the current
//! monotonic time. It hands back packets to transmit, events, and the next time
//! it needs to be woken. It owns descriptor download, the capability check, the
//! connection gate, the poll schedule, request correlation, deadlines, epochs,
//! readiness and unit conversion.
//!
//! Every write is a named typed command. The gate only requests idle. Touchdown
//! temporarily selects torque/passthrough control with a reduced current limit
//! and the firmware velocity limiter. Move, Arm and Home restore position/trap
//! control; Disarm retires staged writes immediately. Nothing saves, erases,
//! reboots or flashes the board.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::descriptor::{check_capabilities, flatten, value_type, Endpoint, ResolvedEndpoints};
use super::protocol::{
    decode_reply, describe_error_words, descriptor_crc16, encode_descriptor_read, encode_request,
    WireValue, AXIS_ERROR_MIN_ENDSTOP_PRESSED, AXIS_STATE_CLOSED_LOOP_CONTROL, AXIS_STATE_HOMING,
    AXIS_STATE_IDLE, CONTROL_MODE_POSITION_CONTROL, CONTROL_MODE_TORQUE_CONTROL,
    DESCRIPTOR_CHUNK_REQUEST_LEN, INPUT_MODE_PASSTHROUGH, INPUT_MODE_TRAP_TRAJ,
    SEQUENCE_FORCED_BIT, SEQUENCE_MASK,
};
use crate::config::{odrive_profile_problems, LiftAxisProfile, LiftDirection};
use crate::MachineProfile;

/// Largest descriptor the engine accepts before blocking the link.
const MAX_DESCRIPTOR_BYTES: usize = 256 * 1024;
/// Ordinary commands that may wait for the link. A fifth is rejected, except
/// Disarm, which retires the queue before it is added.
const ORDINARY_QUEUE_CAPACITY: usize = 4;
/// Count-only status changes (ignored replies) publish at most this often.
const COUNT_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
/// Pause between state-confirmation reads that did not match yet.
const CONFIRM_REREAD_INTERVAL: Duration = Duration::from_millis(1);

/// Identity and status reads made once per connection, in order.
const IDENTITY_READS: [Endpoint; 20] = [
    Endpoint::SerialNumber,
    Endpoint::HwVersionMajor,
    Endpoint::HwVersionMinor,
    Endpoint::HwVersionVariant,
    Endpoint::FwVersionMajor,
    Endpoint::FwVersionMinor,
    Endpoint::FwVersionRevision,
    Endpoint::FwVersionUnreleased,
    Endpoint::VbusVoltage,
    Endpoint::MotorArmedState,
    Endpoint::CurrentLimit,
    Endpoint::TrapDecelLimit,
    Endpoint::ControllerVelLimit,
    Endpoint::CurrentModeVelLimit,
    Endpoint::VelGain,
    Endpoint::TorqueConstant,
    Endpoint::MotorDirection,
    Endpoint::MotorType,
    Endpoint::LoadEncoderAxis,
    Endpoint::TrapVelLimit,
];

/// One telemetry cycle reads every telemetry row of the capability table.
const TELEMETRY_READS: [Endpoint; 16] = [
    Endpoint::CurrentState,
    Endpoint::AxisError,
    Endpoint::MotorError,
    Endpoint::EncoderError,
    Endpoint::ControllerError,
    Endpoint::PosEstimate,
    Endpoint::VelEstimate,
    Endpoint::IqMeasured,
    Endpoint::IqSetpoint,
    Endpoint::TrajectoryDone,
    Endpoint::IsHomed,
    Endpoint::MinEndstopState,
    Endpoint::MotorIsCalibrated,
    Endpoint::EncoderIsReady,
    Endpoint::ControlMode,
    Endpoint::InputMode,
];

/// A caller-chosen command identity; results carry it back.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Ticket(pub u64);

/// Which path a command takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Priority {
    /// Waits for the one ordinary request slot; goes before the next telemetry read.
    Ordinary,
    /// Transmitted at once, without waiting for an outstanding ordinary reply,
    /// and retires every ordinary command not yet transmitted.
    Urgent,
}

/// Typed lift-axis commands. Units are millimetres; the engine converts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LinkCommand {
    /// Write `requested_state` idle; confirmed when `current_state` reads idle,
    /// otherwise the link faults. Accepted whenever endpoints are resolved,
    /// including on a faulted link. Accepting it revokes every arm, Home or
    /// move write that has not left the host yet. An ordinary Disarm also
    /// retires all queued ordinary commands, including ClearErrors, as
    /// `Retired { transmitted: false }` before it is queued.
    Disarm,
    /// Write `requested_state` closed-loop control; confirmed when
    /// `current_state` reads closed-loop control.
    Arm,
    /// Write `requested_state` homing; confirmed when `current_state` is
    /// observed reading homing, which shows entry and never completion. A run
    /// that ends before the first read is reported not confirmed. Upstream
    /// `axis.cpp` clears `requested_state` as soon as it is taken, so reading the
    /// written endpoint back cannot confirm the write. Home progress and
    /// evidence belong to #59.
    Home,
    /// Write `controller.input_pos`; confirmed when it reads back the written
    /// value. Motion completion belongs to #59.
    MoveAbsolute {
        /// Target in millimetres, inside the commissioned travel bounds.
        position_mm: f32,
    },
    /// Write `motor.config.current_lim`; confirmed when it reads back the
    /// written value. Accepted only on a verified, unfaulted, commissioned
    /// link, for a finite positive value; any other value is rejected, never
    /// clamped. The lift module keeps it at most the ODrive's own limit read
    /// at connection. Not an energizing write.
    SetCurrentLimit {
        /// Motor current limit in amps.
        amps: f32,
    },
    /// Call `clear_errors`; confirmed by the next telemetry sample. Accepted
    /// only once this connection passed the capability and
    /// identity checks and read the axis back idle.
    ClearErrors,
    /// Enter torque control with the firmware current-mode velocity limiter.
    /// Current is positive in the machine's descent direction; speed is mm/s.
    BeginTorquePress {
        /// Requested motor current in amps.
        amps: f32,
        /// Positive maximum descent speed, within the board's native limit.
        velocity_mm_s: f32,
    },
    /// Write back what a torque press changed: the controller velocity limit
    /// and current-mode velocity limiter read before the first press, then
    /// `motor.config.current_lim` when `current_limit_a` names one. Each write
    /// is confirmed by readback. Accepted only on a verified, unfaulted,
    /// commissioned link; refused while the axis presses in torque control,
    /// or when there is nothing to restore. Not an energizing write.
    RestoreLimits {
        /// The ODrive's own current limit to write back, in amps.
        current_limit_a: Option<f32>,
    },
}

/// The outcome of one command. `Completed` means the named readback matched;
/// it never means motion finished.
#[derive(Clone, Debug, PartialEq)]
pub enum CommandResult {
    /// The confirming read matched.
    Completed,
    /// Refused before anything was sent.
    Rejected {
        /// Why the command was not accepted.
        reason: String,
    },
    /// The command was sent but its confirming read showed something else.
    NotConfirmed {
        /// What the confirming read observed.
        observed: String,
    },
    /// A request timed out or got a malformed reply; it may or may not have executed.
    OutcomeUnknown {
        /// What went wrong.
        reason: String,
    },
    /// The command ended with its connection or was displaced. When
    /// `transmitted` is true its outcome is unknown.
    Retired {
        /// Whether any of its packets left the host.
        transmitted: bool,
    },
}

/// Coarse link phase for diagnostics and the touchscreen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkPhase {
    /// No connection attempt, or the transport ended.
    Disconnected,
    /// The connection gate is running.
    Connecting,
    /// The gate stopped short of verification; reasons are listed.
    Blocked,
    /// The gate completed and no link fault is latched. Necessary for motion,
    /// not sufficient: it says nothing about calibration, Home, Position trust or Stop.
    Verified,
    /// A link fault latched after verification; a reconnect is required.
    Faulted,
}

/// What the connection discovered about the board.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveryRecord {
    /// USB serial-number string the device reported.
    pub usb_serial: Option<String>,
    /// Raw descriptor length in bytes.
    pub descriptor_length: Option<usize>,
    /// Descriptor CRC16, the request trailer.
    pub descriptor_crc: Option<u16>,
    /// Flattened endpoint count, including endpoint 0.
    pub endpoint_count: Option<usize>,
    /// The board's `serial_number` endpoint.
    pub board_serial: Option<u64>,
    /// Hardware major, minor, variant. Recorded, never compared.
    pub hardware_version: Option<[u8; 3]>,
    /// Firmware major, minor, revision, unreleased. Recorded, never compared.
    pub firmware_version: Option<[u8; 4]>,
    /// Bus voltage at connection.
    pub vbus_voltage: Option<f32>,
    /// `motor.armed_state`, raw and uninterpreted.
    pub armed_state: Option<i32>,
    /// `motor.config.current_lim` in amps, the ODrive's own limit Sans leaves in place.
    pub current_limit_a: Option<f32>,
    /// `trap_traj.config.decel_limit` in motor turns per second squared.
    pub deceleration_turns_per_s2: Option<f32>,
    /// Native settings used to convert current to torque and bound Touchdown.
    pub torque: TorqueSettings,
}

/// Board settings read without modifying stored configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TorqueSettings {
    /// `motor.config.torque_constant`, Nm/A.
    pub torque_constant: f32,
    /// Electrical current direction, either -1 or 1.
    pub motor_direction: i32,
    /// Native motor type; torque Touchdown supports high-current PM motors (0).
    pub motor_type: i32,
    /// Axis whose encoder feeds the controller.
    pub load_encoder_axis: u8,
    /// Controller velocity limit in motor turns/s.
    pub velocity_turns_s: f32,
    /// Native trajectory speed; the default press speed uses the lower limit.
    pub trajectory_velocity_turns_s: f32,
    /// Controller velocity gain in Nm per turn/s.
    pub velocity_gain: f32,
    /// Previous firmware current-mode velocity limiter setting.
    pub velocity_limiter_enabled: bool,
}

impl TorqueSettings {
    pub(crate) fn check(&self, axis: u8, amps: f32, speed: f32) -> Result<(), String> {
        if self.motor_type != 0
            || !matches!(self.motor_direction, -1 | 1)
            || self.load_encoder_axis != axis
            || !(self.torque_constant.is_finite()
                && self.torque_constant > 0.0
                && self.velocity_gain.is_finite()
                && self.velocity_gain > 0.0
                && self.velocity_turns_s.is_finite()
                && self.velocity_turns_s > 0.0)
        {
            return Err("Touchdown needs a PM motor, its own encoder, direction +/-1, and positive finite torque constant, velocity limit and gain".into());
        }
        if !(amps.is_finite() && amps > 0.0) {
            return Err("Touchdown current must be positive and finite".into());
        }
        if !(speed.is_finite() && speed > 0.0 && speed <= self.velocity_turns_s) {
            return Err(
                "Touchdown speed must be positive and no greater than the board velocity limit"
                    .into(),
            );
        }
        let torque = amps * self.torque_constant;
        if !torque.is_finite() {
            return Err("Touchdown current converts to non-finite torque".into());
        }
        Ok(())
    }
}

/// A snapshot of link state.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkStatus {
    /// Current connection epoch; 0 before the first attempt.
    pub epoch: u64,
    /// Coarse phase.
    pub phase: LinkPhase,
    /// Every reason the lift axis is blocked, faulted or disconnected.
    pub blockers: Vec<String>,
    /// What the current connection discovered.
    pub discovery: Option<DiscoveryRecord>,
    /// Replies that matched no pending request, over the process lifetime.
    pub unmatched_replies: u64,
}

/// The axis state as Sans interprets it. Numbers other than the three Sans
/// uses are unknown and count as neither idle nor armed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AxisState {
    /// `current_state` 1.
    Idle,
    /// `current_state` 8.
    ClosedLoopControl,
    /// `current_state` 11.
    Homing,
    /// Any other number.
    Unknown(i32),
}

impl AxisState {
    fn from_raw(raw: i32) -> Self {
        match raw {
            AXIS_STATE_IDLE => Self::Idle,
            AXIS_STATE_CLOSED_LOOP_CONTROL => Self::ClosedLoopControl,
            AXIS_STATE_HOMING => Self::Homing,
            other => Self::Unknown(other),
        }
    }

    /// True only for the idle state.
    pub fn is_idle(self) -> bool {
        self == Self::Idle
    }

    /// True for closed-loop control and homing; never for an unknown state.
    pub fn is_armed(self) -> bool {
        matches!(self, Self::ClosedLoopControl | Self::Homing)
    }
}

/// One complete telemetry cycle in Sans units.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryValues {
    /// Interpreted `current_state`.
    pub axis_state: AxisState,
    /// Raw axis error bits.
    pub axis_error: u32,
    /// Raw motor error bits.
    pub motor_error: u32,
    /// Raw encoder error bits.
    pub encoder_error: u32,
    /// Raw controller error bits.
    pub controller_error: u32,
    /// Position in millimetres; `None` while uncommissioned.
    pub position_mm: Option<f32>,
    /// Velocity in millimetres per second; `None` while uncommissioned.
    pub velocity_mm_s: Option<f32>,
    /// Measured quadrature current in amps.
    pub iq_measured_a: f32,
    /// Quadrature current setpoint in amps.
    pub iq_setpoint_a: f32,
    /// `controller.trajectory_done`.
    pub trajectory_done: bool,
    /// `is_homed`.
    pub is_homed: bool,
    /// `min_endstop.endstop_state`.
    pub min_endstop_pressed: bool,
    /// `motor.is_calibrated`.
    pub motor_calibrated: bool,
    /// `encoder.is_ready`.
    pub encoder_ready: bool,
    /// Raw `controller.config.control_mode`.
    pub control_mode: i32,
    /// Raw `controller.config.input_mode`.
    pub input_mode: i32,
}

impl TelemetryValues {
    /// Everything but position, velocity and current, which change in motion.
    fn condition(&self) -> impl PartialEq + '_ {
        (
            self.axis_state,
            [
                self.axis_error,
                self.motor_error,
                self.encoder_error,
                self.controller_error,
            ],
            [
                self.is_homed,
                self.min_endstop_pressed,
                self.motor_calibrated,
                self.encoder_ready,
                self.trajectory_done,
            ],
            (self.control_mode, self.input_mode),
        )
    }

    /// The error words with their upstream flag names.
    pub fn describe_errors(&self) -> String {
        describe_error_words(
            self.axis_error,
            self.motor_error,
            self.encoder_error,
            self.controller_error,
        )
    }

    fn error_words_zero(&self) -> bool {
        self.axis_error == 0
            && self.motor_error == 0
            && self.encoder_error == 0
            && self.controller_error == 0
    }
}

/// Log the axis condition on a connection's first sample and whenever it
/// changes; a warning while any error word is set.
fn log_condition_change(previous: Option<&TelemetryValues>, values: &TelemetryValues) {
    if previous.is_some_and(|previous| previous.condition() == values.condition()) {
        return;
    }
    let level = if values.error_words_zero() {
        log::Level::Info
    } else {
        log::Level::Warn
    };
    log::log!(
        level,
        "ODrive axis {:?}: errors {}; \
         homed {}, min endstop {}, motor calibrated {}, encoder ready {}, trajectory done {}; \
         control mode {}, input mode {}",
        values.axis_state,
        values.describe_errors(),
        values.is_homed,
        values.min_endstop_pressed,
        values.motor_calibrated,
        values.encoder_ready,
        values.trajectory_done,
        values.control_mode,
        values.input_mode,
    );
}

/// A telemetry sample, readable only while fresh.
///
/// The reads are separate requests, so a sample is not an atomic snapshot. Its
/// timestamp is the send time of its cycle's first read, so its age is never
/// understated.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetrySample {
    epoch: u64,
    taken_at: Instant,
    max_age: Duration,
    cycle_duration: Duration,
    values: TelemetryValues,
}

impl TelemetrySample {
    /// The connection epoch that produced this sample.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Send time of the cycle's first read.
    pub fn taken_at(&self) -> Instant {
        self.taken_at
    }

    /// Measured time from first read sent to last reply received.
    pub fn cycle_duration(&self) -> Duration {
        self.cycle_duration
    }

    /// Age of the sample at `now`.
    pub fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.taken_at)
    }

    /// The values regardless of age, for presentation beside an explicit
    /// freshness flag. Not public, so consumers cannot use stale values as evidence.
    pub(crate) fn display_values(&self) -> &TelemetryValues {
        &self.values
    }

    /// The values, or `None` once older than the profile's maximum age.
    pub fn fresh_values(&self, now: Instant) -> Option<&TelemetryValues> {
        (self.age(now) <= self.max_age).then_some(&self.values)
    }
}

/// Engine output: either a status change, a telemetry sample, or a command result.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkEvent {
    /// Phase, blockers, discovery or diagnostics changed.
    Status(LinkStatus),
    /// One complete telemetry cycle.
    Telemetry(TelemetrySample),
    /// A command finished.
    CommandResult {
        /// The caller's ticket.
        ticket: Ticket,
        /// The epoch the command belonged to.
        epoch: u64,
        /// The command.
        command: LinkCommand,
        /// What happened.
        result: CommandResult,
    },
}

const DISPATCH_QUEUED: u8 = 0;
const DISPATCH_SENT: u8 = 1;
const DISPATCH_REVOKED: u8 = 2;

/// Shared by the engine and the writer for one packet: it is either claimed
/// for sending or revoked, exactly once, so both agree whether it left.
#[derive(Clone, Debug)]
struct DispatchToken(Arc<AtomicU8>);

impl DispatchToken {
    fn new() -> Self {
        Self(Arc::new(AtomicU8::new(DISPATCH_QUEUED)))
    }

    /// Whether the writer claimed the packet, so it may have left the host.
    fn was_sent(&self) -> bool {
        self.0.load(Ordering::SeqCst) == DISPATCH_SENT
    }

    /// Revoke the packet. True when it never left the host.
    fn revoke(&self) -> bool {
        match self.0.compare_exchange(
            DISPATCH_QUEUED,
            DISPATCH_REVOKED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => true,
            Err(state) => state == DISPATCH_REVOKED,
        }
    }
}

/// One packet to hand to the transport writer.
#[derive(Clone, Debug)]
pub struct Transmit {
    /// The epoch the packet belongs to.
    pub epoch: u64,
    /// Urgent packets go before anything still queued.
    pub urgent: bool,
    /// The whole request packet.
    pub packet: Vec<u8>,
    valid_until: Instant,
    token: DispatchToken,
}

impl Transmit {
    /// Claim the packet immediately before handing it to USB. `false` means
    /// drop it unsent: the engine revoked it (deadline, link fault, an urgent
    /// command, or the end of its connection), or `now` is past its validity.
    /// An energizing write is valid only while the sample it was accepted on
    /// is fresh, so readiness cannot go stale between enqueue and dispatch.
    pub fn claim_for_send(&self, now: Instant) -> bool {
        if now >= self.valid_until {
            self.token.revoke();
            return false;
        }
        self.token
            .0
            .compare_exchange(
                DISPATCH_QUEUED,
                DISPATCH_SENT,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }
}

/// Validated link configuration drawn from the Machine profile.
#[derive(Clone, Debug)]
pub struct LinkConfig {
    usb_serial_text: String,
    usb_serial: u64,
    axis: u8,
    poll_interval: Duration,
    max_age: Duration,
    request_deadline: Duration,
    urgent_deadline: Duration,
    gate_deadline: Duration,
    lift_axis: Option<LiftAxisProfile>,
}

impl LinkConfig {
    /// Build from a profile, revalidating the ODrive section.
    pub fn from_profile(profile: &MachineProfile) -> Result<Self, Vec<String>> {
        let odrive = &profile.odrive;
        let mut problems = odrive_profile_problems(odrive);
        if profile.timeouts.device_open_ms == 0 {
            problems.push("timeouts.device_open_ms must be positive".into());
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let usb_serial = u64::from_str_radix(&odrive.usb_serial, 16)
            .map_err(|error| vec![format!("odrive.usb_serial is not hex: {error}")])?;
        Ok(Self {
            usb_serial_text: odrive.usb_serial.clone(),
            usb_serial,
            axis: odrive.axis,
            poll_interval: Duration::from_millis(odrive.poll_interval_ms),
            max_age: Duration::from_millis(odrive.telemetry_max_age_ms),
            request_deadline: Duration::from_millis(odrive.request_deadline_ms),
            urgent_deadline: Duration::from_millis(odrive.urgent_deadline_ms),
            gate_deadline: Duration::from_millis(profile.timeouts.device_open_ms),
            lift_axis: odrive.lift_axis.clone(),
        })
    }

    /// The profile's USB serial as hex text, for the opener.
    pub fn usb_serial(&self) -> &str {
        &self.usb_serial_text
    }

    /// Bound on the whole connection gate, including device open.
    pub fn gate_deadline(&self) -> Duration {
        self.gate_deadline
    }

    /// Ordinary request deadline.
    pub fn request_deadline(&self) -> Duration {
        self.request_deadline
    }

    /// Urgent request deadline.
    pub fn urgent_deadline(&self) -> Duration {
        self.urgent_deadline
    }

    fn direction_sign(&self) -> Option<(f32, f32)> {
        self.lift_axis.as_ref().map(|lift_axis| {
            let sign = match lift_axis.direction {
                LiftDirection::Normal => 1.0,
                LiftDirection::Reversed => -1.0,
            };
            (sign, lift_axis.mm_per_turn)
        })
    }
}

/// Process-lifetime sequence allocation: 15 bits with bit 7 forced on.
struct Sequences {
    counter: u16,
    pending: HashSet<u16>,
    quarantined: HashSet<u16>,
}

impl Sequences {
    fn allocate(&mut self) -> Option<u16> {
        for _ in 0..=SEQUENCE_MASK {
            self.counter = self.counter.wrapping_add(1) & SEQUENCE_MASK;
            let sequence = self.counter | SEQUENCE_FORCED_BIT;
            if !self.pending.contains(&sequence) && !self.quarantined.contains(&sequence) {
                self.pending.insert(sequence);
                return Some(sequence);
            }
        }
        None
    }

    fn complete(&mut self, sequence: u16) {
        self.pending.remove(&sequence);
    }

    /// A transmitted request ended without its reply: never use its number again.
    fn quarantine(&mut self, sequence: u16) {
        self.pending.remove(&sequence);
        self.quarantined.insert(sequence);
    }
}

#[derive(Clone, Copy, Debug)]
enum RequestSpec {
    Chunk(u32),
    Read(Endpoint),
    Write(Endpoint, WireValue),
    Call(Endpoint),
}

impl RequestSpec {
    fn label(self) -> String {
        match self {
            Self::Chunk(offset) => format!("descriptor chunk at offset {offset}"),
            Self::Read(endpoint) => format!("read of {endpoint:?}"),
            Self::Write(endpoint, _) => format!("write of {endpoint:?}"),
            Self::Call(endpoint) => format!("call of {endpoint:?}"),
        }
    }
}

#[derive(Clone, Debug)]
struct InFlight {
    sequence: u16,
    spec: RequestSpec,
    deadline: Instant,
    token: DispatchToken,
}

impl InFlight {
    /// The write or call that opens a command, as opposed to its confirmation read.
    fn is_first_packet(&self) -> bool {
        matches!(self.spec, RequestSpec::Write(..) | RequestSpec::Call(_))
    }

    fn is_energizing(&self) -> bool {
        is_energizing(self.spec)
    }
}

/// Writes that can energize the motor: Arm, Home and Move.
fn is_energizing(spec: RequestSpec) -> bool {
    matches!(
        spec,
        RequestSpec::Write(
            Endpoint::InputPos
                | Endpoint::InputTorque
                | Endpoint::InputVel
                | Endpoint::ControlMode
                | Endpoint::InputMode
                | Endpoint::ControllerVelLimit
                | Endpoint::CurrentModeVelLimit,
            _
        ) | RequestSpec::Write(
            Endpoint::RequestedState,
            WireValue::I32(AXIS_STATE_CLOSED_LOOP_CONTROL | AXIS_STATE_HOMING)
        )
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OrdinaryOwner {
    Gate,
    Telemetry,
    Command,
}

#[derive(Debug)]
enum Reply {
    Value(WireValue),
    Ack,
    Chunk(Vec<u8>),
}

#[derive(Clone, Debug)]
enum GateStep {
    Opening,
    Descriptor { buffer: Vec<u8> },
    Identity { next: usize, reads: IdentityReads },
    IdleWrite,
    IdleRead { not_before: Instant },
    FirstCycle,
}

impl GateStep {
    /// Short step name for diagnostics.
    fn name(&self) -> &'static str {
        match self {
            Self::Opening => "Opening",
            Self::Descriptor { .. } => "Descriptor",
            Self::Identity { .. } => "Identity",
            Self::IdleWrite => "IdleWrite",
            Self::IdleRead { .. } => "IdleRead",
            Self::FirstCycle => "FirstCycle",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Confirm {
    /// Read `current_state` until it equals the value or the window closes.
    State { expected: i32, fault_on_miss: bool },
    /// Read the written endpoint back once and compare 32-bit patterns.
    Readback(Endpoint, WireValue),
    /// Wait for the next complete telemetry sample.
    NextSample,
}

#[derive(Clone, Copy, Debug)]
enum OpStep {
    SendWrite,
    AwaitWrite,
    SendConfirm,
    AwaitConfirm,
}

#[derive(Clone, Debug)]
struct Operation {
    ticket: Ticket,
    command: LinkCommand,
    write: RequestSpec,
    confirm: Confirm,
    step: OpStep,
    transmitted: bool,
    window: Duration,
    confirm_until: Option<Instant>,
    not_before: Option<Instant>,
    remaining: VecDeque<(RequestSpec, Confirm)>,
    completed_stages: usize,
}

impl Operation {
    /// Only a revoked first packet means no part of the command left the host.
    fn was_transmitted(&self, unsent_first: bool) -> bool {
        self.completed_stages > 0 || (self.transmitted && !unsent_first)
    }
}

struct UrgentLane {
    op: Operation,
    in_flight: Option<InFlight>,
}

struct AwaitingSample {
    op: Operation,
    after: Instant,
    until: Instant,
}

struct Cycle {
    started_at: Instant,
    next: usize,
    raw: RawTelemetry,
}

/// Identity reads, assigned by endpoint rather than by position.
#[derive(Clone, Debug, Default)]
struct IdentityReads {
    serial_number: Option<u64>,
    hardware: [Option<u8>; 3],
    firmware: [Option<u8>; 4],
    vbus_voltage: Option<f32>,
    armed_state: Option<i32>,
    current_limit_a: Option<f32>,
    deceleration_turns_per_s2: Option<f32>,
    torque: TorqueSettings,
}

impl IdentityReads {
    fn record(&mut self, endpoint: Endpoint, value: WireValue) -> Result<(), String> {
        match (endpoint, value) {
            (Endpoint::SerialNumber, WireValue::U64(v)) => self.serial_number = Some(v),
            (Endpoint::HwVersionMajor, WireValue::U8(v)) => self.hardware[0] = Some(v),
            (Endpoint::HwVersionMinor, WireValue::U8(v)) => self.hardware[1] = Some(v),
            (Endpoint::HwVersionVariant, WireValue::U8(v)) => self.hardware[2] = Some(v),
            (Endpoint::FwVersionMajor, WireValue::U8(v)) => self.firmware[0] = Some(v),
            (Endpoint::FwVersionMinor, WireValue::U8(v)) => self.firmware[1] = Some(v),
            (Endpoint::FwVersionRevision, WireValue::U8(v)) => self.firmware[2] = Some(v),
            (Endpoint::FwVersionUnreleased, WireValue::U8(v)) => self.firmware[3] = Some(v),
            (Endpoint::VbusVoltage, WireValue::F32(v)) => self.vbus_voltage = Some(v),
            (Endpoint::MotorArmedState, WireValue::I32(v)) => self.armed_state = Some(v),
            (Endpoint::CurrentLimit, WireValue::F32(v)) => self.current_limit_a = Some(v),
            (Endpoint::TrapDecelLimit, WireValue::F32(v)) => {
                self.deceleration_turns_per_s2 = Some(v)
            }
            (Endpoint::TrapVelLimit, WireValue::F32(v)) => {
                self.torque.trajectory_velocity_turns_s = v
            }
            (Endpoint::ControllerVelLimit, WireValue::F32(v)) => self.torque.velocity_turns_s = v,
            (Endpoint::CurrentModeVelLimit, WireValue::Bool(v)) => {
                self.torque.velocity_limiter_enabled = v
            }
            (Endpoint::VelGain, WireValue::F32(v)) => self.torque.velocity_gain = v,
            (Endpoint::TorqueConstant, WireValue::F32(v)) => self.torque.torque_constant = v,
            (Endpoint::MotorDirection, WireValue::I32(v)) => self.torque.motor_direction = v,
            (Endpoint::MotorType, WireValue::I32(v)) => self.torque.motor_type = v,
            (Endpoint::LoadEncoderAxis, WireValue::U8(v)) => self.torque.load_encoder_axis = v,
            (endpoint, value) => {
                return Err(format!("identity read {endpoint:?} returned {value:?}"));
            }
        }
        Ok(())
    }
}

/// One telemetry cycle's raw reads, assigned by endpoint rather than by
/// position, so reordering the read list cannot swap fields.
#[derive(Clone, Debug, Default)]
struct RawTelemetry {
    current_state: Option<i32>,
    axis_error: Option<i32>,
    motor_error: Option<i32>,
    encoder_error: Option<i32>,
    controller_error: Option<i32>,
    pos_estimate_turns: Option<f32>,
    vel_estimate_turns_s: Option<f32>,
    iq_measured: Option<f32>,
    iq_setpoint: Option<f32>,
    trajectory_done: Option<bool>,
    is_homed: Option<bool>,
    min_endstop: Option<bool>,
    motor_calibrated: Option<bool>,
    encoder_ready: Option<bool>,
    control_mode: Option<i32>,
    input_mode: Option<i32>,
}

impl RawTelemetry {
    /// Store one read. Non-finite measurements are rejected: a sample built
    /// from them could pass a readiness check it means nothing for.
    fn record(&mut self, endpoint: Endpoint, value: WireValue) -> Result<(), String> {
        let finite = |value: f32| {
            if value.is_finite() {
                Ok(Some(value))
            } else {
                Err(format!("telemetry {endpoint:?} was not finite ({value})"))
            }
        };
        match (endpoint, value) {
            (Endpoint::CurrentState, WireValue::I32(v)) => self.current_state = Some(v),
            (Endpoint::AxisError, WireValue::I32(v)) => self.axis_error = Some(v),
            (Endpoint::MotorError, WireValue::I32(v)) => self.motor_error = Some(v),
            (Endpoint::EncoderError, WireValue::I32(v)) => self.encoder_error = Some(v),
            (Endpoint::ControllerError, WireValue::I32(v)) => self.controller_error = Some(v),
            (Endpoint::PosEstimate, WireValue::F32(v)) => self.pos_estimate_turns = finite(v)?,
            (Endpoint::VelEstimate, WireValue::F32(v)) => self.vel_estimate_turns_s = finite(v)?,
            (Endpoint::IqMeasured, WireValue::F32(v)) => self.iq_measured = finite(v)?,
            (Endpoint::IqSetpoint, WireValue::F32(v)) => self.iq_setpoint = finite(v)?,
            (Endpoint::TrajectoryDone, WireValue::Bool(v)) => self.trajectory_done = Some(v),
            (Endpoint::IsHomed, WireValue::Bool(v)) => self.is_homed = Some(v),
            (Endpoint::MinEndstopState, WireValue::Bool(v)) => self.min_endstop = Some(v),
            (Endpoint::MotorIsCalibrated, WireValue::Bool(v)) => self.motor_calibrated = Some(v),
            (Endpoint::EncoderIsReady, WireValue::Bool(v)) => self.encoder_ready = Some(v),
            (Endpoint::ControlMode, WireValue::I32(v)) => self.control_mode = Some(v),
            (Endpoint::InputMode, WireValue::I32(v)) => self.input_mode = Some(v),
            (endpoint, value) => {
                return Err(format!("telemetry read {endpoint:?} returned {value:?}"));
            }
        }
        Ok(())
    }

    /// Convert a complete cycle to Sans units; `None` scale means uncommissioned.
    fn finish(&self, scale_mm_per_turn: Option<f32>) -> Result<TelemetryValues, String> {
        let missing = |name: &str| format!("telemetry cycle is missing {name}");
        let millimetres = |turns: Option<f32>, name: &str| -> Result<Option<f32>, String> {
            let turns = turns.ok_or_else(|| missing(name))?;
            match scale_mm_per_turn {
                None => Ok(None),
                Some(scale) => {
                    let value = turns * scale;
                    if value.is_finite() {
                        Ok(Some(value))
                    } else {
                        Err(format!("{name} converted to a non-finite value"))
                    }
                }
            }
        };
        Ok(TelemetryValues {
            axis_state: AxisState::from_raw(
                self.current_state.ok_or_else(|| missing("current_state"))?,
            ),
            axis_error: self.axis_error.ok_or_else(|| missing("error"))? as u32,
            motor_error: self.motor_error.ok_or_else(|| missing("motor.error"))? as u32,
            encoder_error: self.encoder_error.ok_or_else(|| missing("encoder.error"))? as u32,
            controller_error: self
                .controller_error
                .ok_or_else(|| missing("controller.error"))? as u32,
            position_mm: millimetres(self.pos_estimate_turns, "position")?,
            velocity_mm_s: millimetres(self.vel_estimate_turns_s, "velocity")?,
            iq_measured_a: self.iq_measured.ok_or_else(|| missing("Iq_measured"))?,
            iq_setpoint_a: self.iq_setpoint.ok_or_else(|| missing("Iq_setpoint"))?,
            trajectory_done: self
                .trajectory_done
                .ok_or_else(|| missing("trajectory_done"))?,
            is_homed: self.is_homed.ok_or_else(|| missing("is_homed"))?,
            min_endstop_pressed: self.min_endstop.ok_or_else(|| missing("endstop_state"))?,
            motor_calibrated: self
                .motor_calibrated
                .ok_or_else(|| missing("is_calibrated"))?,
            encoder_ready: self.encoder_ready.ok_or_else(|| missing("is_ready"))?,
            control_mode: self.control_mode.ok_or_else(|| missing("control_mode"))?,
            input_mode: self.input_mode.ok_or_else(|| missing("input_mode"))?,
        })
    }
}

struct Connection {
    epoch: u64,
    opened: bool,
    /// Capabilities and identity passed and idle was read back.
    idle_confirmed: bool,
    ended: bool,
    gate: Option<GateStep>,
    gate_until: Instant,
    blockers: Vec<String>,
    fault: Option<String>,
    trailer: Option<u16>,
    endpoints: Option<ResolvedEndpoints>,
    discovery: DiscoveryRecord,
    verified: bool,
    polling: bool,
    freshness_reference: Option<Instant>,
    ordinary: Option<(InFlight, OrdinaryOwner)>,
    active: Option<Operation>,
    queue: VecDeque<(Ticket, LinkCommand)>,
    urgent: Vec<UrgentLane>,
    awaiting_sample: Vec<AwaitingSample>,
    cycle: Option<Cycle>,
    next_cycle_at: Instant,
    latest: Option<TelemetrySample>,
}

impl Connection {
    fn usable(&self) -> bool {
        self.opened && !self.ended
    }
}

/// The deterministic Fibre link state machine for one lift axis.
pub struct LinkEngine {
    config: LinkConfig,
    sequences: Sequences,
    epoch: u64,
    connection: Option<Connection>,
    transmit_urgent: VecDeque<Transmit>,
    transmit_ordinary: VecDeque<Transmit>,
    events: VecDeque<LinkEvent>,
    unmatched_replies: u64,
    last_status: Option<LinkStatus>,
    /// The latest time any input carried.
    clock: Option<Instant>,
    last_count_publish: Option<Instant>,
    count_pending: bool,
    /// Original velocity settings survive a partial press and a reconnect.
    torque_restore: Option<TorqueSettings>,
}

impl LinkEngine {
    /// Create an engine for the life of the process. `sequence_seed` sets the
    /// random starting point of the sequence counter, which continues across epochs.
    pub fn new(config: LinkConfig, sequence_seed: u16) -> Self {
        Self {
            config,
            sequences: Sequences {
                counter: sequence_seed & SEQUENCE_MASK,
                pending: HashSet::new(),
                quarantined: HashSet::new(),
            },
            epoch: 0,
            connection: None,
            transmit_urgent: VecDeque::new(),
            transmit_ordinary: VecDeque::new(),
            events: VecDeque::new(),
            unmatched_replies: 0,
            last_status: None,
            clock: None,
            last_count_publish: None,
            count_pending: false,
            torque_restore: None,
        }
    }

    /// Start a connection attempt with a fresh epoch, ending any current one.
    pub fn begin_attempt(&mut self, now: Instant) -> u64 {
        self.clock = Some(now);
        self.end_epoch("connection ended for a new attempt");
        self.epoch += 1;
        self.connection = Some(Connection {
            epoch: self.epoch,
            opened: false,
            idle_confirmed: false,
            ended: false,
            gate: Some(GateStep::Opening),
            gate_until: now + self.config.gate_deadline,
            blockers: Vec::new(),
            fault: None,
            trailer: None,
            endpoints: None,
            discovery: DiscoveryRecord::default(),
            verified: false,
            polling: false,
            freshness_reference: None,
            ordinary: None,
            active: None,
            queue: VecDeque::new(),
            urgent: Vec::new(),
            awaiting_sample: Vec::new(),
            cycle: None,
            next_cycle_at: now,
            latest: None,
        });
        self.publish_status();
        self.epoch
    }

    /// The device could not be opened; the attempt is blocked with `reason`.
    pub fn open_failed(&mut self, now: Instant, reason: impl Into<String>) {
        self.expire(now);
        if let Some(connection) = self.connection.as_mut() {
            if !connection.opened && connection.gate.is_some() {
                connection.gate = None;
                connection.blockers.push(reason.into());
            }
        }
        self.publish_status();
    }

    /// The device opened and stale IN packets were discarded; start the gate.
    pub fn transport_opened(&mut self, now: Instant, usb_serial: &str) {
        // A gate that already ran out must not start its descriptor download.
        self.expire(now);
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if connection.opened || !matches!(connection.gate, Some(GateStep::Opening)) {
            return;
        }
        connection.opened = true;
        connection.discovery.usb_serial = Some(usb_serial.to_owned());
        let reported = u64::from_str_radix(usb_serial, 16).ok();
        if reported != Some(self.config.usb_serial) {
            let reason = format!(
                "USB serial {usb_serial} does not match profile odrive.usb_serial {}",
                self.config.usb_serial_text
            );
            self.fail_gate(Some(reason));
        } else {
            connection.gate = Some(GateStep::Descriptor { buffer: Vec::new() });
        }
        self.pump(now);
        self.publish_status();
    }

    /// The transport failed or the device went away; end the epoch.
    pub fn transport_lost(&mut self, now: Instant, reason: impl Into<String>) {
        self.expire(now);
        self.end_epoch(&reason.into());
        self.publish_status();
    }

    /// Handle one received packet.
    pub fn receive(&mut self, now: Instant, packet: &[u8]) {
        // Deadlines that passed before this packet arrived take effect first,
        // so a reply after its deadline completes nothing.
        self.expire(now);
        self.handle_packet(now, packet);
        self.pump(now);
        self.publish_status();
    }

    /// Accept a typed command. The result arrives later as an event.
    pub fn submit(
        &mut self,
        now: Instant,
        ticket: Ticket,
        command: LinkCommand,
        priority: Priority,
    ) {
        self.expire(now);
        log::debug!(
            "ODrive epoch {} command {command:?} submitted ({priority:?}, ticket {})",
            self.epoch,
            ticket.0
        );
        let usable = self.connection.as_ref().is_some_and(Connection::usable);
        if !usable {
            self.finish(
                ticket,
                command,
                CommandResult::Rejected {
                    reason: "no ODrive connection".into(),
                },
            );
            self.publish_status();
            return;
        }
        match priority {
            Priority::Urgent => match self.plan(now, command) {
                Err(reason) => self.finish(ticket, command, CommandResult::Rejected { reason }),
                Ok(mut stages) => {
                    let (write, confirm) = stages.pop_front().expect("nonempty plan");
                    if command == LinkCommand::Disarm {
                        // A disarm supersedes energizing writes still waiting to leave.
                        self.revoke_unsent_energizing();
                    }
                    self.retire_staged_commands();
                    let op = Operation {
                        ticket,
                        command,
                        write,
                        confirm,
                        step: OpStep::SendWrite,
                        transmitted: false,
                        window: self.config.urgent_deadline,
                        confirm_until: None,
                        not_before: None,
                        remaining: stages,
                        completed_stages: 0,
                    };
                    let connection = self.connection.as_mut().expect("usable connection");
                    connection.urgent.push(UrgentLane {
                        op,
                        in_flight: None,
                    });
                    let lane = connection.urgent.len() - 1;
                    self.advance_urgent(now, lane);
                    if self.connection.as_ref().is_some_and(|c| {
                        c.urgent
                            .iter()
                            .any(|lane| lane.op.ticket == ticket && lane.op.transmitted)
                    }) {
                        self.retire_queue();
                        self.revoke_ordinary_command(false);
                    }
                }
            },
            Priority::Ordinary => {
                if command == LinkCommand::Disarm {
                    self.retire_queue();
                    self.revoke_unsent_energizing();
                    self.retire_staged_commands();
                }
                let queue = &mut self.connection.as_mut().expect("usable connection").queue;
                if queue.len() < ORDINARY_QUEUE_CAPACITY {
                    queue.push_back((ticket, command));
                } else {
                    self.finish(ticket, command, CommandResult::Rejected {
                        reason: format!(
                            "ordinary command queue already holds {ORDINARY_QUEUE_CAPACITY} commands"
                        ),
                    });
                }
            }
        }
        self.pump(now);
        self.publish_status();
    }

    /// Process deadlines, freshness and the poll schedule at `now`.
    pub fn poll(&mut self, now: Instant) {
        self.expire(now);
        let lanes = self.connection.as_ref().map_or(0, |c| c.urgent.len());
        for lane in 0..lanes {
            self.advance_urgent(now, lane);
        }
        self.pump(now);
        self.publish_status();
    }

    /// The next packet to transmit; urgent packets first.
    pub fn take_transmit(&mut self) -> Option<Transmit> {
        self.transmit_urgent
            .pop_front()
            .or_else(|| self.transmit_ordinary.pop_front())
    }

    /// The next event.
    pub fn take_event(&mut self) -> Option<LinkEvent> {
        let event = self.events.pop_front()?;
        if let LinkEvent::CommandResult {
            ticket,
            epoch,
            command,
            result,
        } = &event
        {
            log_command_result(*ticket, *epoch, command, result);
        }
        Some(event)
    }

    /// The earliest time `poll` has work to do.
    pub fn next_wakeup(&self) -> Option<Instant> {
        let count_due = self
            .last_count_publish
            .filter(|_| self.count_pending)
            .map(|last| last + COUNT_PUBLISH_INTERVAL);
        self.connection_wakeup().into_iter().chain(count_due).min()
    }

    fn connection_wakeup(&self) -> Option<Instant> {
        let connection = self.connection.as_ref()?;
        if connection.ended {
            return None;
        }
        let mut times = Vec::new();
        if connection.gate.is_some() {
            times.push(connection.gate_until);
        }
        if let Some((in_flight, _)) = &connection.ordinary {
            times.push(in_flight.deadline);
        }
        for lane in &connection.urgent {
            times.extend(lane.in_flight.as_ref().map(|in_flight| in_flight.deadline));
            times.extend(lane.op.not_before);
        }
        times.extend(
            connection
                .awaiting_sample
                .iter()
                .map(|waiting| waiting.until),
        );
        times.extend(connection.active.as_ref().and_then(|op| op.not_before));
        if let Some(GateStep::IdleRead { not_before }) = connection.gate {
            times.push(not_before);
        }
        if connection.polling && connection.ordinary.is_none() && connection.cycle.is_none() {
            times.push(connection.next_cycle_at);
        }
        if let Some(reference) = self.freshness_reference(connection) {
            times.push(reference + self.config.max_age + Duration::from_millis(1));
        }
        times.into_iter().min()
    }

    /// Current link status.
    pub fn status(&self) -> LinkStatus {
        let Some(connection) = self.connection.as_ref() else {
            return LinkStatus {
                epoch: 0,
                phase: LinkPhase::Disconnected,
                blockers: vec!["no connection attempt yet".into()],
                discovery: None,
                unmatched_replies: self.unmatched_replies,
            };
        };
        let phase = if connection.ended {
            LinkPhase::Disconnected
        } else if connection.gate.is_some() {
            LinkPhase::Connecting
        } else if connection.verified && connection.fault.is_none() {
            LinkPhase::Verified
        } else if connection.verified {
            LinkPhase::Faulted
        } else {
            LinkPhase::Blocked
        };
        let mut blockers = connection.blockers.clone();
        if let Some(fault) = &connection.fault {
            blockers.push(format!("link fault: {fault}"));
        }
        LinkStatus {
            epoch: connection.epoch,
            phase,
            blockers,
            discovery: connection.opened.then(|| connection.discovery.clone()),
            unmatched_replies: self.unmatched_replies,
        }
    }

    /// The latest current-epoch sample, or `None` if there is none or it is
    /// older than the profile allows. A stale sample latches a link fault.
    pub fn fresh_sample(&mut self, now: Instant) -> Option<TelemetrySample> {
        self.clock = Some(now);
        let sample = self.fresh_sample_inner(now);
        self.publish_status();
        sample
    }

    fn fresh_sample_inner(&mut self, now: Instant) -> Option<TelemetrySample> {
        let connection = self.connection.as_ref()?;
        if connection.ended {
            return None;
        }
        let sample = connection.latest.clone()?;
        if sample.fresh_values(now).is_none() {
            self.latch_fault(format!(
                "telemetry is older than {} ms",
                self.config.max_age.as_millis()
            ));
            return None;
        }
        Some(sample)
    }

    // ----- epochs -------------------------------------------------------------

    fn end_epoch(&mut self, reason: &str) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if connection.ended {
            return;
        }
        connection.ended = true;
        connection.gate = None;
        connection.blockers = vec![reason.to_owned()];
        let epoch = connection.epoch;
        connection.cycle = None;
        connection.polling = false;
        let ordinary = connection.ordinary.take().map(|(in_flight, _)| in_flight);
        let active = connection.active.take();
        let queued = std::mem::take(&mut connection.queue);
        let urgent = std::mem::take(&mut connection.urgent);
        let awaiting = std::mem::take(&mut connection.awaiting_sample);

        let mut results = Vec::new();
        // A command counts as transmitted unless its only packet never left.
        let unsent_first = ordinary.is_some_and(|in_flight| {
            self.settle_unanswered(&in_flight) && in_flight.is_first_packet()
        });
        if let Some(op) = active {
            results.push((op.ticket, op.command, op.was_transmitted(unsent_first)));
        }
        results.extend(
            queued
                .into_iter()
                .map(|(ticket, command)| (ticket, command, false)),
        );
        for lane in urgent {
            let unsent_first = lane.in_flight.is_some_and(|in_flight| {
                self.settle_unanswered(&in_flight) && in_flight.is_first_packet()
            });
            results.push((
                lane.op.ticket,
                lane.op.command,
                lane.op.was_transmitted(unsent_first),
            ));
        }
        results.extend(
            awaiting
                .into_iter()
                .map(|waiting| (waiting.op.ticket, waiting.op.command, true)),
        );
        self.transmit_urgent
            .retain(|transmit| transmit.epoch != epoch);
        self.transmit_ordinary
            .retain(|transmit| transmit.epoch != epoch);
        for (ticket, command, transmitted) in results {
            self.events.push_back(LinkEvent::CommandResult {
                ticket,
                epoch,
                command,
                result: CommandResult::Retired { transmitted },
            });
        }
    }

    // ----- faults and retirement ---------------------------------------------

    fn latch_fault(&mut self, reason: String) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if connection.fault.is_none() {
            log::error!("ODrive epoch {} link fault: {reason}", connection.epoch);
            connection.fault = Some(reason);
        }
        self.retire_queue();
        self.revoke_unsent_energizing();
        self.retire_staged_commands();
    }

    fn retire_queue(&mut self) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let epoch = connection.epoch;
        let retired: Vec<_> = connection.queue.drain(..).collect();
        for (ticket, command) in retired {
            self.events.push_back(LinkEvent::CommandResult {
                ticket,
                epoch,
                command,
                result: CommandResult::Retired { transmitted: false },
            });
        }
    }

    /// Settle a request that will get no reply. A number that never left the
    /// host is handed out again; one that did is quarantined for the process.
    /// True when the request never left.
    fn settle_unanswered(&mut self, in_flight: &InFlight) -> bool {
        let unsent = in_flight.token.revoke();
        if unsent {
            self.sequences.complete(in_flight.sequence);
        } else {
            self.sequences.quarantine(in_flight.sequence);
        }
        unsent
    }

    fn finish(&mut self, ticket: Ticket, command: LinkCommand, result: CommandResult) {
        self.events.push_back(LinkEvent::CommandResult {
            ticket,
            epoch: self.epoch,
            command,
            result,
        });
    }

    fn fail_gate(&mut self, reason: Option<String>) {
        if let Some(connection) = self.connection.as_mut() {
            if connection.gate.take().is_some() {
                if let Some(reason) = reason {
                    connection.blockers.push(reason);
                }
                if connection.polling {
                    connection.freshness_reference = Some(connection.next_cycle_at);
                }
            }
        }
    }

    // ----- sending ------------------------------------------------------------

    fn send(&mut self, now: Instant, spec: RequestSpec, urgent: bool) -> Option<InFlight> {
        let connection = self.connection.as_ref()?;
        // Compound plans can outlive the sample used at acceptance. A link
        // fault also blocks their later stages, before the consumer sees it.
        if connection.fault.is_some() && is_energizing(spec) {
            return None;
        }
        let epoch = connection.epoch;
        let Some(sequence) = self.sequences.allocate() else {
            self.latch_fault(
                "all 16384 Fibre request sequence numbers are pending or quarantined".into(),
            );
            return None;
        };
        let packet = if let RequestSpec::Chunk(offset) = spec {
            encode_descriptor_read(sequence, offset)
        } else {
            let connection = self.connection.as_ref()?;
            let (Some(endpoints), Some(trailer)) =
                (connection.endpoints.as_ref(), connection.trailer)
            else {
                self.sequences.complete(sequence);
                return None;
            };
            match spec {
                RequestSpec::Read(endpoint) => encode_request(
                    sequence,
                    endpoints.id(endpoint),
                    value_type(endpoint).size() as u16,
                    &[],
                    trailer,
                ),
                RequestSpec::Write(endpoint, value) => encode_request(
                    sequence,
                    endpoints.id(endpoint),
                    0,
                    &value.encode(),
                    trailer,
                ),
                RequestSpec::Call(endpoint) => {
                    encode_request(sequence, endpoints.id(endpoint), 0, &[], trailer)
                }
                RequestSpec::Chunk(_) => unreachable!(),
            }
        };
        let lane = if urgent { "urgent" } else { "ordinary" };
        match spec {
            RequestSpec::Write(endpoint, value) => log::debug!(
                "ODrive epoch {epoch} sequence {sequence} queued write {endpoint:?} = {value:?} ({lane})"
            ),
            RequestSpec::Call(endpoint) => {
                log::debug!("ODrive epoch {epoch} sequence {sequence} queued call {endpoint:?} ({lane})")
            }
            RequestSpec::Read(_) | RequestSpec::Chunk(_) => log::trace!(
                "ODrive epoch {epoch} sequence {sequence} queued {} ({lane})",
                spec.label()
            ),
        }
        let deadline = now
            + if urgent {
                self.config.urgent_deadline
            } else {
                self.config.request_deadline
            };
        // An energizing write is valid only while its accepting sample is fresh.
        let energizing = is_energizing(spec);
        let valid_until = match self.connection.as_ref().and_then(|c| c.latest.as_ref()) {
            Some(sample) if energizing => deadline.min(sample.taken_at + self.config.max_age),
            None if energizing => now,
            _ => deadline,
        };
        let token = DispatchToken::new();
        let transmit = Transmit {
            epoch,
            urgent,
            packet,
            valid_until,
            token: token.clone(),
        };
        if urgent {
            self.transmit_urgent.push_back(transmit);
        } else {
            self.transmit_ordinary.push_back(transmit);
        }
        Some(InFlight {
            sequence,
            spec,
            deadline,
            token,
        })
    }

    fn send_ordinary(&mut self, now: Instant, spec: RequestSpec, owner: OrdinaryOwner) -> bool {
        let Some(in_flight) = self.send(now, spec, false) else {
            return false;
        };
        self.connection
            .as_mut()
            .expect("send needs a connection")
            .ordinary = Some((in_flight, owner));
        true
    }

    /// Fill the ordinary slot: gate, then a waiting command, then telemetry.
    fn pump(&mut self, now: Instant) {
        loop {
            let Some(connection) = self.connection.as_ref() else {
                return;
            };
            if !connection.usable() || connection.ordinary.is_some() {
                return;
            }
            if let Some(step) = connection.gate.as_ref() {
                if !matches!(step, GateStep::FirstCycle) {
                    if matches!(step, GateStep::IdleRead { not_before } if now < *not_before) {
                        return;
                    }
                    if let Some(spec) = self.gate_request(step) {
                        self.send_ordinary(now, spec, OrdinaryOwner::Gate);
                    }
                    return;
                }
            }
            let connection = self.connection.as_mut().expect("checked above");
            if let Some(op) = connection.active.clone() {
                // While a confirmation waits to re-read, telemetry may use the
                // slot so freshness is maintained; queued commands still wait.
                let telemetry_due = op.completed_stages > 0
                    && matches!(op.step, OpStep::SendWrite)
                    && (connection.cycle.is_some() || now >= connection.next_cycle_at);
                if !telemetry_due && !op.not_before.is_some_and(|not_before| now < not_before) {
                    if let Some(spec) = self.op_request(&op) {
                        if self.send_ordinary(now, spec, OrdinaryOwner::Command) {
                            let active = self.connection.as_mut().and_then(|c| c.active.as_mut());
                            let active = active.expect("active");
                            active.transmitted = true;
                            advance_after_send(active, now);
                        }
                    }
                    return;
                }
            } else if connection.gate.is_none()
                || matches!(connection.gate, Some(GateStep::FirstCycle))
            {
                if let Some((ticket, command)) = connection.queue.pop_front() {
                    match self.plan(now, command) {
                        Err(reason) => {
                            self.finish(ticket, command, CommandResult::Rejected { reason });
                        }
                        Ok(mut stages) => {
                            let (write, confirm) = stages.pop_front().expect("nonempty plan");
                            let window = self.config.request_deadline;
                            self.connection.as_mut().expect("connection").active =
                                Some(Operation {
                                    ticket,
                                    command,
                                    write,
                                    confirm,
                                    step: OpStep::SendWrite,
                                    transmitted: false,
                                    window,
                                    confirm_until: None,
                                    not_before: None,
                                    remaining: stages,
                                    completed_stages: 0,
                                });
                        }
                    }
                    continue;
                }
            }
            let connection = self.connection.as_ref().expect("connection");
            if !connection.polling {
                return;
            }
            let index = match &connection.cycle {
                Some(cycle) => cycle.next,
                None if now >= connection.next_cycle_at => {
                    self.connection.as_mut().expect("connection").cycle = Some(Cycle {
                        started_at: now,
                        next: 0,
                        raw: RawTelemetry::default(),
                    });
                    0
                }
                None => return,
            };
            self.send_ordinary(
                now,
                RequestSpec::Read(TELEMETRY_READS[index]),
                OrdinaryOwner::Telemetry,
            );
            return;
        }
    }

    fn gate_request(&self, step: &GateStep) -> Option<RequestSpec> {
        Some(match step {
            GateStep::Opening | GateStep::FirstCycle => return None,
            GateStep::Descriptor { buffer } => RequestSpec::Chunk(buffer.len() as u32),
            GateStep::Identity { next, .. } => RequestSpec::Read(IDENTITY_READS[*next]),
            GateStep::IdleWrite => {
                RequestSpec::Write(Endpoint::RequestedState, WireValue::I32(AXIS_STATE_IDLE))
            }
            GateStep::IdleRead { .. } => RequestSpec::Read(Endpoint::CurrentState),
        })
    }

    fn op_request(&self, op: &Operation) -> Option<RequestSpec> {
        match op.step {
            OpStep::SendWrite => Some(op.write),
            OpStep::SendConfirm => Some(match op.confirm {
                Confirm::State { .. } => RequestSpec::Read(Endpoint::CurrentState),
                Confirm::Readback(endpoint, _) => RequestSpec::Read(endpoint),
                Confirm::NextSample => return None,
            }),
            OpStep::AwaitWrite | OpStep::AwaitConfirm => None,
        }
    }

    fn advance_urgent(&mut self, now: Instant, lane: usize) {
        let Some(connection) = self.connection.as_ref() else {
            return;
        };
        let Some(entry) = connection.urgent.get(lane) else {
            return;
        };
        if entry.in_flight.is_some() {
            return;
        }
        let op = entry.op.clone();
        if op.not_before.is_some_and(|not_before| now < not_before) {
            return;
        }
        let Some(spec) = self.op_request(&op) else {
            return;
        };
        if let Some(in_flight) = self.send(now, spec, true) {
            if let Some(entry) = self
                .connection
                .as_mut()
                .and_then(|connection| connection.urgent.get_mut(lane))
            {
                entry.in_flight = Some(in_flight);
                entry.op.transmitted = true;
                advance_after_send(&mut entry.op, now);
            }
        }
    }

    // ----- command acceptance --------------------------------------------------

    /// Check acceptance where the write happens and plan the wire action.
    fn plan(
        &mut self,
        now: Instant,
        command: LinkCommand,
    ) -> Result<VecDeque<(RequestSpec, Confirm)>, String> {
        let resolved = self.connection.as_ref().is_some_and(|connection| {
            connection.endpoints.is_some() && connection.trailer.is_some()
        });
        if !resolved {
            return Err("ODrive endpoints are not resolved on this connection".into());
        }
        let state_write =
            |state| RequestSpec::Write(Endpoint::RequestedState, WireValue::I32(state));
        let single = match command {
            LinkCommand::Disarm => Ok::<_, String>((
                state_write(AXIS_STATE_IDLE),
                Confirm::State {
                    expected: AXIS_STATE_IDLE,
                    fault_on_miss: true,
                },
            )),
            LinkCommand::ClearErrors => {
                // Only a board whose identity and capabilities passed and whose
                // axis read back idle in this connection; Disarm alone needs less.
                if !self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| connection.idle_confirmed)
                {
                    return Err(
                        "clear errors needs a compatible board whose axis read back idle on this connection"
                            .into(),
                    );
                }
                Ok((
                    RequestSpec::Call(Endpoint::ClearErrors),
                    Confirm::NextSample,
                ))
            }
            LinkCommand::Arm => {
                let values = self.ready_to_energize(now)?;
                require_error_words_zero(&values)?;
                Ok((
                    state_write(AXIS_STATE_CLOSED_LOOP_CONTROL),
                    Confirm::State {
                        expected: AXIS_STATE_CLOSED_LOOP_CONTROL,
                        fault_on_miss: false,
                    },
                ))
            }
            LinkCommand::Home => {
                let values = self.ready_to_energize(now)?;
                if values.motor_error != 0
                    || values.encoder_error != 0
                    || values.controller_error != 0
                {
                    return Err(format!(
                        "error words are not zero: motor 0x{:x}, encoder 0x{:x}, controller 0x{:x}",
                        values.motor_error, values.encoder_error, values.controller_error
                    ));
                }
                let only_endstop = values.axis_error == AXIS_ERROR_MIN_ENDSTOP_PRESSED
                    && values.min_endstop_pressed;
                if values.axis_error != 0 && !only_endstop {
                    return Err(format!(
                        "axis error 0x{:x} is not zero or only the minimum-endstop bit with the endstop pressed",
                        values.axis_error
                    ));
                }
                Ok((
                    state_write(AXIS_STATE_HOMING),
                    Confirm::State {
                        expected: AXIS_STATE_HOMING,
                        fault_on_miss: false,
                    },
                ))
            }
            LinkCommand::SetCurrentLimit { amps } => {
                if self.config.lift_axis.is_none() {
                    return Err("the lift axis is uncommissioned".into());
                }
                if !(amps.is_finite() && amps > 0.0) {
                    return Err(format!("current limit {amps} A is not positive and finite"));
                }
                let connection = self.connection.as_ref().expect("checked by caller");
                if let Some(fault) = &connection.fault {
                    return Err(format!("link fault is latched: {fault}"));
                }
                if !connection.verified {
                    return Err("the link is not verified on this connection".into());
                }
                let amps = WireValue::F32(amps);
                Ok((
                    RequestSpec::Write(Endpoint::CurrentLimit, amps),
                    Confirm::Readback(Endpoint::CurrentLimit, amps),
                ))
            }
            LinkCommand::BeginTorquePress {
                amps,
                velocity_mm_s,
            } => {
                let values = self.ready_to_energize(now)?;
                require_error_words_zero(&values)?;
                let (sign, scale) = self
                    .config
                    .direction_sign()
                    .ok_or("lift axis is uncommissioned")?;
                let native = self
                    .connection
                    .as_ref()
                    .expect("connection")
                    .discovery
                    .torque
                    .clone();
                let speed = velocity_mm_s / scale;
                native.check(self.config.axis, amps, speed)?;
                let max_current = self.connection.as_ref().unwrap().discovery.current_limit_a;
                if !max_current.is_some_and(|limit| amps <= limit) {
                    return Err("Touchdown current exceeds the board current limit".into());
                }
                if values.axis_state != AxisState::ClosedLoopControl
                    || values.control_mode != CONTROL_MODE_POSITION_CONTROL
                    || values.input_mode != INPUT_MODE_TRAP_TRAJ
                {
                    return Err("Touchdown needs closed-loop position control".into());
                }
                let position = values
                    .position_mm
                    .ok_or("Touchdown needs a fresh position")?;
                if values.velocity_mm_s.is_none_or(|v| {
                    v.abs()
                        > self
                            .config
                            .lift_axis
                            .as_ref()
                            .unwrap()
                            .stationary_velocity_mm_s
                }) {
                    return Err("Touchdown entry needs a stationary axis".into());
                }
                let mut stages = VecDeque::new();
                stages.push_back(write_stage(
                    Endpoint::InputPos,
                    WireValue::F32(sign * position / scale),
                ));
                stages.push_back(write_stage(Endpoint::InputVel, WireValue::F32(0.0)));
                stages.push_back(write_stage(Endpoint::InputTorque, WireValue::F32(0.0)));
                stages.push_back(write_stage(
                    Endpoint::ControllerVelLimit,
                    WireValue::F32(speed),
                ));
                stages.push_back(write_stage(
                    Endpoint::CurrentModeVelLimit,
                    WireValue::Bool(true),
                ));
                stages.push_back(write_stage(
                    Endpoint::InputMode,
                    WireValue::I32(INPUT_MODE_PASSTHROUGH),
                ));
                stages.push_back(write_stage(
                    Endpoint::ControlMode,
                    WireValue::I32(CONTROL_MODE_TORQUE_CONTROL),
                ));
                stages.push_back(write_stage(
                    Endpoint::InputTorque,
                    WireValue::F32(-sign * amps * native.torque_constant),
                ));
                self.torque_restore.get_or_insert(native);
                return Ok(stages);
            }
            LinkCommand::RestoreLimits { current_limit_a } => {
                if self.config.lift_axis.is_none() {
                    return Err("the lift axis is uncommissioned".into());
                }
                let connection = self.connection.as_ref().expect("checked by caller");
                if let Some(fault) = &connection.fault {
                    return Err(format!("link fault is latched: {fault}"));
                }
                if !connection.verified {
                    return Err("the link is not verified on this connection".into());
                }
                let values = self
                    .fresh_sample_inner(now)
                    .ok_or("restoring limits needs a fresh sample")?
                    .values;
                if values.axis_state != AxisState::Idle
                    && values.control_mode != CONTROL_MODE_POSITION_CONTROL
                {
                    return Err("restoring limits needs an idle axis or position control".into());
                }
                let mut stages = VecDeque::new();
                self.push_torque_restore(&mut stages);
                if let Some(amps) = current_limit_a {
                    if !(amps.is_finite() && amps > 0.0) {
                        return Err(format!("current limit {amps} A is not positive and finite"));
                    }
                    stages.push_back(write_stage(Endpoint::CurrentLimit, WireValue::F32(amps)));
                }
                if stages.is_empty() {
                    return Err("no changed limit to restore".into());
                }
                return Ok(stages);
            }
            LinkCommand::MoveAbsolute { position_mm } => {
                let Some(lift_axis) = self.config.lift_axis.clone() else {
                    return Err("the lift axis is uncommissioned".into());
                };
                if !position_mm.is_finite() {
                    return Err(format!("move target {position_mm} mm is not finite"));
                }
                if position_mm < lift_axis.travel_minimum_mm
                    || position_mm > lift_axis.travel_maximum_mm
                {
                    return Err(format!(
                        "move target {position_mm} mm is outside commissioned travel {} to {} mm",
                        lift_axis.travel_minimum_mm, lift_axis.travel_maximum_mm
                    ));
                }
                let values = self.ready_to_energize(now)?;
                require_error_words_zero(&values)?;
                if values.axis_state != AxisState::ClosedLoopControl
                    || !((values.control_mode == CONTROL_MODE_POSITION_CONTROL
                        && values.input_mode == INPUT_MODE_TRAP_TRAJ)
                        || self.torque_restore.is_some()
                        || (values.control_mode == CONTROL_MODE_TORQUE_CONTROL
                            && values.input_mode == INPUT_MODE_PASSTHROUGH))
                {
                    return Err(format!(
                        "move needs closed-loop control, control mode {CONTROL_MODE_POSITION_CONTROL} and input mode {INPUT_MODE_TRAP_TRAJ}; observed state {:?}, control mode {}, input mode {}",
                        values.axis_state, values.control_mode, values.input_mode
                    ));
                }
                let (sign, mm_per_turn) = self.config.direction_sign().expect("commissioned");
                let native = sign * position_mm / mm_per_turn;
                if !native.is_finite() {
                    return Err(format!(
                        "move target {position_mm} mm converts to a non-finite {native} turns"
                    ));
                }
                let turns = WireValue::F32(native);
                Ok((
                    RequestSpec::Write(Endpoint::InputPos, turns),
                    Confirm::Readback(Endpoint::InputPos, turns),
                ))
            }
        }?;
        let mut stages = if matches!(
            command,
            LinkCommand::Arm | LinkCommand::Home | LinkCommand::MoveAbsolute { .. }
        ) {
            self.position_mode_stages(now)?
        } else {
            VecDeque::new()
        };
        stages.push_back(single);
        Ok(stages)
    }

    /// Recover position mode from either our press or externally selected modes.
    fn position_mode_stages(
        &mut self,
        now: Instant,
    ) -> Result<VecDeque<(RequestSpec, Confirm)>, String> {
        let normalize = self.torque_restore.is_some()
            || self.fresh_sample_inner(now).is_some_and(|s| {
                s.values.control_mode != CONTROL_MODE_POSITION_CONTROL
                    || s.values.input_mode != INPUT_MODE_TRAP_TRAJ
            });
        let mut stages = VecDeque::new();
        if normalize {
            let values = self.ready_to_energize(now)?;
            let (sign, scale) = self
                .config
                .direction_sign()
                .ok_or("lift axis is uncommissioned")?;
            stages.push_back(write_stage(Endpoint::InputVel, WireValue::F32(0.0)));
            if values.axis_state != AxisState::Idle {
                let position = values
                    .position_mm
                    .ok_or("mode recovery needs a fresh position")?;
                let axis = self.config.lift_axis.as_ref().unwrap();
                if position < axis.travel_minimum_mm || position > axis.travel_maximum_mm {
                    return Err("mode recovery position is outside travel".into());
                }
                stages.push_back(write_stage(
                    Endpoint::InputPos,
                    WireValue::F32(sign * position / scale),
                ));
            }
            // While armed, take over the sampled position before removing
            // pressing torque. Idle closed-loop entry seeds from the encoder
            // in fw-v0.5.1 axis.cpp::run_closed_loop_control_loop.
            stages.push_back(write_stage(
                Endpoint::ControlMode,
                WireValue::I32(CONTROL_MODE_POSITION_CONTROL),
            ));
            stages.push_back(write_stage(Endpoint::InputTorque, WireValue::F32(0.0)));
            stages.push_back(write_stage(
                Endpoint::InputMode,
                WireValue::I32(INPUT_MODE_TRAP_TRAJ),
            ));
            self.push_torque_restore(&mut stages);
        }
        Ok(stages)
    }

    /// Append the writes that give back the velocity limit and limiter a
    /// torque press changed, if one did.
    fn push_torque_restore(&self, stages: &mut VecDeque<(RequestSpec, Confirm)>) {
        if let Some(original) = &self.torque_restore {
            stages.push_back(write_stage(
                Endpoint::ControllerVelLimit,
                WireValue::F32(original.velocity_turns_s),
            ));
            stages.push_back(write_stage(
                Endpoint::CurrentModeVelLimit,
                WireValue::Bool(original.velocity_limiter_enabled),
            ));
        }
    }

    fn ready_to_energize(&mut self, now: Instant) -> Result<TelemetryValues, String> {
        let connection = self.connection.as_ref().expect("checked by caller");
        if let Some(fault) = &connection.fault {
            return Err(format!("link fault is latched: {fault}"));
        }
        if !connection.verified {
            return Err("the link is not verified on this connection".into());
        }
        let sample = self
            .fresh_sample_inner(now)
            .ok_or_else(|| "no fresh telemetry sample".to_string())?;
        let values = sample.values;
        if !values.motor_calibrated || !values.encoder_ready {
            return Err(format!(
                "motor calibrated {} and encoder ready {} must both be true",
                values.motor_calibrated, values.encoder_ready
            ));
        }
        Ok(values)
    }

    // ----- receiving ----------------------------------------------------------

    fn handle_packet(&mut self, now: Instant, packet: &[u8]) {
        let Some((sequence, payload)) = decode_reply(packet) else {
            self.note_unmatched("a packet without the reply bit");
            return;
        };
        let Some(connection) = self.connection.as_mut() else {
            self.note_unmatched("a reply before any connection");
            return;
        };
        if connection.ended {
            self.note_unmatched("a reply after its connection ended");
            return;
        }
        let never_sent = connection
            .ordinary
            .as_ref()
            .map(|(in_flight, _)| in_flight)
            .into_iter()
            .chain(
                connection
                    .urgent
                    .iter()
                    .filter_map(|lane| lane.in_flight.as_ref()),
            )
            .any(|in_flight| in_flight.sequence == sequence && !in_flight.token.was_sent());
        if never_sent {
            // A request still waiting for the writer cannot have been answered.
            self.note_unmatched("a reply to a request that was never sent");
            return;
        }
        if connection
            .ordinary
            .as_ref()
            .is_some_and(|(in_flight, _)| in_flight.sequence == sequence)
        {
            let (in_flight, owner) = connection.ordinary.take().expect("checked");
            match validate(&in_flight, payload) {
                Ok(reply) => {
                    self.sequences.complete(sequence);
                    self.on_ordinary_reply(now, owner, in_flight.spec, reply);
                }
                Err(reason) => {
                    self.sequences.quarantine(sequence);
                    self.latch_fault(reason.clone());
                    self.fail_ordinary(now, owner, reason);
                }
            }
            return;
        }
        if let Some(lane) = connection.urgent.iter().position(|lane| {
            lane.in_flight
                .as_ref()
                .is_some_and(|in_flight| in_flight.sequence == sequence)
        }) {
            let in_flight = connection.urgent[lane].in_flight.take().expect("checked");
            match validate(&in_flight, payload) {
                Ok(reply) => {
                    self.sequences.complete(sequence);
                    self.on_urgent_reply(now, lane, reply);
                }
                Err(reason) => {
                    self.sequences.quarantine(sequence);
                    let lane = self
                        .connection
                        .as_mut()
                        .expect("connection")
                        .urgent
                        .remove(lane);
                    self.latch_fault(reason.clone());
                    self.finish(
                        lane.op.ticket,
                        lane.op.command,
                        CommandResult::OutcomeUnknown { reason },
                    );
                }
            }
            return;
        }
        self.note_unmatched("a reply matching no pending Fibre request sequence number");
    }

    /// Count an ignored reply and log it without flooding the log.
    fn note_unmatched(&mut self, what: &str) {
        self.unmatched_replies += 1;
        let count = self.unmatched_replies;
        if count <= 8 || count.is_power_of_two() {
            log::warn!("ODrive link ignored {what} ({count} ignored so far)");
        }
    }

    /// The runner dropped a packet that arrived from an ended connection's reader.
    pub fn stale_packet_dropped(&mut self, now: Instant) {
        self.clock = Some(now);
        self.note_unmatched("a packet from an ended connection");
        self.publish_status();
    }

    /// Urgent commands and link faults retire the remainder of staged plans.
    fn retire_staged_commands(&mut self) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let staged = connection
            .active
            .as_ref()
            .is_some_and(|op| op.completed_stages > 0 || !op.remaining.is_empty());
        let mut retired = Vec::new();
        if staged {
            let pending = if connection
                .ordinary
                .as_ref()
                .is_some_and(|(_, owner)| *owner == OrdinaryOwner::Command)
            {
                connection.ordinary.take().map(|(pending, _)| pending)
            } else {
                None
            };
            retired.push((connection.active.take().unwrap(), pending));
        }
        let mut i = 0;
        while i < connection.urgent.len() {
            let op = &connection.urgent[i].op;
            if op.completed_stages > 0 || !op.remaining.is_empty() {
                let lane = connection.urgent.remove(i);
                retired.push((lane.op, lane.in_flight));
            } else {
                i += 1;
            }
        }
        for (op, pending) in retired {
            let unsent = pending
                .as_ref()
                .is_some_and(|p| self.settle_unanswered(p) && p.is_first_packet());
            self.finish(
                op.ticket,
                op.command,
                CommandResult::Retired {
                    transmitted: op.was_transmitted(unsent),
                },
            );
        }
    }

    /// Revoke every energizing write (Arm, Home, Move) that has not left the
    /// host, in the ordinary slot and in every urgent lane, retiring each
    /// command as not transmitted. Packets already sent keep their outcome, and
    /// disarm, clear-errors and read packets are untouched, so a new disarm
    /// stays possible. Used on link faults and when a disarm is accepted.
    fn revoke_unsent_energizing(&mut self) {
        self.revoke_ordinary_command(true);
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let mut revoked = Vec::new();
        let mut index = 0;
        while index < connection.urgent.len() {
            let unsent = connection.urgent[index]
                .in_flight
                .as_ref()
                .is_some_and(|in_flight| in_flight.is_energizing() && in_flight.token.revoke());
            if unsent {
                revoked.push(connection.urgent.remove(index));
            } else {
                index += 1;
            }
        }
        for lane in revoked {
            self.settle_unanswered(&lane.in_flight.expect("checked"));
            self.finish(
                lane.op.ticket,
                lane.op.command,
                CommandResult::Retired {
                    transmitted: lane.op.was_transmitted(true),
                },
            );
        }
    }

    /// Revoke the ordinary command packet in flight if it has not left the
    /// host (only an energizing one when `energizing_only`), retiring its
    /// command with the exact transmitted flag.
    fn revoke_ordinary_command(&mut self, energizing_only: bool) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let unsent = connection
            .ordinary
            .as_ref()
            .is_some_and(|(in_flight, owner)| {
                *owner == OrdinaryOwner::Command
                    && (!energizing_only || in_flight.is_energizing())
                    && in_flight.token.revoke()
            });
        if !unsent {
            return;
        }
        let (in_flight, _) = connection.ordinary.take().expect("checked");
        self.settle_unanswered(&in_flight);
        if let Some(op) = self.connection.as_mut().and_then(|c| c.active.take()) {
            self.finish(
                op.ticket,
                op.command,
                CommandResult::Retired {
                    transmitted: op.was_transmitted(in_flight.is_first_packet()),
                },
            );
        }
    }

    fn on_ordinary_reply(
        &mut self,
        now: Instant,
        owner: OrdinaryOwner,
        spec: RequestSpec,
        reply: Reply,
    ) {
        match owner {
            OrdinaryOwner::Gate => self.on_gate_reply(now, reply),
            OrdinaryOwner::Telemetry => match spec {
                RequestSpec::Read(endpoint) => self.on_telemetry_reply(now, endpoint, reply),
                other => self.drop_cycle(now, now, format!("telemetry slot sent {other:?}")),
            },
            OrdinaryOwner::Command => {
                let Some(mut op) = self.connection.as_mut().and_then(|c| c.active.take()) else {
                    return;
                };
                match self.on_op_reply(now, &mut op, reply) {
                    OpOutcome::Done(result) => self.finish(op.ticket, op.command, result),
                    OpOutcome::Continue => {
                        if let Some(connection) = self.connection.as_mut() {
                            connection.active = Some(op);
                        }
                    }
                    OpOutcome::AwaitSample => self.await_sample(now, op),
                }
            }
        }
    }

    fn on_urgent_reply(&mut self, now: Instant, lane: usize, reply: Reply) {
        let Some(mut op) = self
            .connection
            .as_ref()
            .and_then(|connection| connection.urgent.get(lane))
            .map(|lane| lane.op.clone())
        else {
            return;
        };
        let outcome = self.on_op_reply(now, &mut op, reply);
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        match outcome {
            OpOutcome::Continue => {
                connection.urgent[lane].op = op;
                self.advance_urgent(now, lane);
            }
            OpOutcome::Done(result) => {
                connection.urgent.remove(lane);
                self.finish(op.ticket, op.command, result);
            }
            OpOutcome::AwaitSample => {
                connection.urgent.remove(lane);
                self.await_sample(now, op);
            }
        }
    }

    /// Wait for the first sample started after `now` to confirm `op`.
    ///
    /// The urgent deadline bounds dispatch, not confirmation: an urgent clear
    /// waits up to one poll interval plus the telemetry age limit like any
    /// other command.
    fn await_sample(&mut self, now: Instant, op: Operation) {
        let until = now + self.config.poll_interval + self.config.max_age;
        if let Some(connection) = self.connection.as_mut() {
            connection.awaiting_sample.push(AwaitingSample {
                op,
                after: now,
                until,
            });
        }
    }

    fn on_op_reply(&mut self, now: Instant, op: &mut Operation, reply: Reply) -> OpOutcome {
        match (op.step, reply) {
            (OpStep::AwaitWrite, Reply::Ack) => {
                if matches!(op.confirm, Confirm::NextSample) {
                    return OpOutcome::AwaitSample;
                }
                op.step = OpStep::SendConfirm;
                OpOutcome::Continue
            }
            (OpStep::AwaitConfirm, Reply::Value(value)) => match op.confirm {
                Confirm::State {
                    expected,
                    fault_on_miss,
                } => {
                    let observed = as_i32(value);
                    if observed == expected {
                        return self.stage_completed(op);
                    }
                    if op.confirm_until.is_some_and(|until| now >= until) {
                        let observed = format!(
                            "current_state {observed} after {} ms, expected {expected}",
                            op.window.as_millis()
                        );
                        if fault_on_miss {
                            self.latch_fault(format!("disarm not confirmed: {observed}"));
                        }
                        return OpOutcome::Done(CommandResult::NotConfirmed { observed });
                    }
                    op.step = OpStep::SendConfirm;
                    op.not_before = Some(now + CONFIRM_REREAD_INTERVAL);
                    OpOutcome::Continue
                }
                Confirm::Readback(endpoint, written) => {
                    if same_bits(value, written) {
                        self.stage_completed(op)
                    } else {
                        OpOutcome::Done(CommandResult::NotConfirmed {
                            observed: format!(
                                "{endpoint:?} read back {value:?}, wrote {written:?}"
                            ),
                        })
                    }
                }
                Confirm::NextSample => OpOutcome::Done(CommandResult::Completed),
            },
            (step, reply) => OpOutcome::Done(CommandResult::OutcomeUnknown {
                reason: format!("unexpected reply {reply:?} in step {step:?}"),
            }),
        }
    }

    fn stage_completed(&mut self, op: &mut Operation) -> OpOutcome {
        op.completed_stages += 1;
        if let Some((write, confirm)) = op.remaining.pop_front() {
            op.write = write;
            op.confirm = confirm;
            op.step = OpStep::SendWrite;
            op.confirm_until = None;
            OpOutcome::Continue
        } else {
            if matches!(
                op.command,
                LinkCommand::Arm
                    | LinkCommand::Home
                    | LinkCommand::MoveAbsolute { .. }
                    | LinkCommand::RestoreLimits { .. }
            ) {
                self.torque_restore = None;
            }
            OpOutcome::Done(CommandResult::Completed)
        }
    }

    fn on_gate_reply(&mut self, now: Instant, reply: Reply) {
        // Descriptor chunks append in place; cloning the growing buffer per
        // chunk would make the download quadratic.
        if let (Some(GateStep::Descriptor { buffer }), Reply::Chunk(chunk)) = (
            self.connection.as_mut().and_then(|c| c.gate.as_mut()),
            &reply,
        ) {
            if chunk.is_empty() {
                let descriptor = std::mem::take(buffer);
                self.finish_descriptor(&descriptor);
                return;
            }
            buffer.extend_from_slice(chunk);
            if buffer.len() > MAX_DESCRIPTOR_BYTES {
                self.fail_gate(Some(format!(
                    "descriptor exceeds {MAX_DESCRIPTOR_BYTES} bytes"
                )));
            }
            return;
        }
        let Some(step) = self.connection.as_ref().and_then(|c| c.gate.clone()) else {
            return;
        };
        match (step, reply) {
            (GateStep::Identity { next, mut reads }, Reply::Value(value)) => {
                if let Err(reason) = reads.record(IDENTITY_READS[next], value) {
                    self.fail_gate(Some(reason));
                    return;
                }
                if next + 1 < IDENTITY_READS.len() {
                    self.set_gate(GateStep::Identity {
                        next: next + 1,
                        reads,
                    });
                    return;
                }
                self.finish_identity(&reads);
            }
            (GateStep::IdleWrite, Reply::Ack) => {
                self.set_gate(GateStep::IdleRead { not_before: now })
            }
            (GateStep::IdleRead { .. }, Reply::Value(value)) => {
                if as_i32(value) != AXIS_STATE_IDLE {
                    self.set_gate(GateStep::IdleRead {
                        not_before: now + CONFIRM_REREAD_INTERVAL,
                    });
                    return;
                }
                if let Some(connection) = self.connection.as_mut() {
                    connection.idle_confirmed = true;
                    connection.polling = true;
                    connection.next_cycle_at = now;
                }
                if self.config.lift_axis.is_none() {
                    self.fail_gate(Some(
                        "lift axis is uncommissioned: [odrive.lift_axis] is absent, so positions cannot be converted"
                            .into(),
                    ));
                    if let Some(connection) = self.connection.as_mut() {
                        connection.freshness_reference = Some(now);
                    }
                } else {
                    // The ODrive's own limits apply: the gate writes none.
                    self.set_gate(GateStep::FirstCycle);
                }
            }
            (step, reply) => self.fail_gate(Some(format!(
                "unexpected reply {reply:?} during gate step {step:?}"
            ))),
        }
    }

    fn set_gate(&mut self, step: GateStep) {
        if let Some(connection) = self.connection.as_mut() {
            connection.gate = Some(step);
        }
    }

    fn finish_descriptor(&mut self, bytes: &[u8]) {
        let flattened = match flatten(bytes) {
            Ok(flattened) => flattened,
            Err(reason) => {
                self.fail_gate(Some(reason));
                return;
            }
        };
        let axis = self.config.axis;
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let crc = descriptor_crc16(bytes);
        connection.discovery.descriptor_length = Some(bytes.len());
        connection.discovery.descriptor_crc = Some(crc);
        connection.discovery.endpoint_count = Some(flattened.len());
        connection.trailer = Some(crc);
        match check_capabilities(&flattened, axis) {
            Ok(endpoints) => {
                connection.endpoints = Some(endpoints);
                connection.gate = Some(GateStep::Identity {
                    next: 0,
                    reads: IdentityReads::default(),
                });
            }
            Err(problems) => {
                connection.gate = None;
                connection.blockers.extend(problems);
            }
        }
    }

    fn finish_identity(&mut self, reads: &IdentityReads) {
        let expected = self.config.usb_serial;
        let expected_text = self.config.usb_serial_text.clone();
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        let record = &mut connection.discovery;
        record.board_serial = reads.serial_number;
        record.hardware_version = match reads.hardware {
            [Some(major), Some(minor), Some(variant)] => Some([major, minor, variant]),
            _ => None,
        };
        record.firmware_version = match reads.firmware {
            [Some(major), Some(minor), Some(revision), Some(unreleased)] => {
                Some([major, minor, revision, unreleased])
            }
            _ => None,
        };
        record.vbus_voltage = reads.vbus_voltage;
        record.armed_state = reads.armed_state;
        record.current_limit_a = reads.current_limit_a;
        record.deceleration_turns_per_s2 = reads.deceleration_turns_per_s2;
        record.torque = self
            .torque_restore
            .clone()
            .unwrap_or_else(|| reads.torque.clone());
        match reads.serial_number {
            Some(board_serial) if board_serial == expected => self.set_gate(GateStep::IdleWrite),
            board_serial => self.fail_gate(Some(format!(
                "board serial_number {} does not match profile odrive.usb_serial {expected_text}",
                board_serial.map_or_else(|| "<unread>".into(), |serial| format!("{serial:x}"))
            ))),
        }
    }

    fn on_telemetry_reply(&mut self, now: Instant, endpoint: Endpoint, reply: Reply) {
        let Reply::Value(value) = reply else {
            return;
        };
        let Some(cycle) = self.connection.as_mut().and_then(|c| c.cycle.as_mut()) else {
            return;
        };
        if let Err(reason) = cycle.raw.record(endpoint, value) {
            let started_at = cycle.started_at;
            self.drop_cycle(now, started_at, reason);
            return;
        }
        cycle.next += 1;
        if cycle.next < TELEMETRY_READS.len() {
            return;
        }
        let connection = self.connection.as_mut().expect("connection");
        let cycle = connection.cycle.take().expect("checked");
        connection.next_cycle_at = (cycle.started_at + self.config.poll_interval).max(now);
        let scale = self
            .config
            .direction_sign()
            .map(|(sign, mm_per_turn)| sign * mm_per_turn);
        let values = match cycle.raw.finish(scale) {
            Ok(values) => values,
            Err(reason) => {
                self.drop_cycle(now, cycle.started_at, reason);
                return;
            }
        };
        let sample = TelemetrySample {
            epoch: self.epoch,
            taken_at: cycle.started_at,
            max_age: self.config.max_age,
            cycle_duration: now.saturating_duration_since(cycle.started_at),
            values,
        };
        let connection = self.connection.as_mut().expect("connection");
        let previous = connection.latest.replace(sample.clone());
        log_condition_change(previous.as_ref().map(|p| &p.values), &sample.values);
        if matches!(connection.gate, Some(GateStep::FirstCycle)) {
            connection.gate = None;
            connection.verified = true;
        }
        let (completed, waiting): (Vec<_>, Vec<_>) = connection
            .awaiting_sample
            .drain(..)
            .partition(|waiting| sample.taken_at >= waiting.after);
        connection.awaiting_sample = waiting;
        self.events.push_back(LinkEvent::Telemetry(sample));
        for waiting in completed {
            self.finish(
                waiting.op.ticket,
                waiting.op.command,
                CommandResult::Completed,
            );
        }
    }

    /// A cycle produced an unusable value: no sample, and the link faults.
    /// The next cycle keeps the normal schedule, so a board that keeps
    /// returning bad values is not polled in a tight loop.
    fn drop_cycle(&mut self, now: Instant, started_at: Instant, reason: String) {
        if let Some(connection) = self.connection.as_mut() {
            connection.cycle = None;
            connection.next_cycle_at = (started_at + self.config.poll_interval).max(now);
        }
        self.latch_fault(reason);
    }

    // ----- deadlines ----------------------------------------------------------

    fn fail_ordinary(&mut self, now: Instant, owner: OrdinaryOwner, reason: String) {
        match owner {
            OrdinaryOwner::Gate => self.fail_gate(None),
            OrdinaryOwner::Telemetry => {
                if let Some(connection) = self.connection.as_mut() {
                    connection.cycle = None;
                    connection.next_cycle_at = now;
                }
            }
            OrdinaryOwner::Command => {
                if let Some(op) = self.connection.as_mut().and_then(|c| c.active.take()) {
                    self.finish(
                        op.ticket,
                        op.command,
                        CommandResult::OutcomeUnknown { reason },
                    );
                }
            }
        }
    }

    fn expire(&mut self, now: Instant) {
        self.clock = Some(now);
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        if connection.ended {
            return;
        }
        if let Some(gate) = connection
            .gate
            .as_ref()
            .filter(|_| now >= connection.gate_until)
        {
            let reason = format!(
                "connection gate did not finish within {} ms (stopped at {})",
                self.config.gate_deadline.as_millis(),
                gate.name()
            );
            self.fail_gate(Some(reason));
        }
        let connection = self.connection.as_mut().expect("connection");
        if connection
            .ordinary
            .as_ref()
            .is_some_and(|(in_flight, _)| now >= in_flight.deadline)
        {
            let (in_flight, owner) = connection.ordinary.take().expect("checked");
            let unsent = self.settle_unanswered(&in_flight);
            let reason = format!(
                "{} {} within {} ms",
                in_flight.spec.label(),
                if unsent {
                    "could not be sent"
                } else {
                    "got no reply"
                },
                self.config.request_deadline.as_millis()
            );
            if unsent && owner == OrdinaryOwner::Command {
                if let Some(op) = self.connection.as_mut().and_then(|c| c.active.take()) {
                    self.finish(
                        op.ticket,
                        op.command,
                        CommandResult::Retired {
                            transmitted: op.was_transmitted(in_flight.is_first_packet()),
                        },
                    );
                }
            }
            self.latch_fault(reason.clone());
            self.fail_ordinary(now, owner, reason);
        }
        loop {
            let connection = self.connection.as_mut().expect("connection");
            let Some(lane) = connection.urgent.iter().position(|lane| {
                lane.in_flight
                    .as_ref()
                    .is_some_and(|in_flight| now >= in_flight.deadline)
            }) else {
                break;
            };
            let lane = connection.urgent.remove(lane);
            let in_flight = lane.in_flight.expect("checked");
            let unsent = self.settle_unanswered(&in_flight);
            let reason = format!(
                "urgent {} {} within {} ms",
                in_flight.spec.label(),
                if unsent {
                    "could not be sent"
                } else {
                    "got no reply"
                },
                self.config.urgent_deadline.as_millis()
            );
            self.latch_fault(reason.clone());
            let result = if unsent {
                CommandResult::Retired {
                    transmitted: lane.op.was_transmitted(in_flight.is_first_packet()),
                }
            } else {
                CommandResult::OutcomeUnknown { reason }
            };
            self.finish(lane.op.ticket, lane.op.command, result);
        }
        let connection = self.connection.as_mut().expect("connection");
        let (expired, waiting): (Vec<_>, Vec<_>) = connection
            .awaiting_sample
            .drain(..)
            .partition(|waiting| now >= waiting.until);
        connection.awaiting_sample = waiting;
        for waiting in expired {
            self.finish(
                waiting.op.ticket,
                waiting.op.command,
                CommandResult::OutcomeUnknown {
                    reason: "no telemetry sample followed the call".into(),
                },
            );
        }
        let connection = self.connection.as_ref().expect("connection");
        if self
            .freshness_reference(connection)
            .is_some_and(|reference| now > reference + self.config.max_age)
        {
            self.latch_fault(format!(
                "telemetry is older than {} ms",
                self.config.max_age.as_millis()
            ));
        }
    }

    fn freshness_reference(&self, connection: &Connection) -> Option<Instant> {
        if connection.ended
            || connection.gate.is_some()
            || !connection.polling
            || connection.fault.is_some()
        {
            return None;
        }
        connection
            .latest
            .as_ref()
            .map(TelemetrySample::taken_at)
            .or(connection.freshness_reference)
    }

    /// Emit a status event on change. Phase, blocker and discovery changes go
    /// out at once; a change of only the ignored-reply count goes out at most
    /// every 250 ms so a stream of stray packets cannot flood consumers.
    fn publish_status(&mut self) {
        let status = self.status();
        let Some(last) = self.last_status.as_ref() else {
            return self.emit_status(status);
        };
        if *last == status {
            return;
        }
        let count_only = LinkStatus {
            unmatched_replies: last.unmatched_replies,
            ..status.clone()
        } == *last;
        if !count_only {
            return self.emit_status(status);
        }
        let due = match (self.clock, self.last_count_publish) {
            (Some(now), Some(last)) => {
                now.saturating_duration_since(last) >= COUNT_PUBLISH_INTERVAL
            }
            _ => true,
        };
        if due {
            self.emit_status(status);
        } else {
            self.count_pending = true;
        }
    }

    fn emit_status(&mut self, status: LinkStatus) {
        log_status_change(self.last_status.as_ref(), &status);
        self.last_status = Some(status.clone());
        self.last_count_publish = self.clock;
        self.count_pending = false;
        self.events.push_back(LinkEvent::Status(status));
    }
}

/// Log a phase or blocker change; a change of only the counts is not logged.
fn log_status_change(last: Option<&LinkStatus>, status: &LinkStatus) {
    let changed = last.is_none_or(|last| {
        last.epoch != status.epoch || last.phase != status.phase || last.blockers != status.blockers
    });
    if !changed {
        return;
    }
    let (epoch, phase) = (status.epoch, status.phase);
    if status.blockers.is_empty() {
        log::info!("ODrive epoch {epoch} link {phase:?}");
        return;
    }
    log::error!(
        "ODrive epoch {epoch} link {phase:?}: {}",
        status.blockers.join("; ")
    );
}

/// Log one command's outcome; anything but a confirmed command is an error,
/// except a command retired before it left the host, which is a warning.
fn log_command_result(ticket: Ticket, epoch: u64, command: &LinkCommand, result: &CommandResult) {
    let ticket = ticket.0;
    match result {
        CommandResult::Completed => {
            log::debug!("ODrive epoch {epoch} command {command:?} (ticket {ticket}) completed")
        }
        CommandResult::Retired { transmitted: false } => log::warn!(
            "ODrive epoch {epoch} command {command:?} (ticket {ticket}) retired before it was sent"
        ),
        result => log::error!(
            "ODrive epoch {epoch} command {command:?} (ticket {ticket}) failed: {result:?}"
        ),
    }
}

enum OpOutcome {
    Continue,
    Done(CommandResult),
    AwaitSample,
}

fn write_stage(endpoint: Endpoint, value: WireValue) -> (RequestSpec, Confirm) {
    (
        RequestSpec::Write(endpoint, value),
        Confirm::Readback(endpoint, value),
    )
}

fn advance_after_send(op: &mut Operation, now: Instant) {
    op.step = match op.step {
        OpStep::SendWrite => {
            op.confirm_until = Some(now + op.window);
            OpStep::AwaitWrite
        }
        OpStep::SendConfirm => OpStep::AwaitConfirm,
        other => other,
    };
}

fn validate(in_flight: &InFlight, payload: &[u8]) -> Result<Reply, String> {
    let wrong = |expected: String| {
        Err(format!(
            "reply to {} had {} payload bytes, expected {expected}",
            in_flight.spec.label(),
            payload.len()
        ))
    };
    match in_flight.spec {
        RequestSpec::Chunk(_) => {
            if payload.len() > usize::from(DESCRIPTOR_CHUNK_REQUEST_LEN) {
                wrong(format!("at most {DESCRIPTOR_CHUNK_REQUEST_LEN}"))
            } else {
                Ok(Reply::Chunk(payload.to_vec()))
            }
        }
        RequestSpec::Read(endpoint) => {
            let value_type = value_type(endpoint);
            match WireValue::decode(value_type, payload) {
                Some(value) => Ok(Reply::Value(value)),
                None if payload.len() == value_type.size() => Err(format!(
                    "reply to {} carried an invalid {} encoding",
                    in_flight.spec.label(),
                    value_type.descriptor_name()
                )),
                None => wrong(value_type.size().to_string()),
            }
        }
        RequestSpec::Write(..) | RequestSpec::Call(_) => {
            if payload.is_empty() {
                Ok(Reply::Ack)
            } else {
                wrong("0".into())
            }
        }
    }
}

fn require_error_words_zero(values: &TelemetryValues) -> Result<(), String> {
    if values.error_words_zero() {
        Ok(())
    } else {
        Err(format!(
            "error words are not zero: axis 0x{:x}, motor 0x{:x}, encoder 0x{:x}, controller 0x{:x}",
            values.axis_error, values.motor_error, values.encoder_error, values.controller_error
        ))
    }
}

fn as_i32(value: WireValue) -> i32 {
    match value {
        WireValue::I32(value) => value,
        _ => i32::MIN,
    }
}

fn same_bits(left: WireValue, right: WireValue) -> bool {
    match (left, right) {
        (WireValue::F32(left), WireValue::F32(right)) => left.to_bits() == right.to_bits(),
        (left, right) => left == right,
    }
}
