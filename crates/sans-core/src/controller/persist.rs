//! Page records and the attempt log of a Scan session directory.
//!
//! Each Page record is one quality-95 baseline JPEG under its zero-padded
//! Sequence number. The session's Vacuum calibration and then each Capture
//! attempt append one line to `scan.jsonl`. Writes go straight to their final paths: no staging,
//! fsync or manifest.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use serde::Serialize;

use super::calibration::VacuumCalibration;
use sans_camera::{CapturePair, CapturedFrame};

/// The attempt log's file name inside a Scan session directory.
/// The Scan session's append-only JSON Lines log (`scan.jsonl`, libreflip/sans#48).
/// Every line carries a `type`: `"calibration"` first, then one `"attempt"`
/// per Capture attempt.
pub(super) const ATTEMPT_LOG: &str = "scan.jsonl";

/// The JPEG quality of every Page record.
const JPEG_QUALITY: u8 = 95;

/// How one Capture attempt ended.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AttemptResult {
    /// The page turned and the Capture cycle's Page records follow.
    Turned,
    /// Vacuum ran but no page sealed to the suction box.
    NeverSealed,
    /// The page sealed, then lost its seal before vacuum off.
    SealLost,
    /// The Pressure drop stayed below the Vacuum-working threshold.
    VacuumFault,
    /// No pressure reading arrived during the dwell.
    NoVerdict,
    /// A lift, board or Camera step failed.
    Failed,
    /// Stop ended the attempt.
    #[default]
    Stopped,
}

/// The bounded evidence of one Capture attempt: one JSONL line. A
/// measurement not obtained before the attempt ended is `null`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(tag = "type", rename = "attempt")]
pub(super) struct AttemptRecord {
    pub(super) result: AttemptResult,
    pub(super) detail: Option<String>,
    pub(super) left_sequence: u32,
    pub(super) attempt: u32,
    /// When `VACUUM OFF` was acknowledged before the Pressure baseline.
    pub(super) vacuum_off_at: Option<String>,
    /// When `PRESS?` answered with the Pressure baseline.
    pub(super) baseline_at: Option<String>,
    pub(super) baseline_mbar: Option<f32>,
    /// Half the calibrated Unsealed drop.
    pub(super) vacuum_working_threshold_mbar: f32,
    /// The calibrated Unsealed drop + 5σ.
    pub(super) pickup_threshold_mbar: f32,
    /// The mean Pressure drop over the dwell once the page was acquired.
    pub(super) sealed_drop_mbar: Option<f32>,
    /// Halfway between the Unsealed and Sealed drops.
    pub(super) seal_lost_threshold_mbar: Option<f32>,
    pub(super) touchdown_mm: Option<f32>,
    pub(super) press_current_a: Option<f32>,
    /// When the dwell started, with vacuum and Flutter fan on in the hold.
    pub(super) dwell_started_at: Option<String>,
    /// When the confirming samples at the Pickup threshold acquired the page.
    pub(super) acquired_at: Option<String>,
    /// When the suction box reached the classification anchor, where a lost
    /// seal starts to count.
    pub(super) classification_started_at: Option<String>,
    /// The lowest streamed pressure while classifying.
    pub(super) lowest_mbar: Option<f32>,
    /// The Pressure drop of the sample that completed the last verdict.
    pub(super) trigger_drop_mbar: Option<f32>,
    /// The page-turn leg that was running when the attempt failed.
    pub(super) failed_leg: Option<String>,
    /// Where a routine cancel stopped the suction box.
    pub(super) stop_position_mm: Option<f32>,
}

/// One save for the Machine thread: an attempt record and, after a turn,
/// the Capture cycle's two Page records.
#[derive(Clone, Debug)]
pub(super) struct SaveRequest {
    pub(super) directory: PathBuf,
    pub(super) record: AttemptRecord,
    /// The canonical pair to write under `record.left_sequence` and the next odd number.
    pub(super) pages: Option<Arc<CapturePair>>,
}

/// Write the pages, Left then Right, then append the record. A failed page
/// write is still logged, as a failed attempt, so every attempt is logged.
pub(super) fn save(request: &SaveRequest) -> io::Result<()> {
    let pages = match &request.pages {
        None => Ok(()),
        Some(pair) => {
            let left = request.record.left_sequence;
            write_page(&request.directory, left, &pair.left)
                .and_then(|()| write_page(&request.directory, left + 1, &pair.right))
        }
    };
    let mut record = request.record.clone();
    if let Err(error) = &pages {
        record.result = AttemptResult::Failed;
        record.detail = Some(format!("cannot save the Page records: {error}"));
    }
    append_attempt(&request.directory, &record)?;
    pages
}

/// The final path of the Page record with `sequence`: four digits at least.
pub(super) fn page_path(directory: &Path, sequence: u32) -> PathBuf {
    directory.join(format!("{sequence:04}.jpg"))
}

/// Encode the full post-rotation frame once and write it to its final name.
fn write_page(directory: &Path, sequence: u32, frame: &CapturedFrame) -> io::Result<()> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode(
            frame.rgb8(),
            frame.width,
            frame.height,
            ExtendedColorType::Rgb8,
        )
        .map_err(io::Error::other)?;
    std::fs::write(page_path(directory, sequence), jpeg)
}

/// Append the Scan session's Vacuum calibration entry.
pub(super) fn append_calibration(
    directory: &Path,
    calibration: &VacuumCalibration,
) -> io::Result<()> {
    append_line(directory, calibration)
}

fn append_attempt(directory: &Path, record: &AttemptRecord) -> io::Result<()> {
    append_line(directory, record)
}

fn append_line(directory: &Path, entry: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(ATTEMPT_LOG))?
        .write_all(&line)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use sans_camera::{CameraRole, CropGeometry};

    fn pair() -> Arc<CapturePair> {
        let frame = |role, value| {
            CapturedFrame::from_rgb8(
                role,
                4,
                6,
                vec![value; 4 * 6 * 3],
                SystemTime::UNIX_EPOCH,
                CropGeometry {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 6,
                },
            )
            .unwrap()
        };
        Arc::new(CapturePair {
            left: frame(CameraRole::Left, 40),
            right: frame(CameraRole::Right, 200),
        })
    }

    fn request(directory: &Path, left_sequence: u32, pages: bool) -> SaveRequest {
        SaveRequest {
            directory: directory.to_path_buf(),
            record: AttemptRecord {
                result: if pages {
                    AttemptResult::Turned
                } else {
                    AttemptResult::NeverSealed
                },
                left_sequence,
                attempt: 1,
                baseline_mbar: Some(1000.0),
                ..AttemptRecord::default()
            },
            pages: pages.then(pair),
        }
    }

    #[test]
    fn writes_even_left_and_odd_right_baseline_jpegs_and_one_line_per_attempt() {
        let dir = tempfile::tempdir().unwrap();

        save(&request(dir.path(), 0, true)).unwrap();
        save(&request(dir.path(), 2, false)).unwrap();
        save(&request(dir.path(), 2, true)).unwrap();

        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["0000.jpg", "0001.jpg", "0002.jpg", "0003.jpg", ATTEMPT_LOG]
        );
        for (sequence, expected) in [(0, 40), (1, 200)] {
            let bytes = std::fs::read(page_path(dir.path(), sequence)).unwrap();
            // Baseline DCT (SOF0), never progressive (SOF2).
            assert!(bytes.windows(2).any(|w| w == [0xFF, 0xC0]));
            assert!(!bytes.windows(2).any(|w| w == [0xFF, 0xC2]));
            let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
            assert_eq!(image.dimensions(), (4, 6), "full post-rotation frame");
            let value = i16::from(image.get_pixel(1, 1)[0]);
            assert!((value - expected).abs() <= 2, "{sequence}: {value}");
        }
        let log = std::fs::read_to_string(dir.path().join(ATTEMPT_LOG)).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"], "turned");
        assert_eq!(lines[1]["result"], "never_sealed");
        assert_eq!(lines[1]["left_sequence"], 2);
        assert_eq!(lines[1]["touchdown_mm"], serde_json::Value::Null);
        assert!(lines.iter().all(|line| line["type"] == "attempt"));
    }

    #[test]
    fn retrying_a_failed_save_rewrites_the_same_paths_at_every_failure_point() {
        for blocked in ["0000.jpg", "0001.jpg", ATTEMPT_LOG] {
            let dir = tempfile::tempdir().unwrap();
            // A directory at a final path makes that write fail.
            let block = dir.path().join(blocked);
            std::fs::create_dir(&block).unwrap();
            let request = request(dir.path(), 0, true);

            assert!(save(&request).is_err(), "{blocked}");
            std::fs::remove_dir(&block).unwrap();
            save(&request).unwrap();

            let mut names: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["0000.jpg", "0001.jpg", ATTEMPT_LOG], "{blocked}");
            let log = std::fs::read_to_string(dir.path().join(ATTEMPT_LOG)).unwrap();
            let last: serde_json::Value =
                serde_json::from_str(log.lines().last().unwrap()).unwrap();
            assert_eq!(last["result"], "turned", "{blocked}");
            assert_eq!(last["left_sequence"], 0, "{blocked}");
        }
    }

    #[test]
    fn the_calibration_entry_is_one_typed_line() {
        let dir = tempfile::tempdir().unwrap();
        let calibration = VacuumCalibration {
            vacuum_off_mbar: 1000.0,
            vacuum_on_mbar: 999.0,
            unsealed_drop_mbar: 1.0,
            sigma_mbar: 0.5,
        };

        append_calibration(dir.path(), &calibration).unwrap();

        let log = std::fs::read_to_string(dir.path().join(ATTEMPT_LOG)).unwrap();
        let line: serde_json::Value = serde_json::from_str(log.trim_end()).unwrap();
        assert_eq!(
            line,
            serde_json::json!({
                "type": "calibration",
                "vacuum_off_mbar": 1000.0,
                "vacuum_on_mbar": 999.0,
                "unsealed_drop_mbar": 1.0,
                "sigma_mbar": 0.5,
            })
        );
    }

    #[test]
    fn a_failed_page_write_fails_the_save_but_still_logs_the_attempt() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the Right page's final path makes its write fail.
        std::fs::create_dir(page_path(dir.path(), 1)).unwrap();

        assert!(save(&request(dir.path(), 0, true)).is_err());
        let log = std::fs::read_to_string(dir.path().join(ATTEMPT_LOG)).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["result"], "failed", "never logged as turned");
    }
}
