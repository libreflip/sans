//! MKS ODrive Mini lift-axis link over legacy native Fibre USB.
//!
//! The factory firmware is never modified: Sans never calls save, erase, reboot
//! or DFU functions. Typed Touchdown commands temporarily select torque control
//! with the firmware velocity limiter; motion and recovery restore position control.
//!
//! The crate depends on no other workspace crate and never sees the Machine
//! profile. Callers build a [`LinkConfig`] from plain [`LinkSettings`].

mod config;
mod descriptor;
mod engine;
#[cfg(feature = "test-support")]
pub mod fake_fibre;
#[cfg(feature = "test-support")]
pub mod fixture;
mod protocol;
mod runner;
mod transport;
mod usb;

pub use self::config::{AxisDirection, AxisGeometry, LinkConfig, LinkConfigError, LinkSettings};
pub use self::engine::{
    AxisState, CommandResult, DiscoveryRecord, LinkCommand, LinkEngine, LinkEvent, LinkPhase,
    LinkStatus, Priority, TelemetrySample, TelemetryValues, Ticket, TorqueSettings, Transmit,
};
pub use self::runner::{spawn_link, LinkClosed, LinkHandle, LinkRunner, LinkWriter, Submission};
pub use self::transport::{FibreConnection, FibreOpener, OpenRequest, PacketReader, PacketWriter};
pub use self::usb::UsbFibreOpener;
