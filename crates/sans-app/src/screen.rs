//! Shared portrait layout. Machine actions stay in the fixed bottom bar,
//! with Stop at the left edge. Only the body scrolls. A drag owns egui's
//! single pointer until released, even when a second finger touches Stop.

mod graphics;
pub(crate) use graphics::{diagram, Icon};

use eframe::egui::{self, Color32, FontId, RichText, Stroke};

pub(crate) const BASE: Color32 = Color32::from_rgb(15, 15, 14);
pub(crate) const SURFACE: Color32 = Color32::from_rgb(29, 29, 27);
pub(crate) const LINE: Color32 = Color32::from_rgb(69, 69, 64);
pub(crate) const INK: Color32 = Color32::from_rgb(249, 248, 239);
pub(crate) const DIM: Color32 = Color32::from_rgb(186, 185, 176);
pub(crate) const BLUE: Color32 = Color32::from_rgb(151, 197, 235);
pub(crate) const WARNING: Color32 = Color32::from_rgb(255, 191, 66);
pub(crate) const ALERT: Color32 = Color32::from_rgb(172, 21, 30);
const KEY: Color32 = Color32::from_rgb(44, 44, 41);
const RED: Color32 = Color32::from_rgb(215, 47, 49);

/// Base dimensions follow the usable width in points, capped at the panel size.
pub(crate) fn width(ui: &egui::Ui) -> f32 {
    ui.ctx().content_rect().width().min(600.0)
}

pub(crate) fn action_height(ui: &egui::Ui) -> f32 {
    (width(ui) * 0.12).max(56.0)
}

pub(crate) struct Header<'a> {
    status: &'a str,
    icon: Icon,
    fill: Color32,
    pub(crate) warning: bool,
    pub(crate) scroll_id: &'a str,
    pub(crate) cycle: Option<u32>,
}

impl<'a> Header<'a> {
    pub(crate) fn new(status: &'a str, icon: Icon) -> Self {
        Self {
            status,
            icon,
            fill: BASE,
            warning: false,
            scroll_id: status,
            cycle: None,
        }
    }

    pub(crate) fn warning(status: &'a str) -> Self {
        Self {
            fill: WARNING,
            ..Self::new(status, Icon::Alert)
        }
    }

    pub(crate) fn alert(status: &'a str) -> Self {
        Self {
            fill: ALERT,
            ..Self::new(status, Icon::Alert)
        }
    }
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    header: Header<'_>,
    action_rows: u8,
    actions: impl FnOnce(&mut egui::Ui),
    body: impl FnOnce(&mut egui::Ui, f32),
) {
    let w = width(ui);
    let compact = ui.available_height() < 360.0;
    let pad = if compact {
        4
    } else {
        // Even insets land on the pixel grid at 1.5x.
        (w * 0.0135).round() as i8 * 2
    };
    let gap = if compact { 3.0 } else { (w * 0.02).round() };
    let style = ui.style_mut();
    style.spacing.item_spacing = egui::Vec2::splat(gap);
    style.spacing.button_padding = egui::vec2(4.0, 3.0);
    style.spacing.scroll = egui::style::ScrollStyle::solid();
    // A fade would dim the pixels that the operator inspects at 100%.
    style.spacing.scroll.fade.strength = 0.0;
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        FontId::monospace((w * 0.035).max(14.0)),
    );
    style.visuals.override_text_color = Some(INK);
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    for (name, size) in [
        (egui::TextStyle::Small, (w * 0.026).max(12.0)),
        (egui::TextStyle::Body, (w * 0.035).max(14.0)),
        (egui::TextStyle::Button, (w * 0.038).max(16.0)),
    ] {
        style.text_styles.insert(name, FontId::proportional(size));
    }
    let frame = egui::Frame::NONE.inner_margin(pad);
    let height = if compact { 36.0 } else { (w * 0.14).max(50.0) };
    egui::Panel::top("screen-header")
        .exact_size(height)
        .frame(egui::Frame::NONE.fill(header.fill))
        .resizable(false)
        .show(ui, |ui| show_header(ui, &header, pad as f32, height));

    // egui otherwise lays out the first frame with the previous screen's
    // height, which can put Stop offscreen when a second row appears.
    let rows = f32::from(action_rows);
    let controls = rows * action_height(ui) + (rows - 1.0) * gap;
    egui::Panel::bottom("screen-actions")
        .exact_size(controls + 2.0 * f32::from(pad) + 1.0)
        .resizable(false)
        .frame(frame.fill(SURFACE))
        .show(ui, actions);

    egui::CentralPanel::default()
        .frame(frame.fill(BASE))
        .show(ui, |ui| {
            let viewport_height = ui.available_height();
            let output = egui::ScrollArea::vertical()
                .id_salt(header.scroll_id)
                .scroll_source(egui::scroll_area::ScrollSource::ALL)
                .auto_shrink(false)
                .show(ui, |ui| body(ui, viewport_height));
            ui.interact(
                output.inner_rect,
                output.id.with("body"),
                egui::Sense::hover(),
            )
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Screen body")
            });
        });
}

fn show_header(ui: &mut egui::Ui, header: &Header<'_>, pad: f32, height: f32) {
    let w = width(ui);
    let foreground = if header.fill == WARNING { BASE } else { INK };
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let mut row = rect.shrink2(egui::vec2(pad, 0.0));
    let painter = ui.painter();
    if header.warning {
        let tag = "100% preview warning";
        let bounds = painter.text(
            row.right_center(),
            egui::Align2::RIGHT_CENTER,
            tag,
            FontId::proportional((w * 0.029).max(11.0)),
            if header.fill == BASE {
                WARNING
            } else {
                foreground
            },
        );
        named(ui, bounds, tag);
        row.set_right(bounds.left() - pad);
    } else if let Some(cycle) = header.cycle {
        let number = painter.text(
            row.right_center(),
            egui::Align2::RIGHT_CENTER,
            cycle.to_string(),
            FontId::monospace((w * 0.052).max(17.0)),
            foreground,
        );
        let caption = painter.text(
            number.left_center() - egui::vec2(8.0, 0.0),
            egui::Align2::RIGHT_CENTER,
            "CYCLE",
            FontId::proportional((w * 0.027).max(12.0)),
            if header.fill == BASE { DIM } else { foreground },
        );
        named(ui, caption.union(number), &format!("Capture cycle {cycle}"));
        row.set_right(caption.left() - pad);
    }
    let side = (w * 0.058).max(20.0);
    let icon = egui::Rect::from_center_size(
        row.left_center() + egui::vec2(side / 2.0, 0.0),
        egui::Vec2::splat(side),
    );
    header.icon.paint(
        painter,
        icon,
        if header.fill == BASE {
            BLUE
        } else {
            foreground
        },
    );
    row.set_left(icon.right() + pad * 0.8);
    // Keep the manual power instruction pinned even when the fault detail scrolls.
    let title = header.status.to_uppercase().replace(": ", "\n");
    let longest = title.lines().map(str::len).max().unwrap_or(1);
    let size = (w * 0.047)
        .max(16.0)
        .min(height / (title.lines().count() as f32 * 1.22))
        .min(row.width() / (longest as f32 * 0.62));
    let bounds = painter.text(
        row.left_center(),
        egui::Align2::LEFT_CENTER,
        title,
        FontId::monospace(size),
        foreground,
    );
    named(ui, bounds, header.status);
}

fn named(ui: &egui::Ui, rect: egui::Rect, label: &str) {
    ui.interact(rect, ui.id().with(label), egui::Sense::hover())
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, label));
}

#[derive(Clone, Copy)]
pub(crate) enum Key {
    Normal,
    Primary,
    Stop,
    Exit,
}

pub(crate) fn button(
    ui: &mut egui::Ui,
    label: &str,
    icon: Option<Icon>,
    key: Key,
) -> egui::Response {
    let w = width(ui);
    let (fill, ink, size) = match key {
        Key::Stop => (RED, Color32::WHITE, (0.046 * w).max(19.0)),
        Key::Primary => (BLUE, BASE, (0.038 * w).max(16.0)),
        Key::Normal => (KEY, INK, (0.038 * w).max(16.0)),
        Key::Exit => (SURFACE, DIM, (0.033 * w).max(15.0)),
    };
    let id = ui.id().with("icon");
    let text = RichText::new(label).size(size).color(ink).strong();
    let icon = icon.filter(|_| ui.available_width() > size * (label.len() as f32 * 0.55 + 1.8));
    let button = if icon.is_some() {
        egui::Button::new((egui::Atom::custom(id, egui::Vec2::splat(size * 1.15)), text))
    } else {
        egui::Button::new(text)
    };
    let stroke = if matches!(key, Key::Normal | Key::Exit) {
        LINE
    } else {
        fill
    };
    let button = button
        .wrap()
        .gap(w * 0.018)
        .corner_radius(4)
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke));
    let result = ui
        .allocate_ui_with_layout(
            egui::vec2(ui.available_width(), action_height(ui)),
            egui::Layout::centered_and_justified(egui::Direction::TopDown),
            |ui| button.atom_ui(ui),
        )
        .inner;
    if let (Some(icon), Some(rect)) = (icon, result.rect(id)) {
        icon.paint(ui.painter(), rect, ink);
    }
    if result.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(result.response.rect, 4, Color32::from_black_alpha(52));
    }
    result.response
}

pub(crate) fn action_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    button(ui, label, None, Key::Normal)
}

pub(crate) fn action_indicator(ui: &mut egui::Ui, label: &str) {
    ui.add_enabled_ui(false, |ui| action_button(ui, label));
}

pub(crate) fn headline(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(
        RichText::new(text)
            .monospace()
            .size((width(ui) * 0.07).max(22.0))
            .strong(),
    );
}

pub(crate) fn instruction(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size((width(ui) * 0.04).max(16.0))
            .color(DIM),
    );
}

pub(crate) fn reading(ui: &mut egui::Ui, label: &str, value: impl Into<String>) {
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(value)
                    .monospace()
                    .size((width(ui) * 0.038).max(15.0)),
            );
        });
    });
}

#[cfg(test)]
mod tests;
