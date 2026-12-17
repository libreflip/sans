//! Scripted fake cameras behind the existing Machine factory seam.

use sans_camera::scripted::{CaptureCount, ScriptedCamera};
use sans_camera::{CameraPair, CameraRole};
use sans_core::test_support::QuietBoard;
use sans_core::{
    MachineBoard, MachineFactory, OpenedBoard, PreparedMachineProfile, SetupBlocker,
    SetupDiagnostic,
};
use sans_odrive::fake_fibre::{FakeFibre, FakeOpener, IS_HOMED, TRAJECTORY_DONE};
use sans_odrive::FibreOpener;

pub use sans_camera::scripted::{Gate, GateRelease, Step};

/// Capture call counts per role.
#[derive(Clone, Debug, Default)]
pub struct CaptureCalls {
    left: CaptureCount,
    right: CaptureCount,
}

impl CaptureCalls {
    /// Calls to the Left camera so far.
    pub fn left(&self) -> usize {
        self.left.get()
    }

    /// Calls to the Right camera so far.
    pub fn right(&self) -> usize {
        self.right.get()
    }
}

/// Scripted Left and Right cameras and their call counters.
fn scripted_pair(
    left: Vec<Step>,
    right: Vec<Step>,
) -> (ScriptedCamera, ScriptedCamera, CaptureCalls) {
    let left = ScriptedCamera::new(CameraRole::Left, left);
    let right = ScriptedCamera::new(CameraRole::Right, right);
    let calls = CaptureCalls {
        left: left.calls(),
        right: right.calls(),
    };
    (left, right, calls)
}

/// A Machine factory that opens scripted cameras or reports Setup blockers.
pub enum FixtureFactory {
    Cameras {
        left: ScriptedCamera,
        right: ScriptedCamera,
    },
    Blocked(Vec<String>),
    /// Scripted cameras, a Monospace that answers every command and a fake
    /// ODrive whose native Home ends cleanly, so the whole scan workflow runs.
    Scanner {
        left: ScriptedCamera,
        right: ScriptedCamera,
        opener: FakeOpener,
    },
}

impl FixtureFactory {
    /// Scripted Left and Right cameras, plus their call counters.
    pub fn cameras(left: Vec<Step>, right: Vec<Step>) -> (Self, CaptureCalls) {
        let (left, right, calls) = scripted_pair(left, right);
        (Self::Cameras { left, right }, calls)
    }

    /// Like [`FixtureFactory::cameras`], with a Monospace and a lift axis that homes.
    pub fn scanner(left: Vec<Step>, right: Vec<Step>) -> (Self, CaptureCalls) {
        let mut board = FakeFibre::compatible();
        board.settle_after_one_read.insert(11, 1);
        board.set_bool(IS_HOMED, false);
        board.set_bool(TRAJECTORY_DONE, true);
        // Touchdown meets the book at -250 mm (8 mm per motor turn), so the
        // Capture cycle reaches its press hold and captures there.
        board.contact_turns = Some(-250.0 / 8.0);
        let (left, right, calls) = scripted_pair(left, right);
        (
            Self::Scanner {
                left,
                right,
                opener: FakeOpener::new(board),
            },
            calls,
        )
    }
}

impl MachineFactory for FixtureFactory {
    type Machine = CameraPair;

    fn odrive_opener(&mut self) -> Box<dyn FibreOpener> {
        match self {
            Self::Scanner { opener, .. } => Box::new(opener.clone()),
            // These fixtures have no lift axis: every open reports no ODrive.
            _ => Box::new(FakeOpener::absent()),
        }
    }

    fn open_board(&mut self, _profile: &PreparedMachineProfile) -> Option<OpenedBoard> {
        let Self::Scanner { .. } = self else {
            return None;
        };
        let board: Box<dyn MachineBoard> = Box::<QuietBoard>::default();
        Some(Ok((board, SetupDiagnostic::ready("Monospace", "fixture"))))
    }

    fn open(
        self,
        _profile: &PreparedMachineProfile,
    ) -> Result<(Self::Machine, Vec<SetupDiagnostic>), Vec<SetupBlocker>> {
        match self {
            Self::Cameras { left, right } | Self::Scanner { left, right, .. } => {
                { CameraPair::new(Box::new(left), Box::new(right)) }
                    .map(|machine| {
                        let ready = ["Left Camera", "Right Camera"]
                            .map(|component| SetupDiagnostic::ready(component, "Ready at fixture"));
                        (machine, ready.into())
                    })
                    .map_err(|error| vec![SetupBlocker::new(error.to_string())])
            }
            Self::Blocked(reasons) => Err(reasons.into_iter().map(SetupBlocker::new).collect()),
        }
    }
}
