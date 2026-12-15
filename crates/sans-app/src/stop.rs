//! The Stop action, Clear Stop, and how a latched Stop is shown.
//!
//! Stop stays at the bottom left even when the controls above it change.
//! A latch replaces the workflow until the controller clears it.

use eframe::egui;
use sans_core::{ControllerClosed, ControllerHandle, ControllerIntent};
use sans_lift::{StopCause, StopStatus, StopVerdict};

use crate::screen::{self, Header, Icon, Key};
use crate::workflow::send;

/// The fixed row shared by every controller screen.
pub(crate) fn stop_actions(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    beside: impl FnOnce(&mut egui::Ui) -> Result<(), ControllerClosed>,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let width = ui.available_width();
    let height = screen::action_height(ui);
    let gap = ui.spacing().item_spacing.x;
    let stop = (width * 0.36).round();
    let end = (width * 0.20).round().max(56.0);
    let middle = width - stop - end - 2.0 * gap;
    let (_, row) = ui.allocate_space(egui::vec2(width, height));
    let mut slot = |x, w| {
        ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
            row.min + egui::vec2(x, 0.0),
            egui::vec2(w, height),
        )))
    };
    let mut left = slot(0.0, stop);
    if screen::button(&mut left, "Stop", Some(Icon::Stop), Key::Stop).clicked() {
        send(&left, handle, ControllerIntent::Stop)?;
    }
    let result = beside(&mut slot(stop + gap, middle));
    exit(&mut slot(width - end, end));
    result
}

pub(crate) fn show_latched(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    stop: &StopStatus,
    reconnect: bool,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let (header, headline) = match stop.verdict {
        StopVerdict::Confirming => (Header::warning("Stopping..."), "Checking Stop"),
        StopVerdict::Confirmed => (Header::warning("Stop confirmed"), "Motion stopped."),
        StopVerdict::Unconfirmed { .. } => (
            Header::alert("UNCONFIRMED STOP: switch off machine power"),
            "Switch off machine power.",
        ),
    };
    let mut result = Ok(());
    screen::show(
        ui,
        header,
        1,
        |ui| {
            result = stop_actions(
                ui,
                handle,
                |ui| {
                    if stop.verdict == StopVerdict::Confirmed {
                        if screen::button(ui, "Clear Stop", None, Key::Primary).clicked() {
                            send(ui, handle, ControllerIntent::ClearStop)?;
                        }
                    } else if reconnect && matches!(stop.verdict, StopVerdict::Unconfirmed { .. }) {
                        return crate::lift_axis::reconnect_action(ui, handle);
                    }
                    Ok(())
                },
                exit,
            );
        },
        |ui, height| {
            if height > 360.0 {
                let side = screen::width(ui) * 0.22;
                let (area, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), side),
                    egui::Sense::hover(),
                );
                Icon::Stop.paint(
                    ui.painter(),
                    egui::Rect::from_center_size(area.center(), egui::Vec2::splat(side)),
                    if matches!(stop.verdict, StopVerdict::Unconfirmed { .. }) {
                        egui::Color32::LIGHT_RED
                    } else {
                        screen::WARNING
                    },
                );
            }
            screen::headline(ui, headline);
            match &stop.verdict {
                StopVerdict::Confirming => {
                    screen::instruction(ui, "Waiting for stopped motion and ALL OFF.")
                }
                StopVerdict::Confirmed => screen::instruction(
                    ui,
                    "ALL OFF processed. Clear Stop to recover. Interrupted work will not resume.",
                ),
                StopVerdict::Unconfirmed { reason } => {
                    screen::instruction(ui, "Check the machine, then press Stop again.");
                    ui.colored_label(egui::Color32::LIGHT_RED, reason);
                }
            }
            ui.separator();
            ui.label(format!("Stop latched: {}", describe(&stop.cause)));
            if let Some(notice) = &stop.notice {
                ui.colored_label(screen::WARNING, format!("Clear Stop failed: {notice}"));
            }
        },
    );
    result
}

fn describe(cause: &StopCause) -> String {
    match cause {
        StopCause::Requested(by) => format!("requested by {by}"),
        StopCause::LinkLost(reason) => format!("link lost: {reason}"),
        StopCause::Uncertain(reason) => format!("uncertain motion: {reason}"),
        StopCause::AxisError(errors) => errors.clone(),
    }
}
