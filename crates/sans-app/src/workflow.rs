//! Operator workflow from Prepare consent, through Machine preparation (Home,
//! then Vacuum calibration), to the running Scan session and Book aborted.
//! The controller owns transitions and validates the page width.

use std::path::Path;
use std::time::Duration;

use eframe::egui;
use sans_core::{
    CaptureStatus, ControllerClosed, ControllerHandle, ControllerIntent, PageWidthEntry, ScanBlock,
    ScanView, VacuumCalibration,
};

use crate::preview::{self, Viewfinder};
use crate::screen::{self, Header, Icon, Key};
use crate::stop::stop_actions;

pub(crate) fn send(
    ui: &egui::Ui,
    handle: &ControllerHandle,
    intent: ControllerIntent,
) -> Result<(), ControllerClosed> {
    handle.send(intent)?;
    ui.ctx().request_repaint_after(Duration::from_millis(16));
    Ok(())
}

pub(crate) fn primary(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    label: &str,
    icon: Option<Icon>,
    intent: ControllerIntent,
) -> Result<(), ControllerClosed> {
    if screen::button(ui, label, icon, Key::Primary).clicked() {
        send(ui, handle, intent)?;
    }
    Ok(())
}

/// What Prepare does, for the consent screens and Idle.
const PREPARE_CONSENT: &str = "Prepare homes the lift, then runs the vacuum for about 5 s.";

pub(crate) fn prepare_action(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
) -> Result<(), ControllerClosed> {
    primary(ui, handle, "Prepare", None, ControllerIntent::Prepare)
}

pub(crate) fn show_prepare_consent(ui: &mut egui::Ui, height: f32) {
    task_figure(ui, height, true);
    screen::headline(ui, "Keep hands clear.");
    screen::instruction(ui, PREPARE_CONSENT);
}

pub(crate) fn show_homing(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
) -> Result<(), ControllerClosed> {
    show_preparing(
        ui,
        handle,
        ("Homing lift axis", "Homing..."),
        "The suction box is moving up. Press Stop to halt it.",
    )
}

pub(crate) fn show_calibrating(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
) -> Result<(), ControllerClosed> {
    show_preparing(
        ui,
        handle,
        ("Calibrating vacuum", "Calibrating..."),
        "The vacuum runs for about 5 s at Home to measure the pickup thresholds. \
         Press Stop to halt it.",
    )
}

/// A Machine preparation step in progress: only Stop is offered.
fn show_preparing(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    (title, indicator): (&str, &str),
    body: &str,
) -> Result<(), ControllerClosed> {
    let mut result = Ok(());
    screen::show(
        ui,
        Header::new(title, Icon::Home),
        1,
        |ui| {
            result = stop_actions(
                ui,
                handle,
                |ui| {
                    screen::action_indicator(ui, indicator);
                    Ok(())
                },
                |_| {},
            )
        },
        |ui, height| {
            task_figure(ui, height, true);
            screen::headline(ui, "Keep hands clear.");
            screen::instruction(ui, body);
        },
    );
    result
}

fn task_figure(ui: &mut egui::Ui, height: f32, lift: bool) {
    let figure = (height * 0.36).min(screen::width(ui) * 0.44);
    ui.add_space(((height - figure - 220.0) / 2.0).max(0.0));
    screen::diagram(ui, figure, lift);
}

pub(crate) fn show_idle(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    calibration: Option<&VacuumCalibration>,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let mut result = Ok(());
    screen::show(
        ui,
        Header::new("Idle", Icon::Book),
        2,
        |ui| {
            if screen::button(ui, "Prepare again", Some(Icon::Home), Key::Normal).clicked() {
                result = send(ui, handle, ControllerIntent::Prepare);
            }
            result = result.and(stop_actions(
                ui,
                handle,
                |ui| {
                    primary(
                        ui,
                        handle,
                        "New Book",
                        Some(Icon::Book),
                        ControllerIntent::NewBook,
                    )
                },
                exit,
            ));
        },
        |ui, height| {
            task_figure(ui, height, false);
            screen::headline(ui, "Load a book.");
            screen::instruction(
                ui,
                "Press New Book or the green button to set the page width.",
            );
            screen::reading(ui, "Lift position", "Verified");
            if let Some(calibration) = calibration {
                screen::reading(
                    ui,
                    "Unsealed drop",
                    format!(
                        "{:.2} mbar, σ {:.3} mbar",
                        calibration.unsealed_drop_mbar, calibration.sigma_mbar
                    ),
                );
            }
            screen::instruction(ui, "Keep hands clear when using Prepare again.");
        },
    );
    result
}

pub(crate) fn show_page_width(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    entry: &PageWidthEntry,
    draft: &mut String,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let millimetres = draft.parse::<u16>().ok();
    let mut result = Ok(());
    screen::show(
        ui,
        Header::new("Enter page width", Icon::Width),
        1,
        |ui| {
            result = stop_actions(
                ui,
                handle,
                |ui| {
                    if let Some(millimetres) = millimetres {
                        primary(
                            ui,
                            handle,
                            &format!("Set {millimetres} mm"),
                            None,
                            ControllerIntent::SetPageWidth { millimetres },
                        )
                    } else {
                        screen::action_indicator(ui, "Set width");
                        Ok(())
                    }
                },
                exit,
            );
        },
        |ui, height| {
            let w = screen::width(ui);
            let gap = ui.spacing().item_spacing.y;
            let key_height = (w * 0.136).max(56.0);
            let keypad = key_height * 4.0 + gap * 3.0;
            let space = height - keypad;
            let rejected = entry.rejected_mm.filter(|v| Some(*v) == millimetres);
            let figure = (space - w * 0.32 - 40.0).min(w * 0.3);
            ui.add_space(((space - figure - w * 0.32 - 40.0) / 2.0).max(0.0));
            screen::diagram(ui, figure, false);
            if space > 110.0 {
                screen::instruction(ui, "Measure one page from spine to edge.");
            }
            let shown = if draft.is_empty() {
                "—"
            } else {
                draft.as_str()
            };
            ui.horizontal(|ui| {
                let size = (w * 0.145).min(space * 0.48).max(28.0);
                let mut value = egui::text::LayoutJob::default();
                value.append(
                    shown,
                    0.0,
                    egui::TextFormat::simple(egui::FontId::monospace(size), screen::INK),
                );
                value.append(
                    " mm",
                    0.0,
                    egui::TextFormat {
                        valign: egui::Align::Center,
                        ..egui::TextFormat::simple(
                            egui::FontId::proportional(size * 0.45),
                            screen::DIM,
                        )
                    },
                );
                ui.label(value);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.monospace(format!("{}–{} mm", entry.minimum_mm, entry.maximum_mm));
                });
            });
            if let Some(rejected) = rejected {
                ui.colored_label(
                    screen::WARNING,
                    format!(
                        "{rejected} mm is outside {}–{} mm.",
                        entry.minimum_mm, entry.maximum_mm
                    ),
                );
            }
            let used = ui.cursor().top() - ui.min_rect().top();
            ui.add_space((space - used - 2.0).max(0.0));
            show_keypad(ui, draft, key_height);
        },
    );
    result
}

fn show_keypad(ui: &mut egui::Ui, draft: &mut String, height: f32) {
    for row in [
        ["1", "2", "3"],
        ["4", "5", "6"],
        ["7", "8", "9"],
        ["Clear", "0", "Delete"],
    ] {
        ui.columns(3, |columns| {
            for (column, key) in columns.iter_mut().zip(row) {
                let digit = key.len() == 1;
                let size = if digit { height * 0.44 } else { height * 0.30 };
                let button = egui::Button::new(egui::RichText::new(key).size(size))
                    .corner_radius(4)
                    .stroke(egui::Stroke::new(1.0, screen::LINE));
                let button = if digit {
                    button
                } else {
                    button.fill(screen::SURFACE)
                };
                if !column
                    .add_sized([column.available_width(), height], button)
                    .clicked()
                {
                    continue;
                }
                match key {
                    "Clear" => draft.clear(),
                    "Delete" => {
                        draft.pop();
                    }
                    digit if draft.len() < 4 => draft.push_str(digit),
                    _ => {}
                }
            }
        });
    }
}

pub(crate) fn show_ready(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    page_width_mm: u16,
    notice: Option<&str>,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let mut result = Ok(());
    screen::show(
        ui,
        Header::new("Ready", Icon::Check),
        2,
        |ui| {
            if screen::button(ui, "Change page width", Some(Icon::Width), Key::Normal).clicked() {
                result = send(ui, handle, ControllerIntent::NewBook);
            }
            result = result.and(stop_actions(
                ui,
                handle,
                |ui| {
                    primary(
                        ui,
                        handle,
                        "Start",
                        Some(Icon::Play),
                        ControllerIntent::Start,
                    )
                },
                exit,
            ));
        },
        |ui, height| {
            if let Some(notice) = notice {
                ui.colored_label(egui::Color32::LIGHT_RED, notice);
            } else {
                task_figure(ui, height, false);
            }
            screen::headline(ui, format!("Page width: {page_width_mm} mm"));
            screen::instruction(ui, "Press Start or the green button to turn on the light and capture the first two pages.");
        },
    );
    result
}

fn cycle_count(
    ui: &egui::Ui,
    at: egui::Pos2,
    color: Option<egui::Color32>,
    cycle: u32,
) -> egui::Rect {
    let w = screen::width(ui);
    let number = ui.painter().text(
        at,
        egui::Align2::RIGHT_CENTER,
        cycle.to_string(),
        egui::FontId::monospace((w * 0.052).max(17.0)),
        color.unwrap_or(screen::INK),
    );
    let caption = ui.painter().text(
        number.left_center() - egui::vec2(8.0, 0.0),
        egui::Align2::RIGHT_CENTER,
        "CYCLE",
        egui::FontId::proportional((w * 0.027).max(12.0)),
        color.unwrap_or(screen::DIM),
    );
    let bounds = caption.union(number);
    screen::named(ui, bounds, &format!("Capture cycle {cycle}"));
    bounds
}

/// Two buttons sharing one action row, `left` first.
fn split_row(
    ui: &mut egui::Ui,
    left: impl FnOnce(&mut egui::Ui) -> Result<(), ControllerClosed>,
    right: impl FnOnce(&mut egui::Ui) -> Result<(), ControllerClosed>,
) -> Result<(), ControllerClosed> {
    let width = ui.available_width();
    let height = screen::action_height(ui);
    let gap = ui.spacing().item_spacing.x;
    let half = (width - gap) / 2.0;
    let (_, row) = ui.allocate_space(egui::vec2(width, height));
    let mut slot = |x| {
        ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
            row.min + egui::vec2(x, 0.0),
            egui::vec2(half, height),
        )))
    };
    let first = left(&mut slot(0.0));
    first.and(right(&mut slot(half + gap)))
}

pub(crate) fn show_scanning(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    view: &ScanView,
    pressure_mbar: Option<f32>,
    finder: &mut Viewfinder,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let mut header = match &view.capture.status {
        CaptureStatus::Capturing => Header::new("Capturing", Icon::Scan),
        CaptureStatus::Ready => Header::new("Scanning", Icon::Scan),
        CaptureStatus::Blocked { .. } => Header::warning(match view.blocked {
            Some(ScanBlock::Capture) => "Capture blocked",
            Some(ScanBlock::Save) => "Save blocked",
            _ => "Scan blocked",
        }),
    };
    let blocked = matches!(view.capture.status, CaptureStatus::Blocked { .. });
    let retry = match view.blocked.filter(|_| blocked) {
        Some(ScanBlock::Capture) => Some(("Retry Capture", ControllerIntent::RetryCapture)),
        Some(ScanBlock::Save) => Some(("Retry Save", ControllerIntent::RetrySave)),
        _ => None,
    };
    let cycle = |ui: &egui::Ui, at, color| cycle_count(ui, at, color, view.capture_cycle);
    header.trailing = if view.capture.preview_warning.is_some() {
        Some(&preview::warning_tag)
    } else {
        Some(&cycle)
    };
    let session = finder.session;
    if session {
        header.scroll_id = "session-details";
    }
    let mut toggle = false;
    let mut result = Ok(());
    screen::show(
        ui,
        header,
        if blocked { 2 } else { 1 },
        |ui| {
            // Recovery adds a row above; the Stop row stays as it was.
            if blocked {
                let abort = |ui: &mut egui::Ui| {
                    if screen::button(ui, "Abort Book", None, Key::Normal).clicked() {
                        send(ui, handle, ControllerIntent::AbortBook)?;
                    }
                    Ok(())
                };
                result = match retry {
                    Some((label, intent)) => {
                        split_row(ui, |ui| primary(ui, handle, label, None, intent), abort)
                    }
                    None => abort(ui),
                };
            }
            result = result.and(stop_actions(
                ui,
                handle,
                |ui| {
                    toggle = if session {
                        screen::button(ui, "Back", Some(Icon::Back), Key::Primary)
                    } else {
                        screen::button(ui, "Session", Some(Icon::Info), Key::Normal)
                    }
                    .clicked();
                    Ok(())
                },
                exit,
            ));
        },
        |ui, height| {
            preview::warnings(ui, &view.capture);
            match view.blocked.filter(|_| blocked) {
                Some(ScanBlock::Capture) => screen::instruction(
                    ui,
                    "The suction box lifted clear and the airflow is off. \
                     Check the Cameras, then press Retry Capture, or Abort Book.",
                ),
                Some(ScanBlock::Save) => {
                    ui.colored_label(
                        screen::WARNING,
                        "The page has already turned. Do not turn it back and do not \
                         close Sans: these pages are only in memory until Retry Save \
                         succeeds.",
                    );
                    screen::instruction(
                        ui,
                        "Free up or fix the storage, then press Retry Save. \
                         Abort Book discards these pages.",
                    );
                }
                Some(ScanBlock::Other) => {
                    screen::instruction(ui, "Press Abort Book to end this Scan session.")
                }
                None => {}
            }
            if session {
                screen::headline(ui, "Scan session");
                screen::reading(ui, "Capture cycle", view.capture_cycle.to_string());
                screen::reading(
                    ui,
                    "Sequence",
                    format!("{:04} / {:04}", view.left_sequence, view.right_sequence),
                );
                screen::reading(ui, "Attempt", view.attempt.to_string());
                screen::reading(ui, "Page width", format!("{} mm", view.page_width_mm));
                screen::reading(
                    ui,
                    "Pressure",
                    pressure_mbar
                        .map_or_else(|| "No reading".into(), |mbar| format!("{mbar:.1} mbar")),
                );
                ui.separator();
                ui.label("Session directory");
                ui.monospace(view.directory.display().to_string());
            } else {
                finder.show(ui, height, view.preview_sequences);
            }
        },
    );
    if toggle {
        finder.session = !session;
    }
    result
}

pub(crate) fn show_book_aborted(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    directory: &Path,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let mut result = Ok(());
    screen::show(
        ui,
        Header::warning("Book aborted"),
        1,
        |ui| {
            result = stop_actions(
                ui,
                handle,
                |ui| {
                    primary(
                        ui,
                        handle,
                        "New Book",
                        Some(Icon::Book),
                        ControllerIntent::NewBook,
                    )
                },
                exit,
            );
        },
        |ui, _| {
            screen::headline(ui, "This book is incomplete.");
            screen::instruction(ui, "The Capture cycle in progress was discarded.");
            ui.label("Pages saved before the abort are in");
            ui.monospace(directory.display().to_string());
            screen::instruction(
                ui,
                "Press New Book or the green button to scan another book.",
            );
        },
    );
    result
}
