//! The link runner: a thin thread shell around the engine.
//!
//! One engine thread owns the [`LinkEngine`]. Each connection gets its own
//! reader thread and writer thread, so a blocked read cannot hold up a write,
//! and the writer always sends urgent packets before anything still queued.
//! Device open runs on a short-lived thread so the engine thread never blocks
//! on device I/O. Events leave on a channel as typed values; no callback runs
//! on an I/O thread.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use super::config::LinkConfig;
use super::engine::{
    LinkCommand, LinkEngine, LinkEvent, LinkPhase, Priority, TelemetrySample, Ticket, Transmit,
};
use super::transport::{FibreConnection, FibreOpener, OpenRequest, PacketReader, PacketWriter};

/// How long the reader waits per call before checking whether to stop.
const READ_SLICE: Duration = Duration::from_millis(20);
/// Stale packets discarded per open, each waited for at most `DRAIN_SLICE`.
const DRAIN_LIMIT: usize = 64;
const DRAIN_SLICE: Duration = Duration::from_millis(5);
/// Longest idle wait of the engine thread when nothing is scheduled.
const IDLE_WAKE: Duration = Duration::from_millis(100);

enum Input {
    Submit(Ticket, LinkCommand, Priority),
    Reconnect,
    Shutdown,
    /// An open finished. The opener lock stays held until the engine thread
    /// acknowledges, after accepting or destroying the connection, so a
    /// superseded connection never overlaps the next open.
    Opened(u64, Result<GuardedConnection, String>, Sender<()>),
    Packet(u64, Vec<u8>),
    TransportFailed(u64, String),
}

#[derive(Default)]
struct Shared {
    epoch: u64,
    ended: bool,
    latest: Option<TelemetrySample>,
}

/// A cloneable handle whose calls never block on device I/O. It reconnects
/// and reads samples; only the link's [`LinkWriter`] submits commands.
#[derive(Clone)]
pub struct LinkHandle {
    inputs: Sender<Input>,
    shared: Arc<Mutex<Shared>>,
}

/// The link's engine thread has stopped, so nothing more can be queued.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("the lift-axis link is closed")]
pub struct LinkClosed;

impl LinkHandle {
    /// End the current epoch and start one new connection attempt.
    pub fn reconnect(&self) {
        let _ = self.inputs.send(Input::Reconnect);
    }

    /// The latest current-epoch sample, or `None` if it is older than the
    /// configuration allows.
    pub fn fresh_sample(&self, now: Instant) -> Option<TelemetrySample> {
        let shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.ended {
            return None;
        }
        shared
            .latest
            .as_ref()
            .filter(|sample| sample.epoch() == shared.epoch && sample.fresh_values(now).is_some())
            .cloned()
    }
}

/// One typed command a [`LinkWriter`] queued, with the ticket it allocated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Submission {
    /// The ticket the command's result will carry.
    pub ticket: Ticket,
    /// The command.
    pub command: LinkCommand,
    /// Its priority.
    pub priority: Priority,
}

type Sink = Box<dyn FnMut(Submission) -> Result<(), LinkClosed> + Send>;
type Observer = Box<dyn FnMut(&Submission, Result<Ticket, LinkClosed>) + Send>;

/// The only way to submit commands on a link. It holds the ticket counter
/// and is not cloneable, so whoever owns it is the link's only writer.
///
/// [`spawn_link`] returns the one writer for its runner. [`LinkWriter::new`]
/// builds a writer for a caller that drives a [`LinkEngine`] itself.
pub struct LinkWriter {
    sink: Sink,
    observer: Option<Observer>,
    next_ticket: u64,
}

impl LinkWriter {
    /// A writer that hands each submission to `sink`, for a caller that
    /// drives a [`LinkEngine`] itself and forwards them to
    /// [`LinkEngine::submit`]. Tickets start at 1, so build one writer per
    /// engine: a second would reuse the first one's tickets.
    pub fn new(sink: impl FnMut(Submission) -> Result<(), LinkClosed> + Send + 'static) -> Self {
        Self {
            sink: Box::new(sink),
            observer: None,
            next_ticket: 1,
        }
    }

    /// A writer for a link that never started: every submission is refused.
    pub fn closed() -> Self {
        Self::new(|_| Err(LinkClosed))
    }

    /// Call `observer` after every submission with its outcome, for logging.
    pub fn inspect(
        mut self,
        observer: impl FnMut(&Submission, Result<Ticket, LinkClosed>) + Send + 'static,
    ) -> Self {
        self.observer = Some(Box::new(observer));
        self
    }

    /// Queue a typed command and return its ticket at once.
    ///
    /// `Ok` means queued. Dropping the runner can discard work still in its
    /// inbox; callers must stop submitting before teardown.
    pub fn submit(
        &mut self,
        command: LinkCommand,
        priority: Priority,
    ) -> Result<Ticket, LinkClosed> {
        let submission = Submission {
            ticket: Ticket(self.next_ticket),
            command,
            priority,
        };
        self.next_ticket += 1;
        let result = (self.sink)(submission).map(|()| submission.ticket);
        if let Some(observer) = self.observer.as_mut() {
            observer(&submission, result);
        }
        result
    }
}

/// Owns the link threads; dropping it stops them.
pub struct LinkRunner {
    inputs: Sender<Input>,
}

impl Drop for LinkRunner {
    fn drop(&mut self) {
        let _ = self.inputs.send(Input::Shutdown);
    }
}

/// Start the engine thread. It makes one connection attempt at once and no
/// further attempt unless [`LinkHandle::reconnect`] is called. The returned
/// [`LinkWriter`] is the only writer the link has.
pub fn spawn_link<E>(
    config: LinkConfig,
    opener: Box<dyn FibreOpener>,
    events: Sender<E>,
) -> io::Result<(LinkHandle, LinkWriter, LinkRunner)>
where
    E: From<LinkEvent> + Send + 'static,
{
    let (inputs, inbox) = mpsc::channel();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let handle = LinkHandle {
        inputs: inputs.clone(),
        shared: Arc::clone(&shared),
    };
    let submissions = inputs.clone();
    let writer = LinkWriter::new(move |submission: Submission| {
        submissions
            .send(Input::Submit(
                submission.ticket,
                submission.command,
                submission.priority,
            ))
            .map_err(|_| LinkClosed)
    });
    let loopback = inputs.clone();
    thread::Builder::new()
        .name("sans-odrive-link".into())
        .spawn(move || {
            EngineThread {
                engine: LinkEngine::new(config.clone(), sequence_seed()),
                config,
                opener: Arc::new(Mutex::new(opener)),
                loopback,
                events,
                shared,
                active: None,
                attempt_epoch: Arc::new(AtomicU64::new(0)),
                release: ReleaseBarrier::new(),
            }
            .run(inbox);
        })?;
    Ok((handle, writer, LinkRunner { inputs }))
}

/// A random starting point for the process-wide sequence counter.
fn sequence_seed() -> u16 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
    );
    hasher.finish() as u16
}

/// How long one shutdown attempt may wait for a half's pending transfers.
const RELEASE_SLICE: Duration = Duration::from_millis(100);

/// Counts device halves from all successful opens not yet proven released. It is
/// shared, so a reconnect that gives up waiting does not lose it: every later
/// attempt waits on the same barrier until the device is truly let go.
struct ReleaseBarrier {
    live: Mutex<usize>,
    released: Condvar,
    /// Halves whose release is not yet proven. The reaper and every later
    /// [`ReleaseBarrier::wait`] retry them, so a reaper that cannot start
    /// delays the next open instead of stranding the barrier.
    held: Mutex<Vec<Box<dyn DeviceHalf>>>,
}

impl ReleaseBarrier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            live: Mutex::new(0),
            released: Condvar::new(),
            held: Mutex::new(Vec::new()),
        })
    }

    fn hold(&self, half: Box<dyn DeviceHalf>) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(half);
    }

    /// Retry held halves within the deadline, without waiting behind another reaper.
    fn reap_held(&self, deadline: Instant) -> bool {
        let mut held = match self.held.try_lock() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let mut index = 0;
        while index < held.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if held[index].shutdown(remaining.min(RELEASE_SLICE)).is_ok() {
                drop(held.remove(index));
                self.half_released();
            } else {
                index += 1;
            }
        }
        held.is_empty()
    }

    fn register_connection(&self) {
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) += 2;
    }

    fn half_released(&self) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        *live = live.saturating_sub(1);
        self.released.notify_all();
    }

    /// Wait at most `bound` for every half to be released.
    fn wait(&self, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            self.reap_held(deadline);
            let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            if *live == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            // Retry locally even if no background reaper could start.
            let _ = self
                .released
                .wait_timeout(live, remaining.min(RELEASE_SLICE))
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A transport half that can prove it no longer holds the device.
trait DeviceHalf: Send + 'static {
    fn shutdown(&mut self, bound: Duration) -> Result<(), String>;
}

impl DeviceHalf for Box<dyn PacketReader> {
    fn shutdown(&mut self, bound: Duration) -> Result<(), String> {
        PacketReader::shutdown(self.as_mut(), bound)
    }
}

impl DeviceHalf for Box<dyn PacketWriter> {
    fn shutdown(&mut self, bound: Duration) -> Result<(), String> {
        PacketWriter::shutdown(self.as_mut(), bound)
    }
}

/// Owns one half for its I/O thread. On every exit it shuts the half down and
/// drops it before counting it released. If shutdown cannot prove release
/// within [`RELEASE_SLICE`], the barrier keeps the half; a background reaper
/// and every later wait retry it and only then count it. Release is never
/// reported early.
struct ReleaseOnExit<T: DeviceHalf> {
    half: Option<T>,
    barrier: Arc<ReleaseBarrier>,
}

impl<T: DeviceHalf> ReleaseOnExit<T> {
    fn new(half: T, barrier: &Arc<ReleaseBarrier>) -> Self {
        Self {
            half: Some(half),
            barrier: Arc::clone(barrier),
        }
    }

    fn half(&mut self) -> &mut T {
        self.half.as_mut().expect("present until drop")
    }
}

impl<T: DeviceHalf> Drop for ReleaseOnExit<T> {
    fn drop(&mut self) {
        let Some(mut half) = self.half.take() else {
            return;
        };
        if let Err(reason) = half.shutdown(RELEASE_SLICE) {
            log::warn!("ODrive transport still held, retrying its release: {reason}");
        } else {
            drop(half);
            self.barrier.half_released();
            return;
        }
        self.barrier.hold(Box::new(half));
        let barrier = Arc::clone(&self.barrier);
        let reaper = thread::Builder::new()
            .name("sans-odrive-reap".into())
            .spawn(move || {
                while !barrier.reap_held(Instant::now() + RELEASE_SLICE) {
                    thread::sleep(RELEASE_SLICE);
                }
            });
        if reaper.is_err() {
            log::error!("cannot start the ODrive release reaper; the next connection attempt retries the release");
        }
    }
}

/// Every successful open is guarded before draining or handing it to the
/// engine, including results that become stale while opening.
struct GuardedConnection {
    usb_serial: String,
    reader: ReleaseOnExit<Box<dyn PacketReader>>,
    writer: ReleaseOnExit<Box<dyn PacketWriter>>,
}

impl GuardedConnection {
    fn new(connection: FibreConnection, release: &Arc<ReleaseBarrier>) -> Self {
        release.register_connection();
        Self {
            usb_serial: connection.usb_serial,
            reader: ReleaseOnExit::new(connection.reader, release),
            writer: ReleaseOnExit::new(connection.writer, release),
        }
    }
}

struct ActiveTransport {
    epoch: u64,
    stop: Arc<AtomicBool>,
    writer: Arc<WriterQueue>,
}

impl ActiveTransport {
    /// Ask both I/O threads to stop; their guards report release on exit.
    fn close(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.writer.close();
    }
}

struct EngineThread<E> {
    engine: LinkEngine,
    config: LinkConfig,
    opener: Arc<Mutex<Box<dyn FibreOpener>>>,
    loopback: Sender<Input>,
    events: Sender<E>,
    shared: Arc<Mutex<Shared>>,
    active: Option<ActiveTransport>,
    /// Fences open threads that are superseded while waiting for the opener.
    attempt_epoch: Arc<AtomicU64>,
    /// One release barrier for every open, including rejected results, so an
    /// attempt that times out waiting leaves the wait for the next attempt.
    release: Arc<ReleaseBarrier>,
}

impl<E: From<LinkEvent> + Send + 'static> EngineThread<E> {
    fn run(mut self, inbox: Receiver<Input>) {
        self.start_attempt();
        loop {
            let now = Instant::now();
            let wait = self
                .engine
                .next_wakeup()
                .map_or(IDLE_WAKE, |wake| wake.saturating_duration_since(now))
                .min(IDLE_WAKE);
            let input = match inbox.recv_timeout(wait) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let now = Instant::now();
            match input {
                None => {}
                Some(Input::Shutdown) => break,
                Some(Input::Submit(ticket, command, priority)) => {
                    self.engine.submit(now, ticket, command, priority);
                }
                Some(Input::Reconnect) => self.start_attempt(),
                Some(Input::Opened(epoch, result, accepted)) => {
                    self.opened(now, epoch, result);
                    // Any superseded connection was dropped inside `opened`.
                    let _ = accepted.send(());
                }
                Some(Input::Packet(epoch, packet)) if self.is_current(epoch) => {
                    self.engine.receive(now, &packet);
                }
                Some(Input::TransportFailed(epoch, reason)) if self.is_current(epoch) => {
                    self.close_transport();
                    self.engine.transport_lost(now, reason);
                }
                // Packets from an ended epoch are counted and dropped.
                Some(Input::Packet(..)) => self.engine.stale_packet_dropped(now),
                Some(Input::TransportFailed(..)) => {}
            }
            self.engine.poll(Instant::now());
            if !self.flush() {
                break;
            }
        }
        self.attempt_epoch.store(0, Ordering::SeqCst);
        self.close_transport();
        // A retained handle must not keep reading the last sample as fresh.
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.ended = true;
    }

    fn is_current(&self, epoch: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.epoch == epoch)
    }

    fn start_attempt(&mut self) {
        self.close_transport();
        let epoch = self.engine.begin_attempt(Instant::now());
        self.attempt_epoch.store(epoch, Ordering::SeqCst);
        let attempt_epoch = Arc::clone(&self.attempt_epoch);
        let opener = Arc::clone(&self.opener);
        let loopback = self.loopback.clone();
        let request = OpenRequest {
            usb_serial: self.config.usb_serial().to_owned(),
        };
        let release = Arc::clone(&self.release);
        let release_bound = self.config.gate_deadline();
        let spawned = thread::Builder::new()
            .name("sans-odrive-open".into())
            .spawn(move || {
                // Serialize release checks with opens: an earlier open can
                // register new halves while this attempt waits for the lock.
                let mut opener = opener.lock().unwrap_or_else(PoisonError::into_inner);
                if attempt_epoch.load(Ordering::SeqCst) != epoch {
                    return;
                }
                // Wait until the previous connection released the device, so a
                // reopen never races the old claim.
                if !release.wait(release_bound) {
                    let reason = format!(
                        "the previous ODrive connection did not release the device within {} ms",
                        release_bound.as_millis()
                    );
                    let (accepted, _) = mpsc::channel();
                    let _ = loopback.send(Input::Opened(epoch, Err(reason), accepted));
                    return;
                }
                if attempt_epoch.load(Ordering::SeqCst) != epoch {
                    return;
                }
                let result = opener.open(&request).and_then(|connection| {
                    // A read failure while draining fails the open; the guard
                    // still releases the device.
                    let mut connection = GuardedConnection::new(connection, &release);
                    drain(connection.reader.half().as_mut())?;
                    Ok(connection)
                });
                let (accepted, acknowledgement) = mpsc::channel();
                if loopback
                    .send(Input::Opened(epoch, result, accepted))
                    .is_ok()
                {
                    // Hold the opener until the engine thread has taken or
                    // destroyed this connection.
                    let _ = acknowledgement.recv_timeout(release_bound);
                }
                drop(opener);
            });
        if let Err(error) = spawned {
            self.engine.open_failed(
                Instant::now(),
                format!("cannot start the ODrive open thread: {error}"),
            );
        }
        let _ = self.flush();
    }

    fn opened(&mut self, now: Instant, epoch: u64, result: Result<GuardedConnection, String>) {
        let current = self.engine.status();
        let still_opening = current.epoch == epoch
            && current.phase == LinkPhase::Connecting
            && current.discovery.is_none();
        if !still_opening {
            return; // A late open after the gate deadline or a newer attempt is dropped.
        }
        let connection = match result {
            Ok(connection) => connection,
            Err(reason) => {
                self.engine.open_failed(now, reason);
                return;
            }
        };
        let GuardedConnection {
            usb_serial,
            reader,
            writer,
        } = connection;
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(WriterQueue::default());
        // A half whose thread cannot start is shut down and released by its
        // guard's destructor, so the barrier always completes.
        let started = spawn_reader(epoch, reader, Arc::clone(&stop), self.loopback.clone())
            .and_then(|()| {
                spawn_writer(
                    epoch,
                    writer,
                    Arc::clone(&queue),
                    self.loopback.clone(),
                    self.config.request_deadline(),
                    self.config.urgent_deadline(),
                )
            });
        self.active = Some(ActiveTransport {
            epoch,
            stop,
            writer: queue,
        });
        match started {
            Ok(()) => self.engine.transport_opened(now, &usb_serial),
            Err(error) => {
                self.close_transport();
                self.engine
                    .open_failed(now, format!("cannot start ODrive I/O threads: {error}"));
            }
        }
    }

    fn close_transport(&mut self) {
        if let Some(active) = self.active.take() {
            active.close();
        }
    }

    /// Hand transmits to the writer and events to the consumer. Returns false
    /// when the consumer is gone.
    fn flush(&mut self) -> bool {
        while let Some(transmit) = self.engine.take_transmit() {
            if let Some(active) = self
                .active
                .as_ref()
                .filter(|active| active.epoch == transmit.epoch)
            {
                active.writer.push(transmit);
            }
        }
        while let Some(event) = self.engine.take_event() {
            {
                let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                match &event {
                    LinkEvent::Status(status) => {
                        if status.epoch != shared.epoch {
                            shared.latest = None;
                        }
                        shared.epoch = status.epoch;
                        shared.ended = status.phase == LinkPhase::Disconnected;
                        if shared.ended {
                            shared.latest = None;
                        }
                    }
                    LinkEvent::Telemetry(sample) => shared.latest = Some(sample.clone()),
                    LinkEvent::CommandResult { .. } => {}
                }
            }
            if self.events.send(E::from(event)).is_err() {
                return false;
            }
        }
        true
    }
}

/// Discard packets already waiting on the IN endpoint before the gate sends.
fn drain(reader: &mut dyn PacketReader) -> Result<(), String> {
    for _ in 0..DRAIN_LIMIT {
        if reader.read_packet(DRAIN_SLICE)?.is_none() {
            break;
        }
    }
    Ok(())
}

fn spawn_reader(
    epoch: u64,
    mut reader: ReleaseOnExit<Box<dyn PacketReader>>,
    stop: Arc<AtomicBool>,
    loopback: Sender<Input>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("sans-odrive-read".into())
        .spawn(move || {
            // `reader` shuts its half down and reports release on every exit.
            while !stop.load(Ordering::SeqCst) {
                match reader.half().read_packet(READ_SLICE) {
                    Ok(Some(packet)) => {
                        if loopback.send(Input::Packet(epoch, packet)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        if !stop.load(Ordering::SeqCst) {
                            let _ = loopback.send(Input::TransportFailed(epoch, reason));
                        }
                        return;
                    }
                }
            }
        })
        .map(|_| ())
}

#[derive(Default)]
struct WriterState {
    urgent: VecDeque<Transmit>,
    ordinary: VecDeque<Transmit>,
    closed: bool,
}

/// Urgent-first packet queue for one connection's writer thread.
#[derive(Default)]
struct WriterQueue {
    state: Mutex<WriterState>,
    ready: Condvar,
}

impl WriterQueue {
    fn push(&self, transmit: Transmit) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if transmit.urgent {
            state.urgent.push_back(transmit);
        } else {
            state.ordinary.push_back(transmit);
        }
        self.ready.notify_one();
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.ready.notify_all();
    }

    /// The next packet, urgent first, or `None` once closed.
    fn pop(&self) -> Option<Transmit> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.closed {
                return None;
            }
            if let Some(transmit) = state.urgent.pop_front() {
                return Some(transmit);
            }
            if let Some(transmit) = state.ordinary.pop_front() {
                return Some(transmit);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn spawn_writer(
    epoch: u64,
    mut writer: ReleaseOnExit<Box<dyn PacketWriter>>,
    queue: Arc<WriterQueue>,
    loopback: Sender<Input>,
    request_deadline: Duration,
    urgent_deadline: Duration,
) -> io::Result<()> {
    thread::Builder::new()
        .name("sans-odrive-write".into())
        .spawn(move || {
            // `writer` shuts its half down and reports release on every exit.
            while let Some(transmit) = queue.pop() {
                // The claim is the dispatch point: a packet the engine revoked,
                // or one past its deadline or readiness horizon, never leaves.
                if !transmit.claim_for_send(Instant::now()) {
                    continue;
                }
                let (urgent, packet) = (transmit.urgent, transmit.packet);
                let timeout = if urgent {
                    urgent_deadline
                } else {
                    request_deadline
                };
                if let Err(reason) = writer.half().write_packet(&packet, timeout) {
                    let _ = loopback.send(Input::TransportFailed(epoch, reason));
                    return;
                }
            }
        })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails its first `failures` shutdowns, then proves release.
    struct SlowHalf {
        failures: usize,
    }

    impl DeviceHalf for SlowHalf {
        fn shutdown(&mut self, _bound: Duration) -> Result<(), String> {
            if self.failures == 0 {
                return Ok(());
            }
            self.failures -= 1;
            Err("transfer still pending".into())
        }
    }

    #[test]
    fn held_half_is_retried_by_the_next_wait_when_no_reaper_runs() {
        let barrier = ReleaseBarrier::new();
        barrier.register_connection();
        barrier.half_released();
        // As if the reaper thread could not start: only the barrier holds it.
        barrier.hold(Box::new(SlowHalf { failures: 1 }));

        assert!(
            !barrier.wait(Duration::ZERO),
            "release is not reported early"
        );
        assert!(
            barrier.wait(Duration::from_secs(5)),
            "the next attempt reaps it"
        );
    }

    struct BudgetHalf(Arc<Mutex<Vec<Duration>>>);

    impl DeviceHalf for BudgetHalf {
        fn shutdown(&mut self, bound: Duration) -> Result<(), String> {
            self.0.lock().unwrap().push(bound);
            thread::sleep(bound);
            Err("still pending".into())
        }
    }

    #[test]
    fn zero_release_budget_never_starts_a_shutdown() {
        let barrier = ReleaseBarrier::new();
        barrier.register_connection();
        barrier.half_released();
        let calls = Arc::new(Mutex::new(Vec::new()));
        barrier.hold(Box::new(BudgetHalf(Arc::clone(&calls))));
        assert!(!barrier.wait(Duration::ZERO));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn shutdown_retry_receives_only_the_remaining_wait_budget() {
        let barrier = ReleaseBarrier::new();
        barrier.register_connection();
        barrier.half_released();
        let calls = Arc::new(Mutex::new(Vec::new()));
        barrier.hold(Box::new(BudgetHalf(Arc::clone(&calls))));
        let budget = Duration::from_millis(20);
        assert!(!barrier.wait(budget));
        let calls = calls.lock().unwrap();
        assert!(!calls.is_empty());
        assert!(calls.iter().all(|bound| *bound <= budget));
    }
    #[test]
    fn release_wait_does_not_wait_for_another_reapers_mutex() {
        let barrier = ReleaseBarrier::new();
        barrier.register_connection();
        let _held_by_reaper = barrier.held.lock().unwrap();
        assert!(!barrier.wait(Duration::ZERO));
    }
}
