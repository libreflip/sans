//! A scripted Camera role for tests, behind the `test-support` feature.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::{CameraCaptureError, CameraRole, CapturedFrame, RoleCamera};

/// What a [`ScriptedCamera`] does on one capture call. The last step repeats.
#[derive(Clone, Debug)]
pub enum Step {
    /// Return this frame immediately.
    Frame(CapturedFrame),
    /// Wait until the gate opens, then return this frame.
    Gated(CapturedFrame, Gate),
    /// Fail with a retryable acquisition error for this camera's role.
    Fail(String),
    /// Fail with exactly this error.
    Error(CameraCaptureError),
}

/// A latch that holds gated captures until the test releases them.
///
/// There is no wall-clock deadline: a slow host, such as the emulated
/// AArch64 job, must not release a capture the test still holds. The
/// [`GateRelease`] opens the gate when the test calls it or drops it, so a
/// failing test never leaves a capture waiting.
#[derive(Clone, Debug)]
pub struct Gate(Arc<(Mutex<bool>, Condvar)>);

/// The test's handle on a [`Gate`]. Opens the gate when dropped.
#[derive(Debug)]
pub struct GateRelease(Gate);

impl Gate {
    /// A closed gate and the handle that opens it.
    pub fn closed() -> (Self, GateRelease) {
        let gate = Self(Arc::default());
        (gate.clone(), GateRelease(gate))
    }

    fn open(&self) {
        let (open, changed) = &*self.0;
        *open.lock().unwrap_or_else(PoisonError::into_inner) = true;
        changed.notify_all();
    }

    fn wait(&self) {
        let (open, changed) = &*self.0;
        let guard = open.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            changed
                .wait_while(guard, |open| !*open)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

impl GateRelease {
    /// Let every waiting and future gated capture finish.
    pub fn open(self) {}
}

impl Drop for GateRelease {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// A shared count of one camera's capture calls.
#[derive(Clone, Debug, Default)]
pub struct CaptureCount(Arc<AtomicUsize>);

impl CaptureCount {
    /// Capture calls so far.
    pub fn get(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// A Camera role that plays a script of [`Step`]s.
pub struct ScriptedCamera {
    role: CameraRole,
    steps: VecDeque<Step>,
    calls: CaptureCount,
}

impl ScriptedCamera {
    /// A camera for `role` that plays `steps` in order, then repeats the last.
    pub fn new(role: CameraRole, steps: impl IntoIterator<Item = Step>) -> Self {
        let steps: VecDeque<_> = steps.into_iter().collect();
        assert!(!steps.is_empty(), "camera script is empty");
        Self {
            role,
            steps,
            calls: CaptureCount::default(),
        }
    }

    /// A handle on this camera's capture call count.
    pub fn calls(&self) -> CaptureCount {
        self.calls.clone()
    }
}

impl RoleCamera for ScriptedCamera {
    fn role(&self) -> CameraRole {
        self.role
    }

    fn capture(&mut self) -> Result<CapturedFrame, CameraCaptureError> {
        self.calls.0.fetch_add(1, Ordering::SeqCst);
        let step = if self.steps.len() > 1 {
            self.steps.pop_front().unwrap()
        } else {
            self.steps.front().cloned().unwrap()
        };
        match step {
            Step::Frame(frame) => Ok(frame),
            Step::Gated(frame, gate) => {
                gate.wait();
                Ok(frame)
            }
            Step::Fail(detail) => Err(CameraCaptureError::acquisition(self.role, detail)),
            Step::Error(error) => Err(error),
        }
    }
}
