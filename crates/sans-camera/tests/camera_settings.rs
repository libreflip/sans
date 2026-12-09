//! Camera settings are plain values checked against the Camera code's own rules.

use std::time::Duration;

use sans_camera::{CameraSettings, CameraSettingsError, CropGeometry};

fn settings() -> CameraSettings {
    CameraSettings {
        rotation_degrees: 90,
        crop: CropGeometry {
            x: 0,
            y: 0,
            width: 2160,
            height: 3840,
        },
        exposure_100us: Some(300),
        white_balance_kelvin: None,
        gain: None,
        capture_limit: Duration::from_millis(2000),
    }
}

#[test]
fn quarter_turn_rotations_with_a_crop_and_a_capture_limit_are_accepted() {
    for rotation_degrees in [0, 90, 180, 270] {
        let settings = CameraSettings {
            rotation_degrees,
            ..settings()
        };
        assert_eq!(settings.check(), Ok(()), "{rotation_degrees}");
    }
}

#[test]
fn rotation_that_is_not_a_quarter_turn_is_rejected() {
    let settings = CameraSettings {
        rotation_degrees: 45,
        ..settings()
    };
    assert_eq!(
        settings.check(),
        Err(CameraSettingsError::UnsupportedRotation(45))
    );
}

#[test]
fn crop_without_pixels_is_rejected() {
    let mut no_height = settings();
    no_height.crop.height = 0;
    assert_eq!(
        no_height.check(),
        Err(CameraSettingsError::EmptyCrop {
            width: 2160,
            height: 0
        })
    );

    let mut no_width = settings();
    no_width.crop.width = 0;
    assert_eq!(
        no_width.check(),
        Err(CameraSettingsError::EmptyCrop {
            width: 0,
            height: 3840
        })
    );
}

#[test]
fn zero_capture_limit_is_rejected() {
    let settings = CameraSettings {
        capture_limit: Duration::ZERO,
        ..settings()
    };
    assert_eq!(settings.check(), Err(CameraSettingsError::ZeroCaptureLimit));
}
