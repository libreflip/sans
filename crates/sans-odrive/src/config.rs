//! The link's configuration, built from plain values.
//!
//! The crate never sees the Machine profile. Callers fill in [`LinkSettings`]
//! and [`LinkConfig::new`] checks only the structural rules the link's own code
//! relies on. Operator-facing rules, ceilings and messages belong to whoever
//! owns the values, such as the Machine profile in `sans-core`.

use std::time::Duration;

/// Which way positive motor turns move the lift axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AxisDirection {
    /// Millimetres equal motor turns times millimetres per turn.
    Normal,
    /// Millimetres equal negated motor turns times millimetres per turn.
    Reversed,
}

/// The commissioned mechanism geometry of the lift axis.
///
/// The link converts between motor turns and millimetres with it, keeps moves
/// inside its travel bounds and asks for a stationary axis before Touchdown.
#[derive(Clone, Debug, PartialEq)]
pub struct AxisGeometry {
    /// Commissioned motor direction.
    pub direction: AxisDirection,
    /// Millimetres of lift travel per motor turn, including gearbox reduction.
    pub mm_per_turn: f32,
    /// Lowest soft bound for absolute moves.
    pub travel_minimum_mm: f32,
    /// Highest soft bound for absolute moves.
    pub travel_maximum_mm: f32,
    /// Speed at or under which the axis counts as stationary.
    pub stationary_velocity_mm_s: f32,
}

impl AxisGeometry {
    /// Check the geometry structurally: a positive finite scale, finite
    /// ordered travel bounds and a positive finite stationary velocity. The
    /// link and the lift axis both rely on it.
    pub fn check(&self) -> Result<(), LinkConfigError> {
        let scale = self.mm_per_turn;
        if !(scale.is_finite() && scale > 0.0) {
            return Err(LinkConfigError::Scale(scale));
        }
        let (minimum_mm, maximum_mm) = (self.travel_minimum_mm, self.travel_maximum_mm);
        if !(minimum_mm.is_finite() && maximum_mm.is_finite() && minimum_mm < maximum_mm) {
            return Err(LinkConfigError::Travel {
                minimum_mm,
                maximum_mm,
            });
        }
        // Touchdown entry compares speed against it; NaN would let a moving axis pass.
        let stationary = self.stationary_velocity_mm_s;
        if !(stationary.is_finite() && stationary > 0.0) {
            return Err(LinkConfigError::StationaryVelocity(stationary));
        }
        Ok(())
    }

    /// Whether `mm` lies inside the travel bounds, inclusive. NaN never does.
    pub fn within_travel(&self, mm: f32) -> bool {
        mm >= self.travel_minimum_mm && mm <= self.travel_maximum_mm
    }
}

/// Plain values for one link, before the structural checks.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkSettings {
    /// USB serial-number string as hex text, for example `316536713335`.
    pub usb_serial: String,
    /// Axis index on the board, 0 or 1.
    pub axis: u8,
    /// Interval between telemetry cycle starts.
    pub poll_interval: Duration,
    /// Oldest usable telemetry sample.
    pub telemetry_max_age: Duration,
    /// Deadline for one ordinary request.
    pub request_deadline: Duration,
    /// Deadline for one urgent request.
    pub urgent_deadline: Duration,
    /// Bound on the whole connection gate, including device open.
    pub gate_deadline: Duration,
    /// The commissioned mechanism. `None` keeps the lift axis blocked.
    pub geometry: Option<AxisGeometry>,
}

/// Why [`LinkConfig::new`] refused its settings.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum LinkConfigError {
    /// The USB serial is not 1 to 16 hex digits.
    #[error("ODrive USB serial {0:?} is not 1 to 16 hex digits")]
    UsbSerial(String),
    /// The board has axes 0 and 1 only.
    #[error("ODrive axis must be 0 or 1, not {0}")]
    Axis(u8),
    /// A named interval or deadline is zero.
    #[error("ODrive {0} must be positive")]
    ZeroDuration(&'static str),
    /// Millimetres per turn is not positive and finite.
    #[error("lift-axis millimetres per turn must be positive and finite, not {0}")]
    Scale(f32),
    /// The stationary velocity is not positive and finite.
    #[error("lift-axis stationary velocity must be positive and finite, not {0} mm/s")]
    StationaryVelocity(f32),
    /// The travel bounds are not finite, or the minimum is not below the maximum.
    #[error("lift-axis travel bounds {minimum_mm}..{maximum_mm} mm must be finite and ordered")]
    Travel {
        /// The rejected lower bound.
        minimum_mm: f32,
        /// The rejected upper bound.
        maximum_mm: f32,
    },
}

/// Link configuration that passed the structural checks.
#[derive(Clone, Debug)]
pub struct LinkConfig {
    pub(crate) usb_serial_text: String,
    pub(crate) usb_serial: u64,
    pub(crate) axis: u8,
    pub(crate) poll_interval: Duration,
    pub(crate) max_age: Duration,
    pub(crate) request_deadline: Duration,
    pub(crate) urgent_deadline: Duration,
    pub(crate) gate_deadline: Duration,
    pub(crate) geometry: Option<AxisGeometry>,
}

impl LinkConfig {
    /// Check `settings` structurally: a serial of 1 to 16 hex digits, an axis
    /// of 0 or 1, non-zero durations and, when commissioned, a positive finite
    /// scale, finite ordered travel bounds and a positive finite stationary
    /// velocity.
    pub fn new(settings: LinkSettings) -> Result<Self, LinkConfigError> {
        let serial = &settings.usb_serial;
        let usb_serial = (serial.len() <= 16 && serial.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u64::from_str_radix(serial, 16).ok())
            .flatten()
            .ok_or_else(|| LinkConfigError::UsbSerial(serial.clone()))?;
        if settings.axis > 1 {
            return Err(LinkConfigError::Axis(settings.axis));
        }
        for (name, duration) in [
            ("poll interval", settings.poll_interval),
            ("telemetry max age", settings.telemetry_max_age),
            ("request deadline", settings.request_deadline),
            ("urgent deadline", settings.urgent_deadline),
            ("gate deadline", settings.gate_deadline),
        ] {
            if duration.is_zero() {
                return Err(LinkConfigError::ZeroDuration(name));
            }
        }
        if let Some(geometry) = &settings.geometry {
            geometry.check()?;
        }
        Ok(Self {
            usb_serial_text: settings.usb_serial,
            usb_serial,
            axis: settings.axis,
            poll_interval: settings.poll_interval,
            max_age: settings.telemetry_max_age,
            request_deadline: settings.request_deadline,
            urgent_deadline: settings.urgent_deadline,
            gate_deadline: settings.gate_deadline,
            geometry: settings.geometry,
        })
    }

    /// The USB serial as hex text, for the opener.
    pub fn usb_serial(&self) -> &str {
        &self.usb_serial_text
    }

    /// Bound on the whole connection gate, including device open.
    pub fn gate_deadline(&self) -> Duration {
        self.gate_deadline
    }

    /// Ordinary request deadline.
    pub fn request_deadline(&self) -> Duration {
        self.request_deadline
    }

    /// Urgent request deadline.
    pub fn urgent_deadline(&self) -> Duration {
        self.urgent_deadline
    }

    /// The direction sign and millimetres per turn, while commissioned.
    pub(crate) fn direction_sign(&self) -> Option<(f32, f32)> {
        self.geometry.as_ref().map(|geometry| {
            let sign = match geometry.direction {
                AxisDirection::Normal => 1.0,
                AxisDirection::Reversed => -1.0,
            };
            (sign, geometry.mm_per_turn)
        })
    }
}
