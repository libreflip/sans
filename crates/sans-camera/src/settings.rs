//! Plain values a caller passes to open one Camera role.

use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::CameraRole;

/// A post-rotation Camera crop rectangle in pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CropGeometry {
    /// Horizontal origin from the left edge.
    pub x: u32,
    /// Vertical origin from the top edge.
    pub y: u32,
    /// Nonzero crop width.
    pub width: u32,
    /// Nonzero crop height.
    pub height: u32,
}

/// How one Camera role is opened and captured.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CameraSettings {
    /// Clockwise quarter-turn rotation in degrees.
    pub rotation_degrees: u16,
    /// Full-page preview crop in post-rotation pixels.
    pub crop: CropGeometry,
    /// Fixed manual exposure in V4L2 `exposure_time_absolute` units of 100 µs.
    /// `None` leaves the Camera's own exposure mode unchanged.
    pub exposure_100us: Option<u32>,
    /// Fixed manual white balance in Kelvin. `None` leaves the Camera's own
    /// white-balance mode unchanged.
    pub white_balance_kelvin: Option<u32>,
    /// Fixed gain in the Camera's own units. `None` leaves it unchanged.
    pub gain: Option<u32>,
    /// Maximum wait for one capture.
    pub capture_limit: Duration,
}

impl CameraSettings {
    /// Check the structural rules the Camera code relies on.
    ///
    /// Opening a Camera runs this check first. Operator-facing limits, such
    /// as crops inside the frame, belong to whoever builds the settings.
    pub fn check(&self) -> Result<(), CameraSettingsError> {
        if !matches!(self.rotation_degrees, 0 | 90 | 180 | 270) {
            return Err(CameraSettingsError::UnsupportedRotation(
                self.rotation_degrees,
            ));
        }
        if self.crop.width == 0 || self.crop.height == 0 {
            return Err(CameraSettingsError::EmptyCrop {
                width: self.crop.width,
                height: self.crop.height,
            });
        }
        if self.capture_limit.is_zero() {
            return Err(CameraSettingsError::ZeroCaptureLimit);
        }
        Ok(())
    }
}

/// Settings that break a structural rule of the Camera code.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum CameraSettingsError {
    /// The rotation is not a clockwise quarter turn.
    #[error("rotation must be 0, 90, 180, or 270 degrees, got {0}")]
    UnsupportedRotation(u16),
    /// The crop has no pixels.
    #[error("crop must have a nonzero width and height, got {width}x{height}")]
    EmptyCrop {
        /// Requested width.
        width: u32,
        /// Requested height.
        height: u32,
    },
    /// A zero capture limit fails every capture.
    #[error("capture limit must be greater than zero")]
    ZeroCaptureLimit,
}

/// One Camera role could not be opened.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum CameraOpenError {
    /// The settings break a structural rule.
    #[error("{role} Camera settings are invalid: {problem}")]
    Settings {
        /// Role being opened.
        role: CameraRole,
        /// The broken rule.
        problem: CameraSettingsError,
    },
    /// The device path cannot be handed to V4L2.
    #[error("{role} Camera device path {} is not valid UTF-8", path.display())]
    PathNotUtf8 {
        /// Role being opened.
        role: CameraRole,
        /// The resolved device path.
        path: PathBuf,
    },
    /// The device could not be opened, or does not offer the fixed profile.
    #[error("{role} Camera device {} {detail}", path.display())]
    Device {
        /// Role being opened.
        role: CameraRole,
        /// The resolved device path.
        path: PathBuf,
        /// What the device did, phrased to follow its path.
        detail: String,
    },
}
