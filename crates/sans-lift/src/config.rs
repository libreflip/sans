//! The lift axis's configuration, built from plain values.
//!
//! The crate never sees the Machine profile. Callers fill in [`LiftSettings`]
//! and [`LiftConfig::new`] checks only the structural rules the lift axis's
//! own code relies on. Operator-facing rules, ceilings and messages belong to
//! whoever owns the values, such as the Machine profile in `sans-core`.

use std::time::Duration;

use sans_odrive::{AxisGeometry, LinkConfigError};

/// The commissioned lift axis: the link's geometry plus the lift axis's own
/// timeouts, tolerance and Touchdown values.
#[derive(Clone, Debug, PartialEq)]
pub struct AxisSettings {
    /// Direction, scale, travel bounds and stationary speed, shared with the link.
    pub geometry: AxisGeometry,
    /// How close a position must be to a target to count as there.
    pub position_tolerance_mm: f32,
    /// Bound on a move, a page-turn leg and the whole of a Touchdown.
    pub move_timeout: Duration,
    /// Bound on a Home.
    pub home_timeout: Duration,
    /// Bound on a routine cancel or a cancelled Home.
    pub cancel_timeout: Duration,
    /// Time after the Touchdown descent starts in which current saturation is ignored.
    pub touchdown_grace: Duration,
    /// How long a stall must last to count as contact, and again to count as settled.
    pub touchdown_dwell: Duration,
    /// Movement within which a stalled axis counts as not progressing.
    pub touchdown_no_progress_mm: f32,
    /// Measured current, as a percentage of the press current, that counts as saturated.
    pub touchdown_saturation_percent: f32,
    /// Maximum downward drift below contact during a torque hold.
    pub touchdown_hold_depth_mm: f32,
}

/// Touchdown defaults and page-turn Lift percentages.
#[derive(Clone, Debug, PartialEq)]
pub struct MotionSettings {
    /// Press current a Touchdown uses unless its request names one, in amps.
    pub touchdown_press_current_a: f32,
    /// Touchdown velocity limit unless its request names one, in mm/s.
    pub touchdown_velocity_limit_mm_s: Option<f32>,
    /// Lift percentage at which pressure classification begins.
    pub classification_start_percent: f32,
    /// Lift percentage at which the downward wiggle begins.
    pub wiggle_start_percent: f32,
    /// Downward wiggle distance as a page-width percentage.
    pub wiggle_retreat_percent: f32,
    /// Lift percentage after which the Turn blower is enabled.
    pub blower_on_percent: f32,
    /// Lift percentage after which vacuum is disabled.
    pub vacuum_off_percent: f32,
    /// Final successful Lift percentage.
    pub final_lift_percent: f32,
    /// Descending Lift percentage at which the Turn blower is disabled.
    pub blower_off_descent_percent: f32,
}

/// Plain values for the lift axis, before the structural checks.
#[derive(Clone, Debug, PartialEq)]
pub struct LiftSettings {
    /// Axis index on the ODrive, 0 or 1.
    pub board_axis: u8,
    /// Oldest usable telemetry sample, as the link counts it.
    pub telemetry_max_age: Duration,
    /// The link's deadline for one urgent request.
    pub urgent_deadline: Duration,
    /// Time from Stop to Confirmed or Unconfirmed Stop.
    pub stop_budget: Duration,
    /// Narrowest accepted page width.
    pub page_width_minimum_mm: f32,
    /// Widest accepted page width.
    pub page_width_maximum_mm: f32,
    /// Touchdown defaults and page-turn percentages.
    pub motion: MotionSettings,
    /// The commissioned lift axis. `None` rejects every operation; Stop still works.
    pub axis: Option<AxisSettings>,
}

/// Why [`LiftConfig::new`] refused its settings.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum LiftConfigError {
    /// The board has axes 0 and 1 only.
    #[error("lift-axis board axis must be 0 or 1, not {0}")]
    BoardAxis(u8),
    /// A named duration is zero.
    #[error("lift-axis {0} must be positive")]
    ZeroDuration(&'static str),
    /// A named value is not finite.
    #[error("lift-axis {name} must be finite, not {value}")]
    NotFinite {
        /// Which value.
        name: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// A named value is not finite, or is out of its sign range.
    #[error("lift-axis {name} must be finite{}, not {value}", if *.positive { " and positive" } else { " and not negative" })]
    Value {
        /// Which value.
        name: &'static str,
        /// The rejected value.
        value: f32,
        /// Whether it must be above zero rather than at least zero.
        positive: bool,
    },
    /// The page-width bounds are not finite, or the minimum is not below the maximum.
    #[error("page-width bounds {minimum_mm}..{maximum_mm} mm must be finite and ordered")]
    PageWidth {
        /// The rejected lower bound.
        minimum_mm: f32,
        /// The rejected upper bound.
        maximum_mm: f32,
    },
    /// The axis geometry failed the link's own checks.
    #[error(transparent)]
    Geometry(#[from] LinkConfigError),
}

/// Lift-axis configuration that passed the structural checks.
#[derive(Clone, Debug)]
pub struct LiftConfig {
    pub(crate) settings: LiftSettings,
}

impl LiftConfig {
    /// Check `settings` structurally: a board axis of 0 or 1, non-zero
    /// deadlines, finite values, ordered page-width bounds and, when
    /// commissioned, the link's own geometry checks.
    pub fn new(settings: LiftSettings) -> Result<Self, LiftConfigError> {
        if settings.board_axis > 1 {
            return Err(LiftConfigError::BoardAxis(settings.board_axis));
        }
        let mut durations = vec![
            ("telemetry max age", settings.telemetry_max_age),
            ("urgent deadline", settings.urgent_deadline),
            ("Stop budget", settings.stop_budget),
        ];
        let (minimum_mm, maximum_mm) = (
            settings.page_width_minimum_mm,
            settings.page_width_maximum_mm,
        );
        if !(minimum_mm.is_finite() && maximum_mm.is_finite() && minimum_mm < maximum_mm) {
            return Err(LiftConfigError::PageWidth {
                minimum_mm,
                maximum_mm,
            });
        }
        let motion = &settings.motion;
        let mut positive = vec![("Touchdown press current", motion.touchdown_press_current_a)];
        if let Some(speed) = motion.touchdown_velocity_limit_mm_s {
            positive.push(("Touchdown velocity limit", speed));
        }
        let mut finite = vec![
            (
                "classification start percent",
                motion.classification_start_percent,
            ),
            ("wiggle start percent", motion.wiggle_start_percent),
            ("wiggle retreat percent", motion.wiggle_retreat_percent),
            ("blower on percent", motion.blower_on_percent),
            ("vacuum off percent", motion.vacuum_off_percent),
            ("final lift percent", motion.final_lift_percent),
            (
                "blower off descent percent",
                motion.blower_off_descent_percent,
            ),
        ];
        let mut not_negative = Vec::new();
        if let Some(axis) = &settings.axis {
            axis.geometry.check()?;
            durations.extend([
                ("move timeout", axis.move_timeout),
                ("Home timeout", axis.home_timeout),
                ("cancel timeout", axis.cancel_timeout),
                ("Touchdown grace", axis.touchdown_grace),
                ("Touchdown dwell", axis.touchdown_dwell),
            ]);
            positive.push((
                "Touchdown saturation percent",
                axis.touchdown_saturation_percent,
            ));
            not_negative.extend([
                ("position tolerance", axis.position_tolerance_mm),
                (
                    "Touchdown no-progress distance",
                    axis.touchdown_no_progress_mm,
                ),
                ("Touchdown hold depth", axis.touchdown_hold_depth_mm),
            ]);
        }
        if let Some((name, _)) = durations.iter().find(|(_, duration)| duration.is_zero()) {
            return Err(LiftConfigError::ZeroDuration(name));
        }
        let invalid = |positive: bool| {
            move |&(name, value): &(&'static str, f32)| {
                let valid = value.is_finite() && if positive { value > 0.0 } else { value >= 0.0 };
                (!valid).then_some(LiftConfigError::Value {
                    name,
                    value,
                    positive,
                })
            }
        };
        finite.retain(|(_, value)| !value.is_finite());
        if let Some(&(name, value)) = finite.first() {
            return Err(LiftConfigError::NotFinite { name, value });
        }
        if let Some(error) = positive
            .iter()
            .find_map(invalid(true))
            .or_else(|| not_negative.iter().find_map(invalid(false)))
        {
            return Err(error);
        }
        Ok(Self { settings })
    }
}
