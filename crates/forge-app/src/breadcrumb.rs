//! Address bar: clickable segmented breadcrumbs with Linux `/` root, middle-segment
//! elision, drag-and-drop onto parent crumbs, and editable text field with autocomplete.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use egui::{CornerRadius, FontId, Key, Margin, RichText, Sense, Stroke, Ui, vec2};

use crate::app::ZxrawApp;
use crate::icons::{self, Icon};
use crate::theme;

/// Splits `path` into clickable `(label, target)` breadcrumb segments.
/// On Unix, preserves `/` as the first clickable root segment.
pub fn segments(path: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut acc = PathBuf::new();
    for c in path.components() {
        acc.push(c.as_os_str());
        let label = match c {
            std::path::Component::Prefix(p) => p.as_os_str().to_string_lossy().into_owned(),
            std::path::Component::RootDir => {
                if cfg!(unix) {
                    "/".to_owned()
                } else {
                    continue;
                }
            }
            other => other.as_os_str().to_string_lossy().into_owned(),
        };
        // Make "C:" navigable as "C:\".
        let target = if matches!(c, std::path::Component::Prefix(_)) {
            let mut p = acc.clone();
            p.push("\\");
            p
        } else {
            acc.clone()
        };
        out.push((label, target));
    }
    out
}

/// Computes which middle segment range `hidden = 1..tail_start` should collapse into a
/// clickable `…` dropdown so the root segment (`0`) and the rightmost segments (current
/// folder + nearest parents) always fit cleanly inside `available_width`.
/// Returns `None` when all segments fit without elision.
pub fn elide_middle(
    widths: &[f32],
    available_width: f32,
    chevron_w: f32,
    overflow_w: f32,
) -> Option<std::ops::Range<usize>> {
    let n = widths.len();
    if n <= 2 {
        return None;
    }
    let total: f32 = widths.iter().sum::<f32>() + chevron_w * (n - 1) as f32;
    if total <= available_width {
        return None;
    }
    // Reserve space for segment 0 (root), `…` pill, and two chevrons around `…`.
    let fixed = widths[0] + overflow_w + chevron_w * 2.0;
    let budget = (available_width - fixed).max(0.0);
    // Always keep at least the final (current) segment visible.
    let mut used = widths[n - 1];
    let mut tail_start = n - 1;
    while tail_start > 1 {
        let needed = widths[tail_start - 1] + chevron_w;
        if used + needed > budget {
            break;
        }
        used += needed;
        tail_start -= 1;
    }
    (tail_start > 1).then_some(1..tail_start)
}

/// Completion reads run on the UI thread, and a server or share that is offline can block a
/// directory read for tens of seconds. So nothing that starts like a UNC or device path
/// (`\\server\`, `//server/`, `\\?\UNC\…`, `\\.\…`) is read, even before a share is typed,
/// and neither is a mapped network drive.
fn completes_on_ui_thread(dir: &str) -> bool {
    let unc_like = dir.starts_with(['\\', '/']) && dir[1..].starts_with(['\\', '/']);
    !unc_like && !forge_core::netpath::is_network_path(Path::new(dir))
}

/// Folder-name completions for a partially typed path (cheap: one read_dir of the parent,
/// capped).
fn completions(text: &str) -> Vec<String> {
    let t = text.trim_matches('"');
    let (dir, prefix) = match t.rfind(['\\', '/']) {
        Some(i) => (&t[..=i], &t[i + 1..]),
        None => return Vec::new(),
    };
    if !completes_on_ui_thread(dir) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let p = prefix.to_lowercase();
    let mut v: Vec<String> = rd
        .take(5000)
        .filter_map(Result::ok)
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.to_lowercase().starts_with(&p))
        .take(12)
        .map(|n| format!("{dir}{n}"))
        .collect();
    v.sort_by(|a, b| forge_core::listing::natural_cmp(a, b));
    v
}

fn append_sep(path: &str) -> String {
    if path.ends_with(MAIN_SEPARATOR) {
        path.to_owned()
    } else {
        format!("{path}{MAIN_SEPARATOR}")
    }
}

fn paint_chevron(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(14.0, 22.0), Sense::hover());
    icons::paint(ui.painter(), rect.center(), 9.0, Icon::ChevronRight, color);
}

fn draw_crumb(
    ui: &mut Ui,
    palette: theme::Palette,
    is_current: bool,
    label: &str,
    target: &Path,
    max_width: Option<f32>,
    nav: &mut Option<PathBuf>,
    add_network: &mut Option<PathBuf>,
    drop_transfer: &mut Option<(Vec<PathBuf>, PathBuf, bool)>,
) {
    let text = if is_current {
        RichText::new(label).color(palette.text)
    } else {
        RichText::new(label).color(palette.text_muted)
    };
    let mut button = egui::Button::new(text)
        .frame_when_inactive(false)
        .corner_radius(CornerRadius::same(6))
        .min_size(vec2(0.0, 22.0));
    if max_width.is_some() {
        button = button.truncate();
    }
    let r = if let Some(max_w) = max_width {
        ui.scope(|ui| {
            ui.set_max_width(max_w.max(24.0));
            ui.add(button)
        })
        .inner
    } else {
        ui.add(button)
    };
    let (hovering, transfer) = crate::dnd::folder_drop(&r, target);
    if hovering {
        ui.painter().rect_stroke(
            r.rect,
            CornerRadius::same(6),
            Stroke::new(1.5, palette.accent),
            egui::StrokeKind::Inside,
        );
    }
    if let Some((paths, copy)) = transfer {
        *drop_transfer = Some((paths, target.to_path_buf(), copy));
    }
    if r.clicked() {
        *nav = Some(target.to_path_buf());
    }
    if forge_core::netpath::is_unc(target) {
        r.context_menu(|ui| {
            if ui.button("Add to Network…").clicked() {
                *add_network = Some(target.to_path_buf());
                ui.close();
            }
        });
    }
}

pub fn address_bar(app: &mut ZxrawApp, ui: &mut Ui) {
    let editing = app.pane().editing_path.is_some() || app.focus_address;
    if !editing {
        let path = app.pane().path.clone();
        let palette = theme::palette(ui.ctx());
        let frame = egui::Frame::new()
            .fill(palette.field)
            .stroke(Stroke::new(1.0, palette.card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(6, 2));
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut nav: Option<PathBuf> = None;
        let mut add_network: Option<PathBuf> = None;
        let mut start_edit = false;

        frame.show(ui, |ui| {
            let bar_w = ui.available_width();
            ui.set_min_width(bar_w);
            ui.set_max_width(bar_w);
            ui.set_min_height(24.0);
            ui.shrink_clip_rect(ui.max_rect());
            let avail_w = (bar_w - 20.0).max(40.0);
            let segs = segments(&path);
            let font = FontId::proportional(13.0);
            let seg_widths: Vec<f32> = segs
                .iter()
                .map(|(label, _)| {
                    ui.painter()
                        .layout_no_wrap(label.clone(), font.clone(), palette.text)
                        .size()
                        .x
                        + 14.0
                })
                .collect();
            let hidden = elide_middle(&seg_widths, avail_w, 14.0, 28.0);
            let last_idx = segs.len().saturating_sub(1);
            let sep_col = palette.text_muted.gamma_multiply(0.7);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if let Some(range) = hidden {
                    if let Some((label, target)) = segs.first() {
                        draw_crumb(
                            ui,
                            palette,
                            0 == last_idx,
                            label,
                            target,
                            None,
                            &mut nav,
                            &mut add_network,
                            &mut drop_transfer,
                        );
                    }
                    paint_chevron(ui, sep_col);
                    let overflow_btn = ui.add(
                        egui::Button::new(RichText::new("…").color(palette.text_muted))
                            .frame_when_inactive(false)
                            .corner_radius(CornerRadius::same(6))
                            .min_size(vec2(24.0, 22.0)),
                    );
                    let popup_id = ui.id().with("crumb-overflow");
                    if overflow_btn.clicked() {
                        egui::Popup::toggle_id(ui.ctx(), popup_id);
                    }
                    egui::Popup::from_toggle_button_response(&overflow_btn)
                        .id(popup_id)
                        .show(|ui| {
                            ui.set_min_width(180.0);
                            for (label, target) in &segs[range.clone()] {
                                if ui.button(label.as_str()).clicked() {
                                    nav = Some(target.clone());
                                    ui.close();
                                }
                            }
                        });
                    for (offset, (label, target)) in segs[range.end..].iter().enumerate() {
                        paint_chevron(ui, sep_col);
                        let is_last = range.end + offset == last_idx;
                        let max_w = is_last.then(|| (ui.available_width() - 16.0).max(24.0));
                        draw_crumb(
                            ui,
                            palette,
                            is_last,
                            label,
                            target,
                            max_w,
                            &mut nav,
                            &mut add_network,
                            &mut drop_transfer,
                        );
                    }
                } else {
                    for (idx, (label, target)) in segs.iter().enumerate() {
                        if idx > 0 {
                            paint_chevron(ui, sep_col);
                        }
                        let is_last = idx == last_idx;
                        let max_w = is_last.then(|| (ui.available_width() - 16.0).max(24.0));
                        draw_crumb(
                            ui,
                            palette,
                            is_last,
                            label,
                            target,
                            max_w,
                            &mut nav,
                            &mut add_network,
                            &mut drop_transfer,
                        );
                    }
                }
                // Click on the blank part of the bar to edit.
                let rest_w = ui.available_width().max(12.0);
                let rest = ui.allocate_response(vec2(rest_w, 22.0), Sense::click());
                if rest.clicked() {
                    start_edit = true;
                }
            });
        });

        if let Some((paths, target, copy)) = drop_transfer {
            crate::actions::transfer(app, paths, target, copy);
        }
        if let Some(t) = nav {
            app.navigate(t);
        }
        if let Some(t) = add_network {
            crate::sidebar::network::open_add_dialog(app, t.to_string_lossy().into_owned());
        }
        if start_edit {
            app.pane_mut().editing_path = Some(path.to_string_lossy().into_owned());
            app.focus_address = true;
        }
        return;
    }

    let mut text = app
        .pane()
        .editing_path
        .clone()
        .unwrap_or_else(|| app.pane().path.to_string_lossy().into_owned());
    let id = egui::Id::new("address-edit");
    let r = ui
        .scope(|ui| {
            theme::pill_field_style(ui);
            ui.add(
                egui::TextEdit::singleline(&mut text)
                    .id(id)
                    .desired_width(ui.available_width())
                    .margin(Margin::symmetric(8, 4))
                    .hint_text(if cfg!(windows) {
                        "Path (e.g. D:\\Shoots)"
                    } else {
                        "Path (e.g. /home/user/Pictures)"
                    }),
            )
        })
        .inner;
    if app.focus_address {
        r.request_focus();
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            let all = egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(text.chars().count()),
            );
            st.cursor.set_char_range(Some(all));
            st.store(ui.ctx(), id);
        }
        app.focus_address = false;
    }
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let esc = ui.input(|i| i.key_pressed(Key::Escape));
    let tab = r.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Tab));

    // Autocomplete popup.
    let comps = if r.has_focus() {
        completions(&text)
    } else {
        Vec::new()
    };
    if tab {
        if let Some(first) = comps.first() {
            text = append_sep(first);
            ui.ctx().memory_mut(|m| m.request_focus(id));
        }
    }
    if r.has_focus() && !comps.is_empty() {
        egui::Area::new(id.with("ac"))
            .fixed_pos(r.rect.left_bottom() + vec2(0.0, 4.0))
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style())
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(r.rect.width().min(600.0));
                        for c in &comps {
                            if ui.selectable_label(false, c).clicked() {
                                text = append_sep(c);
                            }
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            theme::keycap(ui, "Tab");
                            ui.label(RichText::new("Complete").small().color(theme::muted(ui)));
                        });
                    });
            });
    }

    if r.lost_focus() && enter {
        let target = forge_core::paths::normalize_user_path(&text);
        app.pane_mut().editing_path = None;
        app.navigate(target);
    } else if esc || (r.lost_focus() && !enter && !tab) {
        app.pane_mut().editing_path = None;
    } else {
        app.pane_mut().editing_path = Some(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn unc_like_text_is_never_read_on_the_ui_thread() {
        // 192.0.2.1 is TEST-NET-1: a read would hang until the network gives up.
        for text in [
            r"\\192.0.2.1\",
            r"\\192.0.2.1\x\",
            r"\\192.0.2.1\x\su",
            "//192.0.2.1/",
            r"\\?\UNC\192.0.2.1\x\",
            r"\\.\UNC\192.0.2.1\",
            r"\/192.0.2.1\",
            r"\\192.0.2.1",
        ] {
            let started = Instant::now();
            assert!(completions(text).is_empty(), "{text}");
            assert!(started.elapsed() < Duration::from_millis(250), "{text}");
        }
    }

    #[test]
    fn local_folders_still_complete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Shoots")).unwrap();
        let text = format!("{}{}Sh", dir.path().display(), MAIN_SEPARATOR);
        assert_eq!(
            completions(&text),
            vec![format!("{}{}Shoots", dir.path().display(), MAIN_SEPARATOR)]
        );
        assert_eq!(
            append_sep("/home/user/Shoots"),
            format!("/home/user/Shoots{MAIN_SEPARATOR}")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_root_segment_is_preserved() {
        let segs = segments(Path::new("/home/zuhu/Pictures"));
        assert_eq!(segs[0], ("/".into(), PathBuf::from("/")));
        assert_eq!(segs[1], ("home".into(), PathBuf::from("/home")));
        assert_eq!(segs[3], ("Pictures".into(), PathBuf::from("/home/zuhu/Pictures")));
        assert_eq!(segments(Path::new("/")), vec![("/".into(), PathBuf::from("/"))]);
    }

    #[test]
    fn middle_elision_keeps_root_and_trailing_segments() {
        let widths = [28.0, 60.0, 60.0, 120.0, 80.0, 90.0];
        // Plenty of room: no elision.
        assert_eq!(elide_middle(&widths, 700.0, 14.0, 28.0), None);
        // Tight width: collapses middle indices starting at 1 while keeping root + tail.
        let hidden = elide_middle(&widths, 260.0, 14.0, 28.0).unwrap();
        assert_eq!(hidden.start, 1);
        assert!(hidden.end >= 2 && hidden.end < widths.len());
        // Very narrow: collapses everything between root and last segment.
        assert_eq!(elide_middle(&widths, 40.0, 14.0, 28.0), Some(1..5));
    }
}
