//! Instant Spacebar Quick Look overlay (Nautilus `sushi` / macOS Finder style).
//!
//! Pressing Space on any selected item opens a centered floating preview showing:
//! - Images & RAWs: instant cached thumbnail upgraded asynchronously to screen-res decode + EXIF
//! - Text & code: off-thread 64 KiB head preview with aligned monospace line numbers
//! - Audio & video: poster frame (video) + ffprobe stream metadata (duration, codec, audio)
//! - Archives: off-thread entry table (name, uncompressed & compressed sizes)
//! - Folders: item count, recursive size and immediate child listing
//!
//! Arrow keys scrub live through siblings in the focused pane; Space or Esc dismisses instantly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Rect, RichText, Sense,
    Stroke, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use forge_core::archive::ArchiveListing;
use forge_core::model::{EntryKind, MediaKind, format_size};
use forge_core::FileEntry;
use forge_jobs::CancelToken;
use forge_media::{DecodeLimits, FfTools, VideoMetadata};
use parking_lot::Mutex;

use crate::app::ZxrawApp;
use crate::commands::Cmd;
use crate::folder_sizes::FolderSize;
use crate::icons::{self, Icon};
use crate::media_meta::{self, MediaMeta};
use crate::pane::Pane;
use crate::preview::{self, TextPreview};
use crate::theme;
use crate::views::{self, ThumbProvider};

enum ImageResult {
    Ready {
        image: egui::ColorImage,
        natural: [u32; 2],
    },
    Failed(String),
}

struct ImageLoader {
    requested: Option<PathBuf>,
    cancel: CancelToken,
    slot: Arc<Mutex<Option<(PathBuf, ImageResult)>>>,
    texture: Option<(PathBuf, TextureHandle, [u32; 2])>,
}

impl Default for ImageLoader {
    fn default() -> Self {
        Self {
            requested: None,
            cancel: CancelToken::new(),
            slot: Arc::new(Mutex::new(None)),
            texture: None,
        }
    }
}

impl ImageLoader {
    fn clear(&mut self) {
        self.cancel.cancel();
        self.requested = None;
        *self.slot.lock() = None;
    }

    fn get(
        &mut self,
        path: &Path,
        ffmpeg_dir: Option<&Path>,
        ctx: &egui::Context,
    ) -> Option<Result<(TextureHandle, [u32; 2]), String>> {
        if let Some((p, tex, nat)) = &self.texture
            && p == path
        {
            return Some(Ok((tex.clone(), *nat)));
        }
        let pending = self.slot.lock().take();
        if let Some((p, res)) = pending {
            if p == path {
                match res {
                    ImageResult::Ready { image, natural } => {
                        let tex = ctx.load_texture(
                            format!("quicklook-img:{}", p.display()),
                            image,
                            TextureOptions::LINEAR,
                        );
                        self.texture = Some((p, tex.clone(), natural));
                        return Some(Ok((tex, natural)));
                    }
                    ImageResult::Failed(e) => return Some(Err(e)),
                }
            }
        }
        if self.requested.as_deref() != Some(path) {
            self.cancel.cancel();
            self.cancel = CancelToken::new();
            self.requested = Some(path.to_path_buf());
            let cancel = self.cancel.clone();
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ff = FfTools::discover_with(ffmpeg_dir);
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("quicklook-decode".into())
                .spawn(move || {
                    if !forge_core::cloud::background_read_allowed(&p) {
                        *slot.lock() = Some((
                            p,
                            ImageResult::Failed(
                                "Online-only file: open it to download from cloud".into(),
                            ),
                        ));
                        ctx.request_repaint();
                        return;
                    }
                    let res = crate::viewer::decode::decode(
                        &p,
                        Some(1600),
                        &DecodeLimits::default(),
                        &ff,
                        &cancel,
                    );
                    if cancel.is_cancelled() {
                        return;
                    }
                    let msg = match res {
                        Ok(dec) => {
                            let (w, h) = dec.rgba.dimensions();
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [w as usize, h as usize],
                                dec.rgba.as_raw(),
                            );
                            ImageResult::Ready {
                                image,
                                natural: dec.natural,
                            }
                        }
                        Err(e) => ImageResult::Failed(e.to_string()),
                    };
                    *slot.lock() = Some((p, msg));
                    ctx.request_repaint();
                })
                .ok();
        }
        None
    }
}

#[derive(Default)]
struct ArchiveLoader {
    requested: Option<PathBuf>,
    slot: Arc<Mutex<Option<(PathBuf, Result<ArchiveListing, String>)>>>,
}

impl ArchiveLoader {
    fn get(&mut self, path: &Path, ctx: &egui::Context) -> Option<Result<ArchiveListing, String>> {
        if let Some((p, r)) = &*self.slot.lock()
            && p == path
        {
            return Some(r.clone());
        }
        if self.requested.as_deref() != Some(path) {
            self.requested = Some(path.to_path_buf());
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = if !forge_core::cloud::background_read_allowed(&p) {
                    Err("Online-only archive: open it to download from cloud".into())
                } else {
                    forge_core::archive::list(&p).map_err(|e| e.to_string())
                };
                *slot.lock() = Some((p, r));
                ctx.request_repaint();
            });
        }
        None
    }
}

#[derive(Default)]
struct AudioMetaLoader {
    requested: Option<PathBuf>,
    slot: Arc<Mutex<Option<(PathBuf, Result<VideoMetadata, String>)>>>,
}

impl AudioMetaLoader {
    fn get(
        &mut self,
        path: &Path,
        ffmpeg_dir: Option<&Path>,
        ctx: &egui::Context,
    ) -> Option<Result<VideoMetadata, String>> {
        if let Some((p, r)) = &*self.slot.lock()
            && p == path
        {
            return Some(r.clone());
        }
        if self.requested.as_deref() != Some(path) {
            self.requested = Some(path.to_path_buf());
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ff = FfTools::discover_with(ffmpeg_dir);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = if !forge_core::cloud::background_read_allowed(&p) {
                    Err("Online-only file: open it to download from cloud".into())
                } else {
                    ff.probe(&p).map_err(|e| e.to_string())
                };
                *slot.lock() = Some((p, r));
                ctx.request_repaint();
            });
        }
        None
    }
}

#[derive(Clone)]
struct FolderPreview {
    total_items: usize,
    sample: Vec<(String, bool, u64)>,
}

#[derive(Default)]
struct FolderLoader {
    requested: Option<PathBuf>,
    slot: Arc<Mutex<Option<(PathBuf, Result<FolderPreview, String>)>>>,
}

impl FolderLoader {
    fn get(&mut self, path: &Path, ctx: &egui::Context) -> Option<Result<FolderPreview, String>> {
        if let Some((p, r)) = &*self.slot.lock()
            && p == path
        {
            return Some(r.clone());
        }
        if self.requested.as_deref() != Some(path) {
            self.requested = Some(path.to_path_buf());
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = read_folder_sample(&p);
                *slot.lock() = Some((p, r));
                ctx.request_repaint();
            });
        }
        None
    }
}

fn read_folder_sample(dir: &Path) -> Result<FolderPreview, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut total = 0usize;
    let mut items = Vec::new();
    for entry in rd.take(5000).flatten() {
        total += 1;
        if items.len() < 40 {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let size = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            items.push((name, is_dir, size));
        }
    }
    items.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| forge_core::listing::natural_cmp(&a.0, &b.0))
    });
    Ok(FolderPreview {
        total_items: total,
        sample: items,
    })
}

/// Floating Spacebar Quick Look state.
#[derive(Default)]
pub struct QuickLook {
    pub open: bool,
    pub path: Option<PathBuf>,
    image: ImageLoader,
    archive: ArchiveLoader,
    audio: AudioMetaLoader,
    folder: FolderLoader,
}

impl QuickLook {
    /// Toggles Quick Look on the focused pane's cursor (or first visible) entry.
    pub fn toggle(&mut self, pane: &mut Pane) {
        if self.open {
            self.close();
            return;
        }
        if let Some(entry) = pane.cursor_entry().cloned() {
            self.open = true;
            self.path = Some(entry.path);
        } else if !pane.visible.is_empty() {
            pane.click(0, false, false);
            if let Some(entry) = pane.cursor_entry().cloned() {
                self.open = true;
                self.path = Some(entry.path);
            }
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.path = None;
        self.image.clear();
    }

    /// Cycles live to the previous/next sibling in `pane`, keeping the pane's selection in sync.
    pub fn step(&mut self, pane: &mut Pane, delta: isize) -> bool {
        if !self.open || pane.visible.is_empty() {
            return false;
        }
        let cur = pane.cursor.unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, pane.visible.len() as isize - 1) as usize;
        if Some(next) == pane.cursor && self.path.is_some() {
            return false;
        }
        pane.click(next, false, false);
        pane.scroll_to_cursor = true;
        if let Some(entry) = pane.cursor_entry() {
            self.path = Some(entry.path.clone());
            true
        } else {
            false
        }
    }

    /// Renders the Quick Look floating overlay when open.
    pub fn show(app: &mut ZxrawApp, ctx: &egui::Context) {
        if !app.quicklook.open {
            return;
        }
        // Keep Quick Look synced with the focused pane's cursor entry.
        let entry = app.pane().cursor_entry().cloned();
        let Some(entry) = entry else {
            app.quicklook.close();
            return;
        };
        app.quicklook.path = Some(entry.path.clone());

        let pos = app.pane().cursor.unwrap_or(0);
        let total = app.pane().visible.len().max(1);

        // Consume Quick Look keyboard controls first so the browser beneath never moves behind it.
        let (dismiss, prev, next, open_it, rate_cmd) = ctx.input_mut(|i| {
            let m = i.modifiers;
            let plain = !m.command && !m.alt && !m.shift;
            let dismiss = i.consume_key(egui::Modifiers::NONE, Key::Escape)
                || (plain && i.consume_key(egui::Modifiers::NONE, Key::Space));
            let prev = plain
                && (i.consume_key(egui::Modifiers::NONE, Key::ArrowLeft)
                    || i.consume_key(egui::Modifiers::NONE, Key::ArrowUp));
            let next = plain
                && (i.consume_key(egui::Modifiers::NONE, Key::ArrowRight)
                    || i.consume_key(egui::Modifiers::NONE, Key::ArrowDown));
            let open_it = plain && i.consume_key(egui::Modifiers::NONE, Key::Enter);
            let mut rate_cmd = None;
            if plain {
                for (k, c) in [
                    (Key::Num0, Cmd::Rate0),
                    (Key::Num1, Cmd::Rate1),
                    (Key::Num2, Cmd::Rate2),
                    (Key::Num3, Cmd::Rate3),
                    (Key::Num4, Cmd::Rate4),
                    (Key::Num5, Cmd::Rate5),
                    (Key::P, Cmd::MarkPick),
                    (Key::X, Cmd::MarkReject),
                    (Key::U, Cmd::Unflag),
                ] {
                    if i.consume_key(egui::Modifiers::NONE, k) {
                        rate_cmd = Some(c);
                        break;
                    }
                }
            }
            (dismiss, prev, next, open_it, rate_cmd)
        });

        if dismiss {
            app.quicklook.close();
            return;
        }
        if prev {
            let mut ql = std::mem::take(&mut app.quicklook);
            ql.step(app.pane_mut(), -1);
            app.quicklook = ql;
            ctx.request_repaint();
            return;
        }
        if next {
            let mut ql = std::mem::take(&mut app.quicklook);
            ql.step(app.pane_mut(), 1);
            app.quicklook = ql;
            ctx.request_repaint();
            return;
        }
        if let Some(cmd) = rate_cmd {
            app.run(cmd, ctx);
        }
        if open_it {
            app.quicklook.close();
            app.open_entry(&entry);
            return;
        }

        let palette = theme::palette(ctx);
        let screen = ctx.content_rect();
        let panel_w = (screen.width() * 0.76).clamp(520.0, 960.0);
        let panel_h = (screen.height() * 0.78).clamp(380.0, 680.0);

        let mut close_clicked = false;
        let mut open_clicked = false;
        let mut step_delta: isize = 0;

        let modal = egui::Modal::new(egui::Id::new("zxraw-quicklook"))
            .backdrop_color(Color32::from_black_alpha(if palette.dark { 148 } else { 96 }))
            .frame(
                Frame::new()
                    .fill(palette.raised)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(0))
                    .shadow(ctx.global_style().visuals.window_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(panel_w);
                ui.set_height(panel_h);
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                // Header bar (44px)
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.set_height(28.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (ir, _) = ui.allocate_exact_size(vec2(18.0, 20.0), Sense::hover());
                            icons::paint(
                                ui.painter(),
                                ir.center(),
                                16.0,
                                icons::for_entry(&entry),
                                icons::color_for_entry(ctx, &entry),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.name).size(14.0).color(palette.text),
                                )
                                .truncate(),
                            );
                            ui.label(
                                RichText::new(format!("{} / {}", pos + 1, total))
                                    .small()
                                    .monospace()
                                    .color(palette.text_muted),
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if icons::button(ui, Icon::Close, false, true)
                                    .on_hover_text("Close (Space / Esc)")
                                    .clicked()
                                {
                                    close_clicked = true;
                                }
                                let open_label = if matches!(
                                    entry.media_kind(),
                                    MediaKind::Image | MediaKind::Raw
                                ) && entry.kind == EntryKind::File
                                {
                                    "Full Viewer"
                                } else {
                                    "Open"
                                };
                                if ui.add(theme::secondary_button(ctx, open_label)).clicked() {
                                    open_clicked = true;
                                }
                                if icons::button(ui, Icon::ChevronRight, false, pos + 1 < total)
                                    .on_hover_text("Next item (Right)")
                                    .clicked()
                                {
                                    step_delta = 1;
                                }
                                if icons::button(ui, Icon::ChevronLeft, false, pos > 0)
                                    .on_hover_text("Previous item (Left)")
                                    .clicked()
                                {
                                    step_delta = -1;
                                }
                            });
                        });
                    });

                // Crisp header hairline.
                let (hr, _) = ui.allocate_exact_size(vec2(panel_w, 1.0), Sense::hover());
                ui.painter()
                    .hline(hr.x_range(), hr.center().y, Stroke::new(1.0, palette.card_border));

                // Main content body.
                let body_h = (panel_h - 44.0 - 38.0 - 2.0).max(160.0);
                Frame::new()
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 32.0);
                        ui.set_height(body_h - 32.0);
                        render_body(app, ui, &entry, panel_w - 32.0, body_h - 32.0);
                    });

                // Crisp footer hairline.
                let (fr, _) = ui.allocate_exact_size(vec2(panel_w, 1.0), Sense::hover());
                ui.painter()
                    .hline(fr.x_range(), fr.center().y, Stroke::new(1.0, palette.card_border));

                // Footer bar (36px): quiet metadata + keycaps.
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.set_height(20.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let mut meta = vec![views::type_label(&entry)];
                            if entry.kind == EntryKind::File {
                                meta.push(format_size(entry.size));
                            }
                            let mtime = views::format_time(entry.modified);
                            if !mtime.is_empty() {
                                meta.push(mtime);
                            }
                            ui.label(
                                RichText::new(meta.join("  ·  "))
                                    .small()
                                    .monospace()
                                    .color(palette.text_muted),
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new("Close").small().color(palette.text_muted),
                                );
                                theme::keycap(ui, "Space");
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Open").small().color(palette.text_muted),
                                );
                                theme::keycap(ui, "Enter");
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Cycle").small().color(palette.text_muted),
                                );
                                theme::keycap(ui, "→");
                                theme::keycap(ui, "←");
                            });
                        });
                    });
            });

        if modal.should_close() || close_clicked {
            app.quicklook.close();
        } else if open_clicked {
            app.quicklook.close();
            app.open_entry(&entry);
        } else if step_delta != 0 {
            let mut ql = std::mem::take(&mut app.quicklook);
            ql.step(app.pane_mut(), step_delta);
            app.quicklook = ql;
        }
    }
}

fn render_body(app: &mut ZxrawApp, ui: &mut Ui, entry: &FileEntry, w: f32, h: f32) {
    let palette = theme::palette(ui.ctx());
    let in_archive = app.pane().in_archive();

    // 1. Inside an archive: show archive-entry info.
    if in_archive {
        if let Some(view) = app.pane().archive.clone() {
            egui::ScrollArea::vertical().max_height(h).show(ui, |ui| {
                crate::archive_ui::info_grid(ui, entry, &view);
            });
            return;
        }
    }

    // 2. Folder quick look.
    if entry.kind == EntryKind::Dir {
        let folder_size = app.ops.folder_sizes.get(&entry.path);
        let sample = app.quicklook.folder.get(&entry.path, ui.ctx());
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 20.0;
            // Left column: folder summary.
            ui.vertical(|ui| {
                ui.set_width(220.0);
                let (r, _) = ui.allocate_exact_size(vec2(72.0, 72.0), Sense::hover());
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
                    38.0,
                    Icon::Folder,
                    icons::color_for_entry(ui.ctx(), entry),
                );
                ui.add_space(12.0);
                if let Some(Ok(ref fp)) = sample {
                    ui.label(
                        RichText::new(format!("{} items", fp.total_items))
                            .monospace()
                            .color(palette.text),
                    );
                }
                if let FolderSize::Known(t) = folder_size {
                    ui.label(
                        RichText::new(format_size(t.bytes))
                            .small()
                            .monospace()
                            .color(palette.text_muted),
                    );
                }
                ui.add_space(8.0);
                preview::info_grid(ui, entry);
            });
            // Right column: immediate child list.
            Frame::new()
                .fill(palette.sunken)
                .stroke(Stroke::new(1.0, palette.card_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width((w - 260.0).max(180.0));
                    ui.set_height((h - 20.0).max(120.0));
                    match sample {
                        Some(Ok(fp)) if fp.sample.is_empty() => {
                            ui.label(RichText::new("This folder is empty").color(palette.text_muted));
                        }
                        Some(Ok(fp)) => {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                for (name, is_dir, size) in &fp.sample {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let (ir, _) =
                                            ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
                                        icons::paint(
                                            ui.painter(),
                                            ir.center(),
                                            14.0,
                                            if *is_dir { Icon::Folder } else { Icon::File },
                                            palette.text_muted,
                                        );
                                        ui.add(
                                            egui::Label::new(RichText::new(name).color(palette.text))
                                                .truncate(),
                                        );
                                        if !*is_dir {
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(format_size(*size))
                                                            .small()
                                                            .monospace()
                                                            .color(palette.text_muted),
                                                    );
                                                },
                                            );
                                        }
                                    });
                                }
                                if fp.total_items > fp.sample.len() {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(format!(
                                            "and {} more items",
                                            fp.total_items - fp.sample.len()
                                        ))
                                        .small()
                                        .color(palette.text_muted),
                                    );
                                }
                            });
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                        }
                        None => {
                            ui.label(RichText::new("Reading folder…").color(palette.text_muted));
                        }
                    }
                });
        });
        return;
    }

    // 3. Images & RAWs: instant cached thumbnail + async full screen-res upgrade + EXIF rail.
    if matches!(entry.media_kind(), MediaKind::Image | MediaKind::Raw) {
        let meta_w = 248.0;
        let canvas_w = (w - meta_w - 16.0).max(220.0);
        let ffmpeg_dir = app.settings.ffmpeg_dir.clone();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            // Image canvas.
            let (canvas_rect, _) = ui.allocate_exact_size(vec2(canvas_w, h), Sense::hover());
            ui.painter()
                .rect_filled(canvas_rect, CornerRadius::same(10), palette.sunken);
            ui.painter().rect_stroke(
                canvas_rect,
                CornerRadius::same(10),
                Stroke::new(1.0, palette.card_border),
                egui::StrokeKind::Inside,
            );
            let inner = canvas_rect.shrink(8.0);
            let hi_res = app
                .quicklook
                .image
                .get(&entry.path, ffmpeg_dir.as_deref(), ui.ctx());
            let mut drew = false;
            if let Some(Ok((ref tex, _nat))) = hi_res {
                paint_fitted_texture(ui.painter(), inner, tex);
                drew = true;
            } else if let Some(thumb) = app.ops.thumbs.thumb(ui, entry, 512) {
                paint_fitted_texture(ui.painter(), inner, &thumb);
                drew = true;
            }
            if !drew {
                let msg = match hi_res {
                    Some(Err(e)) => e,
                    _ => "Decoding preview…".to_owned(),
                };
                ui.painter().text(
                    inner.center(),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    FontId::proportional(13.0),
                    palette.text_muted,
                );
            }

            // Right metadata rail.
            ui.vertical(|ui| {
                ui.set_width(meta_w);
                egui::ScrollArea::vertical().max_height(h).show(ui, |ui| {
                    match app.ops.meta.get(entry, ui.ctx()) {
                        Some(Ok(MediaMeta::Image(m))) => {
                            media_meta::image_grid(ui, &m);
                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new(e).small().color(palette.text_muted));
                            ui.add_space(8.0);
                        }
                        _ => {}
                    }
                    preview::info_grid(ui, entry);
                });
            });
        });
        return;
    }

    // 4. Video & Audio metadata + poster frame.
    if matches!(entry.media_kind(), MediaKind::Video | MediaKind::Audio) {
        let is_video = entry.media_kind() == MediaKind::Video;
        let ffmpeg_dir = app.settings.ffmpeg_dir.clone();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            let media_w = (w * 0.56).max(240.0);
            let (box_rect, _) = ui.allocate_exact_size(vec2(media_w, h), Sense::hover());
            ui.painter()
                .rect_filled(box_rect, CornerRadius::same(10), palette.sunken);
            ui.painter().rect_stroke(
                box_rect,
                CornerRadius::same(10),
                Stroke::new(1.0, palette.card_border),
                egui::StrokeKind::Inside,
            );
            if is_video {
                if let Some(tex) = app.ops.thumbs.thumb(ui, entry, 640) {
                    paint_fitted_texture(ui.painter(), box_rect.shrink(8.0), &tex);
                } else {
                    icons::paint(
                        ui.painter(),
                        box_rect.center(),
                        48.0,
                        Icon::Video,
                        icons::color_for_entry(ui.ctx(), entry),
                    );
                }
            } else {
                icons::paint(
                    ui.painter(),
                    box_rect.center(),
                    56.0,
                    Icon::Audio,
                    icons::color_for_entry(ui.ctx(), entry),
                );
            }

            let meta_w = (w - media_w - 16.0).max(180.0);
            ui.vertical(|ui| {
                ui.set_width(meta_w);
                egui::ScrollArea::vertical().max_height(h).show(ui, |ui| {
                    if is_video {
                        match app.ops.meta.get(entry, ui.ctx()) {
                            Some(Ok(MediaMeta::Video(m))) => {
                                media_meta::video_grid(ui, &m);
                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(8.0);
                            }
                            Some(Err(e)) => {
                                ui.label(RichText::new(e).small().color(palette.text_muted));
                                ui.add_space(8.0);
                            }
                            None => {
                                ui.label(
                                    RichText::new("Reading media metadata…")
                                        .small()
                                        .color(palette.text_muted),
                                );
                                ui.add_space(8.0);
                            }
                            _ => {}
                        }
                    } else {
                        match app.quicklook.audio.get(&entry.path, ffmpeg_dir.as_deref(), ui.ctx())
                        {
                            Some(Ok(m)) => {
                                media_meta::video_grid(ui, &m);
                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(8.0);
                            }
                            Some(Err(e)) => {
                                ui.label(RichText::new(e).small().color(palette.text_muted));
                                ui.add_space(8.0);
                            }
                            None => {
                                ui.label(
                                    RichText::new("Reading audio metadata…")
                                        .small()
                                        .color(palette.text_muted),
                                );
                                ui.add_space(8.0);
                            }
                        }
                    }
                    preview::info_grid(ui, entry);
                });
            });
        });
        return;
    }

    // 5. Archive contents preview.
    if entry.media_kind() == MediaKind::Archive || forge_core::archive::is_archive_name(&entry.path)
    {
        match app.quicklook.archive.get(&entry.path, ui.ctx()) {
            Some(Ok(listing)) => {
                let total_uncomp: u64 = listing
                    .entries
                    .iter()
                    .fold(0u64, |a, e| a.saturating_add(e.size));
                let total_comp: u64 = listing
                    .entries
                    .iter()
                    .fold(0u64, |a, e| a.saturating_add(e.compressed_size));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.label(
                        RichText::new(format!(
                            "{} entries  ·  {} uncompressed  ·  {} compressed",
                            listing.entries.len(),
                            format_size(total_uncomp),
                            format_size(total_comp),
                        ))
                        .small()
                        .monospace()
                        .color(palette.text_muted),
                    );
                });
                ui.add_space(8.0);
                Frame::new()
                    .fill(palette.sunken)
                    .stroke(Stroke::new(1.0, palette.card_border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width((w - 20.0).max(180.0));
                        ui.set_height((h - 48.0).max(120.0));
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for item in listing.entries.iter().take(200) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let (ir, _) =
                                        ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
                                    icons::paint(
                                        ui.painter(),
                                        ir.center(),
                                        14.0,
                                        if item.is_dir { Icon::Folder } else { Icon::File },
                                        palette.text_muted,
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&item.name)
                                                .monospace()
                                                .size(12.0)
                                                .color(palette.text),
                                        )
                                        .truncate(),
                                    );
                                    if !item.is_dir {
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format_size(item.size))
                                                        .small()
                                                        .monospace()
                                                        .color(palette.text_muted),
                                                );
                                            },
                                        );
                                    }
                                });
                            }
                            if listing.entries.len() > 200 {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!(
                                        "and {} more entries",
                                        listing.entries.len() - 200
                                    ))
                                    .small()
                                    .color(palette.text_muted),
                                );
                            }
                        });
                    });
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("Could not inspect archive: {e}")).color(palette.text_muted));
                ui.add_space(12.0);
                preview::info_grid(ui, entry);
            }
            None => {
                ui.label(RichText::new("Reading archive index…").color(palette.text_muted));
            }
        }
        return;
    }

    // 6. Text & code files: recessed code pane with monospace line numbers.
    if TextPreview::is_text(entry) {
        Frame::new()
            .fill(palette.sunken)
            .stroke(Stroke::new(1.0, palette.card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width((w - 24.0).max(180.0));
                ui.set_height((h - 24.0).max(120.0));
                match app.ops.text_preview.get(&entry.path, ui.ctx()) {
                    Some(Ok(text)) => {
                        let numbered = number_lines(&text, 400);
                        egui::ScrollArea::both().show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(numbered)
                                        .monospace()
                                        .size(12.0)
                                        .color(palette.text),
                                )
                                .extend(),
                            );
                        });
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(palette.text_muted));
                    }
                    None => {
                        ui.label(RichText::new("Loading text preview…").color(palette.text_muted));
                    }
                }
            });
        return;
    }

    // 7. Generic binary / other files: clean icon card + complete metadata grid.
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 20.0;
        let (r, _) = ui.allocate_exact_size(vec2(96.0, 96.0), Sense::hover());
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
            48.0,
            icons::for_entry(entry),
            icons::color_for_entry(ui.ctx(), entry),
        );
        ui.vertical(|ui| {
            preview::info_grid(ui, entry);
        });
    });
}

fn paint_fitted_texture(painter: &egui::Painter, bounds: Rect, tex: &TextureHandle) {
    let sz = tex.size_vec2();
    if sz.x <= 0.0 || sz.y <= 0.0 {
        return;
    }
    let scale = (bounds.width() / sz.x).min(bounds.height() / sz.y).min(1.0);
    let r = Rect::from_center_size(bounds.center(), sz * scale);
    painter.add(
        egui::epaint::RectShape::filled(r, CornerRadius::same(6), Color32::WHITE).with_texture(
            tex.id(),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        ),
    );
}

fn number_lines(text: &str, max_lines: usize) -> String {
    let mut out = String::with_capacity(text.len().min(32 * 1024));
    for (idx, line) in text.lines().take(max_lines).enumerate() {
        use std::fmt::Write;
        let _ = writeln!(out, "{:>4}  {}", idx + 1, line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ViewMode;
    use forge_core::listing::SortSpec;

    fn test_pane(names: &[&str]) -> Pane {
        let dir = Path::new("/tmp/zxraw-ql-test");
        let mut pane = Pane::new(dir.to_path_buf(), SortSpec::default(), ViewMode::Details);
        pane.entries = names
            .iter()
            .map(|name| FileEntry {
                path: dir.join(name),
                name: (*name).into(),
                kind: EntryKind::File,
                size: 1024,
                modified: None,
                created: None,
                hidden: false,
                readonly: false,
                system: false,
                online_only: false,
                ext: name.rsplit('.').next().unwrap_or("").into(),
            })
            .collect();
        pane.load = crate::pane::LoadState::Ready { errors: 0 };
        pane.rebuild_visible();
        pane
    }

    #[test]
    fn quicklook_toggle_cycle_and_dismiss() {
        let mut pane = test_pane(&["a.png", "b.txt", "c.zip"]);
        let mut ql = QuickLook::default();

        // Opening with no cursor selects the first entry.
        ql.toggle(&mut pane);
        assert!(ql.open);
        assert_eq!(
            ql.path.as_deref(),
            Some(Path::new("/tmp/zxraw-ql-test/a.png"))
        );
        assert_eq!(pane.cursor, Some(0));

        // Cycling forward advances sibling + pane cursor.
        assert!(ql.step(&mut pane, 1));
        assert_eq!(
            ql.path.as_deref(),
            Some(Path::new("/tmp/zxraw-ql-test/b.txt"))
        );
        assert_eq!(pane.cursor, Some(1));

        assert!(ql.step(&mut pane, 1));
        assert_eq!(
            ql.path.as_deref(),
            Some(Path::new("/tmp/zxraw-ql-test/c.zip"))
        );
        // At end: stepping forward again is a no-op.
        assert!(!ql.step(&mut pane, 1));

        // Stepping backward moves back to `b.txt`.
        assert!(ql.step(&mut pane, -1));
        assert_eq!(
            ql.path.as_deref(),
            Some(Path::new("/tmp/zxraw-ql-test/b.txt"))
        );

        // Toggle again dismisses cleanly.
        ql.toggle(&mut pane);
        assert!(!ql.open);
        assert_eq!(ql.path, None);
    }

    #[test]
    fn number_lines_formats_clean_aligned_gutter() {
        assert_eq!(number_lines("alpha\nbeta", 10), "   1  alpha\n   2  beta\n");
    }
}
