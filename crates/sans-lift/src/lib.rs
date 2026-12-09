//! The lift axis: lift-axis operations and cross-board Stop behind one type,
//! [`LiftAxis`].
//!
//! [`LiftAxis`] owns lift operations, the Stop latch, the cross-board Stop
//! verdict and the event pump, and it holds the only [`LinkWriter`] for the
//! ODrive link. It has no threads, no USB and no clock: callers pass the time
//! in, feed every link event and call [`LiftAxis::poll`] no later than
//! [`LiftAxis::next_wakeup`].
//!
//! The crate depends on `sans-odrive` and on no other workspace crate. It
//! never sees the Machine profile; callers build a [`LiftConfig`] from plain
//! [`LiftSettings`]. It reaches Monospace `ALL OFF` only through the
//! [`AllOff`] closure each entry borrows.
//!
//! # Integration contract
//!
//! - Every entry settles before it returns: its own work, then operations
//!   whose deadline has passed, then the Stop judgement. A Stop latched
//!   anywhere inside an entry has submitted its urgent Disarm and called
//!   `ALL OFF` by the time the entry returns.
//! - `ALL OFF` is called at most once per Stop attempt, always after the
//!   urgent Disarm was submitted. It sends `ALL OFF` and waits at most the
//!   given time for its `OK`.
//! - Events leave in one ordered queue, [`LiftAxis::take_event`]: each
//!   accepted operation finishes exactly once, a Turn-blower cutoff precedes
//!   its Touchdown's finish, and every change of the Stop status is reported
//!   with its previous and new value.
//! - The caller feeds every link event, in order, with a monotonic time.
//!   Requesting a reconnect through the link handle is allowed and arrives as
//!   an epoch change.
//! - Vacuum evidence is supplied fresh on each `start` and is never cached.
//!   Confirmed off means an exact `OK` to a vacuum-off or all-off command on
//!   the current Monospace connection, with no vacuum-on command since.
//!   Unknown state, a failed relay command or a Monospace reconnect is not
//!   confirmed off. The lift axis cannot check this provenance; the caller is
//!   responsible for it. It checks vacuum evidence at `start` only.

mod config;
#[cfg(feature = "test-support")]
pub mod fixture;
mod operations;
mod stop;

use std::collections::VecDeque;
use std::time::Instant;

use sans_odrive::{LinkCommand, LinkEvent, LinkWriter, Priority, Ticket};

pub use self::config::{AxisSettings, LiftConfig, LiftConfigError, LiftSettings, MotionSettings};
pub use self::operations::{
    LiftEvent, LiftFault, LiftOutcome, LiftRejection, LiftRequest, LiftStatus, OperationId,
    PageTurnLeg, StopCause, StopEvidence, TouchdownHold, VacuumEvidence,
};
pub use self::stop::{AllOff, ClearRefused, StopStatus, StopVerdict};

use self::operations::LiftOperations;
use self::stop::StopControl;

/// The lift axis and its cross-board Stop. See the crate documentation.
pub struct LiftAxis {
    ops: LiftOperations,
    stop: StopControl,
    writer: LinkWriter,
    events: VecDeque<LiftEvent>,
    /// The Stop status the last [`LiftEvent::StopChanged`] reported.
    reported: Option<StopStatus>,
}

/// The writer as the operations' submission port: `None` when the link is closed.
fn port(writer: &mut LinkWriter) -> impl FnMut(LinkCommand, Priority) -> Option<Ticket> + '_ {
    move |command, priority| writer.submit(command, priority).ok()
}

impl LiftAxis {
    /// Take the link's only writer. An uncommissioned configuration rejects
    /// every operation; Stop still works.
    pub fn new(config: LiftConfig, writer: LinkWriter) -> Self {
        Self {
            ops: LiftOperations::new(&config),
            stop: StopControl::new(config.settings.stop_budget),
            writer,
            events: VecDeque::new(),
            reported: None,
        }
    }

    /// Accept one operation, or refuse it with nothing submitted.
    pub fn start(
        &mut self,
        now: Instant,
        request: LiftRequest,
        vacuum: VacuumEvidence,
        all_off: &mut AllOff<'_>,
    ) -> Result<OperationId, LiftRejection> {
        let result = self
            .ops
            .start(now, request, vacuum, &mut port(&mut self.writer));
        self.settle(now, all_off);
        result
    }

    /// Routinely cancel the active operation `id`. Any other ID does nothing.
    pub fn cancel(&mut self, now: Instant, id: OperationId, all_off: &mut AllOff<'_>) {
        self.ops.cancel(now, id, &mut port(&mut self.writer));
        self.settle(now, all_off);
    }

    /// Latch Stop: finish the active operation, urgently disarm the axis,
    /// then send `ALL OFF`. Always accepted.
    ///
    /// A Stop while one is still confirming disarms again but keeps its
    /// deadline and its processed `ALL OFF`. Any other Stop starts a new
    /// attempt that needs fresh evidence from both boards.
    pub fn stop(&mut self, now: Instant, cause: StopCause, all_off: &mut AllOff<'_>) {
        self.stop.stop(
            now,
            cause,
            &mut self.ops,
            &mut port(&mut self.writer),
            all_off,
        );
        self.settle(now, all_off);
    }

    /// Clear a Confirmed Stop: clear the board's errors, then drop the latch
    /// once a later fresh sample reads idle, stationary and clear. Never arms.
    pub fn clear_stop(
        &mut self,
        now: Instant,
        all_off: &mut AllOff<'_>,
    ) -> Result<OperationId, ClearRefused> {
        let result = self
            .stop
            .clear(now, &mut self.ops, &mut port(&mut self.writer));
        self.settle(now, all_off);
        result
    }

    /// Clear the board's errors while no Stop is latched. Never arms. A
    /// latched Stop is cleared only by [`LiftAxis::clear_stop`].
    pub fn clear_fault(
        &mut self,
        now: Instant,
        all_off: &mut AllOff<'_>,
    ) -> Result<OperationId, LiftRejection> {
        let result = if self.ops.status(now).latch.is_some() {
            Err(LiftRejection::Latched)
        } else {
            self.ops.clear_fault(now, &mut port(&mut self.writer))
        };
        self.settle(now, all_off);
        result
    }

    /// Write back the ODrive limits a Touchdown changed, as before exit: from
    /// idle or position control, never during an operation or a live hold.
    /// An idle axis gets this by itself. True while that restore is in
    /// flight; [`LiftStatus::restoring_board_limits`] follows it.
    pub fn restore_board_limits(&mut self, now: Instant, all_off: &mut AllOff<'_>) -> bool {
        let restoring = self.ops.restore_board_limits(&mut port(&mut self.writer));
        self.settle(now, all_off);
        restoring && self.ops.restoring_board_limits()
    }

    /// Feed one link event.
    pub fn handle_link_event(&mut self, now: Instant, event: &LinkEvent, all_off: &mut AllOff<'_>) {
        self.ops
            .handle_link_event(now, event, &mut port(&mut self.writer));
        self.settle(now, all_off);
    }

    /// Process deadlines at `now`.
    pub fn poll(&mut self, now: Instant, all_off: &mut AllOff<'_>) {
        self.settle(now, all_off);
    }

    /// The next event.
    pub fn take_event(&mut self) -> Option<LiftEvent> {
        self.events.pop_front()
    }

    /// The latest time [`LiftAxis::poll`] must be called: an operation's
    /// deadline or a confirming Stop's.
    pub fn next_wakeup(&self) -> Option<Instant> {
        self.ops
            .next_wakeup()
            .into_iter()
            .chain(self.stop.next_wakeup())
            .min()
    }

    /// The latched Stop, as of the last entry.
    pub fn stop_status(&self) -> Option<StopStatus> {
        self.stop.status()
    }

    /// Lift-axis policy state at `now`; Position trust needs fresh native
    /// encoder evidence.
    pub fn status(&self, now: Instant) -> LiftStatus {
        self.ops.status(now)
    }

    /// Run deadlines that have passed, queue the operations' events, then
    /// judge Stop and report a change.
    fn settle(&mut self, now: Instant, all_off: &mut AllOff<'_>) {
        self.ops.poll(now, &mut port(&mut self.writer));
        while let Some(event) = self.ops.take_event() {
            self.stop.note(&event);
            self.events.push_back(event);
        }
        self.stop.observe(now, &self.ops, all_off);
        let current = self.stop.status();
        if current != self.reported {
            let previous = std::mem::replace(&mut self.reported, current.clone());
            self.events
                .push_back(LiftEvent::StopChanged { previous, current });
        }
    }
}
