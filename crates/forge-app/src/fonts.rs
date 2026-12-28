//! System UI font setup with non-blocking fallback loading.
//!
//! Startup loads only the primary UI font (Segoe UI on Windows, Noto Sans / DejaVu Sans on
//! Linux via direct path probes so startup never walks `/usr/share/fonts`). Heavy CJK,
//! symbol, Indic and emoji fallback fonts (30+ MB on Linux) are discovered and parsed on a
//! background thread and merged via `ctx.set_fonts` once ready, keeping Frame 1 instant.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

/// Known direct locations of primary Latin UI fonts on Linux, probed in order without
/// walking `/usr/share/fonts`.
#[cfg(not(windows))]
const LINUX_PRIMARY_PATHS: &[(&str, &str)] = &[
    ("NotoSans-Regular.ttf", "/usr/share/fonts/noto/NotoSans-Regular.ttf"),
    ("NotoSans-Regular.ttf", "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
    ("NotoSans-Regular.ttf", "/usr/share/fonts/google-noto/NotoSans-Regular.ttf"),
    ("DejaVuSans.ttf", "/usr/share/fonts/TTF/DejaVuSans.ttf"),
    ("DejaVuSans.ttf", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
    ("DejaVuSans.ttf", "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf"),
    ("Ubuntu-R.ttf", "/usr/share/fonts/ubuntu/Ubuntu-R.ttf"),
    ("Ubuntu-R.ttf", "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf"),
    ("Cantarell-Regular.otf", "/usr/share/fonts/cantarell/Cantarell-Regular.otf"),
    ("LiberationSans-Regular.ttf", "/usr/share/fonts/liberation/LiberationSans-Regular.ttf"),
    ("LiberationSans-Regular.ttf", "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"),
];

/// Known direct locations of Linux fallback fonts checked before falling back to a walk.
#[cfg(not(windows))]
const LINUX_FALLBACK_DIRECT: &[(&str, &str)] = &[
    ("NotoSansCJK-Regular.ttc", "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"),
    ("NotoSansCJK-Regular.ttc", "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
    ("NotoSansCJK-VF.ttc", "/usr/share/fonts/noto-cjk/NotoSansCJK-VF.ttc"),
    ("NotoSansSymbols2-Regular.ttf", "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf"),
    ("NotoSansSymbols2-Regular.ttf", "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf"),
    ("NotoSansDevanagari-Regular.ttf", "/usr/share/fonts/noto/NotoSansDevanagari-Regular.ttf"),
    ("NotoSansDevanagari-Regular.ttf", "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf"),
    ("NotoColorEmoji.ttf", "/usr/share/fonts/noto/NotoColorEmoji.ttf"),
    ("NotoColorEmoji.ttf", "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf"),
];

#[cfg(not(windows))]
const LINUX_FALLBACK_CANDIDATES: &[(&str, u32)] = &[
    ("NotoSansCJK-Regular.ttc", 0),
    ("NotoSansCJK-VF.ttc", 0),
    ("NotoSansSymbols2-Regular.ttf", 0),
    ("NotoSansDevanagari-Regular.ttf", 0),
    ("NotoColorEmoji.ttf", 0),
];

#[cfg(windows)]
const WINDOWS_FALLBACK_CANDIDATES: &[(&str, u32)] = &[
    ("seguisym.ttf", 0),
    ("msyh.ttc", 0),    // Chinese
    ("YuGothM.ttc", 0), // Japanese
    ("malgun.ttf", 0),  // Korean
    ("Nirmala.ttc", 0), // Indic
    ("Nirmala.ttf", 0),
    ("seguiemj.ttf", 0),
];

#[derive(Clone)]
struct LoadedFont {
    name: String,
    data: Arc<FontData>,
}

/// Installs the primary system UI font synchronously (fast, single file) and loads heavy
/// CJK/symbol/emoji fallbacks asynchronously on a background thread.
pub fn install(ctx: &egui::Context) {
    let primary = load_primary_font();
    if let Some(ref font) = primary {
        ctx.set_fonts(build_font_definitions(Some(font), &[]));
    }

    let ctx = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("zxraw-fonts".into())
        .spawn(move || {
            let fallbacks = load_fallback_fonts();
            if fallbacks.is_empty() {
                return;
            }
            ctx.set_fonts(build_font_definitions(primary.as_ref(), &fallbacks));
            ctx.request_repaint();
        });
}

fn build_font_definitions(
    primary: Option<&LoadedFont>,
    fallbacks: &[LoadedFont],
) -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    if let Some(font) = primary {
        defs.font_data
            .insert(font.name.clone(), font.data.clone());
        defs.families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, font.name.clone());
    }
    let mut fb_names = Vec::with_capacity(fallbacks.len());
    for font in fallbacks {
        defs.font_data
            .insert(font.name.clone(), font.data.clone());
        fb_names.push(font.name.clone());
    }
    if !fb_names.is_empty() {
        defs.families
            .entry(FontFamily::Proportional)
            .or_default()
            .extend(fb_names.iter().cloned());
        defs.families
            .entry(FontFamily::Monospace)
            .or_default()
            .extend(fb_names);
    }
    defs
}

fn read_font(name: &str, path: &Path, index: u32) -> Option<LoadedFont> {
    let bytes = std::fs::read(path).ok()?;
    let mut fd = FontData::from_owned(bytes);
    fd.index = index;
    Some(LoadedFont {
        name: name.to_string(),
        data: Arc::new(fd),
    })
}

fn load_primary_font() -> Option<LoadedFont> {
    #[cfg(windows)]
    {
        let dir = windows_fonts_dir();
        let path = dir.join("segoeui.ttf");
        return read_font("segoeui.ttf", &path, 0);
    }
    #[cfg(not(windows))]
    {
        for &(name, raw_path) in LINUX_PRIMARY_PATHS {
            let path = Path::new(raw_path);
            if path.is_file()
                && let Some(font) = read_font(name, path, 0)
            {
                return Some(font);
            }
        }
        None
    }
}

fn load_fallback_fonts() -> Vec<LoadedFont> {
    #[cfg(windows)]
    {
        let dir = windows_fonts_dir();
        WINDOWS_FALLBACK_CANDIDATES
            .iter()
            .filter_map(|&(file, index)| {
                let path = dir.join(file);
                path.is_file().then(|| read_font(file, &path, index))?
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        let mut files: HashMap<&str, PathBuf> = HashMap::new();
        for &(name, raw_path) in LINUX_FALLBACK_DIRECT {
            if !files.contains_key(name) {
                let path = Path::new(raw_path);
                if path.is_file() {
                    files.insert(name, path.to_path_buf());
                }
            }
        }
        let missing: Vec<&str> = LINUX_FALLBACK_CANDIDATES
            .iter()
            .map(|&(name, _)| name)
            .filter(|name| !files.contains_key(name))
            .collect();
        if !missing.is_empty() {
            files.extend(locate_unix(&missing));
        }
        LINUX_FALLBACK_CANDIDATES
            .iter()
            .filter_map(|&(name, index)| read_font(name, files.get(name)?, index))
            .collect()
    }
}

#[cfg(windows)]
fn windows_fonts_dir() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts")
}

/// Looks for the named font files under the usual font folders (system, local and the user's),
/// up to a few levels deep, and returns the first copy of each name found.
#[cfg(not(windows))]
fn locate_unix<'a>(names: &[&'a str]) -> HashMap<&'a str, PathBuf> {
    let mut roots = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(home) = forge_core::paths::home_dir() {
        roots.push(home.join(".local/share/fonts"));
        roots.push(home.join(".fonts"));
    }
    let mut found = HashMap::new();
    for root in roots {
        if found.len() == names.len() {
            break;
        }
        collect(&root, 4, names, &mut found);
    }
    found
}

#[cfg(not(windows))]
fn collect<'a>(dir: &Path, depth: u32, names: &[&'a str], found: &mut HashMap<&'a str, PathBuf>) {
    if found.len() == names.len() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if found.len() == names.len() {
            break;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                collect(&path, depth - 1, names, found);
            }
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(&wanted) = names.iter().find(|&&n| n == name) {
            found.entry(wanted).or_insert(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_font(name: &str) -> LoadedFont {
        LoadedFont {
            name: name.to_string(),
            data: Arc::new(FontData::from_owned(vec![0, 1, 2, 3])),
        }
    }

    #[test]
    fn primary_font_leads_proportional_and_fallbacks_append_to_both_families() {
        let primary = fake_font("PrimaryUI.ttf");
        let fallbacks = vec![fake_font("CjkFallback.ttc"), fake_font("Emoji.ttf")];
        let defs = build_font_definitions(Some(&primary), &fallbacks);

        assert!(defs.font_data.contains_key("PrimaryUI.ttf"));
        assert!(defs.font_data.contains_key("CjkFallback.ttc"));
        assert!(defs.font_data.contains_key("Emoji.ttf"));

        let prop = &defs.families[&FontFamily::Proportional];
        assert_eq!(prop.first().map(String::as_str), Some("PrimaryUI.ttf"));
        assert_eq!(
            &prop[prop.len() - 2..],
            ["CjkFallback.ttc".to_string(), "Emoji.ttf".to_string()]
        );

        let mono = &defs.families[&FontFamily::Monospace];
        assert_eq!(
            &mono[mono.len() - 2..],
            ["CjkFallback.ttc".to_string(), "Emoji.ttf".to_string()]
        );
    }

    #[test]
    fn missing_primary_still_merges_fallbacks_cleanly() {
        let fallbacks = vec![fake_font("Symbols.ttf")];
        let defs = build_font_definitions(None, &fallbacks);
        assert!(defs.font_data.contains_key("Symbols.ttf"));
        assert_eq!(
            defs.families[&FontFamily::Proportional].last().map(String::as_str),
            Some("Symbols.ttf")
        );
    }
}
