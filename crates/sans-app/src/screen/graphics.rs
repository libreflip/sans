//! Line symbols and the two operator diagrams, drawn at the panel's scale.

use eframe::egui::{self, vec2, Color32, Painter, Rect, Shape, Stroke};

use super::{BLUE, DIM};

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Scan,
    Stop,
    Exit,
    Home,
    Book,
    Width,
    Check,
    Play,
    Alert,
    Info,
    Back,
    Page,
    Zoom,
}

impl Icon {
    pub(crate) fn paint(self, painter: &Painter, rect: Rect, color: Color32) {
        let scale = rect.width() / 24.0;
        let point = |x: u8, y: u8| rect.min + vec2(x as f32, y as f32) * scale;
        let stroke = Stroke::new(1.9 * scale, color);
        let path = |points: &[(u8, u8)]| {
            let mut line: Vec<_> = points.iter().map(|&(x, y)| point(x, y)).collect();
            painter.add(if line.first() == line.last() {
                line.pop();
                Shape::closed_line(line, stroke)
            } else {
                Shape::line(line, stroke)
            });
        };
        match self {
            Self::Scan => {
                path(&[(3, 9), (3, 4), (8, 4)]);
                path(&[(16, 4), (21, 4), (21, 9)]);
                path(&[(3, 15), (3, 20), (8, 20)]);
                path(&[(16, 20), (21, 20), (21, 15)]);
                path(&[(2, 12), (22, 12)]);
            }
            Self::Stop => {
                path(&[
                    (8, 2),
                    (16, 2),
                    (22, 8),
                    (22, 16),
                    (16, 22),
                    (8, 22),
                    (2, 16),
                    (2, 8),
                    (8, 2),
                ]);
                path(&[(9, 9), (15, 9), (15, 15), (9, 15), (9, 9)]);
            }
            Self::Exit => {
                path(&[(10, 4), (4, 4), (4, 20), (10, 20)]);
                path(&[(9, 12), (22, 12)]);
                path(&[(17, 7), (22, 12), (17, 17)]);
            }
            Self::Home => {
                path(&[(4, 4), (20, 4)]);
                path(&[(6, 15), (12, 9), (18, 15)]);
                path(&[(12, 9), (12, 21)]);
            }
            Self::Book => {
                path(&[
                    (2, 4),
                    (7, 4),
                    (12, 6),
                    (17, 4),
                    (22, 4),
                    (22, 19),
                    (17, 19),
                    (12, 21),
                    (7, 19),
                    (2, 19),
                    (2, 4),
                ]);
                path(&[(12, 6), (12, 21)]);
            }
            Self::Width => {
                path(&[(2, 5), (2, 19)]);
                path(&[(22, 5), (22, 19)]);
                path(&[(5, 12), (19, 12)]);
                path(&[(8, 9), (5, 12), (8, 15)]);
                path(&[(16, 9), (19, 12), (16, 15)]);
            }
            Self::Check => path(&[(4, 12), (9, 17), (20, 6)]),
            Self::Play => path(&[(6, 3), (6, 21), (21, 12), (6, 3)]),
            Self::Alert => {
                path(&[(12, 2), (1, 21), (23, 21), (12, 2)]);
                path(&[(12, 9), (12, 14)]);
                painter.circle_filled(point(12, 17), scale, color);
            }
            Self::Info => {
                painter.circle_stroke(rect.center(), 10.0 * scale, stroke);
                path(&[(12, 11), (12, 17)]);
                painter.circle_filled(point(12, 7), scale, color);
            }
            Self::Back => {
                path(&[(21, 12), (3, 12)]);
                path(&[(11, 4), (3, 12), (11, 20)]);
            }
            Self::Page => {
                path(&[(5, 2), (15, 2), (19, 6), (19, 22), (5, 22), (5, 2)]);
                path(&[(14, 2), (14, 7), (19, 7)]);
                path(&[(9, 12), (15, 12)]);
                path(&[(9, 16), (15, 16)]);
            }
            Self::Zoom => {
                painter.circle_stroke(point(10, 10), 7.0 * scale, stroke);
                path(&[(15, 15), (21, 21)]);
                path(&[(7, 10), (13, 10)]);
                path(&[(10, 7), (10, 13)]);
            }
        }
    }
}

/// Show the direction of Home or the span to measure, when there's room.
pub(crate) fn diagram(ui: &mut egui::Ui, height: f32, lift: bool) {
    if height < 60.0 {
        return;
    }
    let (area, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), egui::Sense::hover());
    let scale = (area.width() / 480.0).min(height / 180.0);
    let at = |x: f32, y: f32| area.center() + vec2(x - 240.0, y - 90.0) * scale;
    let painter = ui.painter();
    let line = |a, b, color| {
        painter.line_segment([a, b], Stroke::new(3.0 * scale, color));
    };
    for side in [-1.0, 1.0] {
        let edge = 240.0 + side * 203.0;
        let arc = |y: f32, color| {
            let points = (0..=32)
                .map(|i| {
                    let t = i as f32 / 32.0;
                    at(240.0 + side * 203.0 * t, y - 9.0 * t - 40.0 * t * (1.0 - t))
                })
                .collect();
            painter.add(Shape::line(points, Stroke::new(3.0 * scale, color)));
        };
        let color = if !lift && side > 0.0 { BLUE } else { DIM };
        arc(77.0, color);
        arc(160.0, color);
        arc(170.0, DIM);
        line(at(edge, 68.0), at(edge, 151.0), color);
        line(at(240.0, 77.0), at(240.0, 160.0), color);
    }
    if lift {
        painter.rect_stroke(
            Rect::from_two_pos(at(126.0, 42.0), at(354.0, 55.0)),
            0,
            Stroke::new(3.0 * scale, BLUE),
            egui::StrokeKind::Middle,
        );
        for x in [185.0, 240.0, 295.0] {
            line(at(x, 33.0), at(x, 5.0), BLUE);
            for dx in [-11.0, 11.0] {
                line(at(x, 5.0), at(x + dx, 16.0), BLUE);
            }
        }
    } else {
        line(at(251.0, 25.0), at(432.0, 25.0), BLUE);
        for (x, dx) in [(240.0, 11.0), (443.0, -11.0)] {
            line(at(x, 6.0), at(x, 44.0), BLUE);
            for y in [15.0, 35.0] {
                line(at(x + dx, 25.0), at(x + 2.0 * dx, y), BLUE);
            }
        }
    }
}
