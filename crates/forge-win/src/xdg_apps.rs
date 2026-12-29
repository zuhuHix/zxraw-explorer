//! Default apps through the freedesktop.org MIME Apps mechanism (`mimeapps.list`), and the
//! user's applications menu entry for runs that are not installed (AppImage, a build folder).
//!
//! Everything here is plain file work, written only to the user's own directories
//! (`$XDG_CONFIG_HOME`, `$XDG_DATA_HOME`); nothing under `/usr` or `/etc` is touched. Every
//! function takes an [`XdgDirs`], so the tests run against temp folders. [`XdgDirs::from_env`]
//! returns `None` off Linux, which is what keeps the feature Linux-only.
//!
//! * Lookup follows the MIME Apps spec: `$desktop-mimeapps.list` before `mimeapps.list`, in
//!   `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`, `$XDG_DATA_HOME/applications`, then
//!   `$XDG_DATA_DIRS/applications`; within a `[Default Applications]` value the first desktop
//!   id that is installed wins, else the next file is tried. The legacy `defaults.list` of the
//!   data dirs comes last, as GIO reads it.
//! * [`set_defaults`] writes `$XDG_CONFIG_HOME/mimeapps.list` (and any user-level
//!   `$desktop-mimeapps.list` that already sets the type, since that one would win). Before a
//!   type is taken over, what each file said for it is recorded in a small file the caller
//!   names, and [`restore_defaults`] puts exactly that back. A record file that is not
//!   exactly as written is refused whole. Files are replaced atomically (temp file + rename),
//!   every other line is kept as it was, and a file another program saved in between is
//!   edited again from its new content.
//! * The generated menu entry uses its own icon name ([`ICON_NAME`]), so no `zxraw.png` of a
//!   package or the user is replaced.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::{Result, WinError};

/// The desktop file id of ZXraw Explorer, from the .deb or [`install_menu_entry`].
pub const DESKTOP_ID: &str = "zxraw.desktop";

/// Marks a menu entry this module wrote, so only that one is ever replaced or removed.
const GENERATED_KEY: &str = "X-ZXraw-Generated";

const DEFAULTS: &str = "Default Applications";
const ADDED: &str = "Added Associations";
const REMOVED: &str = "Removed Associations";

/// The XDG base directories and the current desktops, as the MIME Apps spec uses them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgDirs {
    pub config_home: PathBuf,
    pub config_dirs: Vec<PathBuf>,
    pub data_home: PathBuf,
    pub data_dirs: Vec<PathBuf>,
    /// `XDG_CURRENT_DESKTOP` entries, lowercased (`x-cinnamon`, `gnome`).
    pub desktops: Vec<String>,
}

impl XdgDirs {
    /// The directories from the environment, with the spec's defaults. `None` off Linux and
    /// when there is no home folder.
    pub fn from_env() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)?;
        let absolute = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let list = |name: &str, default: &str| -> Vec<PathBuf> {
            let value = std::env::var(name).ok().filter(|v| !v.is_empty());
            value
                .as_deref()
                .unwrap_or(default)
                .split(':')
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .collect()
        };
        Some(Self {
            config_home: absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            config_dirs: list("XDG_CONFIG_DIRS", "/etc/xdg"),
            data_home: absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
            data_dirs: list("XDG_DATA_DIRS", "/usr/local/share:/usr/share"),
            desktops: desktops_from(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()),
        })
    }

    /// The user's own `mimeapps.list`, the one [`set_defaults`] writes.
    pub fn user_mimeapps(&self) -> PathBuf {
        self.config_home.join("mimeapps.list")
    }

    /// The user's applications folder, where [`install_menu_entry`] writes.
    pub fn user_applications(&self) -> PathBuf {
        self.data_home.join("applications")
    }

    fn application_dirs(&self) -> impl Iterator<Item = PathBuf> + '_ {
        std::iter::once(&self.data_home)
            .chain(&self.data_dirs)
            .map(|dir| dir.join("applications"))
    }

    /// Every `mimeapps.list`, highest precedence first.
    fn mimeapps_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let config = std::iter::once(&self.config_home)
            .chain(&self.config_dirs)
            .cloned();
        for dir in config.chain(self.application_dirs()) {
            for desktop in &self.desktops {
                files.push(dir.join(format!("{desktop}-mimeapps.list")));
            }
            files.push(dir.join("mimeapps.list"));
        }
        files
    }

    /// The installed desktop file for `id`, if any. A `Hidden=true` entry counts as removed.
    /// `vendor-app.desktop` may also be `vendor/app.desktop`, including nested hyphenated
    /// subdirectories (`org/my-app/foo.desktop` for `org-my-app-foo.desktop`).
    pub fn find_desktop_file(&self, id: &str) -> Option<PathBuf> {
        if !is_desktop_id(id) {
            return None;
        }
        for dir in self.application_dirs() {
            if let Some(path) = find_nested_desktop_file(&dir, id, 0) {
                let hidden = fs::read_to_string(&path).is_ok_and(|text| {
                    entry_value(&text, "Hidden").is_some_and(|v| v.trim() == "true")
                });
                // The first match shadows the rest, so a hidden one hides the id.
                return (!hidden).then_some(path);
            }
        }
        None
    }
}

/// Bounded recursive lookup for nested or hyphenated subdirectory desktop IDs
/// (e.g. `org/my-app/foo.desktop` matching `org-my-app-foo.desktop`). Checks direct files
/// before subdirectories, never follows directory symlinks, and rejects `.` / `..` /
/// dot-prefixed segments.
fn find_nested_desktop_file(dir: &Path, remaining_id: &str, depth: usize) -> Option<PathBuf> {
    if depth > 4 || remaining_id.is_empty() || remaining_id.starts_with('.') {
        return None;
    }
    let direct = dir.join(remaining_id);
    if direct.is_file() {
        return Some(direct);
    }
    for (i, _) in remaining_id.match_indices('-') {
        let sub = &remaining_id[..i];
        let rest = &remaining_id[i + 1..];
        if sub.is_empty()
            || rest.is_empty()
            || sub == "."
            || sub == ".."
            || sub.starts_with('.')
            || rest.starts_with('.')
        {
            continue;
        }
        let sub_dir = dir.join(sub);
        if fs::symlink_metadata(&sub_dir).is_ok_and(|md| md.is_dir())
            && let Some(found) = find_nested_desktop_file(&sub_dir, rest, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

/// The `XDG_CURRENT_DESKTOP` entries that are safe in a file name, lowercased. Others
/// (`../evil`, `/abs`) are skipped: each becomes part of a path ZXraw writes.
fn desktops_from(value: &str) -> Vec<String> {
    value
        .split(':')
        .map(str::to_ascii_lowercase)
        .filter(|desktop| {
            let safe = is_safe_desktop(desktop);
            if !safe && !desktop.is_empty() {
                tracing::warn!("XDG_CURRENT_DESKTOP entry {desktop:?} skipped: not a plain name");
            }
            safe
        })
        .collect()
}

/// Non-empty, only `[a-z0-9_.-]`, not `.` or `..`.
pub(crate) fn is_safe_desktop(desktop: &str) -> bool {
    !desktop.is_empty()
        && desktop != "."
        && desktop != ".."
        && desktop
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

fn is_desktop_id(id: &str) -> bool {
    id.ends_with(".desktop") && !id.contains('/') && !id.starts_with('.') && id.len() > ".desktop".len()
}

/// The app that opens `mime`: its desktop id and its `Name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultHandler {
    pub desktop_id: String,
    pub name: String,
    /// The app supports the type: its `MimeType` lists it, or an `[Added Associations]` entry
    /// does. Some desktops skip a default that does not.
    pub supports: bool,
}

impl DefaultHandler {
    /// ZXraw Explorer is the default and supports the type.
    pub fn is_zxraw(&self) -> bool {
        self.desktop_id == DESKTOP_ID && self.supports
    }
}

/// The default app for `mime`, or `None` when no list names an installed one (the desktop
/// then picks one itself from the apps that support the type).
pub fn default_for(dirs: &XdgDirs, mime: &str) -> Option<DefaultHandler> {
    defaults_for(dirs, &[mime]).pop().flatten()
}

/// The `Name` and `MimeType` list of an installed desktop file.
fn app_info(dirs: &XdgDirs, id: &str) -> Option<(String, Vec<String>)> {
    let path = dirs.find_desktop_file(id)?;
    let text = fs::read_to_string(&path).unwrap_or_default();
    let name = entry_value(&text, "Name")
        .map(|name| unescape(&name))
        .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string());
    Some((name, listed_types(&text)))
}

fn listed_types(desktop_entry: &str) -> Vec<String> {
    entry_value(desktop_entry, "MimeType")
        .map(|value| split_ids(&value).map(str::to_string).collect())
        .unwrap_or_default()
}

/// [`default_for`] for several types, reading each list once.
pub fn defaults_for(dirs: &XdgDirs, mimes: &[&str]) -> Vec<Option<DefaultHandler>> {
    let legacy = std::iter::once(&dirs.data_home)
        .chain(&dirs.data_dirs)
        .map(|dir| dir.join("applications/defaults.list"));
    let lists: Vec<KeyFile> = dirs
        .mimeapps_files()
        .into_iter()
        .chain(legacy)
        .filter_map(|file| fs::read_to_string(file).ok())
        .map(|text| KeyFile::parse(&text))
        .collect();
    let mut apps: BTreeMap<String, Option<(String, Vec<String>)>> = BTreeMap::new();
    mimes
        .iter()
        .map(|&mime| {
            lists.iter().find_map(|list| {
                let value = list.get(DEFAULTS, mime)?;
                split_ids(&value).find_map(|id| {
                    let (name, types) = apps
                        .entry(id.to_string())
                        .or_insert_with(|| app_info(dirs, id))
                        .clone()?;
                    let added = lists.iter().any(|list| {
                        list.get(ADDED, mime)
                            .is_some_and(|value| split_ids(&value).any(|a| a == id))
                    });
                    Some(DefaultHandler {
                        desktop_id: id.to_string(),
                        name,
                        supports: added || types.iter().any(|t| t == mime),
                    })
                })
            })
        })
        .collect()
}

/// Makes ZXraw Explorer the default for every type in `mimes`. Refuses while no
/// `zxraw.desktop` is installed, so no type is ever pointed at a missing entry.
///
/// In each changed file, and recorded first so [`restore_defaults`] can undo exactly that:
/// * the `[Default Applications]` value becomes ZXraw first, then what was there;
/// * a type the installed `zxraw.desktop` does not list (an older or a custom entry) gets
///   ZXraw under `[Added Associations]`, so the default counts as supported;
/// * ZXraw is taken out of the type's `[Removed Associations]`.
///
/// A value already recorded from before ZXraw took the type over is kept.
pub fn set_defaults(dirs: &XdgDirs, mimes: &[&str], record: &Path) -> Result<()> {
    let Some(entry) = dirs.find_desktop_file(DESKTOP_ID) else {
        return Err(WinError::Invalid(
            "zxraw.desktop is not installed; add ZXraw Explorer to the applications menu first".into(),
        ));
    };
    let listed = listed_types(&fs::read_to_string(&entry).unwrap_or_default());
    let mut records = Records::load(record, dirs)?;
    let mut targets = vec![dirs.user_mimeapps()];
    for desktop in dirs.desktops.iter().filter(|d| is_safe_desktop(d)) {
        targets.push(dirs.config_home.join(format!("{desktop}-mimeapps.list")));
    }
    for (index, file) in targets.iter().enumerate() {
        let main = index == 0;
        // The same check the restore applies to its record: only the user's own lists.
        if !is_user_mimeapps(dirs, file) {
            if main {
                return Err(WinError::Invalid(format!(
                    "{} is not the user's mimeapps.list",
                    file.display()
                )));
            }
            tracing::warn!("{} skipped: not the user's own mimeapps list", file.display());
            continue;
        }
        // A desktop-specific file is changed only where it would override ours.
        if !main && !file.exists() {
            continue;
        }
        let edited = edit_file(
            file,
            |keys| {
                let mut recs = records.clone();
                let mut changed = false;
                for &mime in mimes {
                    let current = keys.get(DEFAULTS, mime);
                    if !main && current.is_none() {
                        continue;
                    }
                    let ours = current
                        .as_deref()
                        .is_some_and(|value| split_ids(value).next() == Some(DESKTOP_ID));
                    if !(ours && recs.get(Kind::Default, mime, file).is_some()) {
                        recs.insert(Kind::Default, mime, file, current.clone());
                    }
                    let others = current.as_deref().map(split_ids).into_iter().flatten();
                    let value = join_ids(
                        std::iter::once(DESKTOP_ID).chain(others.filter(|id| *id != DESKTOP_ID)),
                    );
                    if current != value {
                        keys.set(DEFAULTS, mime, value.as_deref());
                        changed = true;
                    }
                    if !listed.iter().any(|t| t == mime) {
                        let added = keys.get(ADDED, mime);
                        if !added.as_deref().is_some_and(|v| split_ids(v).any(|id| id == DESKTOP_ID)) {
                            if recs.get(Kind::Added, mime, file).is_none() {
                                recs.insert(Kind::Added, mime, file, added.clone());
                            }
                            let ids = added.as_deref().map(split_ids).into_iter().flatten();
                            keys.set(ADDED, mime, join_ids(ids.chain([DESKTOP_ID])).as_deref());
                            changed = true;
                        }
                    }
                    // An explicit "not this app" would hide the default in some desktops.
                    if let Some(removed) = keys.get(REMOVED, mime)
                        && split_ids(&removed).any(|id| id == DESKTOP_ID)
                    {
                        if recs.get(Kind::Removed, mime, file).is_none() {
                            recs.insert(Kind::Removed, mime, file, Some(removed.clone()));
                        }
                        let rest = join_ids(split_ids(&removed).filter(|id| *id != DESKTOP_ID));
                        keys.set(REMOVED, mime, rest.as_deref());
                        changed = true;
                    }
                }
                Ok(changed.then_some(recs))
            },
            // Recorded before the file is replaced: a crash in between leaves a record of a
            // change not made, which restore ignores (the type is not ZXraw's).
            |recs| recs.save(record),
        )?;
        if let Some(recs) = edited {
            records = recs;
        }
    }
    Ok(())
}

/// Turns ZXraw Explorer off for every type in `mimes`, undoing what [`set_defaults`]
/// recorded: the previous default (leaving out apps that are no longer installed, or no entry
/// at all so the system default applies), ZXraw's `[Added Associations]` addition, and its
/// `[Removed Associations]` entry. A type the user has since given to another app keeps that
/// app. A type ZXraw opens without a record loses ZXraw from its entry. A file's records are
/// dropped only once that file was written. A damaged record file refuses the whole restore
/// ([`is_damaged_record`]).
pub fn restore_defaults(dirs: &XdgDirs, mimes: &[&str], record: &Path) -> Result<()> {
    let mut records = Records::load(record, dirs)?;
    let main = dirs.user_mimeapps();
    let mut files = vec![main.clone()];
    for r in &records.entries {
        if mimes.contains(&r.mime.as_str()) && !files.contains(&r.file) {
            files.push(r.file.clone());
        }
    }
    for file in files {
        if !is_user_mimeapps(dirs, &file) {
            return Err(WinError::Invalid(format!(
                "{} is not the user's mimeapps.list",
                file.display()
            )));
        }
        if file.exists() {
            edit_file(
                &file,
                |keys| {
                    let mut changed = false;
                    for &mime in mimes {
                        changed |= restore_type(dirs, keys, &records, mime, &file, file == main);
                    }
                    Ok(changed.then_some(()))
                },
                |_| Ok(()),
            )?;
        }
        records
            .entries
            .retain(|r| !(r.file == file && mimes.contains(&r.mime.as_str())));
        records.save(record)?;
    }
    Ok(())
}

/// One type in one file for [`restore_defaults`]. Returns whether `keys` changed.
fn restore_type(dirs: &XdgDirs, keys: &mut KeyFile, records: &Records, mime: &str, file: &Path, main: bool) -> bool {
    let mut changed = false;
    let recorded = records.get(Kind::Default, mime, file).map(|r| r.previous.clone());
    if let Some(current) = keys.get(DEFAULTS, mime)
        && split_ids(&current).next() == Some(DESKTOP_ID)
        && (recorded.is_some() || main)
    {
        // Recorded: what was there. Unrecorded: the entry without ZXraw.
        let base = recorded.clone().unwrap_or_else(|| Some(current.clone()));
        let usable = |id: &&str| *id != DESKTOP_ID && dirs.find_desktop_file(id).is_some();
        let restored = base.as_deref().and_then(|value| {
            if recorded.is_some() && split_ids(value).all(|id| usable(&id)) {
                // Everything recorded is still there: the line goes back as it was.
                Some(value.to_string()).filter(|v| split_ids(v).next().is_some())
            } else {
                join_ids(split_ids(value).filter(usable))
            }
        });
        keys.set(DEFAULTS, mime, restored.as_deref());
        changed = true;
    }
    if records.get(Kind::Added, mime, file).is_some()
        && let Some(added) = keys.get(ADDED, mime)
        && split_ids(&added).any(|id| id == DESKTOP_ID)
    {
        let rest = join_ids(split_ids(&added).filter(|id| *id != DESKTOP_ID));
        keys.set(ADDED, mime, rest.as_deref());
        changed = true;
    }
    if let Some(r) = records.get(Kind::Removed, mime, file) {
        let current = keys.get(REMOVED, mime);
        if !current.as_deref().is_some_and(|v| split_ids(v).any(|id| id == DESKTOP_ID)) {
            let previous = r.previous.as_deref().unwrap_or_default();
            let written = join_ids(split_ids(previous).filter(|id| *id != DESKTOP_ID));
            let now = current.as_deref().and_then(|v| join_ids(split_ids(v)));
            let value = if now == written {
                // Untouched since: the line goes back as it was.
                r.previous.clone()
            } else {
                let ids = current.as_deref().map(split_ids).into_iter().flatten();
                join_ids(ids.chain([DESKTOP_ID]))
            };
            keys.set(REMOVED, mime, value.as_deref());
            changed = true;
        }
    }
    changed
}

/// An installed desktop application discovered from XDG `.desktop` files, for "Open with…".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    pub desktop_id: String,
    pub desktop_path: PathBuf,
    pub name: String,
    pub comment: Option<String>,
    pub exec: String,
    pub terminal: bool,
    pub is_default: bool,
    pub handles_mime: bool,
}

/// Fast extension-to-MIME fallback table used when `gio info` is unavailable or times out.
pub fn guess_mime_from_extension(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "heic" | "heif" => "image/heif",
        "avif" => "image/avif",
        "dng" => "image/x-adobe-dng",
        "cr2" => "image/x-canon-cr2",
        "cr3" => "image/x-canon-cr3",
        "nef" => "image/x-nikon-nef",
        "arw" => "image/x-sony-arw",
        "raf" => "image/x-fuji-raf",
        "orf" => "image/x-olympus-orf",
        "rw2" => "image/x-panasonic-rw2",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "m4a" | "aac" => "audio/aac",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "xz" => "application/x-xz",
        "zst" => "application/zstd",
        "rar" => "application/vnd.rar",
        "txt" | "log" | "cfg" | "conf" | "ini" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "ts" => "text/typescript",
        "rs" => "text/rust",
        "py" => "text/x-python",
        "sh" | "bash" => "application/x-shellscript",
        "c" | "h" => "text/x-csrc",
        "cpp" | "cc" | "hpp" => "text/x-c++src",
        "csv" => "text/csv",
        _ => "application/octet-stream",
    }
}

/// Determines the MIME type of `path` using `gio info` on Linux (with a short timeout) and
/// falling back to [`guess_mime_from_extension`].
pub fn mime_type_for_path(path: &Path) -> String {
    if path.is_dir() {
        return "inode/directory".into();
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(path_str) = path.to_str()
            && let Ok((true, stdout, _)) = crate::drives::linux::run_cmd_timeout(
                "gio",
                &["info", "-a", "standard::content-type", "--", path_str],
                std::time::Duration::from_millis(800),
            )
        {
            for line in stdout.lines() {
                if let Some(rest) = line.trim().strip_prefix("standard::content-type:") {
                    let mime = rest.trim();
                    if !mime.is_empty() && mime.contains('/') {
                        return mime.to_string();
                    }
                }
            }
        }
    }
    guess_mime_from_extension(path).to_string()
}

/// Recursively collects `(desktop_id, path)` entries under `root`, mapping subdirectories per
/// the Desktop Entry spec (`sub/app.desktop` -> `sub-app.desktop`). Never follows directory
/// symlinks, caps recursion depth, and visits files before subdirectories in sorted order so
/// root-level IDs deterministically take precedence over colliding subdir paths.
fn collect_desktop_entries(
    dir: &Path,
    prefix: &str,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        let name = ent.file_name().to_string_lossy().into_owned();
        if md.is_dir() {
            subdirs.push((name, path));
        } else if path.is_file() {
            files.push((name, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in files {
        let id = format!("{prefix}{name}");
        if is_desktop_id(&id) {
            out.push((id, path));
        }
    }
    for (name, path) in subdirs {
        let next_prefix = if prefix.is_empty() {
            format!("{name}-")
        } else {
            format!("{prefix}{name}-")
        };
        collect_desktop_entries(&path, &next_prefix, depth + 1, out);
    }
}

/// Lists installed XDG desktop applications for `mime`, sorted with the default app first,
/// then apps declaring support for `mime` (or its supertype), then other installed apps.
pub fn apps_for_mime(dirs: &XdgDirs, mime: &str) -> Vec<DesktopApp> {
    let default_id = default_for(dirs, mime).map(|h| h.desktop_id);
    let supertype = mime.split_once('/').map(|(t, _)| format!("{t}/*"));

    let lists: Vec<KeyFile> = dirs
        .mimeapps_files()
        .into_iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .map(|text| KeyFile::parse(&text))
        .collect();

    // Apply Added/Removed associations in `mimeapps_files()` precedence order: the highest
    // precedence file mentioning an app for `mime` decides (`Some(true)` = added, `Some(false)`
    // = removed).
    let mut assoc_override: BTreeMap<String, bool> = BTreeMap::new();
    for list in &lists {
        for group in [DEFAULTS, ADDED] {
            if let Some(v) = list.get(group, mime) {
                for id in split_ids(&v) {
                    assoc_override.entry(id.to_string()).or_insert(true);
                }
            }
        }
        if let Some(v) = list.get(REMOVED, mime) {
            for id in split_ids(&v) {
                assoc_override.entry(id.to_string()).or_insert(false);
            }
        }
    }

    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut apps = Vec::new();

    for app_dir in dirs.application_dirs() {
        let mut found = Vec::new();
        collect_desktop_entries(&app_dir, "", 0, &mut found);
        for (id, path) in found {
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let kf = KeyFile::parse(&text);
            if kf
                .get("Desktop Entry", "Hidden")
                .is_some_and(|v| v.trim() == "true")
                || kf
                    .get("Desktop Entry", "NoDisplay")
                    .is_some_and(|v| v.trim() == "true")
            {
                continue;
            }
            if let Some(ty) = kf.get("Desktop Entry", "Type")
                && ty.trim() != "Application"
            {
                continue;
            }
            let Some(exec) = kf
                .get("Desktop Entry", "Exec")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = kf
                .get("Desktop Entry", "Name")
                .map(|n| unescape(n.trim()))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string());
            let comment = kf
                .get("Desktop Entry", "Comment")
                .map(|c| unescape(c.trim()))
                .filter(|c| !c.is_empty());
            let terminal = kf
                .get("Desktop Entry", "Terminal")
                .is_some_and(|v| v.trim() == "true");
            let types = listed_types(&text);
            let is_default = default_id.as_deref() == Some(id.as_str());
            let declares_mime = types.iter().any(|t| {
                t == mime || supertype.as_deref() == Some(t.as_str())
            });
            let handles_mime = is_default
                || match assoc_override.get(&id).copied() {
                    Some(explicit) => explicit,
                    None => declares_mime,
                };

            apps.push(DesktopApp {
                desktop_id: id,
                desktop_path: path,
                name,
                comment,
                exec,
                terminal,
                is_default,
                handles_mime,
            });
        }
    }

    apps.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| b.handles_mime.cmp(&a.handles_mime))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    apps
}

/// Discovers the MIME type of `path` and all installed desktop apps on this Linux system.
pub fn apps_for_file(path: &Path) -> (String, Vec<DesktopApp>) {
    let mime = mime_type_for_path(path);
    let apps = XdgDirs::from_env()
        .map(|dirs| apps_for_mime(&dirs, &mime))
        .unwrap_or_default();
    (mime, apps)
}

/// Sets `desktop_id` as the user's default application for `mime` in
/// `$XDG_CONFIG_HOME/mimeapps.list` and any existing user-level `<desktop>-mimeapps.list`
/// that already overrides `mime` (matching [`set_defaults`]).
pub fn set_default_app_for_mime(dirs: &XdgDirs, mime: &str, desktop_id: &str) -> Result<()> {
    if !is_mime_type(mime) {
        return Err(WinError::Invalid(format!("invalid MIME type: {mime}")));
    }
    if !is_desktop_id(desktop_id) {
        return Err(WinError::Invalid(format!(
            "invalid desktop id: {desktop_id}"
        )));
    }
    let mut targets = vec![dirs.user_mimeapps()];
    for desktop in dirs.desktops.iter().filter(|d| is_safe_desktop(d)) {
        targets.push(dirs.config_home.join(format!("{desktop}-mimeapps.list")));
    }
    for (index, file) in targets.iter().enumerate() {
        let main = index == 0;
        if !is_user_mimeapps(dirs, file) {
            if main {
                return Err(WinError::Invalid(format!(
                    "{} is not the user's mimeapps.list",
                    file.display()
                )));
            }
            continue;
        }
        if !main && !file.exists() {
            continue;
        }
        edit_file(
            file,
            |keys| {
                let current = keys.get(DEFAULTS, mime);
                if !main && current.is_none() {
                    return Ok(None);
                }
                let others = current.as_deref().map(split_ids).into_iter().flatten();
                let value = join_ids(
                    std::iter::once(desktop_id).chain(others.filter(|id| *id != desktop_id)),
                );
                if current == value {
                    return Ok(None);
                }
                keys.set(DEFAULTS, mime, value.as_deref());
                Ok(Some(()))
            },
            |_| Ok(()),
        )?;
    }
    Ok(())
}

/// Parses a Desktop Entry `Exec=` line into `(program, args)` with field codes (`%f`, `%F`,
/// `%u`, `%U`, `%c`, `%k`, `%%`) expanded for `target`, without invoking a shell.
pub fn expand_exec_args(
    exec: &str,
    target: &Path,
    desktop_path: &Path,
    app_name: &str,
) -> Option<(String, Vec<std::ffi::OsString>)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => in_quotes = !in_quotes,
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }

    let program = tokens.remove(0);
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let mut target_inserted = false;

    #[cfg(target_os = "linux")]
    let target_uri = crate::shell::linux::file_uri(target);
    #[cfg(not(target_os = "linux"))]
    let target_uri = format!("file://{}", target.to_string_lossy());

    for tok in tokens {
        match tok.as_str() {
            "%f" | "%F" => {
                args.push(target.as_os_str().to_os_string());
                target_inserted = true;
            }
            "%u" | "%U" => {
                args.push(std::ffi::OsString::from(&target_uri));
                target_inserted = true;
            }
            "%c" => args.push(std::ffi::OsString::from(app_name)),
            "%k" => args.push(desktop_path.as_os_str().to_os_string()),
            // Deprecated or icon field codes are dropped cleanly.
            "%i" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            other => {
                // Handle embedded `%f` / `%u` / `%%` inside an argument (e.g. `--file=%f`).
                if other.contains('%') {
                    let mut expanded = String::new();
                    let mut it = other.chars();
                    while let Some(ch) = it.next() {
                        if ch == '%' {
                            match it.next() {
                                Some('%') => expanded.push('%'),
                                Some('f' | 'F') => {
                                    expanded.push_str(&target.to_string_lossy());
                                    target_inserted = true;
                                }
                                Some('u' | 'U') => {
                                    expanded.push_str(&target_uri);
                                    target_inserted = true;
                                }
                                Some('c') => expanded.push_str(app_name),
                                Some('k') => expanded.push_str(&desktop_path.to_string_lossy()),
                                Some(_) | None => {}
                            }
                        } else {
                            expanded.push(ch);
                        }
                    }
                    if !expanded.is_empty() {
                        args.push(std::ffi::OsString::from(expanded));
                    }
                } else {
                    args.push(std::ffi::OsString::from(other));
                }
            }
        }
    }

    if !target_inserted {
        args.push(target.as_os_str().to_os_string());
    }
    Some((program, args))
}

/// Launches `app` with `target` on Linux using `gio launch` first (checking briefly for
/// immediate launch errors), falling back to spawning the parsed `Exec=` argument vector
/// directly (or via the user's terminal emulator when `app.terminal` is true).
#[cfg(target_os = "linux")]
pub fn launch_desktop_app(app: &DesktopApp, target: &Path) -> Result<()> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let cwd = if target.is_dir() {
        Some(target)
    } else {
        target.parent().filter(|p| p.is_dir())
    };

    // Try `gio launch <desktop_file> <target>` first (handles Flatpak, Terminal=true, DBus).
    let mut gio = Command::new("gio");
    gio.arg("launch")
        .arg(&app.desktop_path)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        gio.current_dir(dir);
    }
    if let Ok(mut child) = gio.spawn() {
        // Immediately drain stderr on a background thread (keeping only the first 4 KiB) so a
        // launched GUI app that inherits stderr can never block on a full pipe or get SIGPIPE.
        let (err_tx, err_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = std::thread::Builder::new()
                .name("forge-gio-stderr".into())
                .spawn(move || {
                    let mut kept = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stderr.read(&mut chunk) {
                            Ok(0) => break,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                            Ok(n) => {
                                if kept.len() < 4096 {
                                    let room = 4096 - kept.len();
                                    kept.extend_from_slice(&chunk[..n.min(room)]);
                                }
                            }
                        }
                    }
                    let _ = err_tx.send(kept);
                });
        } else {
            let _ = err_tx.send(Vec::new());
        }

        let deadline = Instant::now() + Duration::from_millis(150);
        let mut quick_exit = None;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    quick_exit = Some(status);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(_) => break,
            }
        }
        match quick_exit {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                let err_buf = err_rx
                    .recv_timeout(Duration::from_millis(200))
                    .unwrap_or_default();
                tracing::debug!(
                    "gio launch exited with {status} ({}); falling back to Exec=",
                    String::from_utf8_lossy(&err_buf).trim()
                );
            }
            None => {
                let _ = std::thread::Builder::new()
                    .name("reap gio-launch".into())
                    .spawn(move || {
                        let _ = child.wait();
                    });
                return Ok(());
            }
        }
    }

    // Fallback: direct argument-vector spawn from Exec=.
    let Some((program, args)) =
        expand_exec_args(&app.exec, target, &app.desktop_path, &app.name)
    else {
        return Err(WinError::Invalid(format!(
            "application {} has no runnable Exec line",
            app.name
        )));
    };
    if app.terminal {
        return crate::shell::linux::open_command_in_terminal(cwd, &program, &args);
    }
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().map_err(|source| WinError::Io {
        op: "launch application",
        path: PathBuf::from(program),
        source,
    })?;
    let _ = std::thread::Builder::new()
        .name("reap xdg-app".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn launch_desktop_app(_app: &DesktopApp, _target: &Path) -> Result<()> {
    Err(WinError::Unsupported)
}

/// The applications menu entry for ZXraw Explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    /// No `zxraw.desktop` is installed.
    Missing,
    /// Installed by a package or by the user themselves: never changed here.
    Installed(PathBuf),
    /// Written by [`install_menu_entry`]. `current` is false when its `Exec` no longer
    /// starts the running copy (the AppImage moved).
    Ours { path: PathBuf, current: bool },
}

/// The menu entry for ZXraw Explorer, compared against `exe` (see [`launcher`]).
pub fn menu_entry(dirs: &XdgDirs, exe: &Path) -> MenuEntry {
    let Some(path) = dirs.find_desktop_file(DESKTOP_ID) else {
        return MenuEntry::Missing;
    };
    let text = fs::read_to_string(&path).unwrap_or_default();
    let generated = entry_value(&text, GENERATED_KEY).is_some_and(|v| v.trim() == "true");
    if !generated || path != dirs.user_applications().join(DESKTOP_ID) {
        return MenuEntry::Installed(path);
    }
    let current = entry_value(&text, "Exec").is_some_and(|exec| exec == exec_line(exe));
    MenuEntry::Ours { path, current }
}

/// The program a menu entry should start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launcher {
    /// The AppImage file (`$APPIMAGE`), else this executable.
    Path(PathBuf),
    /// `$APPIMAGE` names a file that is no longer there: the AppImage was moved or deleted
    /// while running. This executable is inside its temporary mount, so it is no answer.
    AppImageGone(PathBuf),
    /// No path at all.
    Unknown,
}

/// The [`Launcher`] for this process.
pub fn launcher() -> Launcher {
    launcher_from(std::env::var_os("APPIMAGE"), std::env::current_exe().ok())
}

fn launcher_from(appimage: Option<std::ffi::OsString>, exe: Option<PathBuf>) -> Launcher {
    match appimage.filter(|value| !value.is_empty()).map(PathBuf::from) {
        Some(path) if path.is_absolute() && path.is_file() => Launcher::Path(path),
        Some(path) => Launcher::AppImageGone(path),
        None => exe.map_or(Launcher::Unknown, Launcher::Path),
    }
}

/// The icon name of the generated entry. Not `zxraw`: the user's or a package's
/// `zxraw.png` is never replaced or removed.
pub const ICON_NAME: &str = "zxraw-appimage";

/// The `zxraw.desktop` text for a copy that is started as `exe`: the packaged entry's
/// fields (with [`ICON_NAME`] as its icon), plus the marker that lets [`menu_entry`]
/// recognise it.
pub fn desktop_entry_text(exe: &Path, mime_types: &[&str]) -> String {
    let mimes: String = mime_types.iter().map(|m| format!("{m};")).collect();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.5\n\
         Name=ZXraw Explorer\n\
         GenericName=Photo and RAW browser\n\
         Comment=Browse, view and organise photos and RAW files\n\
         Exec={}\n\
         Icon={ICON_NAME}\n\
         Terminal=false\n\
         StartupNotify=true\n\
         StartupWMClass=zxraw\n\
         Categories=Graphics;Photography;\n\
         Keywords=photo;raw;image;viewer;camera;\n\
         MimeType={mimes}\n\
         {GENERATED_KEY}=true\n",
        exec_line(exe)
    )
}

/// `Exec` for `exe`: the path quoted per the Desktop Entry spec, then `%f`.
fn exec_line(exe: &Path) -> String {
    format!("{} %f", quote_exec_arg(&exe.to_string_lossy()))
}

/// One `Exec` argument, already escaped for the key file: always in double quotes, with `"`,
/// `` ` ``, `$` and `\` backslash-escaped inside them, `%` doubled, and then each backslash
/// doubled again as a string value needs.
pub fn quote_exec_arg(arg: &str) -> String {
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            '\r' => quoted.push_str("\\r"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Writes the menu entry for `exe` and the icons (`(size, png)`, into
/// `$XDG_DATA_HOME/icons/hicolor/<size>x<size>/apps/zxraw-appimage.png`), then refreshes the
/// desktop and icon caches when their tools are there. Refuses to replace an entry it did
/// not write.
pub fn install_menu_entry(
    dirs: &XdgDirs,
    exe: &Path,
    mime_types: &[&str],
    icons: &[(u32, &[u8])],
) -> Result<PathBuf> {
    let path = dirs.user_applications().join(DESKTOP_ID);
    if path.exists() && !is_generated(&path) {
        return Err(WinError::Invalid(format!(
            "{} exists and was not written by ZXraw Explorer",
            path.display()
        )));
    }
    for (size, png) in icons {
        let icon = icon_path(dirs, *size);
        // A file under our name that is none of our icons is someone else's: kept. The
        // entry still has the other sizes, or the theme's fallback.
        if let Ok(existing) = fs::read(&icon)
            && !icons.iter().any(|(_, ours)| existing == *ours)
        {
            tracing::warn!("{} kept: it is not an icon ZXraw Explorer wrote", icon.display());
            continue;
        }
        write_atomic(&icon, png)?;
    }
    write_atomic(&path, desktop_entry_text(exe, mime_types).as_bytes())?;
    refresh_caches(dirs);
    Ok(path)
}

fn is_generated(path: &Path) -> bool {
    fs::read_to_string(path)
        .is_ok_and(|text| entry_value(&text, GENERATED_KEY).is_some_and(|v| v.trim() == "true"))
}

/// Removes the entry [`install_menu_entry`] wrote, and each icon whose content is still the
/// one written (`icons`). The caller restores the defaults first: a type left pointing at
/// `zxraw.desktop` would point at nothing.
pub fn remove_menu_entry(dirs: &XdgDirs, icons: &[(u32, &[u8])]) -> Result<()> {
    let path = dirs.user_applications().join(DESKTOP_ID);
    if !is_generated(&path) {
        return Ok(());
    }
    fs::remove_file(&path).map_err(|source| io_err("remove the menu entry", &path, source))?;
    for (size, png) in icons {
        let icon = icon_path(dirs, *size);
        if fs::read(&icon).is_ok_and(|bytes| bytes == *png) {
            fs::remove_file(&icon).map_err(|source| io_err("remove the icon", &icon, source))?;
        }
    }
    refresh_caches(dirs);
    Ok(())
}

fn icon_path(dirs: &XdgDirs, size: u32) -> PathBuf {
    dirs.data_home
        .join(format!("icons/hicolor/{size}x{size}/apps/{ICON_NAME}.png"))
}

/// Best effort: menus pick the change up without these too, only later.
fn refresh_caches(dirs: &XdgDirs) {
    let run = |program: &str, args: &[&std::ffi::OsStr]| {
        match std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if !status.success() => tracing::debug!("{program} exited with {status}"),
            Ok(_) => {}
            Err(error) => tracing::debug!("{program} not run: {error}"),
        }
    };
    let applications = dirs.user_applications();
    run("update-desktop-database", &[applications.as_os_str()]);
    let icons = dirs.data_home.join("icons/hicolor");
    if icons.is_dir() {
        run(
            "gtk-update-icon-cache",
            &["-f".as_ref(), "-t".as_ref(), "-q".as_ref(), icons.as_os_str()],
        );
    }
}

fn split_ids(value: &str) -> impl Iterator<Item = &str> {
    value.split(';').map(str::trim).filter(|id| !id.is_empty())
}

fn join_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Option<String> {
    let value: String = ids.map(|id| format!("{id};")).collect();
    (!value.is_empty()).then_some(value)
}

/// A `[Desktop Entry]` key's value as written (escapes kept, so `Exec` compares exactly).
fn entry_value(text: &str, key: &str) -> Option<String> {
    KeyFile::parse(text).get("Desktop Entry", key)
}

/// A string value with its escapes (`\s`, `\n`, `\t`, `\r`, `\\`) resolved, for display.
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// A key file as lines, so a rewrite keeps comments, order and unknown keys as they were.
#[derive(Debug, Default, Clone)]
pub(crate) struct KeyFile {
    lines: Vec<Line>,
}

#[derive(Debug, Clone)]
enum Line {
    Group(String),
    Entry { key: String, value: String },
    Other(String),
}

impl KeyFile {
    pub(crate) fn parse(text: &str) -> Self {
        let lines = text
            .lines()
            .map(|line| {
                let trimmed = line.trim();
                if trimmed.starts_with('[') && trimmed.ends_with(']') {
                    Line::Group(trimmed[1..trimmed.len() - 1].to_string())
                } else if !trimmed.starts_with('#')
                    && let Some((key, value)) = line.split_once('=')
                {
                    Line::Entry {
                        key: key.trim().to_string(),
                        value: value.trim_start().to_string(),
                    }
                } else {
                    Line::Other(line.to_string())
                }
            })
            .collect();
        Self { lines }
    }

    /// The first value of `key` in the first `[group]` that has it (a duplicate group's keys
    /// count as part of the group, as GLib reads them).
    pub(crate) fn get(&self, group: &str, key: &str) -> Option<String> {
        let mut inside = false;
        for line in &self.lines {
            match line {
                Line::Group(name) => inside = name == group,
                Line::Entry { key: k, value } if inside && k == key => return Some(value.clone()),
                _ => {}
            }
        }
        None
    }

    /// Sets (or with `None` removes) `key` in `group`, adding the group at the end when it is
    /// missing. Every other copy of the key in that group is removed, so the file is not
    /// left with two values for one type.
    pub(crate) fn set(&mut self, group: &str, key: &str, value: Option<&str>) {
        let mut inside = false;
        let mut first_group_end = None;
        let mut placed = false;
        let mut keep = Vec::with_capacity(self.lines.len() + 2);
        for line in self.lines.drain(..) {
            match &line {
                Line::Group(name) => {
                    if inside && first_group_end.is_none() {
                        first_group_end = Some(keep.len());
                    }
                    inside = name == group;
                }
                Line::Entry { key: k, .. } if inside && k == key => {
                    if let (false, Some(value)) = (placed, value) {
                        keep.push(Line::Entry {
                            key: key.to_string(),
                            value: value.to_string(),
                        });
                    }
                    placed = true;
                    continue;
                }
                _ => {}
            }
            keep.push(line);
        }
        if inside && first_group_end.is_none() {
            first_group_end = Some(keep.len());
        }
        self.lines = keep;
        let (false, Some(value)) = (placed, value) else {
            return;
        };
        let entry = Line::Entry {
            key: key.to_string(),
            value: value.to_string(),
        };
        match first_group_end {
            Some(mut at) => {
                // After the group's last entry, before trailing blank lines.
                while at > 0 && matches!(&self.lines[at - 1], Line::Other(t) if t.trim().is_empty()) {
                    at -= 1;
                }
                self.lines.insert(at, entry);
            }
            None => {
                if self.lines.last().is_some_and(|l| !matches!(l, Line::Other(t) if t.trim().is_empty())) {
                    self.lines.push(Line::Other(String::new()));
                }
                self.lines.push(Line::Group(group.to_string()));
                self.lines.push(entry);
            }
        }
    }

    pub(crate) fn render(&self) -> String {
        let mut text = String::new();
        for line in &self.lines {
            match line {
                Line::Group(name) => text.push_str(&format!("[{name}]")),
                Line::Entry { key, value } => text.push_str(&format!("{key}={value}")),
                Line::Other(raw) => text.push_str(raw),
            }
            text.push('\n');
        }
        text
    }
}

/// Which part of a `mimeapps.list` a record undoes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The `[Default Applications]` value before ZXraw took the type over.
    Default,
    /// ZXraw was added under `[Added Associations]` (the previous value is kept for reference).
    Added,
    /// ZXraw was taken out of `[Removed Associations]`; the value it had then.
    Removed,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Default => "default",
            Kind::Added => "added",
            Kind::Removed => "removed",
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        [Kind::Default, Kind::Added, Kind::Removed]
            .into_iter()
            .find(|kind| kind.tag() == tag)
    }
}

#[derive(Debug, Clone)]
struct Record {
    kind: Kind,
    mime: String,
    file: PathBuf,
    previous: Option<String>,
}

/// The first line of a record file.
const RECORD_HEADER: &str = "# ZXraw Explorer: default apps to restore, version 2";

/// Starts the message of a refused record file (see [`is_damaged_record`]).
const DAMAGED: &str = "the record of the previous default apps is damaged";

/// Starts the message of an edit given up because another program kept changing the file.
const CHANGED: &str = "the default apps were changed by another program";

/// The record file could not be trusted, so nothing was restored or changed.
pub fn is_damaged_record(error: &WinError) -> bool {
    matches!(error, WinError::Invalid(message) if message.starts_with(DAMAGED))
}

/// Another program changed a `mimeapps.list` twice while ZXraw was writing it.
pub fn is_changed_by_another_program(error: &WinError) -> bool {
    matches!(error, WinError::Invalid(message) if message.starts_with(CHANGED))
}

/// What ZXraw changed, one line per (kind, type, file): `kind<TAB>type<TAB>file<TAB>=value`,
/// or `!` for "no entry", under [`RECORD_HEADER`].
#[derive(Debug, Default, Clone)]
struct Records {
    entries: Vec<Record>,
}

impl Records {
    /// Reads the record. Any line that is not exactly as written, a type that is not
    /// `type/subtype`, or a file other than the user's own `mimeapps.list` or
    /// `<desktop>-mimeapps.list` refuses the whole file: a partly trusted record could put
    /// back the wrong app or write somewhere else.
    fn load(path: &Path, dirs: &XdgDirs) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                return Err(damaged(path, 0, "not UTF-8"));
            }
            Err(source) => return Err(io_err("read the default-app record", path, source)),
        };
        let mut lines = text.lines();
        if lines.next() != Some(RECORD_HEADER) {
            return Err(damaged(path, 1, "unknown header"));
        }
        let mut entries = Vec::new();
        for (index, line) in lines.enumerate() {
            let number = index + 2;
            let fields: Vec<&str> = line.split('\t').collect();
            let [kind, mime, file, previous] = fields[..] else {
                return Err(damaged(path, number, "not four fields"));
            };
            let kind = Kind::from_tag(kind).ok_or_else(|| damaged(path, number, "unknown kind"))?;
            if !is_mime_type(mime) {
                return Err(damaged(path, number, "not a MIME type"));
            }
            let file = PathBuf::from(file);
            if !is_user_mimeapps(dirs, &file) {
                return Err(damaged(path, number, "not the user's mimeapps.list"));
            }
            let previous = match previous {
                "!" => None,
                value => Some(
                    value
                        .strip_prefix('=')
                        .ok_or_else(|| damaged(path, number, "bad value"))?
                        .to_string(),
                ),
            };
            if entries
                .iter()
                .any(|r: &Record| r.kind == kind && r.mime == mime && r.file == file)
            {
                return Err(damaged(path, number, "duplicate record"));
            }
            entries.push(Record {
                kind,
                mime: mime.to_string(),
                file,
                previous,
            });
        }
        Ok(Self { entries })
    }

    fn get(&self, kind: Kind, mime: &str, file: &Path) -> Option<&Record> {
        self.entries
            .iter()
            .find(|r| r.kind == kind && r.mime == mime && r.file == file)
    }

    fn insert(&mut self, kind: Kind, mime: &str, file: &Path, previous: Option<String>) {
        self.entries
            .retain(|r| !(r.kind == kind && r.mime == mime && r.file == file));
        self.entries.push(Record {
            kind,
            mime: mime.to_string(),
            file: file.to_path_buf(),
            previous,
        });
    }

    fn save(&self, path: &Path) -> Result<()> {
        if self.entries.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(io_err("remove the default-app record", path, source)),
            };
        }
        let mut text = format!("{RECORD_HEADER}\n");
        for r in &self.entries {
            let value = match &r.previous {
                Some(value) => format!("={value}"),
                None => "!".to_string(),
            };
            text.push_str(&format!("{}\t{}\t{}\t{value}\n", r.kind.tag(), r.mime, r.file.display()));
        }
        write_atomic(path, text.as_bytes())
    }
}

fn damaged(path: &Path, line: usize, why: &str) -> WinError {
    WinError::Invalid(format!("{DAMAGED} ({}, line {line}: {why})", path.display()))
}

/// `type/subtype`, both RFC 6838 restricted names.
fn is_mime_type(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part.len() <= 127
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
    };
    matches!(text.split_once('/'), Some((kind, sub)) if token(kind) && token(sub))
}

/// `$XDG_CONFIG_HOME/mimeapps.list` or `$XDG_CONFIG_HOME/<desktop>-mimeapps.list`, compared
/// after resolving links and `..`.
fn is_user_mimeapps(dirs: &XdgDirs, file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let named = name == "mimeapps.list"
        || name
            .strip_suffix("-mimeapps.list")
            .is_some_and(|desktop| is_safe_desktop(desktop) && !desktop.starts_with('.'));
    let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    named
        && file.is_absolute()
        && file
            .parent()
            .is_some_and(|parent| resolve(parent) == resolve(&dirs.config_home))
}

/// What tells one version of a file from the next: device, inode, size, modified time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp(u64, u64, u64, i64, i64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(Stamp(meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec()))
    }
    #[cfg(not(unix))]
    {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        Some(Stamp(0, 0, meta.len(), modified.as_secs() as i64, modified.subsec_nanos() as i64))
    }
}

/// Reads the key file at `path` (empty when missing), lets `edit` change it, and replaces
/// the file, unless it changed in between (another program saved its own default): then
/// the edit runs again on the new content, and if the file changes once more it gives up
/// with [`is_changed_by_another_program`]. `edit` returns `None` for "nothing to write";
/// `commit` runs with its result right before the file is replaced.
fn edit_file<R>(
    path: &Path,
    mut edit: impl FnMut(&mut KeyFile) -> Result<Option<R>>,
    mut commit: impl FnMut(&R) -> Result<()>,
) -> Result<Option<R>> {
    for _attempt in 0..2 {
        let before = stamp(path);
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(source) => return Err(io_err("read mimeapps.list", path, source)),
        };
        let mut keys = KeyFile::parse(&text);
        let Some(result) = edit(&mut keys)? else {
            return Ok(None);
        };
        commit(&result)?;
        if write_atomic_if_unchanged(path, keys.render().as_bytes(), before.as_ref())? {
            return Ok(Some(result));
        }
        tracing::info!("{} changed while it was being edited; reading it again", path.display());
    }
    Err(WinError::Invalid(format!(
        "{CHANGED} while ZXraw was saving {}; try again",
        path.display()
    )))
}

#[cfg(test)]
thread_local! {
    /// Tests: runs right before the rename, to change the file behind the writer's back.
    static BEFORE_RENAME: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Replaces `path` with `bytes` through a temp file in the same folder and a rename, so a
/// reader never sees half a file. Follows a symlinked `mimeapps.list` to its target.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_checked(path, bytes, None).map(|_| ())
}

/// [`write_atomic`], but only when the file still has the stamp `before` (`None`: missing).
/// Returns false, writing nothing, when it changed.
fn write_atomic_if_unchanged(path: &Path, bytes: &[u8], before: Option<&Stamp>) -> Result<bool> {
    write_atomic_checked(path, bytes, Some(before))
}

fn write_atomic_checked(path: &Path, bytes: &[u8], expect: Option<Option<&Stamp>>) -> Result<bool> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .ok_or_else(|| WinError::Invalid(format!("no folder for {}", target.display())))?;
    fs::create_dir_all(dir).map_err(|source| io_err("create folder", dir, source))?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = dir.join(format!(".{name}.zxraw-{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Ok(meta) = fs::metadata(&target) {
            fs::set_permissions(&temp, meta.permissions())?;
        }
        #[cfg(test)]
        BEFORE_RENAME.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(&target);
            }
        });
        if let Some(expected) = expect
            && stamp(&target).as_ref() != expected
        {
            fs::remove_file(&temp)?;
            return Ok(false);
        }
        fs::rename(&temp, &target)?;
        Ok(true)
    })();
    result.map_err(|source| {
        let _ = fs::remove_file(&temp);
        io_err("write", &target, source)
    })
}

fn io_err(op: &'static str, path: &Path, source: std::io::Error) -> WinError {
    WinError::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Env {
        _root: tempfile::TempDir,
        dirs: XdgDirs,
        record: PathBuf,
    }

    fn env(desktops: &[&str]) -> Env {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let dirs = XdgDirs {
            config_home: p.join("config"),
            config_dirs: vec![p.join("etc-xdg")],
            data_home: p.join("data"),
            data_dirs: vec![p.join("usr-local-share"), p.join("usr-share")],
            desktops: desktops.iter().map(|d| d.to_string()).collect(),
        };
        let record = p.join("profile/linux-default-apps.tsv");
        Env { _root: root, dirs, record }
    }

    fn app(dir: &Path, id: &str, name: &str) {
        let path = dir.join("applications").join(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("[Desktop Entry]\nType=Application\nName={name}\nExec={name}\n")).unwrap();
    }

    /// A `zxraw.desktop` that lists the types the tests use.
    fn zxraw(dir: &Path) {
        write(
            &dir.join("applications").join(DESKTOP_ID),
            "[Desktop Entry]\nName=ZXraw\nExec=zxraw %f\nMimeType=image/jpeg;image/png;image/gif;image/tiff;inode/directory;\n",
        );
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    fn id(dirs: &XdgDirs, mime: &str) -> Option<String> {
        default_for(dirs, mime).map(|h| h.desktop_id)
    }

    #[test]
    fn precedence_follows_the_mime_apps_spec() {
        let e = env(&["x-cinnamon"]);
        let d = &e.dirs;
        app(&d.data_dirs[1], "nemo.desktop", "Files");
        app(&d.data_dirs[1], "xviewer.desktop", "Image Viewer");
        app(&d.data_home, "gimp.desktop", "GIMP");
        // System defaults, then a desktop-specific system file that wins over them.
        write(&d.data_dirs[1].join("applications/mimeapps.list"), "[Default Applications]\nimage/jpeg=gimp.desktop\n");
        write(&d.data_dirs[1].join("applications/x-cinnamon-mimeapps.list"), "[Default Applications]\nimage/jpeg=xviewer.desktop\n");
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("xviewer.desktop"));
        assert_eq!(default_for(d, "image/jpeg").unwrap().name, "Image Viewer");
        // /etc/xdg beats every data dir; a missing app falls through to the next id.
        write(&d.config_dirs[0].join("mimeapps.list"), "[Default Applications]\nimage/jpeg=gone.desktop;gimp.desktop;\n");
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("gimp.desktop"));
        // A list naming only missing apps falls through to the next file.
        write(&d.user_mimeapps(), "[Default Applications]\nimage/jpeg=gone.desktop\n");
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("gimp.desktop"));
        // Legacy defaults.list comes last.
        write(&d.data_dirs[1].join("applications/defaults.list"), "[Default Applications]\ninode/directory=nemo.desktop\n");
        assert_eq!(id(d, "inode/directory").as_deref(), Some("nemo.desktop"));
        assert_eq!(id(d, "image/png"), None);
        // Hidden=true hides an id; vendor-app.desktop may live in vendor/app.desktop.
        write(&d.data_home.join("applications/gimp.desktop"), "[Desktop Entry]\nName=GIMP\nHidden=true\n");
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("xviewer.desktop"));
        write(&d.data_dirs[0].join("applications/kde/okular.desktop"), "[Desktop Entry]\nName=Okular\n");
        assert!(d.find_desktop_file("kde-okular.desktop").is_some());
    }

    #[test]
    fn set_and_restore_round_trip_keeps_other_entries() {
        let e = env(&[]);
        let d = &e.dirs;
        app(&d.data_dirs[1], "xviewer.desktop", "Image Viewer");
        app(&d.data_dirs[1], "nemo.desktop", "Files");
        assert!(set_defaults(d, &["image/jpeg"], &e.record).is_err(), "refused before zxraw.desktop exists");
        zxraw(&d.data_home);
        let original = "# my comment\n[Default Applications]\nimage/jpeg=xviewer.desktop;\ntext/plain=gedit.desktop\n\n[Added Associations]\nimage/jpeg=xviewer.desktop;gimp.desktop;\n\n[Removed Associations]\nimage/png=zxraw.desktop;\n";
        write(&d.user_mimeapps(), original);
        set_defaults(d, &["image/jpeg", "image/png", "inode/directory"], &e.record).unwrap();
        for mime in ["image/jpeg", "image/png", "inode/directory"] {
            assert_eq!(id(d, mime).as_deref(), Some(DESKTOP_ID), "{mime}");
        }
        let text = read(&d.user_mimeapps());
        assert!(text.starts_with("# my comment\n[Default Applications]\nimage/jpeg=zxraw.desktop;xviewer.desktop;\n"), "{text}");
        assert!(text.contains("text/plain=gedit.desktop\n"));
        assert!(text.contains("[Added Associations]\nimage/jpeg=xviewer.desktop;gimp.desktop;\n"));
        assert!(!text.contains("image/png=zxraw.desktop;\n\n") && !text.contains("[Removed Associations]\nimage/png"), "{text}");
        // Setting again keeps the original record.
        set_defaults(d, &["image/jpeg"], &e.record).unwrap();
        restore_defaults(d, &["image/jpeg", "image/png", "inode/directory"], &e.record).unwrap();
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("xviewer.desktop"));
        assert_eq!(id(d, "image/png"), None);
        assert_eq!(id(d, "inode/directory"), None);
        let text = read(&d.user_mimeapps());
        assert!(text.contains("[Default Applications]\nimage/jpeg=xviewer.desktop;\ntext/plain=gedit.desktop\n"), "{text}");
        // The removed association ZXraw took out is back; nothing else names it.
        assert!(text.ends_with("[Removed Associations]\nimage/png=zxraw.desktop;\n"), "{text}");
        assert_eq!(text.matches("zxraw").count(), 1, "{text}");
        assert!(!e.record.exists(), "record removed once empty");
    }

    #[test]
    fn a_damaged_record_refuses_restore_and_set() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        app(&d.data_dirs[1], "xviewer.desktop", "Image Viewer");
        write(&d.user_mimeapps(), "[Default Applications]\nimage/jpeg=xviewer.desktop;\n");
        set_defaults(d, &["image/jpeg"], &e.record).unwrap();
        let good = read(&e.record);
        assert!(good.starts_with(RECORD_HEADER), "{good}");
        let main = d.user_mimeapps().display().to_string();
        let elsewhere = d.data_home.join("mimeapps.list").display().to_string();
        let damaged_records = [
            good.replace(RECORD_HEADER, "# something else"),
            format!("{good}garbage line\n"),
            format!("{good}default\timage/png\t{main}\n"),
            format!("{good}default\tnot-a-type\t{main}\t!\n"),
            format!("{good}default\timage/png\t{elsewhere}\t!\n"),
            format!("{good}default\timage/png\t/etc/xdg/mimeapps.list\t!\n"),
            format!("{good}default\timage/png\t{main}/../../x/mimeapps.list\t!\n"),
            format!("{good}default\timage/png\t{main}\tvalue-without-equals\n"),
            format!("{good}other\timage/png\t{main}\t!\n"),
            format!("{good}{}", good.lines().nth(1).map(|line| format!("{line}\n")).unwrap()),
        ];
        let before = read(&d.user_mimeapps());
        for bad in damaged_records {
            write(&e.record, &bad);
            let error = restore_defaults(d, &["image/jpeg"], &e.record).unwrap_err();
            assert!(is_damaged_record(&error), "{bad}: {error}");
            assert!(is_damaged_record(&set_defaults(d, &["image/png"], &e.record).unwrap_err()));
            assert_eq!(read(&d.user_mimeapps()), before, "nothing written for {bad}");
            assert_eq!(read(&e.record), bad, "the record is kept for a look");
        }
        // A desktop-specific user file is a valid target.
        write(&e.record, &format!("{good}default\timage/png\t{}\t!\n", d.config_home.join("kde-mimeapps.list").display()));
        restore_defaults(d, &["image/jpeg"], &e.record).unwrap();
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("xviewer.desktop"));
    }

    #[test]
    fn a_type_the_entry_does_not_list_is_associated_and_unassociated() {
        let e = env(&[]);
        let d = &e.dirs;
        // An older entry that does not list HEIF.
        zxraw(&d.data_home);
        write(&d.user_mimeapps(), "[Added Associations]\nimage/heif=gimp.desktop;\n");
        set_defaults(d, &["image/heif", "image/jpeg"], &e.record).unwrap();
        let text = read(&d.user_mimeapps());
        assert!(text.contains("[Added Associations]\nimage/heif=gimp.desktop;zxraw.desktop;\n"), "{text}");
        assert!(!text.contains("[Added Associations]\nimage/jpeg"), "a listed type gets no association: {text}");
        assert!(default_for(d, "image/heif").unwrap().is_zxraw());
        // Without the association the default alone does not count.
        let unassociated = text.replace("gimp.desktop;zxraw.desktop;", "gimp.desktop;");
        write(&d.user_mimeapps(), &unassociated);
        let handler = default_for(d, "image/heif").unwrap();
        assert_eq!(handler.desktop_id, DESKTOP_ID);
        assert!(!handler.is_zxraw());
        write(&d.user_mimeapps(), &text);
        restore_defaults(d, &["image/heif", "image/jpeg"], &e.record).unwrap();
        assert_eq!(read(&d.user_mimeapps()), "[Added Associations]\nimage/heif=gimp.desktop;\n\n[Default Applications]\n");
    }

    #[test]
    fn a_removed_association_is_recorded_and_put_back() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        write(&d.user_mimeapps(), "[Removed Associations]\nimage/gif=zxraw.desktop;gimp.desktop;\nimage/tiff=zxraw.desktop;\n");
        set_defaults(d, &["image/gif", "image/tiff"], &e.record).unwrap();
        let text = read(&d.user_mimeapps());
        assert!(text.starts_with("[Removed Associations]\nimage/gif=gimp.desktop;\n\n[Default"), "tiff's line is gone: {text}");
        // The user edits the gif line meanwhile; ZXraw is added back to it, not over it.
        write(&d.user_mimeapps(), &text.replace("image/gif=gimp.desktop;", "image/gif=gimp.desktop;eog.desktop;"));
        restore_defaults(d, &["image/gif", "image/tiff"], &e.record).unwrap();
        let text = read(&d.user_mimeapps());
        assert!(text.contains("[Removed Associations]\nimage/gif=gimp.desktop;eog.desktop;zxraw.desktop;\nimage/tiff=zxraw.desktop;\n"), "{text}");
    }

    #[test]
    fn a_stale_appimage_path_never_falls_back_to_the_mount() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("ZXraw.AppImage");
        let mount = PathBuf::from("/tmp/.mount_ZXrawXYZ/usr/bin/zxraw");
        assert_eq!(launcher_from(None, Some(mount.clone())), Launcher::Path(mount.clone()));
        assert_eq!(launcher_from(Some(image.clone().into()), Some(mount.clone())), Launcher::AppImageGone(image.clone()));
        assert_eq!(launcher_from(Some("relative.AppImage".into()), Some(mount.clone())), Launcher::AppImageGone("relative.AppImage".into()));
        fs::write(&image, b"x").unwrap();
        assert_eq!(launcher_from(Some(image.clone().into()), Some(mount)), Launcher::Path(image));
        assert_eq!(launcher_from(Some("".into()), None), Launcher::Unknown);
    }

    #[test]
    fn unsafe_desktop_names_are_skipped_and_never_written() {
        assert_eq!(desktops_from("../evil:/abs:X-Cinnamon"), vec!["x-cinnamon"]);
        assert_eq!(desktops_from(".:..::GNOME:a/b:KDE"), vec!["gnome", "kde"]);
        // Even a hand-built XdgDirs with such names writes only the user's own lists.
        let e = env(&[]);
        let mut dirs = e.dirs.clone();
        dirs.desktops = vec!["../evil".into(), "/abs".into(), "..".into(), "x-cinnamon".into()];
        zxraw(&dirs.data_home);
        app(&dirs.data_dirs[1], "xviewer.desktop", "Image Viewer");
        let evil = dirs.config_home.join("../evil-mimeapps.list");
        let abs = PathBuf::from("/abs-mimeapps.list");
        write(&evil, "[Default Applications]\nimage/jpeg=xviewer.desktop\n");
        let cinnamon = dirs.config_home.join("x-cinnamon-mimeapps.list");
        write(&cinnamon, "[Default Applications]\nimage/jpeg=xviewer.desktop\n");
        set_defaults(&dirs, &["image/jpeg"], &e.record).unwrap();
        assert_eq!(read(&evil), "[Default Applications]\nimage/jpeg=xviewer.desktop\n", "outside file untouched");
        assert!(!abs.exists());
        assert!(read(&cinnamon).contains("image/jpeg=zxraw.desktop;xviewer.desktop;"));
        assert!(!read(&e.record).contains("evil"));
        restore_defaults(&dirs, &["image/jpeg"], &e.record).unwrap();
        assert_eq!(read(&cinnamon), "[Default Applications]\nimage/jpeg=xviewer.desktop\n");
    }

    #[test]
    fn a_foreign_file_under_our_icon_name_is_kept() {
        let e = env(&[]);
        let d = &e.dirs;
        let foreign = d.data_home.join("icons/hicolor/48x48/apps/zxraw-appimage.png");
        write(&foreign, "someone else's");
        let exe = Path::new("/opt/ZXraw.AppImage");
        let icons: [(u32, &[u8]); 2] = [(48, b"ours48"), (64, b"ours64")];
        install_menu_entry(d, exe, &[], &icons).unwrap();
        assert_eq!(read(&foreign), "someone else's");
        assert_eq!(read(&d.data_home.join("icons/hicolor/64x64/apps/zxraw-appimage.png")), "ours64");
        // Our own earlier icon (any of our sizes' content) is replaced as usual.
        write(&foreign, "ours64");
        install_menu_entry(d, exe, &[], &icons).unwrap();
        assert_eq!(read(&foreign), "ours48");
    }

    #[test]
    fn icons_never_replace_or_remove_someone_elses() {
        let e = env(&[]);
        let d = &e.dirs;
        let theirs = d.data_home.join("icons/hicolor/48x48/apps/zxraw.png");
        write(&theirs, "their icon");
        let exe = Path::new("/opt/ZXraw.AppImage");
        install_menu_entry(d, exe, &[], &[(48, b"ours48"), (64, b"ours64")]).unwrap();
        assert_eq!(read(&theirs), "their icon");
        // Someone replaced our 64 px icon with their own: it stays.
        let ours64 = d.data_home.join("icons/hicolor/64x64/apps/zxraw-appimage.png");
        write(&ours64, "edited");
        remove_menu_entry(d, &[(48, b"ours48"), (64, b"ours64")]).unwrap();
        assert!(!d.data_home.join("icons/hicolor/48x48/apps/zxraw-appimage.png").exists());
        assert_eq!(read(&ours64), "edited");
        assert_eq!(read(&theirs), "their icon");
    }

    /// Changes the file `times` times right before ZXraw's rename, as another program would.
    fn interfere(times: usize, line: &'static str) {
        let mut left = times;
        BEFORE_RENAME.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
                if left > 0 && path.ends_with("mimeapps.list") {
                    left -= 1;
                    let mut text = fs::read_to_string(path).unwrap_or_default();
                    text.push_str(line);
                    fs::write(path, text).unwrap();
                }
            }));
        });
    }

    #[test]
    fn a_file_changed_between_read_and_write_is_edited_again_or_refused() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        write(&d.user_mimeapps(), "[Default Applications]\ntext/plain=gedit.desktop\n");
        interfere(1, "text/html=firefox.desktop\n");
        set_defaults(d, &["image/jpeg"], &e.record).unwrap();
        let text = read(&d.user_mimeapps());
        assert!(text.contains("text/html=firefox.desktop\n"), "the other program's change is kept: {text}");
        assert!(text.contains("image/jpeg=zxraw.desktop;\n"), "{text}");
        // Changed on every try: refused, and the other program's file is left as it saved it.
        interfere(2, "text/css=gedit.desktop\n");
        let error = restore_defaults(d, &["image/jpeg"], &e.record).unwrap_err();
        assert!(is_changed_by_another_program(&error), "{error}");
        let text = read(&d.user_mimeapps());
        assert!(text.contains("image/jpeg=zxraw.desktop;\n") && text.matches("text/css").count() == 2, "{text}");
        assert!(e.record.exists(), "a failed restore keeps its record");
        BEFORE_RENAME.with(|hook| *hook.borrow_mut() = None);
        restore_defaults(d, &["image/jpeg"], &e.record).unwrap();
        assert!(!read(&d.user_mimeapps()).contains("zxraw"));
        assert!(!e.record.exists());
    }

    #[test]
    fn missing_file_is_created_and_removed_entries_restore_to_system_default() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        app(&d.data_dirs[1], "nemo.desktop", "Files");
        write(&d.data_dirs[1].join("applications/mimeapps.list"), "[Default Applications]\ninode/directory=nemo.desktop\n");
        set_defaults(d, &["inode/directory"], &e.record).unwrap();
        assert_eq!(read(&d.user_mimeapps()), "[Default Applications]\ninode/directory=zxraw.desktop;\n");
        restore_defaults(d, &["inode/directory"], &e.record).unwrap();
        assert_eq!(read(&d.user_mimeapps()), "[Default Applications]\n");
        assert_eq!(id(d, "inode/directory").as_deref(), Some("nemo.desktop"));
    }

    #[test]
    fn restore_never_points_at_an_uninstalled_app_or_undoes_a_later_choice() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        app(&d.data_dirs[1], "old.desktop", "Old");
        app(&d.data_dirs[1], "gimp.desktop", "GIMP");
        write(&d.user_mimeapps(), "[Default Applications]\nimage/jpeg=old.desktop;\nimage/png=old.desktop;gimp.desktop;\n");
        set_defaults(d, &["image/jpeg", "image/png", "image/gif"], &e.record).unwrap();
        fs::remove_file(d.data_dirs[1].join("applications/old.desktop")).unwrap();
        // The user picks another app for gif elsewhere in the meantime.
        let text = read(&d.user_mimeapps()).replace("image/gif=zxraw.desktop;", "image/gif=gimp.desktop;");
        write(&d.user_mimeapps(), &text);
        restore_defaults(d, &["image/jpeg", "image/png", "image/gif"], &e.record).unwrap();
        let text = read(&d.user_mimeapps());
        assert!(!text.contains("image/jpeg="), "{text}");
        assert!(text.contains("image/png=gimp.desktop;\n"), "{text}");
        assert!(text.contains("image/gif=gimp.desktop;\n"), "{text}");
    }

    #[test]
    fn a_desktop_specific_override_is_taken_over_and_restored() {
        let e = env(&["x-cinnamon"]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        app(&d.data_dirs[1], "xviewer.desktop", "Image Viewer");
        let cinnamon = d.config_home.join("x-cinnamon-mimeapps.list");
        write(&cinnamon, "[Default Applications]\nimage/jpeg=xviewer.desktop\nimage/png=xviewer.desktop\n");
        set_defaults(d, &["image/jpeg"], &e.record).unwrap();
        assert_eq!(id(d, "image/jpeg").as_deref(), Some(DESKTOP_ID));
        assert_eq!(id(d, "image/png").as_deref(), Some("xviewer.desktop"));
        restore_defaults(d, &["image/jpeg"], &e.record).unwrap();
        assert_eq!(read(&cinnamon), "[Default Applications]\nimage/jpeg=xviewer.desktop\nimage/png=xviewer.desktop\n");
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("xviewer.desktop"));
    }

    #[test]
    fn unrecorded_type_loses_only_zxraw() {
        let e = env(&[]);
        let d = &e.dirs;
        zxraw(&d.data_home);
        app(&d.data_dirs[1], "gimp.desktop", "GIMP");
        write(&d.user_mimeapps(), "[Default Applications]\nimage/tiff=zxraw.desktop;gimp.desktop;\n");
        restore_defaults(d, &["image/tiff"], &e.record).unwrap();
        assert_eq!(read(&d.user_mimeapps()), "[Default Applications]\nimage/tiff=gimp.desktop;\n");
    }

    #[test]
    fn exec_quoting_follows_the_desktop_entry_spec() {
        assert_eq!(quote_exec_arg("/opt/ZXraw.AppImage"), "\"/opt/ZXraw.AppImage\"");
        assert_eq!(quote_exec_arg("/home/a b/100%/$x\"`"), "\"/home/a b/100%%/\\\\$x\\\\\"\\\\`\"");
        assert_eq!(quote_exec_arg("/a\\b"), "\"/a\\\\\\\\b\"");
    }

    #[test]
    fn menu_entry_install_detects_moves_and_removes_only_its_own() {
        let e = env(&[]);
        let d = &e.dirs;
        let exe = Path::new("/home/me/Apps/ZXraw Explorer.AppImage");
        assert_eq!(menu_entry(d, exe), MenuEntry::Missing);
        let path = install_menu_entry(d, exe, &["image/jpeg", "inode/directory"], &[(48, b"png48"), (256, b"png256")]).unwrap();
        assert_eq!(path, d.user_applications().join(DESKTOP_ID));
        let text = read(&path);
        assert!(text.contains("Exec=\"/home/me/Apps/ZXraw Explorer.AppImage\" %f\n"), "{text}");
        assert!(text.contains("MimeType=image/jpeg;inode/directory;\n"));
        assert!(text.contains("Icon=zxraw-appimage\n"));
        assert_eq!(fs::read(d.data_home.join("icons/hicolor/48x48/apps/zxraw-appimage.png")).unwrap(), b"png48");
        assert!(matches!(menu_entry(d, exe), MenuEntry::Ours { current: true, .. }));
        assert!(matches!(menu_entry(d, Path::new("/elsewhere/ZXraw.AppImage")), MenuEntry::Ours { current: false, .. }));
        // Update after a move.
        install_menu_entry(d, Path::new("/elsewhere/ZXraw.AppImage"), &["image/jpeg"], &[]).unwrap();
        assert!(matches!(menu_entry(d, Path::new("/elsewhere/ZXraw.AppImage")), MenuEntry::Ours { current: true, .. }));
        remove_menu_entry(d, &[(48, b"png48"), (256, b"png256")]).unwrap();
        assert!(!path.exists());
        assert!(!d.data_home.join("icons/hicolor/256x256/apps/zxraw-appimage.png").exists());
        assert_eq!(menu_entry(d, exe), MenuEntry::Missing);
        // A user's own entry, or a package's, is never replaced or removed.
        write(&path, "[Desktop Entry]\nName=Mine\nExec=zxraw %f\n");
        assert!(matches!(menu_entry(d, exe), MenuEntry::Installed(_)));
        assert!(install_menu_entry(d, exe, &[], &[]).is_err());
        remove_menu_entry(d, &[]).unwrap();
        assert!(path.exists());
        fs::remove_file(&path).unwrap();
        app(&d.data_dirs[1], DESKTOP_ID, "ZXraw");
        assert!(matches!(menu_entry(d, exe), MenuEntry::Installed(p) if p.starts_with(&d.data_dirs[1])));
    }

    #[test]
    fn key_file_set_handles_duplicates_and_missing_groups() {
        let mut k = KeyFile::parse("[Default Applications]\na=1\na=2\n\n[Other]\nb=3\n");
        k.set(DEFAULTS, "a", Some("x"));
        k.set(DEFAULTS, "c", Some("y"));
        k.set(ADDED, "d", Some("z"));
        assert_eq!(k.render(), "[Default Applications]\na=x\nc=y\n\n[Other]\nb=3\n\n[Added Associations]\nd=z\n");
        k.set(DEFAULTS, "a", None);
        assert_eq!(k.get(DEFAULTS, "a"), None);
    }

    #[test]
    fn apps_for_mime_sorts_default_then_matching_then_other_and_skips_hidden() {
        let e = env(&[]);
        let d = &e.dirs;
        let apps_dir = d.data_dirs[1].join("applications");
        write(
            &apps_dir.join("gimp.desktop"),
            "[Desktop Entry]\nType=Application\nName=GIMP\nExec=gimp %U\nMimeType=image/jpeg;image/png;\n",
        );
        write(
            &apps_dir.join("xviewer.desktop"),
            "[Desktop Entry]\nType=Application\nName=Image Viewer\nExec=xviewer %F\nMimeType=image/jpeg;\n",
        );
        write(
            &apps_dir.join("vlc.desktop"),
            "[Desktop Entry]\nType=Application\nName=VLC\nExec=vlc %U\nMimeType=video/mp4;\n",
        );
        write(
            &apps_dir.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=true\nNoDisplay=true\nMimeType=image/jpeg;\n",
        );
        write(
            &d.user_mimeapps(),
            "[Default Applications]\nimage/jpeg=xviewer.desktop;\n",
        );

        let list = apps_for_mime(d, "image/jpeg");
        let ids: Vec<&str> = list.iter().map(|a| a.desktop_id.as_str()).collect();
        assert_eq!(ids, ["xviewer.desktop", "gimp.desktop", "vlc.desktop"]);
        assert!(list[0].is_default && list[0].handles_mime);
        assert!(!list[1].is_default && list[1].handles_mime);
        assert!(!list[2].is_default && !list[2].handles_mime);

        set_default_app_for_mime(d, "image/jpeg", "gimp.desktop").unwrap();
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("gimp.desktop"));
    }

    #[test]
    fn apps_for_mime_recurses_subdirs_respects_precedence_and_updates_desktop_mimeapps() {
        let e = env(&["x-cinnamon"]);
        let d = &e.dirs;
        let apps_dir = d.data_dirs[1].join("applications");
        write(
            &apps_dir.join("org/kde/gwenview.desktop"),
            "[Desktop Entry]\nType=Application\nName=Gwenview\nExec=gwenview %U\nMimeType=image/jpeg;\n",
        );
        write(
            &apps_dir.join("gimp.desktop"),
            "[Desktop Entry]\nType=Application\nName=GIMP\nExec=gimp %U\nMimeType=image/png;\n",
        );
        // Lower-precedence system file removes gimp; higher-precedence user file re-adds gimp.
        write(
            &d.config_dirs[0].join("mimeapps.list"),
            "[Removed Associations]\nimage/jpeg=gimp.desktop;\n",
        );
        write(
            &d.config_home.join("x-cinnamon-mimeapps.list"),
            "[Default Applications]\nimage/jpeg=org-kde-gwenview.desktop;\n[Added Associations]\nimage/jpeg=gimp.desktop;\n",
        );

        let list = apps_for_mime(d, "image/jpeg");
        assert!(list.iter().any(|a| a.desktop_id == "org-kde-gwenview.desktop" && a.is_default));
        assert!(list.iter().any(|a| a.desktop_id == "gimp.desktop" && a.handles_mime));

        // Updating default must update x-cinnamon-mimeapps.list as well as mimeapps.list.
        set_default_app_for_mime(d, "image/jpeg", "gimp.desktop").unwrap();
        assert_eq!(id(d, "image/jpeg").as_deref(), Some("gimp.desktop"));

        // Nested hyphenated subdir lookup (`org/my-suite/viewer.desktop` -> `org-my-suite-viewer.desktop`).
        write(
            &apps_dir.join("org/my-suite/viewer.desktop"),
            "[Desktop Entry]\nType=Application\nName=Suite Viewer\nExec=viewer %f\n",
        );
        assert_eq!(
            d.find_desktop_file("org-my-suite-viewer.desktop"),
            Some(apps_dir.join("org/my-suite/viewer.desktop"))
        );
        // Dot / traversal segments in desktop IDs are never resolved.
        assert_eq!(d.find_desktop_file("org-..-gimp.desktop"), None);
        assert_eq!(d.find_desktop_file("org-.-gimp.desktop"), None);
        assert_eq!(d.find_desktop_file("org-.hidden.desktop"), None);
    }

    #[test]
    fn expand_exec_args_expands_placeholders_without_shell() {
        let target = Path::new("/tmp/My Photo.jpg");
        let desktop = Path::new("/usr/share/applications/gimp.desktop");

        let (prog, args) = expand_exec_args("gimp-2.10 --new-instance %F", target, desktop, "GIMP").unwrap();
        assert_eq!(prog, "gimp-2.10");
        assert_eq!(args, ["--new-instance", "/tmp/My Photo.jpg"]);

        let (prog, args) =
            expand_exec_args("\"/opt/My App/bin\" --title %c %u", target, desktop, "My App")
                .unwrap();
        assert_eq!(prog, "/opt/My App/bin");
        assert_eq!(args[0], "--title");
        assert_eq!(args[1], "My App");
        assert!(args[2].to_string_lossy().starts_with("file:///tmp/My"));

        // Exec with no placeholder still gets target appended.
        let (prog, args) = expand_exec_args("feh --scale-down", target, desktop, "feh").unwrap();
        assert_eq!(prog, "feh");
        assert_eq!(args, ["--scale-down", "/tmp/My Photo.jpg"]);
    }
}
