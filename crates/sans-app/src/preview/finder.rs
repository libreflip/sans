//! Touch inspection of a Capture pair. The focal point is relative to the
//! commissioned crop so it can be shared across cameras of different sizes.

use std::sync::Arc;

use eframe::egui::{self, vec2, Color32, Rect, Sense, Vec2};
use sans_camera::CapturePair;

use super::{render_four_views, snap_to_physical_pixels, sync_preview_textures, PreviewTextures};
use crate::screen::{self, Icon, Key};

#[derive(Default)]
pub(crate) struct Viewfinder {
    textures: Option<PreviewTextures>,
    inspection: Inspection,
    pub(crate) session: bool,
}

impl Viewfinder {
    pub(crate) fn sync(
        &mut self,
        context: &egui::Context,
        pair: Option<Arc<CapturePair>>,
        scanning: bool,
    ) {
        if self.textures.is_none() {
            self.inspection = Inspection {
                both: !scanning,
                ..Default::default()
            };
        }
        if !scanning {
            self.session = false;
        }
        sync_preview_textures(context, &mut self.textures, pair);
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, height: f32, sequences: Option<[u32; 2]>) {
        let Some(textures) = &self.textures else {
            ui.label("No complete Capture pair yet.");
            return;
        };
        let mode = &mut self.inspection;
        let gap = ui.spacing().item_spacing.y;
        let viewport = height - screen::action_height(ui) - gap;
        if mode.both && !mode.zoom {
            if let Some((side, focus)) = render_four_views(ui, textures, viewport) {
                mode.side = side;
                mode.focus = focus;
                mode.both = false;
                mode.zoom = true;
            }
        } else {
            let used = ui.cursor().top() - ui.min_rect().top();
            let size = vec2(ui.available_width(), (viewport - used - 2.0).max(228.0));
            let (_, area) = ui.allocate_space(size);
            if mode.both {
                let (left, right) = area.split_left_right_at_fraction(0.5);
                for (i, tile) in [left, right].into_iter().enumerate() {
                    let tile = tile.shrink2(vec2(gap * 0.5, 0.0));
                    let caption = caption(i, sequences);
                    ui.painter().text(
                        tile.left_top(),
                        egui::Align2::LEFT_TOP,
                        caption,
                        egui::FontId::monospace(16.0),
                        screen::INK,
                    );
                    mode.page(ui, textures, i, tile.shrink2(vec2(0.0, 24.0)));
                }
            } else {
                let (page, rail) =
                    area.split_left_right_at_x(area.right() - screen::width(ui) * 0.24);
                mode.page(
                    ui,
                    textures,
                    mode.side,
                    Rect::from_min_max(page.min, page.max - vec2(gap, 0.0)),
                );
                let (top, bottom) = rail.split_top_bottom_at_fraction(0.5);
                for (i, tile) in [top, bottom].into_iter().enumerate() {
                    let tile = tile
                        .translate(vec2(0.0, if i == 0 { -gap / 4.0 } else { gap / 4.0 }))
                        .shrink2(vec2(0.0, gap / 4.0));
                    mode.thumbnail(ui, textures, i, tile, sequences);
                }
            }
        }
        ui.columns_const(|[left, right]| {
            let key = |selected| if selected { Key::Primary } else { Key::Normal };
            let (label, icon) = if mode.both {
                ("Single page", Icon::Page)
            } else {
                ("Both pages", Icon::Book)
            };
            if screen::button(left, label, Some(icon), key(mode.both)).clicked() {
                mode.both = !mode.both;
            }
            let (label, icon) = if mode.zoom {
                ("Fit", Icon::Page)
            } else {
                ("100%", Icon::Zoom)
            };
            if screen::button(right, label, Some(icon), key(mode.zoom)).clicked() {
                mode.zoom = !mode.zoom;
            }
        });
    }
}

struct Inspection {
    side: usize,
    both: bool,
    zoom: bool,
    focus: Vec2,
}

impl Default for Inspection {
    fn default() -> Self {
        Self {
            side: 0,
            both: false,
            zoom: false,
            focus: Vec2::splat(0.5),
        }
    }
}

fn caption(side: usize, sequences: Option<[u32; 2]>) -> String {
    let role = ["Left", "Right"][side];
    match sequences {
        Some(numbers) => format!("{role} {:04}", numbers[side]),
        None => role.to_string(),
    }
}

fn fit(area: Rect, texture: &egui::TextureHandle) -> Rect {
    let size = texture.size_vec2();
    Rect::from_center_size(area.center(), size * (area.size() / size).min_elem())
}

impl PreviewTextures {
    fn page(&self, side: usize) -> &egui::TextureHandle {
        [&self.left_full_page, &self.right_full_page][side]
    }
}

impl Inspection {
    fn thumbnail(
        &mut self,
        ui: &mut egui::Ui,
        textures: &PreviewTextures,
        i: usize,
        rect: Rect,
        sequences: Option<[u32; 2]>,
    ) {
        let active = self.side == i;
        let role = ["Left", "Right"][i];
        let response = ui.interact(rect, ui.id().with(("camera", i)), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                active,
                caption(i, sequences),
            )
        });
        let (fill, ink, border) = if active {
            (Color32::from_rgb(24, 36, 46), screen::BLUE, screen::BLUE)
        } else {
            (screen::SURFACE, screen::INK, screen::LINE)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            4,
            fill,
            egui::Stroke::new(2.0, border),
            egui::StrokeKind::Inside,
        );
        let pad = rect.width() * 0.06;
        let size = (rect.width() * 0.155).clamp(14.0, 22.0);
        let mut area = rect.shrink(pad);
        let mut y = area.bottom() - size * 0.75;
        if let Some(numbers) = sequences {
            painter.text(
                egui::pos2(area.center().x, y),
                egui::Align2::CENTER_CENTER,
                format!("{:04}", numbers[i]),
                egui::FontId::monospace(size),
                ink,
            );
            y -= size * 1.35;
        }
        painter.text(
            egui::pos2(area.center().x, y),
            egui::Align2::CENTER_CENTER,
            role,
            egui::FontId::proportional(size),
            ink,
        );
        area.set_bottom(y - size);
        painter.rect_filled(area, 0, Color32::BLACK);
        let texture = textures.page(i);
        let image = fit(area, texture);
        painter.image(
            texture.id(),
            image,
            Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(1.0)),
            Color32::WHITE,
        );
        if response.clicked() {
            if active && self.zoom {
                self.focus_at(&response, image);
            }
            self.side = i;
        }
    }

    fn focus_at(&mut self, response: &egui::Response, image: Rect) {
        if let Some(pos) = response
            .interact_pointer_pos()
            .filter(|pos| image.contains(*pos))
        {
            self.focus = (pos - image.min) / image.size();
        }
    }

    fn page(&mut self, ui: &mut egui::Ui, textures: &PreviewTextures, i: usize, area: Rect) {
        let role = ["Left", "Right"][i];
        let sense = if self.zoom {
            Sense::click_and_drag()
        } else {
            Sense::click()
        };
        let response = ui.interact(area, ui.id().with(("page", i)), sense);
        let painter = ui.painter();
        painter.rect_filled(area, 0, Color32::BLACK);
        let label = if self.zoom {
            let texture = [&textures.left_detail, &textures.right_detail][i].as_ref();
            if let Some(texture) = texture {
                let scale = ui.pixels_per_point();
                let source = texture.size_vec2();
                let visible = (area.size() * scale).floor().min(source);
                let half = visible * 0.5;
                let center = (self.focus * source).clamp(half, source - half);
                let start = (center - half).round();
                let uv = Rect::from_min_size((start / source).to_pos2(), visible / source);
                let rect = snap_to_physical_pixels(area.center(), visible / scale, scale);
                painter.image(texture.id(), rect, uv, Color32::WHITE);
                if response.dragged() {
                    self.focus = (center - response.drag_delta() * scale)
                        .clamp(half, source - half)
                        / source;
                }
                format!("{role} 100% preview")
            } else {
                painter.text(
                    area.center(),
                    egui::Align2::CENTER_CENTER,
                    "100% preview\nunavailable",
                    egui::FontId::proportional(14.0),
                    screen::WARNING,
                );
                format!("{role} 100% preview unavailable")
            }
        } else {
            let texture = textures.page(i);
            let image = fit(area, texture);
            painter.image(
                texture.id(),
                image,
                Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(1.0)),
                Color32::WHITE,
            );
            if response.clicked() {
                self.focus_at(&response, image);
            }
            format!("{role} Full-page preview")
        };
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
        if response.clicked() {
            self.side = i;
            self.zoom = self.both || !self.zoom;
            self.both = false;
        }
    }
}
