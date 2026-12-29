//! Preview panel: file info for anything, text preview for text-like files, plus media
//! previews/metadata supplied by the media integration.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{RichText, Sense, Ui, vec2};
use forge_core::FileEntry;
use forge_core::model::{EntryKind, MediaKind, format_size};
use parking_lot::Mutex;

use crate::icons;
use crate::theme;
use crate::views;

const TEXT_EXTS: &[&str] = &[
    "txt", "md", "log", "json", "xml", "csv", "ini", "cfg", "toml", "yaml", "yml", "rs", "py",
    "js", "ts", "html", "htm", "css", "c", "h", "cpp", "cs", "java", "go", "ps1", "bat", "sh",
    "xmp", "srt", "vtt", "edl", "fcpxml", "otio", "cube", "sql",
];

/// Loads text previews off the UI thread; caches the last result.
#[derive(Default)]
pub struct TextPreview {
    state: Arc<Mutex<Option<(PathBuf, Result<String, String>)>>>,
    requested: Option<PathBuf>,
}

impl TextPreview {
    pub fn is_text(e: &FileEntry) -> bool {
        TEXT_EXTS.contains(&e.ext.as_str())
    }

    pub fn get(&mut self, path: &Path, ctx: &egui::Context) -> Option<Result<String, String>> {
        if let Some((p, r)) = &*self.state.lock() {
            if p == path {
                return Some(r.clone());
            }
        }
        if self.requested.as_deref() != Some(path) {
            self.requested = Some(path.to_path_buf());
            let st = self.state.clone();
            let p = path.to_path_buf();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = read_text_head(&p, 64 * 1024);
                *st.lock() = Some((p, r));
                ctx.request_repaint();
            });
        }
        None
    }
}

/// Online-only files are not read: that would download them.
const ONLINE_ONLY_MESSAGE: &str = "Online-only file: open it to download it from the cloud.";

fn read_text_head(p: &Path, max: usize) -> Result<String, String> {
    if !forge_core::cloud::background_read_allowed(p) {
        return Err(ONLINE_ONLY_MESSAGE.into());
    }
    let f = std::fs::File::open(p).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(max);
    f.take(max as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.iter().take(4096).filter(|b| **b == 0).count() > 0 {
        return Err("Binary file".into());
    }
    let s = String::from_utf8_lossy(&buf).into_owned();
    Ok(s)
}

pub fn info_grid(ui: &mut Ui, e: &FileEntry) {
    let p = theme::palette(ui.ctx());
    ui.scope(|ui| {
        // Compact read-only metadata rows keep the preview scroll area tight so Related files
        // remain visible without extra vertical bloat.
        ui.spacing_mut().interact_size.y = 16.0;
        egui::Grid::new("info")
            .num_columns(2)
            .spacing([12.0, 4.0])
            .striped(true)
            .show(ui, |ui| {
                let row = |ui: &mut Ui, k: &str, v: String, mono: bool| {
                    ui.label(RichText::new(k).small().color(p.text_muted));
                    let rt = if mono {
                        RichText::new(v).small().monospace().color(p.text)
                    } else {
                        RichText::new(v).small().color(p.text)
                    };
                    // Wrap: a long folder path must not make the panel wider than it is.
                    ui.add(egui::Label::new(rt).wrap());
                    ui.end_row();
                };
                row(ui, "Type", views::type_label(e), false);
                if e.kind == EntryKind::File {
                    row(
                        ui,
                        "Size",
                        format!("{} ({} bytes)", format_size(e.size), e.size),
                        true,
                    );
                }
                let modified = views::format_time(e.modified);
                if !modified.is_empty() {
                    row(ui, "Modified", modified, true);
                }
                let created = views::format_time(e.created);
                if !created.is_empty() {
                    row(ui, "Created", created, true);
                }
                let mut attrs = Vec::new();
                if e.readonly {
                    attrs.push("read-only");
                }
                if e.hidden {
                    attrs.push("hidden");
                }
                if e.system {
                    attrs.push("system");
                }
                if e.kind == EntryKind::Link {
                    attrs.push("link / junction");
                }
                if !attrs.is_empty() {
                    row(ui, "Attributes", attrs.join(", "), false);
                }
                row(
                    ui,
                    "Location",
                    e.path
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                    true,
                );
            });
    });
}

pub fn header(ui: &mut Ui, e: &FileEntry) {
    let p = theme::palette(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (ir, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
        icons::paint(
            ui.painter(),
            ir.center(),
            18.0,
            icons::for_entry(e),
            icons::color_for_entry(ui.ctx(), e),
        );
        ui.add(egui::Label::new(RichText::new(&e.name).size(14.0).color(p.text)).wrap());
    });
}

pub fn is_media(e: &FileEntry) -> bool {
    e.kind == EntryKind::File
        && matches!(
            e.media_kind(),
            MediaKind::Image | MediaKind::Raw | MediaKind::Video
        )
}

/// Visual documents and packaged files (PDF, HTML, SVG, Office, EPUB, APK) that render a
/// visual preview thumbnail outside the standard camera/video `MediaKind` categories.
pub fn is_visual_document(e: &FileEntry) -> bool {
    e.is_visual_document()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preview_does_not_read_online_only_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "hello").unwrap();
        forge_core::cloud::simulate_online_only(&path);
        assert_eq!(read_text_head(&path, 1024), Err(ONLINE_ONLY_MESSAGE.into()));
        forge_core::cloud::clear_simulated_online_only(&path);
        assert_eq!(read_text_head(&path, 1024), Ok("hello".into()));
    }
}
