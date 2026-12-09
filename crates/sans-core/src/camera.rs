//! Adapters that present the `sans-camera` Cameras to the controller.
//!
//! The camera crate ends at the Capture pair and does not know the controller.
//! This module implements the controller's Machine seam for a Camera pair,
//! turns Camera open failures into Setup blockers, resolves the profile's
//! Camera identities and, on Linux, composes the V4L2 Machine factory.

#[cfg(any(target_os = "linux", test))]
use std::fs;
#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", test))]
use sans_camera::CameraRole;
use sans_camera::{CameraOpenError, CameraPair, CapturePair, CapturePairError};

use crate::controller::{ControllerMachine, SetupBlocker};

#[cfg(target_os = "linux")]
pub use self::v4l2::{capture_configured_camera, CameraDiagnosticError, V4lCameraMachineFactory};

impl ControllerMachine for CameraPair {
    fn capture_pair(&mut self) -> Result<CapturePair, CapturePairError> {
        self.capture()
    }
}

impl From<CameraOpenError> for SetupBlocker {
    fn from(error: CameraOpenError) -> Self {
        Self::new(error.to_string())
    }
}

#[cfg(any(target_os = "linux", test))]
fn resolve_live_camera_identities(
    left: &Path,
    right: &Path,
) -> Result<(PathBuf, PathBuf), Vec<SetupBlocker>> {
    let mut blockers = Vec::new();
    let left = resolve_live_camera_identity(CameraRole::Left, left).map_err(|blocker| {
        blockers.push(blocker);
    });
    let right = resolve_live_camera_identity(CameraRole::Right, right).map_err(|blocker| {
        blockers.push(blocker);
    });
    if !blockers.is_empty() {
        return Err(blockers);
    }
    let (left, right) = (left.unwrap(), right.unwrap());
    if left == right {
        return Err(vec![SetupBlocker::new(format!(
            "Left and Right Camera identities resolve to the same live device {}",
            left.display()
        ))]);
    }
    Ok((left, right))
}

#[cfg(any(target_os = "linux", test))]
fn resolve_live_camera_identity(
    role: CameraRole,
    identity: &Path,
) -> Result<PathBuf, SetupBlocker> {
    let resolved = match fs::canonicalize(identity) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Err(SetupBlocker::new(format!(
                "{role} Camera identity {} cannot be resolved: {error}",
                identity.display()
            )));
        }
    };
    let is_video_node = resolved
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("video"))
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()));
    if !is_video_node {
        return Err(SetupBlocker::new(format!(
            "{role} Camera identity {} resolves to {}, not a videoN device node",
            identity.display(),
            resolved.display()
        )));
    }
    Ok(resolved)
}

#[cfg(target_os = "linux")]
mod v4l2 {
    use std::path::Path;

    use sans_camera::{
        CameraCaptureError, CameraPair, CameraRole, CapturedFrame, RoleCamera, V4lCamera,
    };
    use thiserror::Error;

    use super::{resolve_live_camera_identities, resolve_live_camera_identity};
    use crate::config::PreparedMachineProfile;
    use crate::controller::{MachineFactory, SetupBlocker, SetupDiagnostic};
    use crate::device_values::camera_settings;

    /// Opens the two commissioned V4L2 Camera identities on the Machine thread.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct V4lCameraMachineFactory;

    /// Failure from the non-persistent single-role Camera diagnostic path.
    #[derive(Clone, Debug, Error, Eq, PartialEq)]
    pub enum CameraDiagnosticError {
        /// The configured Camera identity or fixed profile is not ready.
        #[error("{0}")]
        Setup(String),
        /// Acquisition, decode, rotation, or crop processing failed.
        #[error(transparent)]
        Capture(#[from] CameraCaptureError),
    }

    impl From<SetupBlocker> for CameraDiagnosticError {
        fn from(blocker: SetupBlocker) -> Self {
            Self::Setup(blocker.summary)
        }
    }

    /// Capture one configured Camera role for a standalone diagnostic.
    ///
    /// The caller decides whether and where to write the owned post-rotation frame.
    pub fn capture_configured_camera(
        prepared: &PreparedMachineProfile,
        role: CameraRole,
    ) -> Result<CapturedFrame, CameraDiagnosticError> {
        let profile = prepared.profile();
        let identity = match role {
            CameraRole::Left => &profile.cameras.left.identity,
            CameraRole::Right => &profile.cameras.right.identity,
        };
        let path = resolve_live_camera_identity(role, Path::new(identity))?;
        let mut camera = V4lCamera::open(role, &path, &camera_settings(profile, role))
            .map_err(SetupBlocker::from)?;
        camera.capture().map_err(CameraDiagnosticError::from)
    }

    impl MachineFactory for V4lCameraMachineFactory {
        type Machine = CameraPair;

        fn odrive_opener(&mut self) -> Box<dyn sans_odrive::FibreOpener> {
            Box::new(sans_odrive::UsbFibreOpener)
        }

        fn open(
            self,
            prepared: &PreparedMachineProfile,
        ) -> Result<(Self::Machine, Vec<SetupDiagnostic>), Vec<SetupBlocker>> {
            let profile = prepared.profile();
            let (left_path, right_path) = resolve_live_camera_identities(
                Path::new(&profile.cameras.left.identity),
                Path::new(&profile.cameras.right.identity),
            )?;
            let open = |role, path: &Path| {
                V4lCamera::open(role, path, &camera_settings(profile, role))
                    .map_err(SetupBlocker::from)
            };
            let left = open(CameraRole::Left, &left_path);
            let right = open(CameraRole::Right, &right_path);
            let (left, right) = match (left, right) {
                (Ok(left), Ok(right)) => (left, right),
                (left, right) => {
                    return Err([left.err(), right.err()].into_iter().flatten().collect())
                }
            };

            let machine = CameraPair::new(Box::new(left), Box::new(right))
                .map_err(|error| vec![SetupBlocker::new(error.to_string())])?;
            Ok((
                machine,
                vec![
                    SetupDiagnostic::ready(
                        "Left Camera",
                        format!("Ready at {}", left_path.display()),
                    ),
                    SetupDiagnostic::ready(
                        "Right Camera",
                        format!("Ready at {}", right_path.display()),
                    ),
                ],
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::resolve_live_camera_identities;

    #[test]
    fn live_camera_identities_must_resolve_to_distinct_video_devices() {
        let temp = tempfile::tempdir().unwrap();
        let device = temp.path().join("video0");
        let left = temp.path().join("left-camera");
        let right = temp.path().join("right-camera");
        fs::write(&device, []).unwrap();
        symlink(&device, &left).unwrap();
        symlink(&device, &right).unwrap();

        let blockers = resolve_live_camera_identities(&left, &right).unwrap_err();

        assert_eq!(blockers.len(), 1);
        assert!(blockers[0].summary.contains("same live device"));
    }

    #[test]
    fn missing_and_mismatched_live_camera_identities_report_both_roles() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("missing-left");
        let non_camera = temp.path().join("ttyACM0");
        let right = temp.path().join("right-camera");
        fs::write(&non_camera, []).unwrap();
        symlink(&non_camera, &right).unwrap();

        let blockers = resolve_live_camera_identities(&left, &right).unwrap_err();

        assert_eq!(blockers.len(), 2);
        assert!(blockers[0].summary.contains("Left Camera identity"));
        assert!(blockers[0].summary.contains("cannot be resolved"));
        assert!(blockers[1].summary.contains("Right Camera identity"));
        assert!(blockers[1].summary.contains("not a videoN device node"));
    }
}
