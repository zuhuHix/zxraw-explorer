//! Modal dialogs. Each dialog is a state struct; `show` returns an outcome when the user
//! confirms or cancels. Destructive confirmations always state counts and consequences.

use std::path::PathBuf;

use egui::{Align, CornerRadius, Frame, Key, Layout, Margin, RichText, Stroke};
use forge_core::ops::{OpIssue, OpKind};

use crate::theme;

pub enum Modal {
    /// Single-line text prompt (new folder, rename).
    Prompt(Prompt),
    /// Yes/No confirmation for destructive actions.
    Confirm(Confirm),
    /// Informational report (job results, errors). `warnings` went wrong without failing an
    /// item (see `OpReport::warnings`); each is listed with "Show in folder".
    Report {
        title: String,
        lines: Vec<String>,
        warnings: Vec<OpIssue>,
    },
}

pub enum PromptKind {
    NewFolder { dir: PathBuf },
    NewFile { dir: PathBuf },
    Rename { path: PathBuf },
    /// Name for "Save layout…" (see `layouts`).
    SaveLayout,
    /// New label for a layout, by index in `Settings::layouts`.
    RenameLayout { index: usize },
    /// New label for a Quick access pin, by its path (see `sidebar`).
    RenamePin { path: PathBuf },
    /// New name for a saved network location, by its path (see `sidebar::network`).
    RenameNetworkLocation { path: PathBuf },
}

impl PromptKind {
    /// A label or name kept in settings rather than a file name on disk.
    pub fn is_label(&self) -> bool {
        matches!(
            self,
            Self::SaveLayout
                | Self::RenameLayout { .. }
                | Self::RenamePin { .. }
                | Self::RenameNetworkLocation { .. }
        )
    }
}

pub struct Prompt {
    pub kind: PromptKind,
    pub title: String,
    pub text: String,
    pub error: Option<String>,
    focused: bool,
}

impl Prompt {
    pub fn new(kind: PromptKind, title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            text: text.into(),
            error: None,
            focused: false,
        }
    }
}

pub enum ConfirmKind {
    DeletePermanently(Vec<PathBuf>),
    /// Permanent delete through Windows, which can ask for administrator permission.
    /// Each item carries what it was when asked, so a replaced one is left alone.
    DeleteWithWindows(Vec<crate::ops_ui::DeleteTarget>),
    Recycle(Vec<PathBuf>),
    /// Add to or delete inside an archive (see `archive_edit`).
    ArchiveUpdate(crate::archive_edit::UpdateRequest),
    /// Download and install FFmpeg (see `ffmpeg_setup`).
    DownloadFfmpeg,
    /// A copy or move that would first download online-only files; Accept resumes it.
    /// `clipboard` is `(generation, expected_sequence)` for a clipboard move.
    DownloadCloudFiles {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        kind: OpKind,
        clipboard: Option<(Option<u64>, Option<u32>)>,
    },
    /// The online-only check of a copy or move runs on a background thread. `result` carries
    /// the check's id and warning. Accept starts the transfer without waiting for it.
    CheckingCloudFiles {
        id: u64,
        result: crossbeam_channel::Receiver<(u64, Option<String>)>,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        kind: OpKind,
        clipboard: Option<(Option<u64>, Option<u32>)>,
        /// Stops the scan when the dialog goes away (Cancel, Continue anyway, replaced).
        _scan: crate::ops_ui::CloudScanGuard,
    },
}

pub struct Confirm {
    pub kind: ConfirmKind,
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub danger: bool,
}

pub enum Outcome {
    None,
    Cancel,
    Accept,
    /// Show this path in Explorer; the dialog stays open.
    Reveal(PathBuf),
}

pub fn show(modal: &mut Modal, ctx: &egui::Context) -> Outcome {
    let mut out = Outcome::None;
    let id = egui::Id::new("forge-modal");
    let enter = ctx.input(|i| i.key_pressed(Key::Enter));
    let esc = ctx.input(|i| i.key_pressed(Key::Escape));
    let pal = theme::palette(ctx);
    let resp = egui::Modal::new(id)
        .frame(
            Frame::new()
                .fill(pal.raised)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(16))
                .shadow(ctx.global_style().visuals.window_shadow),
        )
        .show(ctx, |ui| match modal {
            Modal::Prompt(p) => {
                ui.set_width(420.0);
                ui.heading(&p.title);
                ui.add_space(12.0);
                let r = ui
                    .scope(|ui| {
                        theme::pill_field_style(ui);
                        ui.add(
                            egui::TextEdit::singleline(&mut p.text)
                                .margin(Margin::symmetric(8, 6))
                                .desired_width(f32::INFINITY),
                        )
                    })
                    .inner;
                if !p.focused {
                    r.request_focus();
                    // Pre-select the stem (not the extension) like Explorer does.
                    let stem_len = match p.kind {
                        PromptKind::Rename { .. } => p
                            .text
                            .rfind('.')
                            .filter(|&i| i > 0)
                            .map(|i| p.text[..i].chars().count())
                            .unwrap_or_else(|| p.text.chars().count()),
                        _ => p.text.chars().count(),
                    };
                    if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), r.id) {
                        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(stem_len),
                        )));
                        st.store(ui.ctx(), r.id);
                    }
                    p.focused = true;
                }
                if r.changed() {
                    p.error = None;
                }
                if let Some(e) = &p.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                }
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(theme::primary_button(ctx, "OK")).clicked()
                        || (enter && !p.text.trim().is_empty())
                    {
                        out = Outcome::Accept;
                    }
                    if ui.add(theme::secondary_button(ctx, "Cancel")).clicked() || esc {
                        out = Outcome::Cancel;
                    }
                });
            }
            Modal::Confirm(c) => {
                ui.set_width(460.0);
                ui.heading(&c.title);
                ui.add_space(8.0);
                ui.label(RichText::new(&c.body).color(pal.text));
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let btn = if c.danger {
                        theme::danger_button(&c.confirm_label)
                    } else {
                        theme::primary_button(ctx, &c.confirm_label)
                    };
                    let confirm_resp = ui.add(btn);
                    let cancel_resp = ui.add(theme::secondary_button(ctx, "Cancel"));
                    out = confirm_dialog_buttons(ui, &confirm_resp, &cancel_resp, enter, esc);
                });
            }
            Modal::Report {
                title,
                lines,
                warnings,
            } => {
                ui.set_width(560.0);
                ui.heading(title.as_str());
                ui.add_space(12.0);
                Frame::new()
                    .fill(pal.sunken)
                    .stroke(Stroke::new(1.0, pal.card_border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(340.0)
                            .show(ui, |ui| {
                                for l in lines.iter() {
                                    ui.label(RichText::new(l).monospace().small());
                                }
                                let warn = ui.visuals().warn_fg_color;
                                for w in warnings.iter() {
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(w.path.display().to_string())
                                                .monospace()
                                                .small()
                                                .color(warn),
                                        );
                                        if ui.small_button("Show in folder").clicked() {
                                            out = Outcome::Reveal(w.path.clone());
                                        }
                                    });
                                    ui.label(RichText::new(&w.reason).small().color(pal.text_muted));
                                }
                            });
                    });
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(theme::primary_button(ctx, "Close")).clicked() || esc || enter {
                        out = Outcome::Cancel;
                    }
                    if ui.add(theme::secondary_button(ctx, "Copy report")).clicked() {
                        let mut text = lines.clone();
                        text.extend(warning_lines(warnings));
                        ui.ctx().copy_text(text.join("\r\n"));
                    }
                });
            }
        });
    if resp.should_close() && matches!(out, Outcome::None) {
        out = Outcome::Cancel;
    }
    out
}

/// Keeps keyboard focus inside a Cancel/Confirm button pair (with Confirm focused initially),
/// paints a visible focus ring around the active button, and maps Enter/Escape/clicks to an
/// [`Outcome`]. Expects `cancel` visually to the left of `confirm` (right-to-left button row).
pub(crate) fn confirm_dialog_buttons(
    ui: &egui::Ui,
    confirm: &egui::Response,
    cancel: &egui::Response,
    enter: bool,
    esc: bool,
) -> Outcome {
    let was_cancel_focused = cancel.has_focus();
    let mut confirm_focused = confirm.has_focus();
    let mut cancel_focused = was_cancel_focused;

    if !confirm_focused && !cancel_focused && confirm.enabled() {
        confirm.request_focus();
        confirm_focused = true;
    } else if confirm.enabled() {
        let (tab, left, right) = ui.ctx().input_mut(|i| {
            let tab = i.consume_key(egui::Modifiers::NONE, Key::Tab)
                || i.consume_key(egui::Modifiers::SHIFT, Key::Tab);
            let left = i.consume_key(egui::Modifiers::NONE, Key::ArrowLeft);
            let right = i.consume_key(egui::Modifiers::NONE, Key::ArrowRight);
            (tab, left, right)
        });
        if tab || left || right {
            ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            let target_cancel = if left {
                true
            } else if right {
                false
            } else {
                !was_cancel_focused
            };
            if target_cancel {
                cancel.request_focus();
                cancel_focused = true;
                confirm_focused = false;
            } else {
                confirm.request_focus();
                confirm_focused = true;
                cancel_focused = false;
            }
        }
    }

    if confirm_focused {
        paint_button_focus(ui, confirm.rect);
    } else if cancel_focused {
        paint_button_focus(ui, cancel.rect);
    }

    if cancel.clicked() || esc || (enter && was_cancel_focused) {
        Outcome::Cancel
    } else if confirm.clicked() || (enter && !was_cancel_focused) {
        Outcome::Accept
    } else {
        Outcome::None
    }
}

/// Crisp keyboard focus ring around a modal action button so Enter-to-confirm is obvious.
pub(crate) fn paint_button_focus(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().rect_stroke(
        rect.expand(2.5),
        CornerRadius::same(10),
        Stroke::new(1.75, theme::focus_ring(ui.ctx())),
        egui::StrokeKind::Inside,
    );
}

/// Warnings as report text ("warning <path>: <reason>"), as logged and copied.
pub fn warning_lines(warnings: &[OpIssue]) -> Vec<String> {
    warnings
        .iter()
        .map(|w| format!("warning {}: {}", w.path.display(), w.reason))
        .collect()
}

/// Summarise a list of paths for a confirmation dialog ("3 items: a.jpg, b.jpg, c.jpg").
pub fn describe_items(paths: &[PathBuf]) -> String {
    let names: Vec<String> = paths
        .iter()
        .take(5)
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    let more = if paths.len() > 5 {
        format!(" and {} more", paths.len() - 5)
    } else {
        String::new()
    };
    format!("{}{}", names.join(", "), more)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(key: Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn run_frame(ctx: &egui::Context, modal: &mut Modal, events: Vec<egui::Event>) -> Outcome {
        let mut out = Outcome::None;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            out = show(modal, ui.ctx());
        });
        output.drop_without_applying_deltas();
        out
    }

    fn delete_confirm() -> Modal {
        Modal::Confirm(Confirm {
            kind: ConfirmKind::DeletePermanently(vec![PathBuf::from("a.pdf")]),
            title: "Delete permanently".into(),
            body: "Permanently delete 1 item(s)?".into(),
            confirm_label: "Delete permanently".into(),
            danger: true,
        })
    }

    #[test]
    fn danger_confirm_focuses_confirm_button_and_accepts_enter() {
        let ctx = egui::Context::default();
        let mut modal = delete_confirm();

        // First frame opens the modal and focuses the confirm button.
        assert!(matches!(run_frame(&ctx, &mut modal, vec![]), Outcome::None));
        // Second frame: pressing Enter immediately confirms without moving the mouse.
        assert!(matches!(
            run_frame(
                &ctx,
                &mut modal,
                vec![key_event(Key::Enter, egui::Modifiers::NONE)],
            ),
            Outcome::Accept
        ));
    }

    #[test]
    fn confirm_dialog_accepts_enter_even_while_shift_is_still_held() {
        let ctx = egui::Context::default();
        let mut modal = delete_confirm();

        assert!(matches!(run_frame(&ctx, &mut modal, vec![]), Outcome::None));
        assert!(matches!(
            run_frame(
                &ctx,
                &mut modal,
                vec![key_event(Key::Enter, egui::Modifiers::SHIFT)],
            ),
            Outcome::Accept
        ));
    }

    #[test]
    fn arrow_left_or_tab_moves_focus_to_cancel_so_enter_cancels() {
        let ctx = egui::Context::default();
        let mut modal = delete_confirm();

        // Frame 1: open (confirm focused).
        assert!(matches!(run_frame(&ctx, &mut modal, vec![]), Outcome::None));
        // Frame 2: ArrowLeft moves focus to Cancel.
        assert!(matches!(
            run_frame(
                &ctx,
                &mut modal,
                vec![key_event(Key::ArrowLeft, egui::Modifiers::NONE)],
            ),
            Outcome::None
        ));
        // Frame 3: Enter now cancels instead of deleting.
        assert!(matches!(
            run_frame(
                &ctx,
                &mut modal,
                vec![key_event(Key::Enter, egui::Modifiers::NONE)],
            ),
            Outcome::Cancel
        ));
    }

    #[test]
    fn escape_cancels_confirm_dialog() {
        let ctx = egui::Context::default();
        let mut modal = delete_confirm();

        assert!(matches!(run_frame(&ctx, &mut modal, vec![]), Outcome::None));
        assert!(matches!(
            run_frame(
                &ctx,
                &mut modal,
                vec![key_event(Key::Escape, egui::Modifiers::NONE)],
            ),
            Outcome::Cancel
        ));
    }
}
