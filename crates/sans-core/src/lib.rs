//! sans-core – Libreflip backend daemon core library
//!
//! Diagnostics and failures go through the `log` facade; each executable
//! installs the logger that prints them.

mod camera;
mod config;
mod controller;
mod device_values;
#[cfg(feature = "test-support")]
pub mod test_support;

#[cfg(target_os = "linux")]
pub use crate::camera::{
    capture_configured_camera, CameraDiagnosticError, V4lCameraMachineFactory,
};
pub use crate::config::{
    prepare_machine_profile, resolve_machine_profile_path, BoardProfile, CameraProfiles,
    CameraRoleProfile, CropGeometry, LiftAxisProfile, LiftDirection, MachineProfile, MotionProfile,
    OdriveProfile, PageWidthProfile, PickupProfile, PreparedMachineProfile, ProfileSaveError,
    StartupError, TimeoutProfile, MACHINE_PROFILE_TEMPLATE,
};
pub use crate::controller::{
    bootstrap, CapturePreview, CaptureStatus, ControllerClosed, ControllerHandle, ControllerIntent,
    ControllerMachine, ControllerSnapshot, Led, LiftAxisStatus, MachineBoard, MachineEvent,
    MachineFactory, MachineScreen, OpenedBoard, PageWidthEntry, Relay, ScanBlock, ScanReadiness,
    ScanView, SetupBlocker, SetupDiagnostic, SetupState, TelemetrySummary, VacuumCalibration,
};
pub use crate::device_values::{camera_settings, lift_settings, link_settings};
