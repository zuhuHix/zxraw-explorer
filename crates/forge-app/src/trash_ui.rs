//! First-class Linux Trash browser: lists freedesktop Trash entries with original path and
//! deletion date, restores items safely (`RENAME_NOREPLACE`, parent dir creation, conflict
//! handling), deletes individual trashed items, and empties Trash behind an explicit
//! confirmation dialog.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Align, CornerRadius, Frame, Key, Layout, Margin, RichText, Stroke, Ui};
use forge_core::model::format_size;
use forge_win::recycle::{RestoreOutcome, TrashEntry, TrashSummary};
use parking_lot::Mutex;

use crate::app::ZxrawApp;
use crate::theme;

enum TrashJobResult {
    Listed(Result<Vec<TrashEntry>, String>),
    Restored {
        entry: TrashEntry,
        outcome: Result<RestoreOutcome, String>,
    },
    RestoredBatch {
        restored: Vec<PathBuf>,
        conflicts: Vec<(TrashEntry, PathBuf)>,
        errors: Vec<String>,
    },
    DeletedOne {
        name: String,
        result: Result<(), String>,
    },
    Emptied {
        done: usize,
        failed: Vec<String>,
    },
}

/// Trash browser state, owned by `SidebarState`.
pub struct TrashState {
    pub open: bool,
    /// Shared lightweight summary updated off the UI thread for the sidebar badge.
    pub summary: Arc<Mutex<TrashSummary>>,
    entries: Vec<TrashEntry>,
    loading: bool,
    busy: bool,
    filter: String,
    selected: HashSet<PathBuf>,
    confirm_empty: bool,
    confirm_delete: Option<TrashEntry>,
    conflict: Option<(TrashEntry, PathBuf)>,
    tx: Sender<TrashJobResult>,
    rx: Receiver<TrashJobResult>,
    ctx: egui::Context,
}

impl TrashState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let summary = Arc::new(Mutex::new(TrashSummary::default()));
        Self {
            open: false,
            summary,
            entries: Vec::new(),
            loading: false,
            busy: false,
            filter: String::new(),
            selected: HashSet::new(),
            confirm_empty: false,
            confirm_delete: None,
            conflict: None,
            tx,
            rx,
            ctx,
        }
    }

    /// Latest known Trash item count and byte total (never blocks).
    pub fn summary(&self) -> TrashSummary {
        *self.summary.lock()
    }

    /// Opens the Trash browser window and refreshes its contents off-thread.
    pub fn open_window(&mut self) {
        self.open = true;
        self.refresh();
    }

    /// Opens the explicit Empty Trash confirmation dialog.
    pub fn request_empty_confirm(&mut self) {
        self.open = true;
        self.confirm_empty = true;
        if self.entries.is_empty() && !self.loading {
            self.refresh();
        }
    }

    /// Refreshes the list of trashed items on a background thread.
    pub fn refresh(&mut self) {
        if self.loading {
            return;
        }
        self.loading = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let summary = Arc::clone(&self.summary);
        let _ = std::thread::Builder::new()
            .name("trash-list".into())
            .spawn(move || {
                let res = forge_win::recycle::list_trash_entries().map_err(|e| e.to_string());
                if let Ok(ref list) = res {
                    *summary.lock() = TrashSummary {
                        count: list.len(),
                        total_bytes: list.iter().map(|e| e.size_bytes).sum(),
                    };
                }
                let _ = tx.send(TrashJobResult::Listed(res));
                ctx.request_repaint();
            });
    }

    fn start_restore(&mut self, entry: TrashEntry, custom_dest: Option<PathBuf>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new()
            .name("trash-restore".into())
            .spawn(move || {
                let outcome = match custom_dest {
                    Some(dest) => forge_win::recycle::restore_trash_entry_to(&entry, &dest),
                    None => forge_win::recycle::restore_trash_entry(&entry),
                }
                .map_err(|e| e.to_string());
                let _ = tx.send(TrashJobResult::Restored { entry, outcome });
                ctx.request_repaint();
            });
    }

    fn start_restore_batch(&mut self, entries: Vec<TrashEntry>) {
        if self.busy || entries.is_empty() {
            return;
        }
        if entries.len() == 1 {
            let entry = entries.into_iter().next().unwrap();
            self.start_restore(entry, None);
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new()
            .name("trash-restore-batch".into())
            .spawn(move || {
                let mut restored = Vec::new();
                let mut conflicts = Vec::new();
                let mut errors = Vec::new();
                for entry in entries {
                    match forge_win::recycle::restore_trash_entry(&entry) {
                        Ok(RestoreOutcome::Restored(dest)) => restored.push(dest),
                        Ok(RestoreOutcome::Conflict(dest)) => conflicts.push((entry, dest)),
                        Err(e) => errors.push(format!("{}: {e}", entry.name)),
                    }
                }
                let _ = tx.send(TrashJobResult::RestoredBatch {
                    restored,
                    conflicts,
                    errors,
                });
                ctx.request_repaint();
            });
    }

    fn start_delete_one(&mut self, entry: TrashEntry) {
        if self.busy {
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new()
            .name("trash-delete-one".into())
            .spawn(move || {
                let name = entry.name.clone();
                let result = forge_win::recycle::delete_trash_entry_permanently(&entry)
                    .map_err(|e| e.to_string());
                let _ = tx.send(TrashJobResult::DeletedOne { name, result });
                ctx.request_repaint();
            });
    }

    fn start_empty(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new()
            .name("trash-empty".into())
            .spawn(move || {
                let msg = match forge_win::recycle::empty_trash() {
                    Ok(report) => TrashJobResult::Emptied {
                        done: report.done.len(),
                        failed: report
                            .failed
                            .into_iter()
                            .map(|(p, why)| format!("{}: {why}", p.display()))
                            .collect(),
                    },
                    Err(e) => TrashJobResult::Emptied {
                        done: 0,
                        failed: vec![e.to_string()],
                    },
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
    }
}

/// Builds a non-conflicting sibling path like `photo (restored).jpg` or `photo (restored 2).jpg`.
pub fn alternate_restore_path(original: &Path) -> PathBuf {
    let parent = original.parent().unwrap_or_else(|| Path::new("/"));
    let fname = original
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restored".into());
    let (stem, ext) = match fname.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (fname.as_str(), None),
    };
    for n in 1..10_000u32 {
        let candidate_name = match (n, ext) {
            (1, Some(e)) => format!("{stem} (restored).{e}"),
            (1, None) => format!("{stem} (restored)"),
            (n, Some(e)) => format!("{stem} (restored {n}).{e}"),
            (n, None) => format!("{stem} (restored {n})"),
        };
        let candidate = parent.join(candidate_name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("{fname}.restored"))
}

/// Formats a freedesktop `.trashinfo` timestamp `2026-12-28T14:22:10` for display.
pub fn format_deletion_date(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return "—".into();
    };
    if let Some((date, time)) = s.split_once('T') {
        let short_time = time.get(..5).unwrap_or(time);
        format!("{date} {short_time}")
    } else {
        s.to_string()
    }
}

/// Drains finished background Trash operations and updates the app state.
pub fn tick(app: &mut ZxrawApp) {
    let mut needs_refresh = false;
    let mut refresh_dirs: Vec<PathBuf> = Vec::new();
    let mut toasts: Vec<(String, bool)> = Vec::new();

    while let Ok(msg) = app.sidebar.trash.rx.try_recv() {
        match msg {
            TrashJobResult::Listed(Ok(list)) => {
                app.sidebar.trash.loading = false;
                let valid: HashSet<PathBuf> =
                    list.iter().map(|e| e.trashed_path.clone()).collect();
                app.sidebar.trash.selected.retain(|p| valid.contains(p));
                app.sidebar.trash.entries = list;
            }
            TrashJobResult::Listed(Err(err)) => {
                app.sidebar.trash.loading = false;
                toasts.push((format!("Could not read Trash: {err}"), true));
            }
            TrashJobResult::Restored { entry, outcome } => {
                app.sidebar.trash.busy = false;
                match outcome {
                    Ok(RestoreOutcome::Restored(dest)) => {
                        toasts.push((format!("Restored {} to {}", entry.name, dest.display()), false));
                        if let Some(parent) = dest.parent() {
                            refresh_dirs.push(parent.to_path_buf());
                        }
                        needs_refresh = true;
                    }
                    Ok(RestoreOutcome::Conflict(dest)) => {
                        app.sidebar.trash.conflict = Some((entry, dest));
                    }
                    Err(err) => {
                        toasts.push((format!("Could not restore {}: {err}", entry.name), true));
                    }
                }
            }
            TrashJobResult::RestoredBatch {
                restored,
                conflicts,
                errors,
            } => {
                app.sidebar.trash.busy = false;
                for dest in &restored {
                    if let Some(parent) = dest.parent() {
                        refresh_dirs.push(parent.to_path_buf());
                    }
                }
                if !restored.is_empty() {
                    let n = restored.len();
                    toasts.push((
                        format!("Restored {n} {}", if n == 1 { "item" } else { "items" }),
                        false,
                    ));
                }
                if !errors.is_empty() {
                    toasts.push((
                        format!(
                            "Could not restore {} item(s): {}",
                            errors.len(),
                            errors[0]
                        ),
                        true,
                    ));
                }
                if let Some((first_entry, first_dest)) = conflicts.first().cloned() {
                    if conflicts.len() > 1 {
                        toasts.push((
                            format!(
                                "{} items already exist at their original locations",
                                conflicts.len()
                            ),
                            true,
                        ));
                    }
                    app.sidebar.trash.conflict = Some((first_entry, first_dest));
                }
                needs_refresh = true;
            }
            TrashJobResult::DeletedOne { name, result } => {
                app.sidebar.trash.busy = false;
                match result {
                    Ok(()) => {
                        toasts.push((format!("Permanently deleted {name}"), false));
                        needs_refresh = true;
                    }
                    Err(err) => {
                        toasts.push((format!("Could not delete {name}: {err}"), true));
                    }
                }
            }
            TrashJobResult::Emptied { done, failed } => {
                app.sidebar.trash.busy = false;
                if failed.is_empty() {
                    if done == 0 {
                        toasts.push(("Trash is already empty".into(), false));
                    } else {
                        toasts.push((
                            format!(
                                "Emptied Trash ({done} {})",
                                if done == 1 { "item" } else { "items" }
                            ),
                            false,
                        ));
                    }
                } else {
                    toasts.push((
                        format!(
                            "Emptied {done} item(s), {} failed: {}",
                            failed.len(),
                            failed[0]
                        ),
                        true,
                    ));
                }
                needs_refresh = true;
            }
        }
    }

    if needs_refresh {
        app.sidebar.trash.refresh();
    }
    for dir in refresh_dirs {
        app.refresh_all_showing(&dir);
    }
    for (msg, is_err) in toasts {
        if is_err {
            app.toast_err(msg);
        } else {
            app.toast(msg);
        }
    }
}

/// Draws the Trash browser window and its confirmation / conflict modals.
pub fn window(app: &mut ZxrawApp, ctx: &egui::Context) {
    tick(app);
    if !app.sidebar.trash.open {
        return;
    }

    let mut open = app.sidebar.trash.open;
    let mut action_restore: Option<TrashEntry> = None;
    let mut action_restore_selected = false;
    let mut action_delete_confirm: Option<TrashEntry> = None;
    let mut action_refresh = false;
    let mut action_open_raw = false;
    let mut action_empty_confirm = false;

    egui::Window::new("Trash")
        .id(egui::Id::new("linux-trash-window"))
        .open(&mut open)
        .default_size(egui::vec2(780.0, 480.0))
        .resizable(true)
        .show(ctx, |ui| {
            let count = app.sidebar.trash.entries.len();
            let total_bytes: u64 = app.sidebar.trash.entries.iter().map(|e| e.size_bytes).sum();
            let busy = app.sidebar.trash.busy || app.sidebar.trash.loading;

            ui.horizontal(|ui| {
                let status = if app.sidebar.trash.loading {
                    "Loading Trash…".to_string()
                } else if count == 0 {
                    "Trash is empty".to_string()
                } else {
                    format!(
                        "{count} {} ({})",
                        if count == 1 { "item" } else { "items" },
                        format_size(total_bytes)
                    )
                };
                ui.label(RichText::new(status).strong());

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_empty = count > 0 && !busy;
                    if ui
                        .add_enabled(
                            can_empty,
                            egui::Button::new(
                                RichText::new("Empty Trash…").color(if can_empty {
                                    ui.visuals().error_fg_color
                                } else {
                                    theme::muted(ui)
                                }),
                            ),
                        )
                        .clicked()
                    {
                        action_empty_confirm = true;
                    }
                    if ui
                        .add_enabled(!busy, egui::Button::new("Refresh"))
                        .clicked()
                    {
                        action_refresh = true;
                    }
                    if forge_win::recycle::trash_files_dir().is_some()
                        && ui
                            .button("Open folder")
                            .on_hover_text("Browse the raw ~/.local/share/Trash/files directory")
                            .clicked()
                    {
                        action_open_raw = true;
                    }
                    if !app.sidebar.trash.selected.is_empty()
                        && ui
                            .add_enabled(!busy, egui::Button::new("Restore selected"))
                            .clicked()
                    {
                        action_restore_selected = true;
                    }
                });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Filter:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.sidebar.trash.filter)
                        .hint_text("Search by name or original path…")
                        .desired_width(280.0),
                );
                if !app.sidebar.trash.filter.is_empty() && ui.button("✕").clicked() {
                    app.sidebar.trash.filter.clear();
                }
            });

            ui.separator();

            let needle = app.sidebar.trash.filter.trim().to_ascii_lowercase();
            let visible: Vec<TrashEntry> = app
                .sidebar
                .trash
                .entries
                .iter()
                .filter(|e| {
                    needle.is_empty()
                        || e.name.to_ascii_lowercase().contains(&needle)
                        || e.original_path
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .contains(&needle)
                })
                .cloned()
                .collect();

            if visible.is_empty() {
                ui.add_space(24.0);
                let msg = if count == 0 {
                    "No items in Trash."
                } else {
                    "No trashed items match this filter."
                };
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new(msg).color(theme::muted(ui)));
                });
                return;
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("trash-entries-grid")
                        .num_columns(5)
                        .striped(true)
                        .spacing([12.0, 6.0])
                        .min_col_width(60.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new("Name").strong().small());
                            ui.label(RichText::new("Original Location").strong().small());
                            ui.label(RichText::new("Deleted").strong().small());
                            ui.label(RichText::new("Size").strong().small());
                            ui.label(RichText::new("Actions").strong().small());
                            ui.end_row();

                            for entry in &visible {
                                let is_sel = app
                                    .sidebar
                                    .trash
                                    .selected
                                    .contains(&entry.trashed_path);
                                let icon = if entry.is_dir { "📁" } else { "📄" };
                                if ui
                                    .selectable_label(is_sel, format!("{icon}  {}", entry.name))
                                    .clicked()
                                {
                                    if is_sel {
                                        app.sidebar.trash.selected.remove(&entry.trashed_path);
                                    } else {
                                        app.sidebar
                                            .trash
                                            .selected
                                            .insert(entry.trashed_path.clone());
                                    }
                                }

                                let orig_parent = entry
                                    .original_path
                                    .parent()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| entry.original_path.display().to_string());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(orig_parent).small().color(theme::muted(ui)),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(entry.original_path.display().to_string());

                                ui.label(
                                    RichText::new(format_deletion_date(
                                        entry.deletion_date.as_deref(),
                                    ))
                                    .small()
                                    .color(theme::muted(ui)),
                                );

                                let size_text = if entry.is_dir && entry.size_bytes == 0 {
                                    "Folder".into()
                                } else {
                                    format_size(entry.size_bytes)
                                };
                                ui.label(RichText::new(size_text).small());

                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled(!busy, egui::Button::new("Restore").small())
                                        .on_hover_text(format!(
                                            "Restore to {}",
                                            entry.original_path.display()
                                        ))
                                        .clicked()
                                    {
                                        action_restore = Some(entry.clone());
                                    }
                                    if ui
                                        .add_enabled(!busy, egui::Button::new("Delete").small())
                                        .on_hover_text("Permanently delete this item")
                                        .clicked()
                                    {
                                        action_delete_confirm = Some(entry.clone());
                                    }
                                });
                                ui.end_row();
                            }
                        });
                });
        });

    app.sidebar.trash.open = open;

    if action_refresh {
        app.sidebar.trash.refresh();
    }
    if action_open_raw && let Some(dir) = forge_win::recycle::trash_files_dir() {
        app.navigate(dir);
    }
    if action_empty_confirm {
        app.sidebar.trash.confirm_empty = true;
    }
    if let Some(entry) = action_restore {
        app.sidebar.trash.start_restore(entry, None);
    } else if action_restore_selected {
        let selected_entries: Vec<TrashEntry> = app
            .sidebar
            .trash
            .entries
            .iter()
            .filter(|e| app.sidebar.trash.selected.contains(&e.trashed_path))
            .cloned()
            .collect();
        app.sidebar.trash.start_restore_batch(selected_entries);
    }
    if let Some(entry) = action_delete_confirm {
        app.sidebar.trash.confirm_delete = Some(entry);
    }

    // Explicit confirmation modal for Empty Trash (count & bytes from one consistent snapshot).
    if app.sidebar.trash.confirm_empty {
        let busy = app.sidebar.trash.busy;
        let (count, bytes) = if !app.sidebar.trash.entries.is_empty() {
            (
                app.sidebar.trash.entries.len(),
                app.sidebar.trash.entries.iter().map(|e| e.size_bytes).sum(),
            )
        } else {
            let summary = app.sidebar.trash.summary();
            (summary.count, summary.total_bytes)
        };
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        let pal = theme::palette(ctx);
        let mut outcome = crate::modal::Outcome::None;
        let resp = egui::Modal::new(egui::Id::new("trash-empty-confirm"))
            .frame(
                Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16))
                    .shadow(ctx.global_style().visuals.window_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.heading("Empty Trash?");
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "Permanently delete {count} {} ({})? This cannot be undone.",
                        if count == 1 { "item" } else { "items" },
                        format_size(bytes)
                    ))
                    .color(pal.text),
                );
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let confirm_resp = ui.add_enabled(!busy, theme::danger_button("Empty Trash"));
                    let cancel_resp = ui.add(theme::secondary_button(ctx, "Cancel"));
                    outcome = crate::modal::confirm_dialog_buttons(
                        ui,
                        &confirm_resp,
                        &cancel_resp,
                        enter && !busy,
                        esc,
                    );
                });
            });
        if matches!(outcome, crate::modal::Outcome::Accept) && !app.sidebar.trash.busy {
            app.sidebar.trash.confirm_empty = false;
            app.sidebar.trash.start_empty();
        } else if matches!(outcome, crate::modal::Outcome::Cancel) || resp.should_close() {
            app.sidebar.trash.confirm_empty = false;
        }
    }

    // Explicit confirmation modal for deleting one item permanently.
    if let Some(entry) = app.sidebar.trash.confirm_delete.clone() {
        let busy = app.sidebar.trash.busy;
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        let pal = theme::palette(ctx);
        let mut outcome = crate::modal::Outcome::None;
        let resp = egui::Modal::new(egui::Id::new("trash-delete-one-confirm"))
            .frame(
                Frame::new()
                    .fill(pal.raised)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16))
                    .shadow(ctx.global_style().visuals.window_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.heading("Delete permanently?");
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "Permanently delete \"{}\"? This cannot be undone.",
                        entry.name
                    ))
                    .color(pal.text),
                );
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let confirm_resp =
                        ui.add_enabled(!busy, theme::danger_button("Delete permanently"));
                    let cancel_resp = ui.add(theme::secondary_button(ctx, "Cancel"));
                    outcome = crate::modal::confirm_dialog_buttons(
                        ui,
                        &confirm_resp,
                        &cancel_resp,
                        enter && !busy,
                        esc,
                    );
                });
            });
        if matches!(outcome, crate::modal::Outcome::Accept) && !app.sidebar.trash.busy {
            app.sidebar.trash.confirm_delete = None;
            app.sidebar.trash.start_delete_one(entry);
        } else if matches!(outcome, crate::modal::Outcome::Cancel) || resp.should_close() {
            app.sidebar.trash.confirm_delete = None;
        }
    }

    // Conflict modal when original destination already exists (never overwrites).
    if let Some((entry, dest)) = app.sidebar.trash.conflict.clone() {
        let busy = app.sidebar.trash.busy;
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        let alt = alternate_restore_path(&dest);
        let alt_name = alt
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| alt.display().to_string());
        let mut restore_alt = false;
        let mut cancel = false;
        let resp = egui::Modal::new(egui::Id::new("trash-restore-conflict")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading("Item already exists");
            ui.add_space(6.0);
            ui.label(format!(
                "\"{}\" already exists at {}. Existing files are never overwritten.",
                entry.name,
                dest.display()
            ));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(format!("Restore as \"{alt_name}\"")),
                    )
                    .clicked()
                {
                    restore_alt = true;
                }
                if ui.button("Cancel").clicked() || esc {
                    cancel = true;
                }
            });
        });
        if restore_alt && !app.sidebar.trash.busy {
            app.sidebar.trash.conflict = None;
            app.sidebar.trash.start_restore(entry, Some(alt));
        } else if cancel || resp.should_close() {
            app.sidebar.trash.conflict = None;
        }
    }
}

/// Renders the sidebar Trash entry on Linux (with item count and context menu).
pub fn sidebar_row(app: &mut ZxrawApp, ui: &mut Ui) {
    let summary = app.sidebar.trash.summary();
    let label = if summary.count > 0 {
        format!("Trash ({})", summary.count)
    } else {
        "Trash".to_string()
    };
    let text = format!("🗑  {label}");
    let open = app.sidebar.trash.open;
    let button = if open {
        egui::Button::new(text)
            .truncate()
            .selected(true)
            .fill(theme::palette(ui.ctx()).nav_selected)
            .stroke(egui::Stroke::NONE)
    } else {
        egui::Button::new(text)
            .truncate()
            .selected(false)
            .frame_when_inactive(false)
    };
    let r = ui.add(button.min_size(egui::vec2(ui.available_width(), 0.0)));
    if open {
        theme::paint_indicator(ui, r.rect, true);
    }
    if summary.count > 0 {
        let dot = egui::pos2(r.rect.right() - 10.0, r.rect.center().y);
        ui.painter().circle_filled(dot, 3.0, theme::accent(ui.ctx()));
    }
    let tip = if summary.count > 0 {
        format!(
            "{} {} in Trash ({})",
            summary.count,
            if summary.count == 1 { "item" } else { "items" },
            format_size(summary.total_bytes)
        )
    } else {
        "Trash is empty".into()
    };
    let r = r.on_hover_text(tip);
    if r.clicked() {
        app.sidebar.trash.open_window();
    }
    r.context_menu(|ui| {
        if ui.button("Open Trash").clicked() {
            app.sidebar.trash.open_window();
            ui.close();
        }
        if ui.button("Refresh").clicked() {
            app.sidebar.trash.refresh();
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(summary.count > 0, egui::Button::new("Empty Trash…"))
            .clicked()
        {
            app.sidebar.trash.request_empty_confirm();
            ui.close();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_deletion_date_formats_iso_timestamps() {
        assert_eq!(
            format_deletion_date(Some("2026-12-28T14:22:10")),
            "2026-12-28 14:22"
        );
        assert_eq!(format_deletion_date(None), "—");
    }

    #[test]
    fn alternate_restore_path_avoids_existing_files() {
        let d = tempfile::tempdir().unwrap();
        let orig = d.path().join("photo.jpg");
        std::fs::write(&orig, b"a").unwrap();
        let first = alternate_restore_path(&orig);
        assert_eq!(first, d.path().join("photo (restored).jpg"));
        std::fs::write(&first, b"b").unwrap();
        let second = alternate_restore_path(&orig);
        assert_eq!(second, d.path().join("photo (restored 2).jpg"));
    }
}
