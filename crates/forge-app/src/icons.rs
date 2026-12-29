//! Native GPU-painted vector line icons (Lucide / COSMIC / Adwaita aesthetic).
//!
//! Every icon is drawn with `egui::Painter` geometric strokes and fills so icons stay razor
//! sharp at every HiDPI scale factor (1.0x–3.0x) and never fall back to emoji or missing
//! Unicode glyphs (tofu boxes) across Linux or Windows fonts.

use std::f32::consts::PI;

use egui::{
    Color32, CornerRadius, Frame, Margin, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2,
};
use forge_core::model::{EntryKind, MediaKind};
use forge_core::FileEntry;

use crate::theme;
use crate::views::{PlainKind, plain_kind};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    // Navigation & chrome
    Back,
    Forward,
    Up,
    Refresh,
    Plus,
    Close,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronDown,
    // View & panel toggles
    ViewDetails,
    ViewGrid,
    ViewColumns,
    DualPane,
    PreviewPanel,
    QuickLook,
    Search,
    CommandPalette,
    Settings,
    Pin,
    Warning,
    Layers,
    // Sidebar / locations (exposed cleanly for sidebar.rs consumers)
    Home,
    Drive,
    Usb,
    Network,
    Trash,
    Star,
    Bookmark,
    Eject,
    // File types
    Folder,
    File,
    Image,
    Video,
    Audio,
    Archive,
    Code,
    Document,
    Sheet,
    Config,
    Executable,
    Link,
    Tag,
    Lock,
    Note,
}

/// Maps a [`FileEntry`] to its semantic vector [`Icon`].
pub fn for_entry(e: &FileEntry) -> Icon {
    match e.kind {
        EntryKind::Dir => Icon::Folder,
        EntryKind::Link => Icon::Link,
        EntryKind::File => match e.media_kind() {
            MediaKind::Image | MediaKind::Raw => Icon::Image,
            MediaKind::Video => Icon::Video,
            MediaKind::Audio => Icon::Audio,
            MediaKind::Archive => Icon::Archive,
            MediaKind::Sidecar => Icon::Tag,
            MediaKind::Project => Icon::Video,
            MediaKind::Document | MediaKind::Other => match plain_kind(&e.name, &e.ext) {
                PlainKind::Code => Icon::Code,
                PlainKind::Text => Icon::Document,
                PlainKind::Sheet => Icon::Sheet,
                PlainKind::Executable => Icon::Executable,
                PlainKind::Config => Icon::Config,
                PlainKind::Other => Icon::File,
            },
        },
    }
}

/// Quiet, semantic tint for file-type vector icons (neutral studio palette with restrained
/// category hues so thumbnails and photos carry the visual colour).
pub fn color_for_entry(ctx: &egui::Context, e: &FileEntry) -> Color32 {
    let p = theme::palette(ctx);
    let dark = p.dark;
    match e.kind {
        EntryKind::Dir => {
            if dark {
                Color32::from_rgb(218, 178, 86)
            } else {
                Color32::from_rgb(184, 134, 34)
            }
        }
        EntryKind::Link => {
            if dark {
                Color32::from_rgb(132, 168, 212)
            } else {
                Color32::from_rgb(76, 118, 174)
            }
        }
        EntryKind::File => match e.media_kind() {
            MediaKind::Raw => {
                if dark {
                    Color32::from_rgb(216, 126, 98)
                } else {
                    Color32::from_rgb(180, 86, 58)
                }
            }
            MediaKind::Image => {
                if dark {
                    Color32::from_rgb(112, 182, 132)
                } else {
                    Color32::from_rgb(56, 138, 84)
                }
            }
            MediaKind::Video => {
                if dark {
                    Color32::from_rgb(164, 132, 214)
                } else {
                    Color32::from_rgb(114, 78, 172)
                }
            }
            MediaKind::Audio => {
                if dark {
                    Color32::from_rgb(94, 176, 196)
                } else {
                    Color32::from_rgb(46, 128, 148)
                }
            }
            MediaKind::Archive => {
                if dark {
                    Color32::from_rgb(196, 156, 108)
                } else {
                    Color32::from_rgb(148, 106, 58)
                }
            }
            MediaKind::Sidecar | MediaKind::Project => theme::neutral_icon(ctx),
            MediaKind::Document | MediaKind::Other => match plain_kind(&e.name, &e.ext) {
                PlainKind::Code => {
                    if dark {
                        Color32::from_rgb(122, 158, 224)
                    } else {
                        Color32::from_rgb(66, 106, 178)
                    }
                }
                PlainKind::Sheet => {
                    if dark {
                        Color32::from_rgb(112, 182, 140)
                    } else {
                        Color32::from_rgb(58, 136, 92)
                    }
                }
                PlainKind::Executable => {
                    if dark {
                        Color32::from_rgb(210, 124, 124)
                    } else {
                        Color32::from_rgb(172, 74, 74)
                    }
                }
                PlainKind::Text | PlainKind::Config | PlainKind::Other => theme::neutral_icon(ctx),
            },
        },
    }
}

/// Draws a crisp geometric line icon centered at `center` inside a `size × size` square.
pub fn paint(painter: &egui::Painter, center: Pos2, size: f32, icon: Icon, color: Color32) {
    let s = size * 0.5;
    let sw = (size * 0.095).clamp(1.25, 2.4);
    let st = Stroke::new(sw, color);
    let pt = |x: f32, y: f32| pos2(center.x + x * s, center.y + y * s);
    let rect = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pt(x0, y0), pt(x1, y1));

    match icon {
        Icon::Back => {
            painter.line_segment([pt(0.55, 0.0), pt(-0.55, 0.0)], st);
            painter.add(egui::Shape::line(
                vec![pt(-0.08, -0.48), pt(-0.58, 0.0), pt(-0.08, 0.48)],
                st,
            ));
        }
        Icon::Forward => {
            painter.line_segment([pt(-0.55, 0.0), pt(0.55, 0.0)], st);
            painter.add(egui::Shape::line(
                vec![pt(0.08, -0.48), pt(0.58, 0.0), pt(0.08, 0.48)],
                st,
            ));
        }
        Icon::Up => {
            painter.line_segment([pt(0.0, 0.58), pt(0.0, -0.52)], st);
            painter.add(egui::Shape::line(
                vec![pt(-0.46, -0.08), pt(0.0, -0.56), pt(0.46, -0.08)],
                st,
            ));
        }
        Icon::Refresh => {
            let r = s * 0.62;
            let n = 14;
            let start = -0.35 * PI;
            let end = 1.25 * PI;
            let pts: Vec<Pos2> = (0..=n)
                .map(|i| {
                    let a = start + (end - start) * (i as f32 / n as f32);
                    pos2(center.x + a.cos() * r, center.y + a.sin() * r)
                })
                .collect();
            painter.add(egui::Shape::line(pts, st));
            let tip = pos2(center.x + start.cos() * r, center.y + start.sin() * r);
            painter.add(egui::Shape::line(
                vec![
                    tip + vec2(-0.34 * s, -0.02 * s),
                    tip,
                    tip + vec2(-0.04 * s, -0.34 * s),
                ],
                st,
            ));
        }
        Icon::Plus => {
            painter.line_segment([pt(-0.52, 0.0), pt(0.52, 0.0)], st);
            painter.line_segment([pt(0.0, -0.52), pt(0.0, 0.52)], st);
        }
        Icon::Close => {
            painter.line_segment([pt(-0.42, -0.42), pt(0.42, 0.42)], st);
            painter.line_segment([pt(0.42, -0.42), pt(-0.42, 0.42)], st);
        }
        Icon::ChevronLeft => {
            painter.add(egui::Shape::line(
                vec![pt(0.22, -0.46), pt(-0.26, 0.0), pt(0.22, 0.46)],
                st,
            ));
        }
        Icon::ChevronRight => {
            painter.add(egui::Shape::line(
                vec![pt(-0.20, -0.46), pt(0.28, 0.0), pt(-0.20, 0.46)],
                st,
            ));
        }
        Icon::ChevronUp => {
            painter.add(egui::Shape::line(
                vec![pt(-0.46, 0.22), pt(0.0, -0.24), pt(0.46, 0.22)],
                st,
            ));
        }
        Icon::ChevronDown => {
            painter.add(egui::Shape::line(
                vec![pt(-0.46, -0.20), pt(0.0, 0.26), pt(0.46, -0.20)],
                st,
            ));
        }
        Icon::ViewDetails => {
            for y in [-0.46, 0.0, 0.46] {
                painter.line_segment([pt(-0.68, y), pt(-0.50, y)], st);
                painter.line_segment([pt(-0.24, y), pt(0.68, y)], st);
            }
        }
        Icon::ViewGrid => {
            let r = (size * 0.10).clamp(1.5, 3.0);
            for (x0, x1) in [(-0.68, -0.10), (0.10, 0.68)] {
                for (y0, y1) in [(-0.68, -0.10), (0.10, 0.68)] {
                    painter.rect_stroke(rect(x0, y0, x1, y1), r, st, egui::StrokeKind::Middle);
                }
            }
        }
        Icon::ViewColumns => {
            let r = (size * 0.14).clamp(2.0, 4.0);
            painter.rect_stroke(rect(-0.72, -0.60, 0.72, 0.60), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.24, -0.60), pt(-0.24, 0.60)], st);
            painter.line_segment([pt(0.24, -0.60), pt(0.24, 0.60)], st);
        }
        Icon::DualPane => {
            let r = (size * 0.14).clamp(2.0, 4.0);
            painter.rect_stroke(rect(-0.72, -0.60, 0.72, 0.60), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(0.0, -0.60), pt(0.0, 0.60)], st);
        }
        Icon::PreviewPanel => {
            let r = (size * 0.14).clamp(2.0, 4.0);
            painter.rect_stroke(rect(-0.72, -0.60, 0.72, 0.60), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(0.18, -0.60), pt(0.18, 0.60)], st);
        }
        Icon::QuickLook => {
            let mut top = Vec::with_capacity(9);
            let mut bot = Vec::with_capacity(9);
            for i in 0..=8 {
                let t = i as f32 / 8.0;
                let x = -0.76 + 1.52 * t;
                let arch = (t * PI).sin() * 0.48;
                top.push(pt(x, -arch));
                bot.push(pt(x, arch));
            }
            painter.add(egui::Shape::line(top, st));
            painter.add(egui::Shape::line(bot, st));
            painter.circle_stroke(center, s * 0.24, st);
        }
        Icon::Search => {
            painter.circle_stroke(pt(-0.14, -0.14), s * 0.48, st);
            painter.line_segment([pt(0.22, 0.22), pt(0.68, 0.68)], st);
        }
        Icon::CommandPalette => {
            let r = (size * 0.14).clamp(2.0, 4.0);
            painter.rect_stroke(rect(-0.72, -0.58, 0.72, 0.58), r, st, egui::StrokeKind::Middle);
            painter.add(egui::Shape::line(
                vec![pt(-0.42, -0.22), pt(-0.14, 0.0), pt(-0.42, 0.22)],
                st,
            ));
            painter.line_segment([pt(0.06, 0.22), pt(0.44, 0.22)], st);
        }
        Icon::Settings => {
            // Crisp 6-tooth gear/cog outline with a clean center hub.
            let r_in = s * 0.50;
            let r_out = s * 0.74;
            let r_hole = s * 0.23;
            let mut pts = Vec::with_capacity(30);
            for i in 0..6 {
                let base = -PI / 2.0 + i as f32 * (PI / 3.0);
                for (da, r) in [
                    (-0.28_f32, r_in),
                    (-0.15, r_out),
                    (0.15, r_out),
                    (0.28, r_in),
                    (PI / 6.0, r_in),
                ] {
                    let a = base + da;
                    pts.push(pos2(center.x + a.cos() * r, center.y + a.sin() * r));
                }
            }
            painter.add(egui::Shape::closed_line(pts, st));
            painter.circle_stroke(center, r_hole, st);
        }
        Icon::Pin | Icon::Bookmark => {
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(-0.42, -0.66),
                    pt(0.42, -0.66),
                    pt(0.42, 0.66),
                    pt(0.0, 0.34),
                    pt(-0.42, 0.66),
                ],
                st,
            ));
        }
        Icon::Warning => {
            painter.add(egui::Shape::closed_line(
                vec![pt(0.0, -0.66), pt(0.72, 0.60), pt(-0.72, 0.60)],
                st,
            ));
            painter.line_segment([pt(0.0, -0.22), pt(0.0, 0.18)], st);
            painter.circle_filled(pt(0.0, 0.38), (sw * 0.75).max(1.0), color);
        }
        Icon::Layers => {
            painter.add(egui::Shape::closed_line(
                vec![pt(0.0, -0.64), pt(0.70, -0.22), pt(0.0, 0.20), pt(-0.70, -0.22)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![pt(-0.70, 0.18), pt(0.0, 0.60), pt(0.70, 0.18)],
                st,
            ));
        }
        Icon::Home => {
            painter.add(egui::Shape::line(
                vec![pt(-0.70, -0.06), pt(0.0, -0.66), pt(0.70, -0.06)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    pt(-0.52, -0.20),
                    pt(-0.52, 0.62),
                    pt(0.52, 0.62),
                    pt(0.52, -0.20),
                ],
                st,
            ));
        }
        Icon::Drive => {
            let r = (size * 0.14).clamp(2.0, 4.0);
            painter.rect_stroke(rect(-0.70, -0.44, 0.70, 0.44), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.44, 0.12), pt(0.04, 0.12)], st);
            painter.circle_filled(pt(0.40, 0.12), (sw * 0.75).max(1.2), color);
        }
        Icon::Usb => {
            let r = (size * 0.12).clamp(1.5, 3.0);
            painter.rect_stroke(rect(-0.34, -0.66, 0.34, -0.22), r, st, egui::StrokeKind::Middle);
            painter.rect_stroke(rect(-0.48, -0.22, 0.48, 0.64), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.14, -0.46), pt(-0.14, -0.34)], st);
            painter.line_segment([pt(0.14, -0.46), pt(0.14, -0.34)], st);
        }
        Icon::Network => {
            painter.circle_stroke(center, s * 0.64, st);
            painter.line_segment([pt(-0.62, 0.0), pt(0.62, 0.0)], st);
            painter.line_segment([pt(0.0, -0.62), pt(0.0, 0.62)], st);
        }
        Icon::Trash => {
            painter.line_segment([pt(-0.60, -0.42), pt(0.60, -0.42)], st);
            painter.line_segment([pt(-0.22, -0.62), pt(0.22, -0.62)], st);
            painter.add(egui::Shape::line(
                vec![
                    pt(-0.48, -0.42),
                    pt(-0.40, 0.64),
                    pt(0.40, 0.64),
                    pt(0.48, -0.42),
                ],
                st,
            ));
            painter.line_segment([pt(-0.14, -0.14), pt(-0.14, 0.38)], st);
            painter.line_segment([pt(0.14, -0.14), pt(0.14, 0.38)], st);
        }
        Icon::Star => {
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let a = -PI / 2.0 + i as f32 * PI / 5.0;
                let r = if i % 2 == 0 { s * 0.68 } else { s * 0.30 };
                pts.push(pos2(center.x + a.cos() * r, center.y + a.sin() * r));
            }
            painter.add(egui::Shape::closed_line(pts, st));
        }
        Icon::Eject => {
            painter.add(egui::Shape::closed_line(
                vec![pt(0.0, -0.54), pt(0.58, 0.14), pt(-0.58, 0.14)],
                st,
            ));
            painter.line_segment([pt(-0.58, 0.46), pt(0.58, 0.46)], st);
        }
        Icon::Folder => {
            let outline = vec![
                pt(-0.74, -0.52),
                pt(-0.18, -0.52),
                pt(-0.02, -0.32),
                pt(0.74, -0.32),
                pt(0.74, 0.56),
                pt(-0.74, 0.56),
            ];
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pt(-0.74, -0.32),
                    pt(0.74, -0.32),
                    pt(0.74, 0.56),
                    pt(-0.74, 0.56),
                ],
                color.gamma_multiply(0.16),
                Stroke::NONE,
            ));
            painter.add(egui::Shape::closed_line(outline, st));
        }
        Icon::File => paint_page_outline(painter, center, s, st),
        Icon::Document => {
            paint_page_outline(painter, center, s, st);
            painter.line_segment([pt(-0.34, 0.04), pt(0.34, 0.04)], st);
            painter.line_segment([pt(-0.34, 0.32), pt(0.20, 0.32)], st);
        }
        Icon::Image => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.72, -0.58, 0.72, 0.58), r, st, egui::StrokeKind::Middle);
            painter.circle_filled(pt(-0.34, -0.24), (s * 0.13).max(1.2), color);
            painter.add(egui::Shape::line(
                vec![
                    pt(-0.68, 0.44),
                    pt(-0.18, -0.02),
                    pt(0.14, 0.26),
                    pt(0.36, 0.04),
                    pt(0.68, 0.44),
                ],
                st,
            ));
        }
        Icon::Video => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.72, -0.58, 0.72, 0.58), r, st, egui::StrokeKind::Middle);
            // Play triangle optically nudged right by ~0.08w.
            painter.add(egui::Shape::closed_line(
                vec![pt(-0.18, -0.30), pt(0.34, 0.0), pt(-0.18, 0.30)],
                st,
            ));
        }
        Icon::Audio => {
            for (x, h) in [(-0.54, 0.24), (-0.18, 0.58), (0.18, 0.38), (0.54, 0.20)] {
                painter.line_segment([pt(x, -h), pt(x, h)], st);
            }
        }
        Icon::Archive => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.66, -0.62, 0.66, 0.62), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.66, -0.20), pt(0.66, -0.20)], st);
            painter.line_segment([pt(-0.22, 0.12), pt(0.22, 0.12)], st);
            painter.line_segment([pt(0.0, -0.62), pt(0.0, -0.20)], st);
        }
        Icon::Code => {
            painter.add(egui::Shape::line(
                vec![pt(-0.34, -0.38), pt(-0.72, 0.0), pt(-0.34, 0.38)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![pt(0.34, -0.38), pt(0.72, 0.0), pt(0.34, 0.38)],
                st,
            ));
            painter.line_segment([pt(0.12, -0.50), pt(-0.12, 0.50)], st);
        }
        Icon::Sheet => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.68, -0.58, 0.68, 0.58), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.68, -0.14), pt(0.68, -0.14)], st);
            painter.line_segment([pt(-0.68, 0.24), pt(0.68, 0.24)], st);
            painter.line_segment([pt(-0.14, -0.58), pt(-0.14, 0.58)], st);
        }
        Icon::Config => {
            for (y, knob_x) in [(-0.38, -0.18), (0.38, 0.22)] {
                painter.line_segment([pt(-0.64, y), pt(knob_x - 0.18, y)], st);
                painter.line_segment([pt(knob_x + 0.18, y), pt(0.64, y)], st);
                painter.circle_stroke(pt(knob_x, y), s * 0.18, st);
            }
        }
        Icon::Executable => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.68, -0.58, 0.68, 0.58), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.68, -0.22), pt(0.68, -0.22)], st);
            painter.add(egui::Shape::line(
                vec![pt(-0.32, 0.06), pt(-0.08, 0.24), pt(-0.32, 0.42)],
                st,
            ));
            painter.line_segment([pt(0.08, 0.40), pt(0.36, 0.40)], st);
        }
        Icon::Link => {
            let r = (size * 0.12).clamp(1.5, 4.0);
            painter.rect_stroke(rect(-0.62, -0.22, 0.22, 0.62), r, st, egui::StrokeKind::Middle);
            painter.line_segment([pt(-0.08, 0.08), pt(0.60, -0.60)], st);
            painter.add(egui::Shape::line(
                vec![pt(0.14, -0.60), pt(0.60, -0.60), pt(0.60, -0.14)],
                st,
            ));
        }
        Icon::Tag => {
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(-0.62, -0.62),
                    pt(0.06, -0.62),
                    pt(0.66, -0.02),
                    pt(-0.02, 0.66),
                    pt(-0.62, 0.06),
                ],
                st,
            ));
            painter.circle_filled(pt(-0.28, -0.28), (s * 0.12).max(1.2), color);
        }
        Icon::Lock => {
            let r = (size * 0.12).clamp(1.5, 3.0);
            painter.rect_stroke(rect(-0.54, -0.08, 0.54, 0.62), r, st, egui::StrokeKind::Middle);
            painter.add(egui::Shape::line(
                vec![
                    pt(-0.32, -0.08),
                    pt(-0.32, -0.44),
                    pt(-0.14, -0.62),
                    pt(0.14, -0.62),
                    pt(0.32, -0.44),
                    pt(0.32, -0.08),
                ],
                st,
            ));
        }
        Icon::Note => {
            paint_page_outline(painter, center, s, st);
            painter.line_segment([pt(-0.26, 0.16), pt(0.28, 0.16)], st);
        }
    }
}

fn paint_page_outline(painter: &egui::Painter, center: Pos2, s: f32, st: Stroke) {
    let pt = |x: f32, y: f32| pos2(center.x + x * s, center.y + y * s);
    painter.add(egui::Shape::closed_line(
        vec![
            pt(-0.56, -0.70),
            pt(0.18, -0.70),
            pt(0.56, -0.32),
            pt(0.56, 0.70),
            pt(-0.56, 0.70),
        ],
        st,
    ));
    painter.add(egui::Shape::line(
        vec![pt(0.18, -0.70), pt(0.18, -0.32), pt(0.56, -0.32)],
        st,
    ));
}

/// Crisp toolbar vector icon button (`28 × 28`, 8px radius, quiet hover/active state)
/// with AccessKit button semantics and keyboard focus/activation support.
pub fn button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    button_impl(ui, icon, label, selected, enabled, selected.then_some(true))
}

/// Crisp toolbar vector toggle button (`28 × 28`, 8px radius) that always reports
/// AccessKit `Toggled::True` / `Toggled::False` state.
pub fn toggle_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    pressed: bool,
    enabled: bool,
) -> egui::Response {
    button_impl(ui, icon, label, pressed, enabled, Some(pressed))
}

fn button_impl(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    selected: bool,
    enabled: bool,
    toggled: Option<bool>,
) -> egui::Response {
    let p = theme::palette(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(
        vec2(28.0, 28.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label);
        if let Some(pressed) = toggled {
            node.set_toggled(if pressed {
                egui::accesskit::Toggled::True
            } else {
                egui::accesskit::Toggled::False
            });
        }
    });
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if selected {
        p.accent_soft
    } else if resp.is_pointer_button_down_on() {
        p.card_border
    } else if resp.hovered() {
        p.hover
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
    }
    if resp.has_focus() && enabled {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.5, p.focus),
            egui::StrokeKind::Inside,
        );
    } else if selected && enabled {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0, p.accent.gamma_multiply(0.45)),
            egui::StrokeKind::Inside,
        );
    }
    let disabled_alpha = if p.dark { 0.45 } else { 0.55 };
    let fg = if !enabled {
        p.text_muted.gamma_multiply(disabled_alpha)
    } else if selected {
        p.accent_soft_text
    } else if resp.hovered() {
        p.text
    } else {
        p.text_muted
    };
    paint(ui.painter(), rect.center(), 15.0, icon, fg);
    resp
}

/// Compact segmented icon control (e.g. Details | Grid | Columns) in a single recessed track.
/// Always presents items in canonical left-to-right order without stretching inside a
/// right-to-left toolbar, with full AccessKit button semantics.
pub fn segmented<const N: usize>(ui: &mut Ui, items: [(Icon, &str, bool); N]) -> Option<usize> {
    let p = theme::palette(ui.ctx());
    let mut clicked = None;
    let rtl = ui.layout().main_dir() == egui::Direction::RightToLeft;
    Frame::new()
        .fill(p.sunken)
        .stroke(Stroke::new(1.0, p.card_border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let mut indices: [usize; N] = std::array::from_fn(|i| i);
                if rtl {
                    indices.reverse();
                }
                for idx in indices {
                    let (icon, tip, selected) = items[idx];
                    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 24.0), Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip)
                    });
                    resp.ctx.accesskit_node_builder(resp.id, |node| {
                        node.set_role(egui::accesskit::Role::Button);
                        node.set_label(tip);
                        node.set_toggled(if selected {
                            egui::accesskit::Toggled::True
                        } else {
                            egui::accesskit::Toggled::False
                        });
                    });
                    if selected {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(6), p.accent_soft);
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(6), p.hover);
                    }
                    if resp.has_focus() {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.5, p.focus),
                            egui::StrokeKind::Inside,
                        );
                    } else if selected {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0, p.accent.gamma_multiply(0.4)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let fg = if selected {
                        p.accent_soft_text
                    } else if resp.hovered() {
                        p.text
                    } else {
                        p.text_muted
                    };
                    paint(ui.painter(), rect.center(), 14.0, icon, fg);
                    if resp.on_hover_text(tip).clicked() {
                        clicked = Some(idx);
                    }
                }
            });
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fake_entry(name: &str, kind: EntryKind, ext: &str) -> FileEntry {
        FileEntry {
            path: PathBuf::from(name),
            name: name.into(),
            kind,
            size: 128,
            modified: None,
            created: None,
            hidden: false,
            readonly: false,
            system: false,
            online_only: false,
            ext: ext.into(),
        }
    }

    #[test]
    fn maps_file_entries_to_semantic_vector_icons() {
        assert_eq!(for_entry(&fake_entry("Shoots", EntryKind::Dir, "")), Icon::Folder);
        assert_eq!(for_entry(&fake_entry("link", EntryKind::Link, "")), Icon::Link);
        assert_eq!(for_entry(&fake_entry("a.cr3", EntryKind::File, "cr3")), Icon::Image);
        assert_eq!(for_entry(&fake_entry("clip.mp4", EntryKind::File, "mp4")), Icon::Video);
        assert_eq!(for_entry(&fake_entry("mix.flac", EntryKind::File, "flac")), Icon::Audio);
        assert_eq!(for_entry(&fake_entry("pack.zip", EntryKind::File, "zip")), Icon::Archive);
        assert_eq!(for_entry(&fake_entry("main.rs", EntryKind::File, "rs")), Icon::Code);
        assert_eq!(for_entry(&fake_entry("README.md", EntryKind::File, "md")), Icon::Document);
        assert_eq!(for_entry(&fake_entry("data.csv", EntryKind::File, "csv")), Icon::Sheet);
        assert_eq!(for_entry(&fake_entry("blob.bin", EntryKind::File, "bin")), Icon::File);
    }
}
