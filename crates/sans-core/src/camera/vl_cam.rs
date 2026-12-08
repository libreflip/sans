//! Linux V4L2 adapters for the fixed Sans Camera profile.

use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use rscam::{
    Camera, Config, CtrlData, IntervalInfo, ResolutionInfo, CID_AUTOGAIN, CID_AUTO_WHITE_BALANCE,
    CID_EXPOSURE_ABSOLUTE, CID_EXPOSURE_AUTO, CID_GAIN, CID_WHITE_BALANCE_TEMPERATURE,
    EXPOSURE_MANUAL,
};
use thiserror::Error;

use super::{
    acquisition::{capture_fresh_frame, CAPTURE_BUFFERS},
    jpeg::decode_camera_jpeg,
    resolve_live_camera_identities, resolve_live_camera_identity, CameraCaptureError, CameraRole,
    CapturePairMachine, CapturedFrame, RoleCamera,
};
use crate::config::{CameraRoleProfile, PreparedMachineProfile};
use crate::controller::{MachineFactory, SetupBlocker, SetupDiagnostic};

const FRAME_WIDTH: u32 = 3840;
const FRAME_HEIGHT: u32 = 2160;
const MJPEG: &[u8; 4] = b"MJPG";

/// Opens the two commissioned V4L2 Camera identities on the controller thread.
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
    let profile = match role {
        CameraRole::Left => &prepared.profile().cameras.left,
        CameraRole::Right => &prepared.profile().cameras.right,
    };
    let path = resolve_live_camera_identity(role, Path::new(&profile.identity))?;
    let mut camera = V4lRoleCamera::open(role, &path, profile, capture_limit(prepared))?;
    camera.capture().map_err(CameraDiagnosticError::from)
}

impl MachineFactory for V4lCameraMachineFactory {
    type Machine = CapturePairMachine;

    fn odrive_opener(&mut self) -> Box<dyn sans_odrive::FibreOpener> {
        Box::new(sans_odrive::UsbFibreOpener)
    }

    fn open(
        self,
        prepared: &PreparedMachineProfile,
    ) -> Result<(Self::Machine, Vec<SetupDiagnostic>), Vec<SetupBlocker>> {
        let cameras = &prepared.profile().cameras;
        let (left_path, right_path) = resolve_live_camera_identities(
            Path::new(&cameras.left.identity),
            Path::new(&cameras.right.identity),
        )?;
        let limit = capture_limit(prepared);
        let left = V4lRoleCamera::open(CameraRole::Left, &left_path, &cameras.left, limit);
        let right = V4lRoleCamera::open(CameraRole::Right, &right_path, &cameras.right, limit);
        let mut blockers = Vec::new();
        if let Err(blocker) = &left {
            blockers.push(blocker.clone());
        }
        if let Err(blocker) = &right {
            blockers.push(blocker.clone());
        }
        if !blockers.is_empty() {
            return Err(blockers);
        }

        let machine = CapturePairMachine::new(Box::new(left.unwrap()), Box::new(right.unwrap()))
            .map_err(|error| vec![SetupBlocker::new(error.to_string())])?;
        Ok((
            machine,
            vec![
                SetupDiagnostic::ready("Left Camera", format!("Ready at {}", left_path.display())),
                SetupDiagnostic::ready(
                    "Right Camera",
                    format!("Ready at {}", right_path.display()),
                ),
            ],
        ))
    }
}

/// The profile's `timeouts.camera_capture_ms`.
fn capture_limit(prepared: &PreparedMachineProfile) -> Duration {
    Duration::from_millis(prepared.profile().timeouts.camera_capture_ms)
}

struct V4lRoleCamera {
    role: CameraRole,
    path: PathBuf,
    profile: CameraRoleProfile,
    capture_limit: Duration,
    /// None after a failed frame; the next capture opens the device again.
    stream: Option<Stream>,
}

/// One open, streaming device.
struct Stream {
    backend: Camera,
    /// rscam's own device handle, found in `/proc/self/fd`, so a capture can
    /// wait for a frame with a time limit. rscam alone waits forever.
    fd: RawFd,
}

impl V4lRoleCamera {
    fn open(
        role: CameraRole,
        path: &Path,
        profile: &CameraRoleProfile,
        capture_limit: Duration,
    ) -> Result<Self, SetupBlocker> {
        let stream = open_stream(role, path, profile)?;
        Ok(Self {
            role,
            path: path.to_path_buf(),
            profile: profile.clone(),
            capture_limit,
            stream: Some(stream),
        })
    }
}

/// Open the device, check and fix its profile and start streaming.
fn open_stream(
    role: CameraRole,
    path: &Path,
    profile: &CameraRoleProfile,
) -> Result<Stream, SetupBlocker> {
    let blocker = |detail: String| {
        SetupBlocker::new(format!("{role} Camera device {} {detail}", path.display()))
    };
    let before = device_handles(path)
        .map_err(|error| blocker(format!("cannot be found in /proc/self/fd: {error}")))?;
    let path_text = path.to_str().ok_or_else(|| {
        SetupBlocker::new(format!(
            "{role} Camera device path {} is not valid UTF-8",
            path.display()
        ))
    })?;
    let mut backend =
        Camera::new(path_text).map_err(|error| blocker(format!("cannot be opened: {error}")))?;
    let after = device_handles(path)
        .map_err(|error| blocker(format!("cannot be found in /proc/self/fd: {error}")))?;
    let fd = opened_handle(&before, &after)
        .ok_or_else(|| blocker("opened, but has no single new handle in /proc/self/fd".into()))?;
    verify_fixed_profile(role, path, &backend)?;
    apply_fixed_controls(role, path, &backend, profile)?;
    let interval = select_interval(role, path, &backend)?;
    backend
        .start(&capture_config(interval))
        .map_err(|error| blocker(format!("rejected 3840x2160 MJPEG: {error}")))?;
    Ok(Stream { backend, fd })
}

impl RoleCamera for V4lRoleCamera {
    fn role(&self) -> CameraRole {
        self.role
    }

    fn capture(&mut self) -> Result<CapturedFrame, CameraCaptureError> {
        let stream = match &mut self.stream {
            Some(stream) => stream,
            stream => {
                stream.insert(open_stream(self.role, &self.path, &self.profile).map_err(
                    |blocker| CameraCaptureError::acquisition(self.role, blocker.summary),
                )?)
            }
        };
        let deadline = Instant::now() + self.capture_limit;
        let frame = match capture_fresh_frame(|| {
            wait_for_frame(stream.fd, deadline, self.capture_limit)?;
            stream.backend.capture()
        }) {
            Ok(frame) => frame,
            Err(error) => {
                // A Camera that stalled often recovers once reopened, and
                // rscam cannot restart a stopped stream, so drop the device.
                self.stream = None;
                return Err(CameraCaptureError::acquisition(
                    self.role,
                    error.to_string(),
                ));
            }
        };
        let captured_at = SystemTime::now();
        if frame.resolution != (FRAME_WIDTH, FRAME_HEIGHT) || frame.format != *MJPEG {
            return Err(CameraCaptureError::Profile {
                role: self.role,
                detail: format!(
                    "expected 3840x2160 MJPEG, received {}x{} {:?}",
                    frame.resolution.0, frame.resolution.1, frame.format
                ),
            });
        }
        let jpeg = frame.to_vec();
        drop(frame);

        let decoded = decode_camera_jpeg(&jpeg)
            .map_err(|error| CameraCaptureError::decode(self.role, error))?;
        if decoded.dimensions() != (FRAME_WIDTH, FRAME_HEIGHT) {
            return Err(CameraCaptureError::Profile {
                role: self.role,
                detail: format!(
                    "decoded MJPEG dimensions are {}x{}, expected 3840x2160",
                    decoded.width(),
                    decoded.height()
                ),
            });
        }

        CapturedFrame::from_unrotated_rgb8(
            self.role,
            decoded.width(),
            decoded.height(),
            decoded.into_raw(),
            captured_at,
            self.profile.rotation_degrees,
            self.profile.crop,
        )
        .map_err(|error| CameraCaptureError::Geometry {
            role: self.role,
            detail: error.to_string(),
        })
    }
}

/// Wait until the device has a frame to dequeue, or fail at `deadline`.
fn wait_for_frame(fd: RawFd, deadline: Instant, limit: Duration) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `poll` points at one valid pollfd for the length of the call.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("sent no frame within {} ms", limit.as_millis()),
                ))
            }
            ready if ready > 0 => {
                return if poll.revents & libc::POLLIN != 0 {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "reported a device error (poll events {:#x})",
                        poll.revents
                    )))
                };
            }
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// The open handles in this process that point at `path`'s device. A handle
/// that closes while the list is read is skipped.
fn device_handles(path: &Path) -> io::Result<Vec<RawFd>> {
    let device = fs::canonicalize(path)?;
    let mut handles = Vec::new();
    for entry in fs::read_dir("/proc/self/fd")? {
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        if fs::read_link(entry.path()).is_ok_and(|target| target == device) {
            handles.push(fd);
        }
    }
    Ok(handles)
}

/// The one handle in `after` that was not in `before`.
fn opened_handle(before: &[RawFd], after: &[RawFd]) -> Option<RawFd> {
    let mut new = after.iter().filter(|fd| !before.contains(fd));
    match (new.next(), new.next()) {
        (Some(&fd), None) => Some(fd),
        _ => None,
    }
}

fn capture_config(interval: (u32, u32)) -> Config<'static> {
    Config {
        interval,
        resolution: (FRAME_WIDTH, FRAME_HEIGHT),
        format: MJPEG,
        nbuffers: CAPTURE_BUFFERS,
        ..Default::default()
    }
}

fn verify_fixed_profile(
    role: CameraRole,
    path: &Path,
    backend: &Camera,
) -> Result<(), SetupBlocker> {
    let formats = backend
        .formats()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            SetupBlocker::new(format!(
                "{role} Camera device {} cannot list pixel formats: {error}",
                path.display()
            ))
        })?;
    if !formats.iter().any(|format| format.format == *MJPEG) {
        return Err(SetupBlocker::new(format!(
            "{role} Camera device {} does not expose MJPEG",
            path.display()
        )));
    }
    let resolutions = backend.resolutions(MJPEG).map_err(|error| {
        SetupBlocker::new(format!(
            "{role} Camera device {} cannot list MJPEG resolutions: {error}",
            path.display()
        ))
    })?;
    if !resolution_supported(&resolutions, (FRAME_WIDTH, FRAME_HEIGHT)) {
        return Err(SetupBlocker::new(format!(
            "{role} Camera device {} does not expose 3840x2160 MJPEG",
            path.display()
        )));
    }
    Ok(())
}

/// Fixes the image controls the profile names; omitted ones keep the Camera's own behaviour.
///
/// Every value is checked against its control's reported type, range and step before any control
/// is written, so a value outside what the Camera reports leaves all of its controls as they were.
/// A write the Camera still rejects blocks Setup after the controls before it have been set.
fn apply_fixed_controls(
    role: CameraRole,
    path: &Path,
    backend: &Camera,
    profile: &CameraRoleProfile,
) -> Result<(), SetupBlocker> {
    let blocker = |detail: String| {
        SetupBlocker::new(format!("{role} Camera device {} {detail}", path.display()))
    };
    let check = |id: u32, control: &str, field: &str, value: u32| {
        let control = backend
            .get_control(id)
            .map_err(|error| blocker(format!("has no {control} control: {error}")))?;
        integer_value_problem(&control.data, field, value)
            .map_or(Ok(()), |problem| Err(blocker(problem)))
    };
    let set = |id: u32, value: i64, what: &str| {
        backend
            .set_control(id, value)
            .map_err(|error| blocker(format!("rejected {what}: {error}")))
    };
    // Turns an automatic mode off when the Camera has one; a Camera without it has nothing to
    // override the fixed value.
    let disable_if_present = |id: u32, what: &str| match backend.get_control(id) {
        Ok(_) => set(id, 0, what),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        Err(error) => Err(blocker(format!("cannot query {what}: {error}"))),
    };

    if let Some(exposure) = profile.exposure_100us {
        check(
            CID_EXPOSURE_ABSOLUTE,
            "absolute exposure",
            "exposure_100us",
            exposure,
        )?;
    }
    if let Some(kelvin) = profile.white_balance_kelvin {
        check(
            CID_WHITE_BALANCE_TEMPERATURE,
            "white balance temperature",
            "white_balance_kelvin",
            kelvin,
        )?;
    }
    if let Some(gain) = profile.gain {
        check(CID_GAIN, "gain", "gain", gain)?;
    }

    if let Some(exposure) = profile.exposure_100us {
        set(
            CID_EXPOSURE_AUTO,
            i64::from(EXPOSURE_MANUAL),
            "manual exposure mode",
        )?;
        set(
            CID_EXPOSURE_ABSOLUTE,
            i64::from(exposure),
            &format!("exposure_100us {exposure}"),
        )?;
    }
    if let Some(kelvin) = profile.white_balance_kelvin {
        disable_if_present(CID_AUTO_WHITE_BALANCE, "automatic white balance")?;
        set(
            CID_WHITE_BALANCE_TEMPERATURE,
            i64::from(kelvin),
            &format!("white_balance_kelvin {kelvin}"),
        )?;
    }
    if let Some(gain) = profile.gain {
        disable_if_present(CID_AUTOGAIN, "automatic gain")?;
        set(CID_GAIN, i64::from(gain), &format!("gain {gain}"))?;
    }
    Ok(())
}

/// Describes why `value` cannot be written to an integer control, or `None` when it can.
fn integer_value_problem(data: &CtrlData, field: &str, value: u32) -> Option<String> {
    let CtrlData::Integer {
        minimum,
        maximum,
        step,
        ..
    } = *data
    else {
        return Some(format!("reports a non-integer control for {field}"));
    };
    let value = i64::from(value);
    let (minimum, maximum, step) = (i64::from(minimum), i64::from(maximum), i64::from(step));
    if !(minimum..=maximum).contains(&value) {
        return Some(format!(
            "accepts {field} from {minimum} to {maximum}, not {value}"
        ));
    }
    if step > 1 && (value - minimum) % step != 0 {
        return Some(format!(
            "accepts {field} in steps of {step} from {minimum}, not {value}"
        ));
    }
    None
}

fn resolution_supported(info: &ResolutionInfo, requested: (u32, u32)) -> bool {
    match info {
        ResolutionInfo::Discretes(resolutions) => resolutions.contains(&requested),
        ResolutionInfo::Stepwise { min, max, step } => {
            requested.0 >= min.0
                && requested.0 <= max.0
                && requested.1 >= min.1
                && requested.1 <= max.1
                && step_matches(requested.0, min.0, step.0)
                && step_matches(requested.1, min.1, step.1)
        }
    }
}

fn step_matches(value: u32, minimum: u32, step: u32) -> bool {
    step == 0 || (value - minimum).is_multiple_of(step)
}

fn select_interval(
    role: CameraRole,
    path: &Path,
    backend: &Camera,
) -> Result<(u32, u32), SetupBlocker> {
    let intervals = backend
        .intervals(MJPEG, (FRAME_WIDTH, FRAME_HEIGHT))
        .map_err(|error| {
            SetupBlocker::new(format!(
                "{role} Camera device {} cannot list 3840x2160 MJPEG frame intervals: {error}",
                path.display()
            ))
        })?;
    match intervals {
        IntervalInfo::Discretes(intervals) => intervals.first().copied().ok_or_else(|| {
            SetupBlocker::new(format!(
                "{role} Camera device {} exposes no 3840x2160 MJPEG frame interval",
                path.display()
            ))
        }),
        IntervalInfo::Stepwise { min, .. } => Ok(min),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use rscam::{CtrlData, ResolutionInfo};

    use super::{
        device_handles, integer_value_problem, opened_handle, resolution_supported, wait_for_frame,
    };

    #[test]
    fn a_frame_wait_ends_at_the_capture_limit() {
        let (reader, _writer) = io::pipe().unwrap();
        let limit = Duration::from_millis(20);
        let error = wait_for_frame(reader.as_raw_fd(), Instant::now() + limit, limit).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "sent no frame within 20 ms");
    }

    #[test]
    fn a_frame_wait_returns_once_the_device_is_readable() {
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"x").unwrap();
        let limit = Duration::from_secs(5);
        wait_for_frame(reader.as_raw_fd(), Instant::now() + limit, limit).unwrap();
    }

    #[test]
    fn the_opened_device_handle_is_found_in_proc() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let before = device_handles(file.path()).unwrap();
        let reopened = std::fs::File::open(file.path()).unwrap();
        let after = device_handles(file.path()).unwrap();
        assert_eq!(opened_handle(&before, &after), Some(reopened.as_raw_fd()));
        assert_eq!(opened_handle(&after, &after), None);
    }

    fn integer(minimum: i32, maximum: i32, step: i32) -> CtrlData {
        CtrlData::Integer {
            value: minimum,
            default: minimum,
            minimum,
            maximum,
            step,
        }
    }

    #[test]
    fn fixed_control_values_must_fit_the_reported_range_and_step() {
        let temperature = integer(2800, 6500, 10);
        assert_eq!(
            integer_value_problem(&temperature, "white_balance_kelvin", 4600),
            None
        );
        assert_eq!(
            integer_value_problem(&temperature, "white_balance_kelvin", 2700).as_deref(),
            Some("accepts white_balance_kelvin from 2800 to 6500, not 2700")
        );
        assert_eq!(
            integer_value_problem(&temperature, "white_balance_kelvin", 4605).as_deref(),
            Some("accepts white_balance_kelvin in steps of 10 from 2800, not 4605")
        );
        assert_eq!(integer_value_problem(&integer(0, 100, 1), "gain", 0), None);
        assert_eq!(
            integer_value_problem(&integer(0, 100, 0), "gain", u32::MAX).as_deref(),
            Some("accepts gain from 0 to 100, not 4294967295")
        );
        assert_eq!(
            integer_value_problem(
                &CtrlData::Boolean {
                    value: false,
                    default: false
                },
                "gain",
                1
            )
            .as_deref(),
            Some("reports a non-integer control for gain")
        );
    }

    #[test]
    fn fixed_resolution_must_be_explicitly_supported() {
        assert!(resolution_supported(
            &ResolutionInfo::Discretes(vec![(1920, 1080), (3840, 2160)]),
            (3840, 2160)
        ));
        assert!(!resolution_supported(
            &ResolutionInfo::Discretes(vec![(1920, 1080)]),
            (3840, 2160)
        ));
        assert!(resolution_supported(
            &ResolutionInfo::Stepwise {
                min: (640, 480),
                max: (3840, 2160),
                step: (16, 16),
            },
            (3840, 2160)
        ));
    }
}
