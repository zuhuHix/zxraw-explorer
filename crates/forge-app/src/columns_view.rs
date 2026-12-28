//! COSMIC Files / macOS Finder / Yazi-style Miller Columns view (`ViewMode::Columns`).
//!
//! Renders a horizontally scrollable chain of virtualized vertical directory columns from
//! the column anchor root down to `pane.path`, an optional live child-peek column when a
//! folder is selected, and a crisp right-most inline preview column (thumbnail, metadata,
//! or text snippet).

use std::path::{Path, PathBuf};

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, Ui,
    pos2, vec2,
};
use forge_core::model::{EntryKind, MediaKind, format_size};
use forge_core::FileEntry;

use crate::commands::Cmd;
use crate::folder_sizes::FolderSize;
use crate::icons::{self, Icon};
use crate::pane::{LoadState, Pane};
use crate::preview::TextPreview;
use crate::theme;
use crate::views::{self, ThumbProvider, ViewEvent};

/// Default width of a directory column (4px grid).
const COLUMN_WIDTH: f32 = 228.0;
/// Minimum width of the right-most inline preview column.
const PREVIEW_MIN_WIDTH: f32 = 264.0;
/// Fixed row height inside every Miller column (4px grid).
const ROW_H: f32 = 28.0;
/// Column header bar height.
const HEADER_H: f32 = 28.0;

/// Extra services the inline preview column uses (non-blocking text & metadata).
pub struct ColumnsPreviewCtx<'a> {
    pub text_preview: &'a mut TextPreview,
    pub meta: &'a mut crate::media_meta::MetaLoader,
}

/// Renders the Miller Columns view for `pane`.
pub fn columns(
    ui: &mut Ui,
    pane: &mut Pane,
    focused: bool,
    id: egui::Id,
    thumbs: &mut dyn ThumbProvider,
    preview_ctx: &mut ColumnsPreviewCtx<'_>,
) -> Vec<ViewEvent> {
    let mut out = Vec::new();
    let palette = theme::palette(ui.ctx());

    if focused {
        views::handle_columns_keys(ui, pane, id, &mut out);
    }

    let chain = pane.columns_chain();
    let peek_dir = pane.columns_peek_dir();
    let active_idx = chain.len().saturating_sub(1);
    let total_h = ui.available_height().max(120.0);
    let avail_w = ui.available_width();
    let dir_col_count = chain.len() + usize::from(peek_dir.is_some());
    let dir_total_w = dir_col_count as f32 * COLUMN_WIDTH;
    let preview_w = (avail_w - dir_total_w).max(PREVIEW_MIN_WIDTH);

    let scroll_end = std::mem::take(&mut pane.columns_scroll_to_end);
    let mut click_nav: Option<(PathBuf, Option<String>)> = None;

    egui::ScrollArea::horizontal()
        .id_salt(id.with("miller-hscroll"))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_height(total_h);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;

                // 1. Ancestor columns (read-only navigation trail, active child highlighted).
                for (col_idx, dir) in chain.iter().take(active_idx).enumerate() {
                    let next_child = chain.get(col_idx + 1).map(PathBuf::as_path);
                    draw_cached_column(
                        ui,
                        pane,
                        id.with(("ancestor", col_idx)),
                        dir,
                        next_child,
                        total_h,
                        true,
                        col_idx == 0,
                        &mut click_nav,
                        &mut out,
                    );
                    draw_column_divider(ui, total_h, palette.card_border);
                }

                // 2. Active column (backed directly by `pane.entries` / `pane.visible`).
                draw_active_column(ui, pane, focused, id, total_h, active_idx == 0, thumbs, &mut out);
                draw_column_divider(ui, total_h, palette.card_border);

                // 3. Live child-peek column when the cursor rests on a folder/archive.
                if let Some(ref peek) = peek_dir {
                    draw_cached_column(
                        ui,
                        pane,
                        id.with("peek"),
                        peek,
                        None,
                        total_h,
                        false,
                        false,
                        &mut click_nav,
                        &mut out,
                    );
                    draw_column_divider(ui, total_h, palette.card_border);
                }

                // 4. Right-most inline preview column (metadata + thumbnail / text snippet).
                let preview_resp = draw_preview_column(
                    ui,
                    pane,
                    preview_w,
                    total_h,
                    thumbs,
                    preview_ctx,
                    &mut out,
                );
                if scroll_end {
                    preview_resp.scroll_to_me(Some(Align::Max));
                }
            });
        });

    if let Some((dir, select)) = click_nav {
        pane.columns_navigate_to(dir, select);
        out.push(ViewEvent::Focus);
    }

    out
}

fn draw_column_divider(ui: &mut Ui, height: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(1.0, height), Sense::hover());
    ui.painter().vline(rect.center().x, rect.y_range(), Stroke::new(1.0, color));
}

fn column_title(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

fn draw_column_header(
    ui: &mut Ui,
    width: f32,
    title: &str,
    count: Option<usize>,
    active: bool,
    round_nw: bool,
    round_ne: bool,
) {
    let palette = theme::palette(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(width, HEADER_H), Sense::hover());
    let painter = ui.painter_at(rect);
    let bg = if active { palette.header } else { palette.content };
    let radius = CornerRadius {
        nw: if round_nw { 6 } else { 0 },
        ne: if round_ne { 6 } else { 0 },
        sw: 0,
        se: 0,
    };
    painter.rect_filled(rect, radius, bg);
    painter.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, palette.card_border),
    );
    let count_text = count.map(|n| n.to_string()).unwrap_or_default();
    let count_w = if count_text.is_empty() {
        0.0
    } else {
        let g = painter.layout_no_wrap(
            count_text.clone(),
            FontId::monospace(11.0),
            palette.text_muted,
        );
        let w = g.size().x;
        painter.galley(
            pos2(rect.right() - 8.0 - w, rect.center().y - g.size().y / 2.0),
            g,
            palette.text_muted,
        );
        w + 12.0
    };
    let max_title_w = (width - 16.0 - count_w).max(24.0);
    let title_color = if active { palette.text } else { palette.text_muted };
    let (galley, _) = views::truncated_galley(
        &painter,
        title,
        FontId::proportional(12.0),
        title_color,
        max_title_w,
    );
    painter.galley(
        pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        title_color,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_cached_column(
    ui: &mut Ui,
    pane: &Pane,
    id: egui::Id,
    dir: &Path,
    active_child: Option<&Path>,
    total_h: f32,
    is_ancestor: bool,
    is_first_col: bool,
    click_nav: &mut Option<(PathBuf, Option<String>)>,
    out: &mut Vec<ViewEvent>,
) {
    let palette = theme::palette(ui.ctx());
    let entries: Vec<&FileEntry> = pane.column_visible_entries(dir);
    let (loading, error) = match pane.column_listing(dir) {
        Some(col) => (col.loading, col.error.as_deref()),
        None => (true, None),
    };
    let count = (!loading && error.is_none()).then_some(entries.len());

    ui.allocate_ui_with_layout(
        vec2(COLUMN_WIDTH, total_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            draw_column_header(
                ui,
                COLUMN_WIDTH,
                &column_title(dir),
                count,
                false,
                is_first_col,
                false,
            );

            let list_h = (total_h - HEADER_H).max(40.0);
            if let Some(err) = error {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("Cannot read: {err}"))
                            .small()
                            .color(ui.visuals().error_fg_color),
                    );
                });
                return;
            }
            if entries.is_empty() {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    let msg = if loading { "Loading…" } else { "Empty folder" };
                    ui.label(RichText::new(msg).small().color(palette.text_muted));
                });
                return;
            }

            egui::ScrollArea::vertical()
                .id_salt(id.with("rows"))
                .max_height(list_h)
                .auto_shrink([false, false])
                .show_rows(ui, ROW_H, entries.len(), |ui, range| {
                    for idx in range {
                        let entry = entries[idx];
                        let is_active_branch = active_child.is_some_and(|c| c == entry.path);
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(COLUMN_WIDTH, ROW_H), Sense::click());
                        let painter = ui.painter_at(rect);
                        let pill = rect.shrink2(vec2(4.0, 1.0));
                        if is_active_branch {
                            painter.rect_filled(pill, CornerRadius::same(6), palette.nav_selected);
                        } else if resp.hovered() {
                            painter.rect_filled(pill, CornerRadius::same(6), palette.hover);
                        }
                        let fg = if is_active_branch {
                            palette.text
                        } else if entry.hidden {
                            palette.text_muted
                        } else {
                            palette.text
                        };
                        let icon = icons::for_entry(entry);
                        let icon_col = icons::color_for_entry(ui.ctx(), entry);
                        icons::paint(
                            &painter,
                            pos2(rect.left() + 18.0, rect.center().y),
                            15.0,
                            icon,
                            icon_col,
                        );
                        let is_dir = entry.kind == EntryKind::Dir
                            || (entry.kind == EntryKind::File
                                && forge_core::archive::is_archive_name(&entry.path));
                        let right_pad = if is_dir { 24.0 } else { 10.0 };
                        let name_left = rect.left() + 32.0;
                        let name_w = (rect.right() - right_pad - name_left).max(16.0);
                        let (galley, truncated) = views::truncated_galley(
                            &painter,
                            &entry.name,
                            FontId::proportional(13.0),
                            fg,
                            name_w,
                        );
                        painter.galley(
                            pos2(name_left, rect.center().y - galley.size().y / 2.0),
                            galley,
                            fg,
                        );
                        if is_dir {
                            icons::paint(
                                &painter,
                                pos2(rect.right() - 16.0, rect.center().y),
                                9.0,
                                Icon::ChevronRight,
                                palette.text_muted,
                            );
                        }
                        let resp = if truncated {
                            resp.on_hover_text_at_pointer(entry.name.clone())
                        } else {
                            resp
                        };
                        if resp.clicked() {
                            if is_ancestor {
                                if is_dir {
                                    *click_nav = Some((entry.path.clone(), None));
                                } else {
                                    *click_nav =
                                        Some((dir.to_path_buf(), Some(entry.name.clone())));
                                }
                            } else {
                                // Clicked inside the child-peek column: step right into `dir`
                                // with this child selected!
                                *click_nav =
                                    Some((dir.to_path_buf(), Some(entry.name.clone())));
                            }
                        }
                        if resp.double_clicked() && !is_dir {
                            *click_nav = Some((dir.to_path_buf(), Some(entry.name.clone())));
                            out.push(ViewEvent::Focus);
                        }
                    }
                });
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_active_column(
    ui: &mut Ui,
    pane: &mut Pane,
    focused: bool,
    id: egui::Id,
    total_h: f32,
    is_first_col: bool,
    thumbs: &dyn ThumbProvider,
    out: &mut Vec<ViewEvent>,
) {
    let palette = theme::palette(ui.ctx());
    let n = pane.visible.len();
    let count = (!pane.is_loading()).then_some(n);

    ui.allocate_ui_with_layout(
        vec2(COLUMN_WIDTH, total_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            draw_column_header(
                ui,
                COLUMN_WIDTH,
                &column_title(&pane.path),
                count,
                true,
                is_first_col,
                false,
            );

            let list_h = (total_h - HEADER_H).max(40.0);
            let bg = ui.interact(
                Rect::from_min_size(ui.cursor().min, vec2(COLUMN_WIDTH, list_h)),
                id.with("col-bg"),
                Sense::click(),
            );
            crate::testhook::note_view_rect(ui, bg.rect);
            if n == 0 {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    let msg = match &pane.load {
                        LoadState::Loading { .. } => "Loading…",
                        LoadState::Ready { .. } if pane.entries.is_empty() => "Empty folder",
                        LoadState::Ready { .. } => "No matching files",
                        LoadState::Failed(_) => "Cannot read folder",
                    };
                    ui.label(RichText::new(msg).small().color(palette.text_muted));
                });
                views::handle_background_interactions(ui, &bg, pane, out);
                return;
            }

            let mut scroll = egui::ScrollArea::vertical()
                .id_salt(id.with("active-col"))
                .max_height(list_h)
                .auto_shrink([false, false]);
            if pane.scroll_to_cursor {
                if let Some(cursor) = pane.cursor {
                    let off = ui
                        .ctx()
                        .data(|d| d.get_temp::<f32>(id.with("coff")))
                        .unwrap_or(0.0);
                    let top = cursor as f32 * ROW_H;
                    let target = if top < off {
                        top
                    } else if top + ROW_H > off + list_h - ROW_H {
                        top + 2.0 * ROW_H - list_h
                    } else {
                        off
                    };
                    scroll = scroll.vertical_scroll_offset(target.max(0.0));
                }
                pane.scroll_to_cursor = false;
            }

            let sa = scroll.show_rows(ui, ROW_H, n, |ui, range| {
                for vis in range {
                    let Some(&entry_index) = pane.visible.get(vis) else {
                        break;
                    };
                    let entry = pane.entries[entry_index].clone();
                    let selected = pane.is_selected(&entry);
                    let is_cursor = focused && pane.cursor == Some(vis);
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(COLUMN_WIDTH, ROW_H), Sense::click_and_drag());
                    crate::testhook::note_entry_rect(ui, &entry.path, rect);
                    let painter = ui.painter_at(rect);

                    let drop_hover = if entry.kind != EntryKind::File {
                        views::handle_drop_into(&resp, &entry.path, out)
                    } else {
                        false
                    };

                    let pill = rect.shrink2(vec2(4.0, 1.0));
                    if selected {
                        painter.rect_filled(pill, CornerRadius::same(6), palette.selection);
                    } else if resp.hovered() || drop_hover {
                        painter.rect_filled(pill, CornerRadius::same(6), palette.hover);
                    }
                    if drop_hover {
                        painter.rect_stroke(
                            pill,
                            CornerRadius::same(6),
                            Stroke::new(1.5, palette.accent),
                            egui::StrokeKind::Inside,
                        );
                    } else if is_cursor && !selected {
                        painter.rect_stroke(
                            pill,
                            CornerRadius::same(6),
                            Stroke::new(1.5, palette.focus),
                            egui::StrokeKind::Inside,
                        );
                    } else if is_cursor {
                        painter.rect_stroke(
                            pill,
                            CornerRadius::same(6),
                            Stroke::new(1.0, palette.focus.gamma_multiply(0.75)),
                            egui::StrokeKind::Inside,
                        );
                    }

                    let git = thumbs.git_badge(&entry.path, entry.kind == EntryKind::Dir);
                    let fg = if selected {
                        palette.selection_text
                    } else if entry.hidden || git == Some(crate::git_status::GitBadge::Ignored) {
                        palette.text_muted
                    } else {
                        palette.text
                    };
                    let icon = icons::for_entry(&entry);
                    let icon_col = if selected {
                        palette.selection_text
                    } else {
                        icons::color_for_entry(ui.ctx(), &entry)
                    };
                    icons::paint(
                        &painter,
                        pos2(rect.left() + 18.0, rect.center().y),
                        15.0,
                        icon,
                        icon_col,
                    );

                    let is_dir = entry.kind == EntryKind::Dir
                        || (entry.kind == EntryKind::File
                            && forge_core::archive::is_archive_name(&entry.path));
                    let mut right_edge = rect.right() - 10.0;
                    if is_dir {
                        icons::paint(
                            &painter,
                            pos2(rect.right() - 16.0, rect.center().y),
                            9.0,
                            Icon::ChevronRight,
                            if selected {
                                palette.selection_text.gamma_multiply(0.85)
                            } else {
                                palette.text_muted
                            },
                        );
                        right_edge -= 16.0;
                    }
                    if let Some(badge) = git {
                        let w = crate::git_status::paint_badge(
                            &painter,
                            pos2(right_edge, rect.center().y),
                            badge,
                        );
                        right_edge -= w + 4.0;
                    }
                    let mut name_left = rect.left() + 32.0;
                    if let Some(label_col) = thumbs
                        .annotation(&entry.path)
                        .and_then(|a| a.label)
                        .and_then(|idx| theme::LABEL_COLORS.get(idx as usize))
                    {
                        painter.circle_filled(
                            pos2(name_left + 3.0, rect.center().y),
                            3.5,
                            *label_col,
                        );
                        name_left += 11.0;
                    }
                    let name_w = (right_edge - name_left).max(16.0);
                    let (galley, truncated) = views::truncated_galley(
                        &painter,
                        &entry.name,
                        FontId::proportional(13.0),
                        fg,
                        name_w,
                    );
                    painter.galley(
                        pos2(name_left, rect.center().y - galley.size().y / 2.0),
                        galley,
                        fg,
                    );

                    views::sync_row_accessibility(
                        ui,
                        id,
                        &resp,
                        &entry,
                        thumbs,
                        selected,
                        is_cursor,
                    );
                    let resp = if truncated {
                        resp.on_hover_text_at_pointer(entry.name.clone())
                    } else {
                        resp
                    };
                    views::wire_row_interactions(&resp, pane, vis, &entry, out);
                }
            });

            ui.ctx()
                .data_mut(|d| d.insert_temp(id.with("coff"), sa.state.offset.y));
            views::handle_background_interactions(ui, &bg, pane, out);
        },
    );
}

fn draw_preview_column(
    ui: &mut Ui,
    pane: &Pane,
    width: f32,
    total_h: f32,
    thumbs: &mut dyn ThumbProvider,
    preview_ctx: &mut ColumnsPreviewCtx<'_>,
    out: &mut Vec<ViewEvent>,
) -> egui::Response {
    let palette = theme::palette(ui.ctx());
    let entry = pane.cursor_entry().cloned();

    ui.allocate_ui_with_layout(
        vec2(width, total_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            draw_column_header(ui, width, "Preview", None, false, false, true);

            let body_h = (total_h - HEADER_H).max(80.0);
            egui::ScrollArea::vertical()
                .id_salt("miller-preview-scroll")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                        ui.set_width((width - 32.0).max(120.0));
                        let Some(entry) = entry else {
                            ui.add_space(24.0);
                            ui.vertical_centered(|ui| {
                                let (ir, _) =
                                    ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
                                icons::paint(
                                    ui.painter(),
                                    ir.center(),
                                    36.0,
                                    Icon::Folder,
                                    palette.text_muted,
                                );
                                ui.add_space(8.0);
                                ui.label(RichText::new(column_title(&pane.path)).color(palette.text));
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!("{} items", pane.visible.len()))
                                        .small()
                                        .monospace()
                                        .color(palette.text_muted),
                                );
                            });
                            return;
                        };

                        let media_w = (width - 32.0).clamp(120.0, 320.0);
                        let is_media = entry.kind == EntryKind::File
                            && matches!(
                                entry.media_kind(),
                                MediaKind::Image | MediaKind::Raw | MediaKind::Video
                            );

                        // Top visual preview block.
                        if is_media && !pane.in_archive() {
                            if let Some(tex) = thumbs.thumb(ui, &entry, 320) {
                                let sz = tex.size_vec2();
                                let scale = (media_w / sz.x).min(200.0 / sz.y).min(1.0);
                                let disp = sz * scale;
                                ui.vertical_centered(|ui| {
                                    let (r, _) = ui.allocate_exact_size(disp, Sense::hover());
                                    ui.painter().add(
                                        egui::epaint::RectShape::filled(
                                            r,
                                            CornerRadius::same(8),
                                            Color32::WHITE,
                                        )
                                        .with_texture(
                                            tex.id(),
                                            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                        ),
                                    );
                                    ui.painter().rect_stroke(
                                        r,
                                        CornerRadius::same(8),
                                        Stroke::new(1.0, palette.card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                });
                            } else {
                                ui.vertical_centered(|ui| {
                                    let (r, _) = ui.allocate_exact_size(
                                        vec2(media_w.min(180.0), 120.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(8),
                                        palette.sunken,
                                    );
                                    icons::paint(
                                        ui.painter(),
                                        r.center(),
                                        36.0,
                                        icons::for_entry(&entry),
                                        icons::color_for_entry(ui.ctx(), &entry),
                                    );
                                });
                            }
                        } else if !pane.in_archive()
                            && entry.kind == EntryKind::File
                            && TextPreview::is_text(&entry)
                        {
                            Frame::new()
                                .fill(palette.sunken)
                                .stroke(Stroke::new(1.0, palette.card_border))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    ui.set_width((media_w - 16.0).max(100.0));
                                    match preview_ctx.text_preview.get(&entry.path, ui.ctx()) {
                                        Some(Ok(text)) => {
                                            let snippet: String =
                                                text.lines().take(14).collect::<Vec<_>>().join("\n");
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(snippet)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(palette.text),
                                                )
                                                .truncate(),
                                            );
                                        }
                                        Some(Err(e)) => {
                                            ui.label(
                                                RichText::new(e).small().color(palette.text_muted),
                                            );
                                        }
                                        None => {
                                            ui.label(
                                                RichText::new("Loading preview…")
                                                    .small()
                                                    .color(palette.text_muted),
                                            );
                                        }
                                    }
                                });
                        } else {
                            ui.vertical_centered(|ui| {
                                let (r, _) =
                                    ui.allocate_exact_size(vec2(72.0, 72.0), Sense::hover());
                                ui.painter()
                                    .rect_filled(r, CornerRadius::same(12), palette.sunken);
                                ui.painter().rect_stroke(
                                    r,
                                    CornerRadius::same(12),
                                    Stroke::new(1.0, palette.card_border),
                                    egui::StrokeKind::Inside,
                                );
                                icons::paint(
                                    ui.painter(),
                                    r.center(),
                                    36.0,
                                    icons::for_entry(&entry),
                                    icons::color_for_entry(ui.ctx(), &entry),
                                );
                            });
                        }

                        ui.add_space(12.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&entry.name).size(14.0).color(palette.text),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(views::type_label(&entry))
                                .small()
                                .color(palette.text_muted),
                        );

                        ui.add_space(12.0);
                        ui.separator();
                        ui.add_space(8.0);

                        let ctx = ui.ctx().clone();
                        egui::Grid::new("miller-meta-grid")
                            .num_columns(2)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                let mut kv = |k: &str, v: String, mono: bool| {
                                    ui.label(RichText::new(k).small().color(palette.text_muted));
                                    let rt = if mono {
                                        RichText::new(v).small().monospace().color(palette.text)
                                    } else {
                                        RichText::new(v).small().color(palette.text)
                                    };
                                    ui.add(egui::Label::new(rt).wrap());
                                    ui.end_row();
                                };

                                if entry.kind == EntryKind::File {
                                    kv("Size", format_size(entry.size), true);
                                } else if entry.kind == EntryKind::Dir {
                                    if let Some(col) = pane.column_listing(&entry.path)
                                        && !col.loading
                                        && col.error.is_none()
                                    {
                                        kv("Items", col.entries.len().to_string(), true);
                                    }
                                    if let FolderSize::Known(t) = thumbs.folder_size(&entry.path) {
                                        kv("Size", format_size(t.bytes), true);
                                    }
                                }
                                let modified = views::format_time(entry.modified);
                                if !modified.is_empty() {
                                    kv("Modified", modified, true);
                                }
                                if is_media && !pane.in_archive() {
                                    match preview_ctx.meta.get(&entry, &ctx) {
                                        Some(Ok(crate::media_meta::MediaMeta::Image(m))) => {
                                            if let Some((w, h)) = m.display_dimensions() {
                                                kv("Dimensions", format!("{w} × {h}"), true);
                                            }
                                            if let Some(model) = &m.model {
                                                kv("Camera", model.clone(), false);
                                            }
                                        }
                                        Some(Ok(crate::media_meta::MediaMeta::Video(m))) => {
                                            if let (Some(w), Some(h)) = (m.width, m.height) {
                                                kv("Resolution", format!("{w} × {h}"), true);
                                            }
                                            if let Some(d) = m.duration_s {
                                                kv(
                                                    "Duration",
                                                    crate::media_meta::format_duration(d),
                                                    true,
                                                );
                                            }
                                            if let Some(c) = &m.codec {
                                                kv("Codec", c.clone(), false);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            });

                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui
                                .add(theme::primary_button(ui.ctx(), "Open"))
                                .clicked()
                            {
                                out.push(ViewEvent::Command(Cmd::Open));
                            }
                            if ui
                                .add(theme::secondary_button(ui.ctx(), "Quick Look"))
                                .on_hover_text("Preview in floating overlay (Space)")
                                .clicked()
                            {
                                out.push(ViewEvent::Command(Cmd::QuickLook));
                            }
                            theme::keycap(ui, "Space");
                        });
                    });
                });
        },
    )
    .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ViewMode;
    use forge_core::listing::SortSpec;

    fn wait_ready(pane: &mut Pane) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (pane.is_loading() || pane.is_busy()) && std::time::Instant::now() < deadline {
            pane.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        pane.poll();
    }

    #[test]
    fn miller_columns_traverse_right_left_and_maintain_ancestor_chain() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("01_Shoots");
        let leaf = sub.join("Day_01");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("frame.txt"), "hello").unwrap();
        std::fs::write(root.path().join("notes.txt"), "top").unwrap();

        let mut pane = Pane::new(root.path().to_path_buf(), SortSpec::default(), ViewMode::Columns);
        wait_ready(&mut pane);

        // Select `01_Shoots` and verify peek dir points into it.
        pane.select_name("01_Shoots");
        assert_eq!(pane.columns_peek_dir().as_deref(), Some(sub.as_path()));

        // Right arrow descends into `01_Shoots`, keeping root in the ancestor chain.
        assert!(pane.columns_right());
        wait_ready(&mut pane);
        assert_eq!(pane.path, sub);
        assert!(pane.columns_chain().contains(&root.path().to_path_buf()));
        assert_eq!(pane.cursor_entry().map(|e| e.name.as_str()), Some("Day_01"));

        // Right arrow again descends into `Day_01`.
        assert!(pane.columns_right());
        wait_ready(&mut pane);
        assert_eq!(pane.path, leaf);
        assert_eq!(pane.cursor_entry().map(|e| e.name.as_str()), Some("frame.txt"));

        // Left arrow steps back to `01_Shoots` with `Day_01` selected.
        assert!(pane.columns_left());
        wait_ready(&mut pane);
        assert_eq!(pane.path, sub);
        assert_eq!(pane.cursor_entry().map(|e| e.name.as_str()), Some("Day_01"));

        // Clicking an ancestor entry jumps straight back to root with `notes.txt` selected.
        pane.columns_navigate_to(root.path().to_path_buf(), Some("notes.txt".into()));
        wait_ready(&mut pane);
        assert_eq!(pane.path, root.path());
        assert_eq!(pane.cursor_entry().map(|e| e.name.as_str()), Some("notes.txt"));
        assert_eq!(pane.columns_peek_dir(), None);
    }
}
