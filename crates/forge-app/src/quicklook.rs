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
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Sender, unbounded};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Rect, RichText, Sense,
    Stroke, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use forge_core::archive::ArchiveIndex;
use forge_core::model::{EntryKind, MediaKind, format_size};
use forge_core::ops::JobCtx;
use forge_core::FileEntry;
use forge_jobs::{CancelToken, Progress};
use forge_media::{DecodeLimits, FfTools, VideoMetadata};
use parking_lot::Mutex;

use crate::app::ZxrawApp;
use crate::commands::Cmd;
use crate::folder_sizes::FolderSize;
use crate::icons::{self, Icon};
use crate::media_meta::{self, MediaMeta};
use crate::pane::Pane;
use crate::preview::TextPreview;
use crate::theme;
use crate::views::{self, ThumbProvider};

// ---------------------------------------------------------------------------
// Bounded isolated worker queues for Quick Look background loads
// ---------------------------------------------------------------------------

type QuickLookTask = Box<dyn FnOnce() + Send + 'static>;

fn spawn_single_worker(name: &'static str) -> Sender<QuickLookTask> {
    let (tx, rx) = unbounded::<QuickLookTask>();
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            for task in rx {
                task();
            }
        });
    tx
}

/// Dedicated worker for screen-res image/RAW decodes so slow audio/archive probes never starve them.
fn quicklook_image_worker() -> &'static Sender<QuickLookTask> {
    static WORKER: OnceLock<Sender<QuickLookTask>> = OnceLock::new();
    WORKER.get_or_init(|| spawn_single_worker("quicklook-image"))
}

/// Dedicated worker for audio ffprobe, archive indexing, and folder sampling.
fn quicklook_probe_worker() -> &'static Sender<QuickLookTask> {
    static WORKER: OnceLock<Sender<QuickLookTask>> = OnceLock::new();
    WORKER.get_or_init(|| spawn_single_worker("quicklook-probe"))
}

/// Refuses background Quick Look reads on network paths and online-only cloud placeholders.
fn check_background_access(path: &Path, noun: &str) -> Result<(), String> {
    if forge_core::netpath::is_network_path(path) {
        return Err(format!(
            "Network {noun} preview is skipped to keep browsing responsive"
        ));
    }
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(format!(
            "Online-only {noun}: open it to download from the cloud"
        ));
    }
    Ok(())
}

enum ImageResult {
    Ready {
        image: egui::ColorImage,
        natural: [u32; 2],
    },
    Failed(String),
}

struct ImageLoader {
    generation: u64,
    requested: Option<(PathBuf, u64)>,
    cancel: CancelToken,
    slot: Arc<Mutex<Option<(u64, PathBuf, ImageResult)>>>,
    texture: Option<(PathBuf, TextureHandle, [u32; 2])>,
    cached_error: Option<(PathBuf, String)>,
}

impl Default for ImageLoader {
    fn default() -> Self {
        Self {
            generation: 0,
            requested: None,
            cancel: CancelToken::new(),
            slot: Arc::new(Mutex::new(None)),
            texture: None,
            cached_error: None,
        }
    }
}

impl ImageLoader {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.cancel();
        self.requested = None;
        *self.slot.lock() = None;
        self.texture = None;
        self.cached_error = None;
    }

    fn get(
        &mut self,
        path: &Path,
        ffmpeg_dir: Option<&Path>,
        ctx: &egui::Context,
        allow_spawn: bool,
    ) -> Option<Result<(TextureHandle, [u32; 2]), String>> {
        if let Some((p, tex, nat)) = &self.texture
            && p == path
        {
            return Some(Ok((tex.clone(), *nat)));
        }
        if let Some((p, err)) = &self.cached_error
            && p == path
        {
            return Some(Err(err.clone()));
        }
        let pending = self.slot.lock().take();
        if let Some((id, p, res)) = pending
            && id == self.generation
            && p == path
        {
            match res {
                ImageResult::Ready { image, natural } => {
                    let tex = ctx.load_texture(
                        format!("quicklook-img:{}", p.display()),
                        image,
                        TextureOptions::LINEAR,
                    );
                    self.cached_error = None;
                    self.texture = Some((p, tex.clone(), natural));
                    return Some(Ok((tex, natural)));
                }
                ImageResult::Failed(e) => {
                    self.cached_error = Some((p, e.clone()));
                    return Some(Err(e));
                }
            }
        }
        if !allow_spawn {
            return None;
        }
        if self.requested.as_ref().map(|(p, _)| p.as_path()) != Some(path) {
            self.generation = self.generation.wrapping_add(1);
            let id = self.generation;
            self.cancel.cancel();
            self.cancel = CancelToken::new();
            self.requested = Some((path.to_path_buf(), id));
            self.cached_error = None;
            let cancel = self.cancel.clone();
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ff_dir = ffmpeg_dir.map(Path::to_path_buf);
            let ctx = ctx.clone();
            let sent = quicklook_image_worker().send(Box::new(move || {
                if cancel.is_cancelled() {
                    return;
                }
                if let Err(msg) = check_background_access(&p, "file") {
                    if !cancel.is_cancelled() {
                        *slot.lock() = Some((id, p, ImageResult::Failed(msg)));
                        ctx.request_repaint();
                    }
                    return;
                }
                let ff = FfTools::discover_with(ff_dir.as_deref());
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
                if !cancel.is_cancelled() {
                    *slot.lock() = Some((id, p, msg));
                    ctx.request_repaint();
                }
            }));
            if sent.is_err() {
                let err = "Preview worker is unavailable".to_owned();
                self.cached_error = Some((path.to_path_buf(), err.clone()));
                return Some(Err(err));
            }
        }
        None
    }
}

struct AsyncSlot<T: Clone + Send + 'static> {
    generation: u64,
    requested: Option<PathBuf>,
    cancel: CancelToken,
    slot: Arc<Mutex<Option<(u64, PathBuf, Result<T, String>)>>>,
}

impl<T: Clone + Send + 'static> Default for AsyncSlot<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            requested: None,
            cancel: CancelToken::new(),
            slot: Arc::new(Mutex::new(None)),
        }
    }
}

impl<T: Clone + Send + 'static> AsyncSlot<T> {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.cancel();
        self.requested = None;
        *self.slot.lock() = None;
    }

    fn get_or_spawn(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        allow_spawn: bool,
        work: impl FnOnce(PathBuf, CancelToken) -> Result<T, String> + Send + 'static,
    ) -> Option<Result<T, String>> {
        if let Some((id, p, r)) = &*self.slot.lock()
            && *id == self.generation
            && p == path
        {
            return Some(r.clone());
        }
        if !allow_spawn {
            return None;
        }
        if self.requested.as_deref() != Some(path) {
            self.generation = self.generation.wrapping_add(1);
            let id = self.generation;
            self.cancel.cancel();
            self.cancel = CancelToken::new();
            self.requested = Some(path.to_path_buf());
            let cancel = self.cancel.clone();
            let slot = self.slot.clone();
            let p = path.to_path_buf();
            let ctx = ctx.clone();
            let sent = quicklook_probe_worker().send(Box::new(move || {
                if cancel.is_cancelled() {
                    return;
                }
                let r = work(p.clone(), cancel.clone());
                if !cancel.is_cancelled() {
                    *slot.lock() = Some((id, p, r));
                    ctx.request_repaint();
                }
            }));
            if sent.is_err() {
                let err = Err("Preview worker is unavailable".to_owned());
                *self.slot.lock() = Some((id, path.to_path_buf(), err.clone()));
                return Some(err);
            }
        }
        None
    }
}

#[derive(Clone)]
struct FolderPreview {
    total_items: usize,
    sample: Vec<(String, bool, u64)>,
}

fn read_folder_sample(dir: &Path, cancel: &CancelToken) -> Result<FolderPreview, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled".into());
    }
    check_background_access(dir, "folder")?;
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut total = 0usize;
    let mut items = Vec::new();
    for entry in rd.take(5000).flatten() {
        if cancel.is_cancelled() {
            return Err("Cancelled".into());
        }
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

fn read_archive_index(path: &Path, cancel: &CancelToken) -> Result<Arc<ArchiveIndex>, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled".into());
    }
    check_background_access(path, "archive")?;
    let stamp = forge_core::archive::archive_stamp(path).map_err(|e| e.to_string())?;
    let progress = Progress::default();
    let ctx = JobCtx::new(cancel, &progress);
    forge_core::archive::index_cached_stamped(path, stamp, None, Some(&ctx))
        .map_err(|e| e.to_string())
}

/// Floating Spacebar Quick Look state.
#[derive(Default)]
pub struct QuickLook {
    pub open: bool,
    pub path: Option<PathBuf>,
    image: ImageLoader,
    archive: AsyncSlot<Arc<ArchiveIndex>>,
    audio: AsyncSlot<VideoMetadata>,
    folder: AsyncSlot<FolderPreview>,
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
        self.archive.clear();
        self.audio.clear();
        self.folder.clear();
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
        let input_blocked =
            app.viewer.is_some() || app.palette.is_some() || crate::actions::modal_open(app);

        // Keep Quick Look synced with the focused pane's cursor entry; do not auto-close while
        // another modal, palette, or viewer is on top.
        let entry = app.pane().cursor_entry().cloned();
        let Some(entry) = entry else {
            if !input_blocked {
                app.quicklook.close();
            }
            return;
        };
        app.quicklook.path = Some(entry.path.clone());

        let pos = app.pane().cursor.unwrap_or(0);
        let total = app.pane().visible.len().max(1);

        // Consume Quick Look keyboard controls only when no modal, viewer, or palette is on top.
        let (dismiss, prev, next, open_it, rate_cmd) = if input_blocked {
            (false, false, false, false, None)
        } else {
            ctx.input_mut(|i| {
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
            })
        };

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
                if input_blocked {
                    ui.disable();
                }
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
                                if icons::button(ui, Icon::Close, "Close Quick Look", false, true)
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
                                if icons::button(
                                    ui,
                                    Icon::ChevronRight,
                                    "Next item",
                                    false,
                                    pos + 1 < total,
                                )
                                .on_hover_text("Next item (Right)")
                                .clicked()
                                {
                                    step_delta = 1;
                                }
                                if icons::button(
                                    ui,
                                    Icon::ChevronLeft,
                                    "Previous item",
                                    false,
                                    pos > 0,
                                )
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
                ui.painter().hline(
                    hr.x_range(),
                    hr.center().y,
                    Stroke::new(1.0, palette.card_border),
                );

                // Main content body.
                let body_h = (panel_h - 44.0 - 38.0 - 2.0).max(160.0);
                Frame::new()
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 32.0);
                        ui.set_height(body_h - 32.0);
                        render_body(
                            app,
                            ui,
                            &entry,
                            panel_w - 32.0,
                            body_h - 32.0,
                            !input_blocked,
                        );
                    });

                // Crisp footer hairline.
                let (fr, _) = ui.allocate_exact_size(vec2(panel_w, 1.0), Sense::hover());
                ui.painter().hline(
                    fr.x_range(),
                    fr.center().y,
                    Stroke::new(1.0, palette.card_border),
                );

                // Footer bar (36px): proportional prose + mono figures & keycaps.
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.set_height(20.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(footer_summary_job(&entry, palette.text_muted));

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new("Close").small().color(palette.text_muted));
                                theme::keycap(ui, "Space");
                                ui.add_space(6.0);
                                ui.label(RichText::new("Open").small().color(palette.text_muted));
                                theme::keycap(ui, "Enter");
                                ui.add_space(6.0);
                                ui.label(RichText::new("Cycle").small().color(palette.text_muted));
                                theme::keycap(ui, "→");
                                theme::keycap(ui, "←");
                            });
                        });
                    });
            });

        if (!input_blocked && modal.should_close()) || close_clicked {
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

/// Builds a mixed Proportional (prose) + Monospace (sizes/dates) summary line for the footer.
fn footer_summary_job(entry: &FileEntry, color: Color32) -> LayoutJob {
    let prop = TextFormat::simple(FontId::proportional(11.5), color);
    let mono = TextFormat::simple(FontId::monospace(11.5), color);
    let mut job = LayoutJob::default();
    job.append(&views::type_label(entry), 0.0, prop.clone());
    if entry.kind == EntryKind::File {
        job.append("  ·  ", 0.0, prop.clone());
        job.append(&format_size(entry.size), 0.0, mono.clone());
    }
    let mtime = views::format_time(entry.modified);
    if !mtime.is_empty() {
        job.append("  ·  ", 0.0, prop);
        job.append(&mtime, 0.0, mono);
    }
    job
}

/// Middle-elides a long filesystem path to at most `max_chars` so metadata tables stay crisp.
pub(crate) fn elide_path_middle(path: &str, max_chars: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max_chars || max_chars < 12 {
        return path.to_owned();
    }
    let tail_len = (max_chars * 3 / 5).max(8);
    let head_len = max_chars.saturating_sub(tail_len + 1).max(3);
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head}…{tail}")
}

/// A single key/value row in the unified Quick Look metadata rail.
struct MetaRow {
    key: String,
    value: String,
    mono: bool,
    tooltip: Option<String>,
}

fn push_file_meta_rows(rows: &mut Vec<MetaRow>, e: &FileEntry) {
    rows.push(MetaRow {
        key: "Type".into(),
        value: views::type_label(e),
        mono: false,
        tooltip: None,
    });
    if e.kind == EntryKind::File {
        rows.push(MetaRow {
            key: "Size".into(),
            value: format_size(e.size),
            mono: true,
            tooltip: Some(format!("{} bytes", e.size)),
        });
    }
    let modified = views::format_time(e.modified);
    if !modified.is_empty() {
        rows.push(MetaRow {
            key: "Modified".into(),
            value: modified,
            mono: true,
            tooltip: None,
        });
    }
    let created = views::format_time(e.created);
    if !created.is_empty() {
        rows.push(MetaRow {
            key: "Created".into(),
            value: created,
            mono: true,
            tooltip: None,
        });
    }
    let mut attrs = Vec::new();
    if e.readonly {
        attrs.push("Read-only");
    }
    if e.hidden {
        attrs.push("Hidden");
    }
    if e.system {
        attrs.push("System");
    }
    if e.kind == EntryKind::Link {
        attrs.push("Link");
    }
    if !attrs.is_empty() {
        rows.push(MetaRow {
            key: "Attributes".into(),
            value: attrs.join(", "),
            mono: false,
            tooltip: None,
        });
    }
    if let Some(parent) = e.path.parent() {
        let full = parent.display().to_string();
        let short = elide_path_middle(&full, 30);
        let tip = (short != full).then_some(full);
        rows.push(MetaRow {
            key: "Location".into(),
            value: short,
            mono: true,
            tooltip: tip,
        });
    }
}

fn push_image_meta_rows(rows: &mut Vec<MetaRow>, m: &forge_media::ImageMetadata) {
    if let Some((w, h)) = m.display_dimensions() {
        rows.push(MetaRow {
            key: "Dimensions".into(),
            value: format!("{w} × {h} ({:.1} MP)", (w as f64 * h as f64) / 1e6),
            mono: true,
            tooltip: None,
        });
    }
    let camera = match (&m.make, &m.model) {
        (Some(mk), Some(md)) if md.starts_with(mk.as_str()) => Some(md.clone()),
        (Some(mk), Some(md)) => Some(format!("{mk} {md}")),
        (a, b) => a.clone().or(b.clone()),
    };
    if let Some(c) = camera {
        rows.push(MetaRow {
            key: "Camera".into(),
            value: c,
            mono: false,
            tooltip: None,
        });
    }
    if let Some(lens) = &m.lens {
        rows.push(MetaRow {
            key: "Lens".into(),
            value: lens.clone(),
            mono: false,
            tooltip: None,
        });
    }
    if let Some(f) = m.focal_length_mm {
        let val = match m.focal_length_35mm {
            Some(e) if e as f64 != f.round() => format!("{f:.0} mm ({e} mm eq.)"),
            _ => format!("{f:.0} mm"),
        };
        rows.push(MetaRow {
            key: "Focal length".into(),
            value: val,
            mono: true,
            tooltip: None,
        });
    }
    if let Some(a) = m.aperture {
        rows.push(MetaRow {
            key: "Aperture".into(),
            value: format!("f/{a:.1}"),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(s) = &m.shutter {
        rows.push(MetaRow {
            key: "Shutter".into(),
            value: format!("{s} s"),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(iso) = m.iso {
        rows.push(MetaRow {
            key: "ISO".into(),
            value: iso.to_string(),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(cs) = &m.color_space {
        rows.push(MetaRow {
            key: "Color space".into(),
            value: cs.clone(),
            mono: false,
            tooltip: None,
        });
    }
    if let Some(bits) = m.bit_depth {
        rows.push(MetaRow {
            key: "Bit depth".into(),
            value: format!("{bits}-bit"),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(taken) = &m.date_taken {
        rows.push(MetaRow {
            key: "Taken".into(),
            value: taken.clone(),
            mono: true,
            tooltip: None,
        });
    }
}

fn push_video_meta_rows(rows: &mut Vec<MetaRow>, m: &VideoMetadata) {
    if let Some(d) = m.duration_s {
        rows.push(MetaRow {
            key: "Duration".into(),
            value: media_meta::format_duration(d),
            mono: true,
            tooltip: None,
        });
    }
    if let (Some(w), Some(h)) = (m.width, m.height) {
        rows.push(MetaRow {
            key: "Resolution".into(),
            value: format!("{w} × {h}"),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(fps) = m.fps {
        rows.push(MetaRow {
            key: "Frame rate".into(),
            value: format!("{fps:.2} fps"),
            mono: true,
            tooltip: None,
        });
    }
    if let Some(c) = &m.codec {
        rows.push(MetaRow {
            key: "Codec".into(),
            value: c.clone(),
            mono: false,
            tooltip: None,
        });
    }
    if let Some(b) = m.bitrate {
        rows.push(MetaRow {
            key: "Bitrate".into(),
            value: format!("{:.1} Mb/s", b as f64 / 1e6),
            mono: true,
            tooltip: None,
        });
    }
    for (i, a) in m.audio.iter().enumerate() {
        rows.push(MetaRow {
            key: format!("Audio {}", i + 1),
            value: format!(
                "{} {}ch {} Hz",
                a.codec.clone().unwrap_or_default(),
                a.channels.unwrap_or(0),
                a.sample_rate.unwrap_or(0)
            ),
            mono: true,
            tooltip: None,
        });
    }
}

/// Renders one unified full-width 2-column metadata table with clean alternating stripes
/// and zero floating narrow bars.
fn render_unified_meta(ui: &mut Ui, width: f32, rows: &[MetaRow]) {
    let palette = theme::palette(ui.ctx());
    let inner_w = (width - 16.0).max(160.0);
    let key_w = 76.0;
    let gap = 12.0;
    let val_w = (inner_w - key_w - gap).max(72.0);
    ui.spacing_mut().item_spacing.y = 4.0;

    for (idx, row) in rows.iter().enumerate() {
        let fill = if idx % 2 == 1 {
            palette.stripe
        } else {
            Color32::TRANSPARENT
        };
        let resp = Frame::new()
            .fill(fill)
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        vec2(key_w, 16.0),
                        Layout::left_to_right(Align::Min),
                        |ui| {
                            ui.set_min_width(key_w);
                            ui.set_max_width(key_w);
                            ui.label(
                                RichText::new(&row.key)
                                    .size(11.5)
                                    .color(palette.text_muted),
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(val_w, 16.0),
                        Layout::left_to_right(Align::Min),
                        |ui| {
                            ui.set_min_width(val_w);
                            ui.set_max_width(val_w);
                            let rt = if row.mono {
                                RichText::new(&row.value)
                                    .monospace()
                                    .size(12.0)
                                    .color(palette.text)
                            } else {
                                RichText::new(&row.value).size(12.0).color(palette.text)
                            };
                            ui.add(egui::Label::new(rt).wrap());
                        },
                    );
                });
            })
            .response;
        if let Some(tip) = &row.tooltip {
            resp.on_hover_text(tip);
        }
    }
}

fn render_body(
    app: &mut ZxrawApp,
    ui: &mut Ui,
    entry: &FileEntry,
    w: f32,
    h: f32,
    allow_spawn: bool,
) {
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
        let sample = app.quicklook.folder.get_or_spawn(
            &entry.path,
            ui.ctx(),
            allow_spawn,
            |p, cancel| read_folder_sample(&p, &cancel),
        );
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            let left_w = 248.0;
            // Left column: folder icon + unified metadata.
            ui.vertical(|ui| {
                ui.set_width(left_w);
                let (r, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
                ui.painter()
                    .rect_filled(r, CornerRadius::same(8), palette.sunken);
                ui.painter().rect_stroke(
                    r,
                    CornerRadius::same(8),
                    Stroke::new(1.0, palette.card_border),
                    egui::StrokeKind::Inside,
                );
                icons::paint(
                    ui.painter(),
                    r.center(),
                    34.0,
                    Icon::Folder,
                    icons::color_for_entry(ui.ctx(), entry),
                );
                ui.add_space(12.0);
                let mut rows = Vec::new();
                if let Some(Ok(ref fp)) = sample {
                    rows.push(MetaRow {
                        key: "Items".into(),
                        value: fp.total_items.to_string(),
                        mono: true,
                        tooltip: None,
                    });
                }
                if let FolderSize::Known(t) = folder_size {
                    rows.push(MetaRow {
                        key: "Size".into(),
                        value: format_size(t.bytes),
                        mono: true,
                        tooltip: None,
                    });
                }
                push_file_meta_rows(&mut rows, entry);
                render_unified_meta(ui, left_w, &rows);
            });
            // Right column: immediate child list.
            Frame::new()
                .fill(palette.sunken)
                .stroke(Stroke::new(1.0, palette.card_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    let list_w = (w - left_w - 32.0).max(180.0);
                    ui.set_width(list_w);
                    ui.set_height((h - 16.0).max(120.0));
                    match sample {
                        Some(Ok(fp)) if fp.sample.is_empty() => {
                            ui.label(
                                RichText::new("This folder is empty").color(palette.text_muted),
                            );
                        }
                        Some(Ok(fp)) => {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                for (idx, (name, is_dir, size)) in fp.sample.iter().enumerate() {
                                    draw_listing_row(
                                        ui,
                                        list_w - 8.0,
                                        idx,
                                        if *is_dir { Icon::Folder } else { Icon::File },
                                        name,
                                        (!*is_dir).then(|| format_size(*size)),
                                        false,
                                    );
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
                            ui.label(RichText::new(e).color(palette.text_muted));
                        }
                        None => {
                            ui.label(RichText::new("Reading folder…").color(palette.text_muted));
                        }
                    }
                });
        });
        return;
    }

    // 3. Images & RAWs: instant cached thumbnail + async screen-res upgrade + unified EXIF rail.
    if matches!(entry.media_kind(), MediaKind::Image | MediaKind::Raw) {
        let meta_w = 248.0;
        let canvas_w = (w - meta_w - 16.0).max(220.0);
        let ffmpeg_dir = app.settings.ffmpeg_dir.clone();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            // Image canvas (`8px` radius matching `14px` outer modal with `16px` padding).
            let (canvas_rect, _) = ui.allocate_exact_size(vec2(canvas_w, h), Sense::hover());
            ui.painter()
                .rect_filled(canvas_rect, CornerRadius::same(8), palette.sunken);
            ui.painter().rect_stroke(
                canvas_rect,
                CornerRadius::same(8),
                Stroke::new(1.0, palette.card_border),
                egui::StrokeKind::Inside,
            );
            let inner = canvas_rect.shrink(8.0);
            let hi_res =
                app.quicklook
                    .image
                    .get(&entry.path, ffmpeg_dir.as_deref(), ui.ctx(), allow_spawn);
            let mut drew = false;
            if let Some(Ok((ref tex, _nat))) = hi_res {
                paint_fitted_texture(ui.painter(), inner, tex);
                drew = true;
            } else if allow_spawn
                && let Some(thumb) = app.ops.thumbs.thumb(ui, entry, 512)
            {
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

            // Unified right metadata rail.
            ui.vertical(|ui| {
                ui.set_width(meta_w);
                egui::ScrollArea::vertical().max_height(h).show(ui, |ui| {
                    let mut rows = Vec::new();
                    if allow_spawn {
                        match app.ops.meta.get(entry, ui.ctx()) {
                            Some(Ok(MediaMeta::Image(m))) => push_image_meta_rows(&mut rows, &m),
                            Some(Err(e)) => {
                                ui.label(RichText::new(e).small().color(palette.text_muted));
                                ui.add_space(6.0);
                            }
                            _ => {}
                        }
                    }
                    push_file_meta_rows(&mut rows, entry);
                    render_unified_meta(ui, meta_w, &rows);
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
                .rect_filled(box_rect, CornerRadius::same(8), palette.sunken);
            ui.painter().rect_stroke(
                box_rect,
                CornerRadius::same(8),
                Stroke::new(1.0, palette.card_border),
                egui::StrokeKind::Inside,
            );
            if is_video {
                if allow_spawn && let Some(tex) = app.ops.thumbs.thumb(ui, entry, 640) {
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

            let meta_w = (w - media_w - 16.0).max(200.0);
            ui.vertical(|ui| {
                ui.set_width(meta_w);
                egui::ScrollArea::vertical().max_height(h).show(ui, |ui| {
                    let mut rows = Vec::new();
                    if is_video {
                        if allow_spawn {
                            match app.ops.meta.get(entry, ui.ctx()) {
                                Some(Ok(MediaMeta::Video(m))) => {
                                    push_video_meta_rows(&mut rows, &m)
                                }
                                Some(Err(e)) => {
                                    ui.label(RichText::new(e).small().color(palette.text_muted));
                                    ui.add_space(6.0);
                                }
                                None => {
                                    ui.label(
                                        RichText::new("Reading media metadata…")
                                            .small()
                                            .color(palette.text_muted),
                                    );
                                    ui.add_space(6.0);
                                }
                                _ => {}
                            }
                        }
                    } else {
                        let ff_dir = ffmpeg_dir.clone();
                        match app.quicklook.audio.get_or_spawn(
                            &entry.path,
                            ui.ctx(),
                            allow_spawn,
                            move |p, cancel| {
                                if cancel.is_cancelled() {
                                    return Err("Cancelled".into());
                                }
                                check_background_access(&p, "audio")?;
                                FfTools::discover_with(ff_dir.as_deref())
                                    .probe(&p)
                                    .map_err(|e| e.to_string())
                            },
                        ) {
                            Some(Ok(m)) => push_video_meta_rows(&mut rows, &m),
                            Some(Err(e)) => {
                                ui.label(RichText::new(e).small().color(palette.text_muted));
                                ui.add_space(6.0);
                            }
                            None => {
                                ui.label(
                                    RichText::new("Reading audio metadata…")
                                        .small()
                                        .color(palette.text_muted),
                                );
                                ui.add_space(6.0);
                            }
                        }
                    }
                    push_file_meta_rows(&mut rows, entry);
                    render_unified_meta(ui, meta_w, &rows);
                });
            });
        });
        return;
    }

    // 5. Archive contents preview.
    if entry.media_kind() == MediaKind::Archive || forge_core::archive::is_archive_name(&entry.path)
    {
        let listed = app.quicklook.archive.get_or_spawn(
            &entry.path,
            ui.ctx(),
            allow_spawn,
            |p, cancel| read_archive_index(&p, &cancel),
        );
        match listed {
            Some(Ok(index)) => {
                let listing = &index.listing;
                let total_uncomp: u64 = listing
                    .entries
                    .iter()
                    .fold(0u64, |a, e| a.saturating_add(e.size));
                let total_comp: u64 = listing
                    .entries
                    .iter()
                    .fold(0u64, |a, e| a.saturating_add(e.compressed_size));
                let prop = TextFormat::simple(FontId::proportional(11.5), palette.text_muted);
                let mono = TextFormat::simple(FontId::monospace(11.5), palette.text_muted);
                let mut sum_job = LayoutJob::default();
                sum_job.append(&listing.entries.len().to_string(), 0.0, mono.clone());
                sum_job.append(" entries  ·  ", 0.0, prop.clone());
                sum_job.append(&format_size(total_uncomp), 0.0, mono.clone());
                sum_job.append(" uncompressed  ·  ", 0.0, prop.clone());
                sum_job.append(&format_size(total_comp), 0.0, mono);
                sum_job.append(" compressed", 0.0, prop);
                ui.label(sum_job);

                ui.add_space(8.0);
                Frame::new()
                    .fill(palette.sunken)
                    .stroke(Stroke::new(1.0, palette.card_border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        let table_w = (w - 16.0).max(180.0);
                        ui.set_width(table_w);
                        ui.set_height((h - 44.0).max(120.0));
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (idx, item) in listing.entries.iter().take(200).enumerate() {
                                draw_listing_row(
                                    ui,
                                    table_w - 8.0,
                                    idx,
                                    if item.is_dir { Icon::Folder } else { Icon::File },
                                    &item.name,
                                    (!item.is_dir).then(|| format_size(item.size)),
                                    true,
                                );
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
                ui.label(
                    RichText::new(format!("Could not inspect archive: {e}"))
                        .color(palette.text_muted),
                );
                ui.add_space(12.0);
                let mut rows = Vec::new();
                push_file_meta_rows(&mut rows, entry);
                render_unified_meta(ui, 360.0, &rows);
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
                let text_res = if allow_spawn {
                    app.ops.text_preview.get(&entry.path, ui.ctx())
                } else {
                    None
                };
                match text_res {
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

    // 7. Generic binary / other files: clean icon card + unified metadata table.
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 20.0;
        let (r, _) = ui.allocate_exact_size(vec2(96.0, 96.0), Sense::hover());
        ui.painter()
            .rect_filled(r, CornerRadius::same(10), palette.sunken);
        ui.painter().rect_stroke(
            r,
            CornerRadius::same(10),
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
        let meta_w = (w - 120.0).clamp(240.0, 420.0);
        ui.vertical(|ui| {
            let mut rows = Vec::new();
            push_file_meta_rows(&mut rows, entry);
            render_unified_meta(ui, meta_w, &rows);
        });
    });
}

/// Full-width 28px striped + hoverable listing row for Quick Look archive & folder previews.
fn draw_listing_row(
    ui: &mut Ui,
    width: f32,
    idx: usize,
    icon: Icon,
    name: &str,
    size_text: Option<String>,
    mono_name: bool,
) {
    let palette = theme::palette(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(width.max(120.0), 28.0), Sense::hover());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), palette.hover);
    } else if idx % 2 == 1 {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(4),
            palette.stripe.gamma_multiply(0.55),
        );
    }
    let inner = rect.shrink2(vec2(8.0, 0.0));
    let icon_w = 16.0;
    let gap = 8.0;
    icons::paint(
        ui.painter(),
        pos2(inner.min.x + icon_w * 0.5, inner.center().y),
        14.0,
        icon,
        palette.text_muted,
    );
    // Measure and reserve the right-aligned size text first so long names truncate cleanly
    // instead of pushing size_text off the right edge.
    let size_galley = size_text.map(|sz| {
        ui.painter()
            .layout_no_wrap(sz, FontId::monospace(11.0), palette.text_muted)
    });
    let size_reserved = size_galley.as_ref().map_or(0.0, |g| g.size().x + gap);
    let name_min_x = inner.min.x + icon_w + gap;
    let name_max_x = (inner.max.x - size_reserved).max(name_min_x + 24.0);
    let name_rect = Rect::from_min_max(pos2(name_min_x, inner.min.y), pos2(name_max_x, inner.max.y));
    let mut name_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(name_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let label_rt = if mono_name {
        RichText::new(name).monospace().size(12.0).color(palette.text)
    } else {
        RichText::new(name).size(12.5).color(palette.text)
    };
    name_ui.add(egui::Label::new(label_rt).truncate());
    if let Some(galley) = size_galley {
        let pos = pos2(
            inner.max.x - galley.size().x,
            inner.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, palette.text_muted);
    }
}

fn paint_fitted_texture(painter: &egui::Painter, bounds: Rect, tex: &TextureHandle) {
    let sz = tex.size_vec2();
    if sz.x <= 0.0 || sz.y <= 0.0 {
        return;
    }
    let scale = (bounds.width() / sz.x).min(bounds.height() / sz.y).min(1.0);
    let r = Rect::from_center_size(bounds.center(), sz * scale);
    painter.add(
        egui::epaint::RectShape::filled(r, CornerRadius::same(4), Color32::WHITE).with_texture(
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

        // Toggle again dismisses cleanly and cancels all loader tokens.
        let img_cancel = ql.image.cancel.clone();
        let arc_cancel = ql.archive.cancel.clone();
        let aud_cancel = ql.audio.cancel.clone();
        let dir_cancel = ql.folder.cancel.clone();
        ql.toggle(&mut pane);
        assert!(!ql.open);
        assert_eq!(ql.path, None);
        assert!(img_cancel.is_cancelled());
        assert!(arc_cancel.is_cancelled());
        assert!(aud_cancel.is_cancelled());
        assert!(dir_cancel.is_cancelled());
    }

    #[test]
    fn read_folder_sample_respects_cancel_cloud_and_network_guards() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hi").unwrap();

        // Cancelled token returns immediately.
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(read_folder_sample(dir.path(), &cancel).is_err());

        // Online-only folder is refused.
        forge_core::cloud::simulate_online_only(dir.path());
        let ok_cancel = CancelToken::new();
        assert!(read_folder_sample(dir.path(), &ok_cancel).is_err());
        forge_core::cloud::clear_simulated_online_only(dir.path());

        // Real local folder succeeds.
        let sample = read_folder_sample(dir.path(), &ok_cancel).unwrap();
        assert_eq!(sample.total_items, 1);

        // UNC network path is refused without touching the network.
        let net = Path::new(r"\\192.0.2.1\share");
        if forge_core::netpath::is_network_path(net) {
            assert!(read_folder_sample(net, &ok_cancel).is_err());
        }
    }

    #[test]
    fn stale_generation_slot_result_is_ignored() {
        let mut slot: AsyncSlot<String> = AsyncSlot::default();
        let path = PathBuf::from("/tmp/x.txt");
        // Write a stale result for generation 0, then bump generation via clear().
        *slot.slot.lock() = Some((0, path.clone(), Ok("stale".into())));
        slot.clear();
        assert!(slot.slot.lock().is_none());
        assert!(slot.generation > 0);
        // Even if a stale worker writes back with generation 0 after clear(), it does not match.
        *slot.slot.lock() = Some((0, path.clone(), Ok("stale".into())));
        slot.requested = Some(path.clone());
        let ctx = egui::Context::default();
        assert!(
            slot.get_or_spawn(&path, &ctx, true, |_, _| Ok("fresh".into()))
                .is_none()
        );
    }

    #[test]
    fn blocked_input_does_not_spawn_background_work() {
        let mut slot: AsyncSlot<String> = AsyncSlot::default();
        let path = PathBuf::from("/tmp/blocked.txt");
        let ctx = egui::Context::default();
        let gen_before = slot.generation;
        assert!(
            slot.get_or_spawn(&path, &ctx, false, |_, _| Ok("should-not-run".into()))
                .is_none()
        );
        assert_eq!(slot.generation, gen_before);
        assert!(slot.requested.is_none());
    }

    #[test]
    fn background_access_and_cancellable_archive_guards() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("sample.zip");
        std::fs::write(&fake, b"not-a-zip").unwrap();

        // Cloud online-only file is rejected uniformly for file/audio/archive.
        forge_core::cloud::simulate_online_only(&fake);
        assert!(check_background_access(&fake, "file").is_err());
        assert!(check_background_access(&fake, "audio").is_err());
        assert!(read_archive_index(&fake, &CancelToken::new()).is_err());
        forge_core::cloud::clear_simulated_online_only(&fake);

        // Pre-cancelled token exits read_archive_index immediately.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(read_archive_index(&fake, &cancelled).is_err());

        // UNC network path is rejected without touching the network.
        let net = Path::new(r"\\192.0.2.1\share\demo.zip");
        if forge_core::netpath::is_network_path(net) {
            assert!(check_background_access(net, "file").is_err());
            assert!(read_archive_index(net, &CancelToken::new()).is_err());
        }
    }

    #[test]
    fn number_lines_and_elide_path_middle() {
        assert_eq!(number_lines("alpha\nbeta", 10), "   1  alpha\n   2  beta\n");
        let short = elide_path_middle("/home/zuhu/Pictures", 40);
        assert_eq!(short, "/home/zuhu/Pictures");
        let long = elide_path_middle(
            "/home/zuhu/.t3/userdata/providers/antigravity/scratch/fixture",
            30,
        );
        assert!(long.contains('…'));
        assert!(long.ends_with("fixture"));
        assert!(long.chars().count() <= 30);
    }
}
