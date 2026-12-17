//! Diagnostic comparison and the Scan session share the latest complete pair.

mod finder;
pub(crate) use finder::Viewfinder;

use std::sync::Arc;

use eframe::egui;
use sans_camera::{CapturePair, CapturedFrame, PreviewImage};
use sans_core::{
    CapturePreview, CaptureStatus, ControllerClosed, ControllerHandle, ControllerIntent,
};

use crate::screen::{self, Header, Icon, Key};
use crate::stop::stop_actions;
use crate::workflow;

/// Smallest Full-page height before the body scrolls instead.
const FULL_PAGE_MIN_HEIGHT: f32 = 240.0;
/// Largest side of a 100% tile.
const DETAIL_MAX_SIDE: f32 = 220.0;
/// Gap between the Full-page row and the 100% row.
const ROW_GAP: f32 = 8.0;
/// Room for rounding so a composition that fits never overflows by a fraction.
const LAYOUT_SLACK: f32 = 2.0;

struct PreviewTextures {
    pair: Arc<CapturePair>,
    left_full_page: egui::TextureHandle,
    right_full_page: egui::TextureHandle,
    left_detail: Option<egui::TextureHandle>,
    right_detail: Option<egui::TextureHandle>,
}

fn sync_preview_textures(
    context: &egui::Context,
    textures: &mut Option<PreviewTextures>,
    pair: Option<Arc<CapturePair>>,
) {
    let Some(pair) = pair else {
        *textures = None;
        return;
    };
    if textures
        .as_ref()
        .is_some_and(|textures| Arc::ptr_eq(&textures.pair, &pair))
    {
        return;
    }
    let left_full_page = load_texture(
        context,
        "latest-left-full-page",
        pair.left.full_page_preview(),
        egui::TextureOptions::LINEAR,
    );
    let right_full_page = load_texture(
        context,
        "latest-right-full-page",
        pair.right.full_page_preview(),
        egui::TextureOptions::LINEAR,
    );
    let left_detail = pair.left.native_detail_preview().ok().map(|image| {
        load_texture(
            context,
            "latest-left-100-percent",
            image,
            egui::TextureOptions::NEAREST,
        )
    });
    let right_detail = pair.right.native_detail_preview().ok().map(|image| {
        load_texture(
            context,
            "latest-right-100-percent",
            image,
            egui::TextureOptions::NEAREST,
        )
    });
    *textures = Some(PreviewTextures {
        pair,
        left_full_page,
        right_full_page,
        left_detail,
        right_detail,
    });
}

fn load_texture(
    context: &egui::Context,
    name: &str,
    image: &PreviewImage,
    options: egui::TextureOptions,
) -> egui::TextureHandle {
    let color_image =
        egui::ColorImage::from_rgb([image.width as usize, image.height as usize], image.rgb8());
    context.load_texture(name, color_image, options)
}

/// Start diagnostics in comparison mode. Keep the operator's inspection
/// position when a new pair replaces the previous one.
pub(crate) fn show_capture_preview(
    ui: &mut egui::Ui,
    handle: &ControllerHandle,
    preview: &CapturePreview,
    finder: &mut Viewfinder,
    prepare_allowed: bool,
    exit: impl FnOnce(&mut egui::Ui),
) -> Result<(), ControllerClosed> {
    let mut header = match &preview.status {
        CaptureStatus::Ready => Header::new("Cameras ready", Icon::Scan),
        CaptureStatus::Capturing => Header::new("Capturing", Icon::Scan),
        CaptureStatus::Blocked { .. } => Header::warning("Capture blocked"),
    };
    if preview.preview_warning.is_some() {
        header.trailing = Some(&warning_tag);
    }
    header.scroll_id = "diagnostic-preview";
    let offer_prepare = prepare_allowed && preview.status != CaptureStatus::Capturing;
    let mut result = Ok(());
    screen::show(
        ui,
        header,
        if offer_prepare { 2 } else { 1 },
        |ui| {
            if offer_prepare
                && screen::button(ui, "Prepare", Some(Icon::Home), Key::Normal).clicked()
            {
                result = workflow::send(ui, handle, ControllerIntent::Prepare);
            }
            result = result.and(stop_actions(
                ui,
                handle,
                |ui| {
                    let label = match preview.status {
                        CaptureStatus::Capturing => {
                            screen::action_indicator(ui, "Capturing...");
                            return Ok(());
                        }
                        CaptureStatus::Ready => "Capture pair",
                        CaptureStatus::Blocked { .. } => "Retry Capture",
                    };
                    workflow::primary(ui, handle, label, None, ControllerIntent::CapturePair)
                },
                exit,
            ));
        },
        |ui, height| {
            warnings(ui, preview);
            finder.show(ui, height, None);
        },
    );
    result
}

pub(crate) fn warning_tag(
    ui: &egui::Ui,
    at: egui::Pos2,
    color: Option<egui::Color32>,
) -> egui::Rect {
    let tag = "100% preview warning";
    let bounds = ui.painter().text(
        at,
        egui::Align2::RIGHT_CENTER,
        tag,
        egui::FontId::proportional((screen::width(ui) * 0.029).max(11.0)),
        color.unwrap_or(screen::WARNING),
    );
    screen::named(ui, bounds, tag);
    bounds
}

pub(crate) fn warnings(ui: &mut egui::Ui, preview: &CapturePreview) {
    if let CaptureStatus::Blocked { reason } = &preview.status {
        ui.colored_label(screen::WARNING, reason);
    }
    if let Some(warning) = &preview.preview_warning {
        ui.colored_label(screen::WARNING, warning);
    }
}

/// Lay out both Full-page previews over both 100% previews.
///
/// The Full-page previews take whatever height the body viewport has left
/// after the content above them, their labels and captions, and the 100% row,
/// down to [`FULL_PAGE_MIN_HEIGHT`]. Below that floor the body scrolls instead.
fn render_four_views(
    ui: &mut egui::Ui,
    textures: &PreviewTextures,
    viewport_height: f32,
) -> Option<(usize, egui::Vec2)> {
    let mut selected = None;
    let spacing = ui.spacing().item_spacing;
    let column_width = (ui.available_width() - spacing.x) / 2.0;
    // Reserve a physical pixel for rounding on fractional scale factors.
    let scale = ui.pixels_per_point();
    let detail_side = (column_width - 1.0 / scale).floor().min(DETAIL_MAX_SIDE);
    let label_height = ui.text_style_height(&egui::TextStyle::Body);
    let caption_height = ui.text_style_height(&egui::TextStyle::Small);
    let used_above = ui.cursor().top() - ui.min_rect().top();
    let fixed_rows = 2.0 * label_height
        + caption_height
        + 4.0 * spacing.y
        + ROW_GAP
        + detail_side
        + LAYOUT_SLACK;
    let full_page_height = (viewport_height - used_above - fixed_rows).max(FULL_PAGE_MIN_HEIGHT);
    let full_page_area = egui::vec2(column_width, full_page_height);

    ui.columns(2, |columns| {
        if let Some(focus) = render_full_page(
            &mut columns[0],
            "Left",
            &textures.left_full_page,
            &textures.pair.left,
            full_page_area,
        ) {
            selected = Some((0, focus));
        }
        if let Some(focus) = render_full_page(
            &mut columns[1],
            "Right",
            &textures.right_full_page,
            &textures.pair.right,
            full_page_area,
        ) {
            selected = Some((1, focus));
        }
    });
    ui.add_space(ROW_GAP);
    ui.columns(2, |columns| {
        if let Some(focus) = render_detail(
            &mut columns[0],
            "Left",
            textures.left_detail.as_ref(),
            textures.pair.left.native_detail_preview().ok(),
            detail_side,
        ) {
            selected = Some((0, focus));
        }
        if let Some(focus) = render_detail(
            &mut columns[1],
            "Right",
            textures.right_detail.as_ref(),
            textures.pair.right.native_detail_preview().ok(),
            detail_side,
        ) {
            selected = Some((1, focus));
        }
    });
    selected
}

fn render_full_page(
    ui: &mut egui::Ui,
    role: &str,
    texture: &egui::TextureHandle,
    frame: &CapturedFrame,
    area: egui::Vec2,
) -> Option<egui::Vec2> {
    ui.vertical_centered(|ui| {
        ui.label(format!("{role} Full-page"));
        ui.label(egui::RichText::new(crop_caption(frame)).small().weak());
        let image = frame.full_page_preview();
        let layout = full_page_layout(area, image);
        // Keep the row height independent of crop aspect and scroll-bar width.
        let (id, row) = ui.allocate_space(area);
        let rect = egui::Rect::from_center_size(row.center(), layout.draw_size);
        let response = ui.interact(rect, id, egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Image,
                true,
                format!("{role} Full-page preview"),
            )
        });
        ui.painter()
            .image(texture.id(), rect, layout.uv, egui::Color32::WHITE);
        tapped_focus(&response, rect, layout.uv)
    })
    .inner
}

/// Say whether the Full-page preview is the whole post-rotation frame or a commissioned crop.
fn crop_caption(frame: &CapturedFrame) -> String {
    let crop = frame.crop;
    if crop.x == 0 && crop.y == 0 && crop.width == frame.width && crop.height == frame.height {
        format!("Full frame, {}x{} px", frame.width, frame.height)
    } else {
        format!(
            "Crop {}x{} px of {}x{} px frame",
            crop.width, crop.height, frame.width, frame.height
        )
    }
}

fn render_detail(
    ui: &mut egui::Ui,
    role: &str,
    texture: Option<&egui::TextureHandle>,
    image: Option<&PreviewImage>,
    side: f32,
) -> Option<egui::Vec2> {
    ui.vertical_centered(|ui| {
        ui.label(format!("{role} 100%"));
        let (tile, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
        ui.painter().rect_filled(
            tile.expand(1.0 / ui.pixels_per_point()),
            0.0,
            egui::Color32::BLACK,
        );
        match (texture, image) {
            (Some(texture), Some(image)) => {
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Image,
                        true,
                        format!("{role} 100% preview"),
                    )
                });
                let pixels_per_point = ui.ctx().pixels_per_point();
                let layout = native_detail_layout(side, pixels_per_point, image);
                let rect =
                    snap_to_physical_pixels(tile.center(), layout.draw_size, pixels_per_point);
                ui.painter()
                    .image(texture.id(), rect, layout.uv, egui::Color32::WHITE);
                tapped_focus(&response, rect, layout.uv)
            }
            _ => {
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Image,
                        true,
                        format!("{role} 100% preview unavailable"),
                    )
                });
                ui.painter().text(
                    tile.center(),
                    egui::Align2::CENTER_CENTER,
                    "100% preview\nunavailable",
                    egui::FontId::proportional(18.0),
                    screen::WARNING,
                );
                response.clicked().then(|| egui::Vec2::splat(0.5))
            }
        }
    })
    .inner
}

/// Both the full crop and a native detail tile map back to crop coordinates.
fn tapped_focus(response: &egui::Response, rect: egui::Rect, uv: egui::Rect) -> Option<egui::Vec2> {
    response.clicked().then(|| {
        let pos = response.interact_pointer_pos().unwrap_or(rect.center());
        egui::emath::RectTransform::from_to(rect, uv)
            .transform_pos_clamped(pos)
            .to_vec2()
    })
}

/// Centre `size` on `center`, then move its origin to the nearest physical pixel.
///
/// Recomputed every frame from the tile's current position, so the image
/// stays on the physical pixel grid after any scroll offset. The image may
/// sit up to half a physical pixel off the tile centre.
fn snap_to_physical_pixels(
    center: egui::Pos2,
    size: egui::Vec2,
    pixels_per_point: f32,
) -> egui::Rect {
    let origin = center - size / 2.0;
    let snapped = egui::pos2(
        (origin.x * pixels_per_point).round() / pixels_per_point,
        (origin.y * pixels_per_point).round() / pixels_per_point,
    );
    egui::Rect::from_min_size(snapped, size)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PreviewLayout {
    draw_size: egui::Vec2,
    uv: egui::Rect,
}

fn full_page_layout(available: egui::Vec2, image: &PreviewImage) -> PreviewLayout {
    let image_size = egui::vec2(image.width as f32, image.height as f32);
    let scale = (available.x / image_size.x)
        .min(available.y / image_size.y)
        .min(1.0);
    PreviewLayout {
        draw_size: image_size * scale,
        uv: egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
    }
}

fn native_detail_layout(side: f32, pixels_per_point: f32, image: &PreviewImage) -> PreviewLayout {
    let source_side = (side * pixels_per_point).floor();
    let width = source_side.min(image.width as f32) as u32;
    let height = source_side.min(image.height as f32) as u32;
    let x = (image.width - width) / 2;
    let y = (image.height - height) / 2;
    PreviewLayout {
        draw_size: egui::vec2(
            width as f32 / pixels_per_point,
            height as f32 / pixels_per_point,
        ),
        uv: egui::Rect::from_min_max(
            egui::pos2(
                x as f32 / image.width as f32,
                y as f32 / image.height as f32,
            ),
            egui::pos2(
                (x + width) as f32 / image.width as f32,
                (y + height) as f32 / image.height as f32,
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::SystemTime;

    use sans_camera::{CameraRole, CapturePair, CapturedFrame, CropGeometry};

    use super::{
        full_page_layout, native_detail_layout, snap_to_physical_pixels, sync_preview_textures,
        PreviewTextures,
    };

    fn frame(role: CameraRole) -> CapturedFrame {
        CapturedFrame::from_rgb8(
            role,
            400,
            300,
            vec![0; 400 * 300 * 3],
            SystemTime::UNIX_EPOCH,
            CropGeometry {
                x: 50,
                y: 20,
                width: 200,
                height: 100,
            },
        )
        .unwrap()
    }

    #[test]
    fn full_page_preview_aspect_fits_without_distortion() {
        let frame = frame(CameraRole::Left);
        let layout = full_page_layout(eframe::egui::vec2(100.0, 100.0), frame.full_page_preview());

        assert_eq!(layout.draw_size, eframe::egui::vec2(100.0, 50.0));
        assert_eq!(layout.uv.min, eframe::egui::Pos2::ZERO);
        assert_eq!(layout.uv.max, eframe::egui::pos2(1.0, 1.0));
    }

    #[test]
    fn detail_preview_centers_one_image_pixel_per_physical_display_pixel() {
        let frame = frame(CameraRole::Left);
        let layout = native_detail_layout(80.0, 2.0, frame.native_detail_preview().unwrap());

        assert_eq!(layout.draw_size, eframe::egui::vec2(80.0, 50.0));
        assert_eq!(layout.uv.min, eframe::egui::pos2(20.0 / 200.0, 0.0));
        assert_eq!(layout.uv.max, eframe::egui::pos2(180.0 / 200.0, 1.0));
    }

    #[test]
    fn detail_preview_origin_lands_on_the_physical_pixel_grid() {
        // A 120x75 pixel block centred on a tile centre that sits between pixels at scale 1.5.
        // Unsnapped, the origin would be (60.2, 25.1) points, or (90.3, 37.65) pixels.
        let rect = snap_to_physical_pixels(
            eframe::egui::pos2(100.2, 50.1),
            eframe::egui::vec2(80.0, 50.0),
            1.5,
        );

        assert_eq!(rect.min, eframe::egui::pos2(90.0 / 1.5, 38.0 / 1.5));
        assert_eq!(rect.size(), eframe::egui::vec2(80.0, 50.0));
    }

    #[test]
    fn full_page_and_detail_textures_use_their_required_filters() {
        let context = eframe::egui::Context::default();
        let pair = Arc::new(CapturePair {
            left: frame(CameraRole::Left),
            right: frame(CameraRole::Right),
        });
        let mut textures = None;

        context.begin_pass(Default::default());
        sync_preview_textures(&context, &mut textures, Some(pair));
        let mut output = context.end_pass();
        let PreviewTextures {
            left_full_page,
            right_full_page,
            left_detail,
            right_detail,
            ..
        } = textures.unwrap();
        let options_for = |texture: &eframe::egui::TextureHandle| {
            output
                .textures_delta
                .set
                .iter()
                .find(|(id, _)| **id == texture.id())
                .and_then(|(_, deltas)| deltas.last())
                .map(|delta| delta.options)
                .unwrap()
        };

        assert_eq!(
            options_for(&left_full_page),
            eframe::egui::TextureOptions::LINEAR
        );
        assert_eq!(
            options_for(&right_full_page),
            eframe::egui::TextureOptions::LINEAR
        );
        assert_eq!(
            options_for(left_detail.as_ref().unwrap()),
            eframe::egui::TextureOptions::NEAREST
        );
        assert_eq!(
            options_for(right_detail.as_ref().unwrap()),
            eframe::egui::TextureOptions::NEAREST
        );
        output.textures_delta.clear();
    }
}
