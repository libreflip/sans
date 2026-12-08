//! Native portrait touchscreen application for Sans.
//!
//! The binary parses arguments and bootstraps the controller. This library
//! owns the application, its screens, and the startup window request so tests
//! can drive the same application headlessly.

mod lift_axis;
mod preview;
mod screen;
mod stop;
mod workflow;

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use sans_camera::CapturePair;
use sans_core::{
    ControllerClosed, ControllerHandle, ControllerIntent, ControllerSnapshot, MachineScreen,
    ScanReadiness, SetupState, StartupError,
};
use sans_odrive::LinkPhase;

use crate::lift_axis::{reconnect_action, show_lift_axis};
use crate::preview::{show_capture_preview, Viewfinder};
use crate::screen::{Header, Icon, Key};
use crate::stop::{show_latched, stop_actions};

/// Initial size hint, used only when no window manager honours the maximize request.
const PORTRAIT_SIZE_HINT: [f32; 2] = [600.0, 1_024.0];
/// Small enough that the window manager is never forced past the work area,
/// even at scale factor 2 on the 600 pixel wide display with window borders.
const MINIMUM_INNER_SIZE: [f32; 2] = [280.0, 240.0];
const EXIT_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);

/// The startup window request for the native application.
///
/// Sans opens maximized and decorated, so the desktop decides the usable size
/// after its title bar and menu bar. Sizes are in points and the reported
/// scale factor is respected. Screens lay out from whatever rectangle they
/// receive.
pub fn window_request() -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_title("Sans")
        .with_maximized(true)
        .with_decorations(true)
        .with_inner_size(PORTRAIT_SIZE_HINT)
        .with_min_inner_size(MINIMUM_INNER_SIZE)
}

/// What the application shows after startup validation.
pub enum Startup {
    /// Startup failed before a controller existed.
    Fatal(String),
    /// A controller is running and publishes snapshots.
    Controller(ControllerHandle),
}

impl Startup {
    /// Map the result of [`sans_core::bootstrap`] to the first screen.
    pub fn from_bootstrap(result: Result<ControllerHandle, StartupError>) -> Self {
        match result {
            Ok(handle) => Self::Controller(handle),
            Err(error) => Self::Fatal(error.to_string()),
        }
    }
}

enum StartupView {
    Fatal(String),
    Controller {
        handle: ControllerHandle,
        latest: Option<Box<ControllerSnapshot>>,
        exit_requested_at: Option<Instant>,
    },
}

/// The native Sans application.
pub struct SansApp {
    startup: StartupView,
    screens: ScreenState,
}

#[derive(Default)]
struct ScreenState {
    diagnostics: bool,
    finder: Viewfinder,
    /// Digits typed on the page-width keypad, not yet sent.
    page_width_draft: String,
}

impl SansApp {
    /// Configure the egui context and show the first screen for `startup`.
    pub fn new(context: &egui::Context, startup: Startup) -> Self {
        context.set_visuals(egui::Visuals::dark());
        // A drag that starts on selectable text selects it instead of scrolling.
        context.all_styles_mut(|style| style.interaction.selectable_labels = false);
        let startup = match startup {
            Startup::Fatal(message) => StartupView::Fatal(message),
            Startup::Controller(handle) => StartupView::Controller {
                handle,
                latest: None,
                exit_requested_at: None,
            },
        };
        Self {
            startup,
            screens: ScreenState::default(),
        }
    }
}

impl eframe::App for SansApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        match &mut self.startup {
            StartupView::Fatal(message) => show_fatal(ui, &context, message),
            StartupView::Controller {
                handle,
                latest,
                exit_requested_at,
            } => {
                while let Ok(snapshot) = handle.try_snapshot() {
                    // Even a transition between frames ends the current Setup visit.
                    if snapshot.stop.is_some()
                        || snapshot.scan_readiness != ScanReadiness::Enabled
                        || !matches!(
                            snapshot.screen,
                            MachineScreen::Setup(SetupState::Ready { .. })
                        )
                    {
                        self.screens.diagnostics = false;
                    }
                    if !matches!(snapshot.screen, MachineScreen::PageWidth(_)) {
                        self.screens.page_width_draft.clear();
                    }
                    *latest = Some(Box::new(snapshot));
                }
                let latest_pair = latest.as_deref().and_then(latest_complete_pair);
                let scanning = matches!(
                    latest.as_deref().map(|s| &s.screen),
                    Some(MachineScreen::Scanning(_))
                );
                self.screens
                    .finder
                    .sync(&context, latest_pair.cloned(), scanning);
                show_controller(
                    ui,
                    &context,
                    handle,
                    latest.as_deref(),
                    exit_requested_at,
                    &mut self.screens,
                );
            }
        }
    }
}

fn latest_complete_pair(snapshot: &ControllerSnapshot) -> Option<&Arc<CapturePair>> {
    match &snapshot.screen {
        MachineScreen::CapturePreview(preview) => preview.latest_complete_pair.as_ref(),
        MachineScreen::Scanning(view) => view.capture.latest_complete_pair.as_ref(),
        MachineScreen::Setup(_)
        | MachineScreen::Homing
        | MachineScreen::CalibratingVacuum
        | MachineScreen::Idle
        | MachineScreen::PageWidth(_)
        | MachineScreen::Ready { .. }
        | MachineScreen::BookAborted { .. }
        | MachineScreen::Exited => None,
    }
}

fn show_fatal(ui: &mut egui::Ui, context: &egui::Context, message: &str) {
    screen::show(
        ui,
        Header::alert("Fatal startup error"),
        1,
        |ui| {
            if screen::button(ui, "Close Sans", Some(Icon::Exit), Key::Normal).clicked() {
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        },
        |ui, _| {
            ui.label(message);
        },
    );
}

fn show_controller(
    ui: &mut egui::Ui,
    context: &egui::Context,
    handle: &ControllerHandle,
    snapshot: Option<&ControllerSnapshot>,
    exit_requested_at: &mut Option<Instant>,
    screens: &mut ScreenState,
) {
    let ScreenState {
        diagnostics,
        finder,
        page_width_draft,
    } = screens;
    let screen = snapshot.map(|snapshot| &snapshot.screen);
    let prepare_allowed =
        snapshot.is_some_and(|snapshot| snapshot.scan_readiness == ScanReadiness::Enabled);
    if matches!(screen, Some(MachineScreen::Exited)) {
        context.send_viewport_cmd(egui::ViewportCommand::Close);
        return;
    }
    if let Some(requested_at) = *exit_requested_at {
        if exit_fallback_elapsed(requested_at, Instant::now()) {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        context.request_repaint_after(Duration::from_millis(16));
    }
    if screen_needs_polling(screen) {
        // Keep draining snapshots so live connection faults reach the screen.
        context.request_repaint_after(Duration::from_millis(16));
    }
    // The lift-axis status changes without operator input on every screen,
    // including before its first status or sample arrives.
    let lift_axis = snapshot.map(|snapshot| &snapshot.lift_axis);
    if lift_axis.is_some_and(|status| status.phase == LinkPhase::Connecting) {
        context.request_repaint_after(Duration::from_millis(100));
    } else if lift_axis.is_some() {
        context.request_repaint_after(Duration::from_millis(250));
    }
    let exit = |ui: &mut egui::Ui| show_exit_action(ui, context, handle, exit_requested_at);
    let result = if let Some(stop) = snapshot.and_then(|snapshot| snapshot.stop.as_ref()) {
        show_latched(
            ui,
            handle,
            stop,
            matches!(screen, Some(MachineScreen::Setup(_))),
            exit,
        )
    } else {
        match screen {
            None | Some(MachineScreen::Exited) => {
                let mut result = Ok(());
                screen::show(
                    ui,
                    Header::new("Checking cameras", Icon::Scan),
                    1,
                    |ui| result = stop_actions(ui, handle, |_| Ok(()), exit),
                    |ui, _| {
                        ui.spinner();
                    },
                );
                result
            }
            Some(MachineScreen::Setup(setup)) => {
                show_setup(ui, handle, snapshot.unwrap(), setup, diagnostics, exit)
            }
            Some(MachineScreen::CapturePreview(preview)) => {
                show_capture_preview(ui, handle, preview, finder, prepare_allowed, exit)
            }
            Some(MachineScreen::Homing) => workflow::show_homing(ui, handle),
            Some(MachineScreen::CalibratingVacuum) => workflow::show_calibrating(ui, handle),
            Some(MachineScreen::Idle) => {
                let calibration = snapshot.and_then(|snapshot| snapshot.calibration.as_ref());
                workflow::show_idle(ui, handle, calibration, exit)
            }
            Some(MachineScreen::PageWidth(entry)) => {
                workflow::show_page_width(ui, handle, entry, page_width_draft, exit)
            }
            Some(MachineScreen::Ready {
                page_width_mm,
                notice,
            }) => workflow::show_ready(ui, handle, *page_width_mm, notice.as_deref(), exit),
            Some(MachineScreen::Scanning(view)) => {
                let pressure = snapshot.and_then(|snapshot| snapshot.pressure_mbar);
                workflow::show_scanning(ui, handle, view, pressure, finder, exit)
            }
            Some(MachineScreen::BookAborted { directory }) => {
                workflow::show_book_aborted(ui, handle, directory, exit)
            }
        }
    };
    if result.is_err() {
        context.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

fn show_setup(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    snapshot: &ControllerSnapshot,
    setup: &SetupState,
    diagnostics: &mut bool,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let prepare = snapshot.scan_readiness == ScanReadiness::Enabled;
    let ready = matches!(setup, SetupState::Ready { .. });
    let consent = prepare && ready && !*diagnostics;
    let header = if !ready {
        Header::warning("Setup blocked")
    } else if consent {
        Header::new("Preparation required", Icon::Home)
    } else if prepare {
        Header::new("Diagnostics", Icon::Info)
    } else {
        Header::new("Machine ready", Icon::Check)
    };
    let mut result = Ok(());
    screen::show(
        ui,
        header,
        if ready || prepare { 2 } else { 1 },
        |ui| {
            if consent {
                if screen::button(ui, "Diagnostics", Some(Icon::Info), Key::Normal).clicked() {
                    *diagnostics = true;
                }
            } else if prepare && ready {
                result = ui.columns_const(|[left, right]| {
                    if screen::button(left, "Back", Some(Icon::Back), Key::Normal).clicked() {
                        *diagnostics = false;
                    }
                    reconnect_action(right, handle)
                });
            } else if ready || prepare {
                result = reconnect_action(ui, handle);
            }
            result = result.and(stop_actions(
                ui,
                handle,
                |ui| {
                    if consent || (prepare && !ready) {
                        workflow::prepare_action(ui, handle)
                    } else if ready {
                        workflow::primary(
                            ui,
                            handle,
                            "Capture pair",
                            None,
                            ControllerIntent::CapturePair,
                        )
                    } else {
                        reconnect_action(ui, handle)
                    }
                },
                exit,
            ));
        },
        |ui, height| {
            if consent {
                workflow::show_prepare_consent(ui, height);
                return;
            }
            match setup {
                SetupState::Blocked { reasons } => {
                    for reason in reasons {
                        ui.label(&reason.summary);
                    }
                    if prepare {
                        workflow::show_prepare_consent(ui, 0.0);
                    }
                }
                SetupState::Ready { diagnostics } => {
                    for diagnostic in diagnostics {
                        ui.label(format!("{}: {}", diagnostic.component, diagnostic.summary));
                    }
                }
            }
            show_lift_axis(ui, &snapshot.lift_axis, &snapshot.scan_readiness);
        },
    );
    result
}

fn show_exit_action(
    ui: &mut egui::Ui,
    context: &egui::Context,
    handle: &ControllerHandle,
    exit_requested_at: &mut Option<Instant>,
) {
    if exit_requested_at.is_some() {
        screen::action_indicator(ui, "Exiting Sans...");
    } else if screen::button(ui, "Exit", Some(Icon::Exit), Key::Exit).clicked() {
        if handle.send(ControllerIntent::Exit).is_ok() {
            *exit_requested_at = Some(Instant::now());
            context.request_repaint();
        } else {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Whether the screen can change without operator input, so frames must keep running.
fn screen_needs_polling(screen: Option<&MachineScreen>) -> bool {
    matches!(
        screen,
        None | Some(
            MachineScreen::Setup(SetupState::Ready { .. })
                | MachineScreen::CapturePreview(_)
                | MachineScreen::Homing
                | MachineScreen::CalibratingVacuum
                | MachineScreen::Idle
                | MachineScreen::PageWidth(_)
                | MachineScreen::Ready { .. }
                | MachineScreen::Scanning(_)
                | MachineScreen::BookAborted { .. }
        )
    )
}

fn exit_fallback_elapsed(requested_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(requested_at) >= EXIT_FALLBACK_TIMEOUT
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use sans_core::{MachineScreen, SetupState};

    use super::{exit_fallback_elapsed, screen_needs_polling, EXIT_FALLBACK_TIMEOUT};

    #[test]
    fn exit_fallback_closes_after_controller_deadline() {
        let requested_at = Instant::now();

        assert!(!exit_fallback_elapsed(
            requested_at,
            requested_at + EXIT_FALLBACK_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(exit_fallback_elapsed(
            requested_at,
            requested_at + EXIT_FALLBACK_TIMEOUT
        ));
    }

    #[test]
    fn live_machine_screens_keep_polling_for_connection_faults() {
        let ready = MachineScreen::Setup(SetupState::Ready {
            diagnostics: Vec::new(),
        });
        let blocked = MachineScreen::Setup(SetupState::Blocked {
            reasons: Vec::new(),
        });

        assert!(screen_needs_polling(None));
        assert!(screen_needs_polling(Some(&ready)));
        assert!(screen_needs_polling(Some(&MachineScreen::CapturePreview(
            sans_core::CapturePreview {
                status: sans_core::CaptureStatus::Ready,
                latest_complete_pair: None,
                preview_warning: None,
            }
        ))));
        assert!(!screen_needs_polling(Some(&blocked)));
        assert!(!screen_needs_polling(Some(&MachineScreen::Exited)));
    }
}
