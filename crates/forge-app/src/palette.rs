//! Command palette (Ctrl+Shift+P): fuzzy-filter commands by name, or prefix with `@` or `/`
//! to jump directly to pinned Quick access folders, saved network locations, and open tabs.

use std::path::PathBuf;

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, CornerRadius, FontId, Frame, Key, Layout, Margin, RichText, Sense, Stroke, vec2};

use crate::commands::Cmd;
use crate::icons::{self, Icon};
use crate::theme;

#[derive(Default)]
pub struct Palette {
    pub query: String,
    pub selected: usize,
    pub open: bool,
    focused_once: bool,
}

/// Outcome of one frame of the command palette.
pub enum PaletteAction {
    Command(Cmd),
    Navigate(PathBuf),
}

/// Jumpable folder destination offered in `@` / `/` quick-jump mode.
pub struct JumpTarget {
    pub label: String,
    pub path: PathBuf,
    pub icon: Icon,
}

/// Subsequence fuzzy score; higher is better, `None` = no match.
pub fn fuzzy_score(hay: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let h: Vec<char> = hay.to_lowercase().chars().collect();
    let mut score = 0;
    let mut hi = 0;
    let mut prev_match = false;
    for nc in needle.to_lowercase().chars() {
        let mut found = false;
        while hi < h.len() {
            let c = h[hi];
            hi += 1;
            if c == nc {
                score += if prev_match { 5 } else { 1 };
                if hi == 1 || h.get(hi.wrapping_sub(2)).is_some_and(|p| *p == ' ') {
                    score += 8; // word start
                }
                prev_match = true;
                found = true;
                break;
            }
            prev_match = false;
        }
        if !found {
            return None;
        }
    }
    Some(score - h.len() as i32 / 8)
}

/// Highlighted label `LayoutJob` emphasizing subsequence match characters in the accent colour.
/// Handles multi-codepoint Unicode lowercasing (e.g. `İ` -> `i\u{307}`).
fn highlighted_label(
    text: &str,
    needle: &str,
    base: egui::Color32,
    accent: egui::Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let font = FontId::proportional(13.0);
    if needle.is_empty() {
        job.append(text, 0.0, TextFormat::simple(font, base));
        return job;
    }
    let need: Vec<char> = needle.to_lowercase().chars().collect();
    let mut ni = 0;
    let mut buf = String::new();
    let mut buf_hit = false;
    for ch in text.chars() {
        let mut hit = false;
        for lc in ch.to_lowercase() {
            if ni < need.len() && lc == need[ni] {
                ni += 1;
                hit = true;
            }
        }
        if !buf.is_empty() && hit != buf_hit {
            let col = if buf_hit { accent } else { base };
            job.append(&buf, 0.0, TextFormat::simple(font.clone(), col));
            buf.clear();
        }
        buf_hit = hit;
        buf.push(ch);
    }
    if !buf.is_empty() {
        let col = if buf_hit { accent } else { base };
        job.append(&buf, 0.0, TextFormat::simple(font, col));
    }
    job
}

fn icon_for_cmd(c: Cmd) -> Icon {
    match c {
        Cmd::Back => Icon::Back,
        Cmd::Forward => Icon::Forward,
        Cmd::Up => Icon::Up,
        Cmd::Refresh => Icon::Refresh,
        Cmd::Open => Icon::Folder,
        Cmd::NewTab => Icon::Plus,
        Cmd::CloseTab => Icon::Close,
        Cmd::NextTab => Icon::ChevronRight,
        Cmd::PrevTab => Icon::ChevronLeft,
        Cmd::ViewDetails => Icon::ViewDetails,
        Cmd::ViewGrid => Icon::ViewGrid,
        Cmd::ViewColumns => Icon::ViewColumns,
        Cmd::ToggleDualPane | Cmd::SwitchPane => Icon::DualPane,
        Cmd::TogglePreview => Icon::PreviewPanel,
        Cmd::QuickLook => Icon::QuickLook,
        Cmd::Search | Cmd::FocusFilter => Icon::Search,
        Cmd::Settings => Icon::Settings,
        Cmd::BookmarkFolder | Cmd::PinToQuickAccess => Icon::Pin,
        Cmd::Recycle | Cmd::DeletePermanently => Icon::Trash,
        Cmd::AddToNetwork => Icon::Network,
        Cmd::BrowseArchive
        | Cmd::CreateArchive
        | Cmd::ExtractHere
        | Cmd::ExtractToFolder
        | Cmd::ExtractTo
        | Cmd::TestArchive
        | Cmd::OpenAsArchive => Icon::Archive,
        Cmd::NewFolder => Icon::Folder,
        Cmd::NewFile => Icon::File,
        Cmd::GroupSimilar => Icon::Layers,
        _ => Icon::CommandPalette,
    }
}

impl Palette {
    /// Returns the chosen action, if any. Sets `open = false` when dismissed.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        keys: &crate::commands::Keybindings,
        jumps: &[JumpTarget],
    ) -> Option<PaletteAction> {
        if !self.focused_once {
            self.open = true;
        }
        let (jump_mode, needle) = {
            let trimmed = self.query.trim_start();
            let jm = trimmed.starts_with('@') || trimmed.starts_with('/');
            let n = if jm {
                trimmed[1..].trim().to_owned()
            } else {
                trimmed.to_owned()
            };
            (jm, n)
        };

        let mut cmd_items: Vec<(i32, Cmd)> = Vec::new();
        let mut jump_items: Vec<(i32, usize)> = Vec::new();
        if jump_mode {
            for (idx, j) in jumps.iter().enumerate() {
                let hay = format!("{} {}", j.label, j.path.display());
                if let Some(s) = fuzzy_score(&hay, &needle) {
                    jump_items.push((s, idx));
                }
            }
            jump_items.sort_by(|a, b| b.0.cmp(&a.0));
        } else {
            cmd_items = Cmd::ALL
                .iter()
                .filter(|c| **c != Cmd::CommandPalette)
                .filter(|c| crate::platform::command_available(**c))
                .filter_map(|c| fuzzy_score(c.label(), &needle).map(|s| (s, *c)))
                .collect();
            cmd_items.sort_by(|a, b| b.0.cmp(&a.0));
        }

        let item_count = if jump_mode {
            jump_items.len()
        } else {
            cmd_items.len()
        };
        self.selected = self.selected.min(item_count.saturating_sub(1));

        let mut chosen: Option<PaletteAction> = None;
        let (up, down, enter, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, Key::Enter),
                i.consume_key(egui::Modifiers::NONE, Key::Escape),
            )
        });
        if up {
            self.selected = self.selected.saturating_sub(1);
        }
        if down && self.selected + 1 < item_count {
            self.selected += 1;
        }
        if enter {
            chosen = if jump_mode {
                jump_items
                    .get(self.selected)
                    .map(|(_, idx)| PaletteAction::Navigate(jumps[*idx].path.clone()))
            } else {
                cmd_items
                    .get(self.selected)
                    .map(|(_, c)| PaletteAction::Command(*c))
            };
        }
        if esc {
            self.open = false;
        }

        let p = theme::palette(ctx);
        let modal = egui::Modal::new(egui::Id::new("palette"))
            .frame(
                Frame::new()
                    .fill(p.raised)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(12))
                    .shadow(ctx.global_style().visuals.window_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(544.0);

                // Search input row with leading vector search icon (6px nested radius).
                Frame::new()
                    .fill(p.sunken)
                    .stroke(Stroke::new(1.0, p.card_border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (icon_rect, _) =
                                ui.allocate_exact_size(vec2(16.0, 20.0), Sense::hover());
                            icons::paint(
                                ui.painter(),
                                icon_rect.center(),
                                15.0,
                                if jump_mode { Icon::Folder } else { Icon::Search },
                                p.text_muted,
                            );
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut self.query)
                                    .frame(Frame::NONE)
                                    .hint_text("Type a command, or @ to jump to a folder")
                                    .desired_width(f32::INFINITY),
                            );
                            if !self.focused_once {
                                r.request_focus();
                                self.focused_once = true;
                            }
                            if r.changed() {
                                self.selected = 0;
                            }
                        });
                    });

                ui.add_space(8.0);
                if item_count == 0 {
                    ui.add_space(12.0);
                    ui.vertical_centered(|ui| {
                        let msg = if jump_mode {
                            "No matching folders"
                        } else {
                            "No matching commands"
                        };
                        ui.label(RichText::new(msg).color(p.text_muted));
                    });
                    ui.add_space(12.0);
                } else {
                    // Exact 10 rows × 32px + 9 gaps × 4px = 356px (no clipped row at bottom).
                    egui::ScrollArea::vertical()
                        .max_height(356.0)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            if jump_mode {
                                for (i, (_, idx)) in jump_items.iter().enumerate() {
                                    let j = &jumps[*idx];
                                    let sel = i == self.selected;
                                    let width = ui.available_width();
                                    let (rect, resp) =
                                        ui.allocate_exact_size(vec2(width, 32.0), Sense::click());
                                    if sel {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(6),
                                            p.accent_soft,
                                        );
                                        ui.painter().rect_stroke(
                                            rect,
                                            CornerRadius::same(6),
                                            Stroke::new(1.0, p.accent.gamma_multiply(0.4)),
                                            egui::StrokeKind::Inside,
                                        );
                                    } else if resp.hovered() {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(6),
                                            p.hover,
                                        );
                                    }
                                    let inner = rect.shrink2(vec2(10.0, 0.0));
                                    let mut row_ui = ui.new_child(
                                        egui::UiBuilder::new()
                                            .max_rect(inner)
                                            .layout(Layout::left_to_right(Align::Center)),
                                    );
                                    row_ui.spacing_mut().item_spacing.x = 8.0;
                                    let (ir, _) = row_ui
                                        .allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                    icons::paint(
                                        row_ui.painter(),
                                        ir.center(),
                                        14.0,
                                        j.icon,
                                        if sel { p.accent_soft_text } else { p.text_muted },
                                    );
                                    row_ui.label(highlighted_label(
                                        &j.label, &needle, p.text, p.accent,
                                    ));
                                    row_ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(j.path.display().to_string())
                                                        .small()
                                                        .monospace()
                                                        .color(p.text_muted),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                    if sel && (up || down) {
                                        resp.scroll_to_me(None);
                                    }
                                    if resp.clicked() {
                                        chosen = Some(PaletteAction::Navigate(j.path.clone()));
                                    }
                                }
                            } else {
                                for (i, (_, c)) in cmd_items.iter().enumerate() {
                                    let sel = i == self.selected;
                                    let width = ui.available_width();
                                    let (rect, resp) =
                                        ui.allocate_exact_size(vec2(width, 32.0), Sense::click());
                                    if sel {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(6),
                                            p.accent_soft,
                                        );
                                        ui.painter().rect_stroke(
                                            rect,
                                            CornerRadius::same(6),
                                            Stroke::new(1.0, p.accent.gamma_multiply(0.4)),
                                            egui::StrokeKind::Inside,
                                        );
                                    } else if resp.hovered() {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(6),
                                            p.hover,
                                        );
                                    }
                                    let inner = rect.shrink2(vec2(10.0, 0.0));
                                    let mut row_ui = ui.new_child(
                                        egui::UiBuilder::new()
                                            .max_rect(inner)
                                            .layout(Layout::left_to_right(Align::Center)),
                                    );
                                    row_ui.spacing_mut().item_spacing.x = 8.0;
                                    let (ir, _) = row_ui
                                        .allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                    icons::paint(
                                        row_ui.painter(),
                                        ir.center(),
                                        14.0,
                                        icon_for_cmd(*c),
                                        if sel { p.accent_soft_text } else { p.text_muted },
                                    );
                                    row_ui.label(highlighted_label(
                                        c.label(),
                                        &needle,
                                        p.text,
                                        p.accent,
                                    ));
                                    let binding = c.binding_text(keys);
                                    if !binding.is_empty() {
                                        row_ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                theme::keycap_chord(ui, &binding);
                                            },
                                        );
                                    }
                                    if sel && (up || down) {
                                        resp.scroll_to_me(None);
                                    }
                                    if resp.clicked() {
                                        chosen = Some(PaletteAction::Command(*c));
                                    }
                                }
                            }
                        });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    theme::keycap(ui, "↑");
                    theme::keycap(ui, "↓");
                    ui.label(RichText::new("Navigate").small().color(p.text_muted));
                    ui.add_space(8.0);
                    theme::keycap(ui, "Enter");
                    ui.label(RichText::new("Run").small().color(p.text_muted));
                    ui.add_space(8.0);
                    theme::keycap(ui, "@");
                    ui.label(RichText::new("Jump to folder").small().color(p.text_muted));
                    ui.add_space(8.0);
                    theme::keycap(ui, "Esc");
                    ui.label(RichText::new("Close").small().color(p.text_muted));
                });
            });
        if modal.should_close() {
            self.open = false;
        }
        if chosen.is_some() {
            self.open = false;
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::{fuzzy_score, highlighted_label};

    #[test]
    fn fuzzy() {
        assert!(fuzzy_score("Find duplicates…", "dup").is_some());
        assert!(fuzzy_score("Find duplicates…", "fd").is_some());
        assert!(fuzzy_score("Refresh", "xyz").is_none());
        assert!(
            fuzzy_score("New tab", "nt").unwrap()
                > fuzzy_score("Next tab", "nt").unwrap_or(-100) - 10
        );
    }

    #[test]
    fn multi_codepoint_lowercase_highlights_cleanly() {
        let base = egui::Color32::WHITE;
        let accent = egui::Color32::BLUE;
        // Turkish capital I with dot (`İ`) lowercases to `i` + `\u{307}` (2 codepoints).
        let job = highlighted_label("İstanbul", "is", base, accent);
        assert_eq!(job.text, "İstanbul");
        assert!(job.sections.iter().any(|s| s.format.color == accent));
    }
}
