//! Custom ZXraw Explorer File Chooser dialog (`zxraw --file-chooser`).
//!
//! Renders a fast, native-feeling ZXraw Explorer file chooser window for the XDG FileChooser
//! portal backend (`portal_daemon.rs`), reusing ZXraw's theme palette, vector line icons,
//! sidebar quick-access & drives, breadcrumb path bar, Details/Grid views, live filter,
//! New Folder creation, file-type filter dropdown, editable filename field with stem
//! auto-selection and extension completion, and overwrite confirmation.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crossbeam_channel::{Receiver, bounded, unbounded};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Modifiers, RichText, Sense,
    Stroke, Ui, pos2, vec2,
};
use forge_core::listing::{SortKey, SortSpec, list_dir_streaming, sort_entries};
use forge_core::model::{EntryKind, FileEntry};
use forge_jobs::CancelToken;
use serde::{Deserialize, Serialize};

use crate::icons::{self, Icon};
use crate::settings::{Paths, Settings, ThemeChoice, load_json};
use crate::theme;

/// Portal response code: user accepted the dialog.
pub const PORTAL_RESPONSE_OK: u32 = 0;
/// Portal response code: user cancelled the dialog.
pub const PORTAL_RESPONSE_CANCELLED: u32 = 1;
/// Portal response code: dialog closed or failed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const PORTAL_RESPONSE_OTHER: u32 = 2;

/// Which XDG FileChooser method invoked this dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChooserMode {
    OpenFile,
    SaveFile,
    SaveFiles,
}

/// One pattern inside an XDG FileChooser filter (`(u, s)` where 0 = glob, 1 = MIME).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FilterPattern {
    Glob(String),
    Mime(String),
}

/// A named file filter (`(s, a(us))` in the XDG FileChooser portal).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFilter {
    pub label: String,
    pub patterns: Vec<FilterPattern>,
}

impl FileFilter {
    /// Returns true if a file named `name` matches this filter. Directories always pass so
    /// the user can browse into subfolders.
    pub fn matches_entry(&self, name: &str, is_dir: bool) -> bool {
        if is_dir || self.patterns.is_empty() {
            return true;
        }
        self.patterns.iter().any(|p| p.matches_file_name(name))
    }

    /// Returns a concrete default file extension (without leading dot) if this filter has
    /// one unambiguous extension glob such as `*.png` or `*.pdf`.
    pub fn default_extension(&self) -> Option<String> {
        for pat in &self.patterns {
            if let FilterPattern::Glob(glob) = pat
                && let Some(ext) = concrete_glob_extension(glob)
            {
                return Some(ext);
            }
        }
        None
    }
}

impl FilterPattern {
    pub fn matches_file_name(&self, name: &str) -> bool {
        match self {
            FilterPattern::Glob(pattern) => glob_matches_ci(pattern, name),
            FilterPattern::Mime(mime) => mime_matches_file_name(mime, name),
        }
    }
}

/// An extra combo box or checkbox choice passed by the calling app (`a(ssa(ss)s)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChooserChoice {
    pub id: String,
    pub label: String,
    /// Empty options list means a boolean checkbox (`"true"` / `"false"`).
    pub options: Vec<(String, String)>,
    pub selected: String,
}

/// JSON request handed from `portal_daemon` to `zxraw --file-chooser`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChooserRequest {
    pub mode: FileChooserMode,
    pub title: String,
    #[serde(default)]
    pub accept_label: Option<String>,
    #[serde(default)]
    pub initial_dir: Option<PathBuf>,
    #[serde(default)]
    pub initial_name: Option<String>,
    #[serde(default)]
    pub multiple: bool,
    #[serde(default)]
    pub directory: bool,
    #[serde(default)]
    pub filters: Vec<FileFilter>,
    #[serde(default)]
    pub current_filter: Option<FileFilter>,
    #[serde(default)]
    pub choices: Vec<ChooserChoice>,
    /// Target filenames for `SaveFiles` mode.
    #[serde(default)]
    pub save_files: Vec<String>,
    #[serde(default)]
    pub app_id: String,
}

/// JSON response returned by `zxraw --file-chooser` to `portal_daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChooserResponse {
    pub response: u32,
    #[serde(default)]
    pub uris: Vec<String>,
    #[serde(default)]
    pub current_filter: Option<FileFilter>,
    #[serde(default)]
    pub choices: Vec<(String, String)>,
    #[serde(default)]
    pub writable: Option<bool>,
}

impl FileChooserResponse {
    pub fn cancelled() -> Self {
        Self {
            response: PORTAL_RESPONSE_CANCELLED,
            uris: Vec::new(),
            current_filter: None,
            choices: Vec::new(),
            writable: None,
        }
    }
}

/// Strips GTK mnemonic underlines (`_Save` -> `Save`, `__foo` -> `_foo`).
pub fn strip_mnemonic(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Encodes an absolute local path as a normalized percent-encoded `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let bytes: &[u8] = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let owned = path.to_string_lossy().replace('\\', "/");
    #[cfg(not(unix))]
    let bytes: &[u8] = owned.as_bytes();

    let mut out = String::with_capacity(bytes.len() + 16);
    out.push_str("file://");
    if !bytes.starts_with(b"/") {
        out.push('/');
    }
    for &b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Decodes a `file://` URI (or plain absolute path) into a local [`PathBuf`].
#[cfg(any(target_os = "linux", test))]
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))
    {
        // Strip query or fragment if unescaped.
        let rest = rest
            .split_once('#')
            .map_or(rest, |(head, _)| head);
        let rest = rest
            .split_once('?')
            .map_or(rest, |(head, _)| head);

        let path_part = if rest.starts_with('/') {
            rest
        } else if let Some(after_host) = rest.strip_prefix("localhost/") {
            // Re-add leading slash below.
            let mut decoded = Vec::with_capacity(after_host.len() + 1);
            decoded.push(b'/');
            decoded.extend_from_slice(&percent_decode(after_host));
            return Some(bytes_to_pathbuf(decoded));
        } else {
            return None;
        };
        let mut bytes = percent_decode(path_part);
        if bytes.len() > 1 && bytes.ends_with(b"/") {
            bytes.pop();
        }
        return Some(bytes_to_pathbuf(bytes));
    }
    let p = PathBuf::from(trimmed);
    p.is_absolute().then_some(p)
}

#[cfg(any(target_os = "linux", test))]
fn percent_decode(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn bytes_to_pathbuf(bytes: Vec<u8>) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        let mut s = String::from_utf8_lossy(&bytes).into_owned();
        #[cfg(windows)]
        {
            let b = s.as_bytes();
            if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
                s.remove(0);
            }
        }
        PathBuf::from(s)
    }
}

/// Case-insensitive glob matcher supporting `*` and `?`.
pub fn glob_matches_ci(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.to_lowercase().chars().collect();
    let txt: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn normalize_mime_alias(mime: &str) -> &str {
    match mime {
        "image/jpg" => "image/jpeg",
        "application/x-gzip" => "application/gzip",
        "text/x-markdown" => "text/markdown",
        other => other,
    }
}

/// Matches an XDG MIME filter against a filename using ZXraw's fast extension-to-MIME table.
pub fn mime_matches_file_name(filter_mime: &str, file_name: &str) -> bool {
    let filter_lower = filter_mime.trim().to_ascii_lowercase();
    let filter = normalize_mime_alias(&filter_lower);
    if filter == "*/*" || filter == "application/octet-stream" {
        return true;
    }
    let guessed = normalize_mime_alias(forge_win::xdg_apps::guess_mime_from_extension(Path::new(
        file_name,
    )));
    if filter == guessed {
        return true;
    }
    if let Some(prefix) = filter.strip_suffix("/*")
        && let Some((kind, _)) = guessed.split_once('/')
    {
        return kind == prefix;
    }
    false
}

fn concrete_glob_extension(glob: &str) -> Option<String> {
    let rest = glob.trim().strip_prefix("*.")?;
    if rest.is_empty() || rest.contains('*') || rest.contains('?') || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

/// Appends the active filter's default extension when saving a filename without an extension.
pub fn complete_save_filename(name: &str, active_filter: Option<&FileFilter>) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Keep explicit extensions (including dotfiles with an extension like `.env.local`,
    // and anything with a non-leading dot).
    let has_ext = trimmed
        .rfind('.')
        .is_some_and(|dot| dot > 0 && dot + 1 < trimmed.len());
    if has_ext {
        return trimmed.to_string();
    }
    if let Some(ext) = active_filter.and_then(FileFilter::default_extension) {
        format!("{trimmed}.{ext}")
    } else {
        trimmed.to_string()
    }
}

/// Returns the character range of the stem to auto-select in Save mode (e.g. `report` in
/// `report.pdf`, or the full string for `.gitignore` / `README`).
pub fn save_stem_char_range(name: &str) -> Range<usize> {
    let total_chars = name.chars().count();
    if total_chars == 0 {
        return 0..0;
    }
    if let Some(dot_byte) = name.rfind('.')
        && dot_byte > 0
    {
        let stem_chars = name[..dot_byte].chars().count();
        if stem_chars > 0 {
            return 0..stem_chars;
        }
    }
    0..total_chars
}

/// Validates a single filename for `SaveFile` / `SaveFiles`, rejecting empty strings,
/// `.` / `..`, path separators (`/` or `\`), NUL bytes, and anything that is not a single
/// normal path component.
pub fn validate_save_file_name(name: &str) -> Result<&str, String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(format!("Invalid file name: {name:?}"));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(name),
        _ => Err(format!("Invalid file name: {name:?}")),
    }
}

/// Resolves target paths for `SaveFiles` inside `dest_dir`, rejecting any entry that could
/// escape `dest_dir`.
pub fn resolve_save_files_targets(
    dest_dir: &Path,
    save_files: &[String],
) -> Result<Vec<PathBuf>, String> {
    if save_files.is_empty() {
        return Ok(vec![dest_dir.to_path_buf()]);
    }
    let mut targets = Vec::with_capacity(save_files.len());
    for name in save_files {
        let safe = validate_save_file_name(name)?;
        targets.push(dest_dir.join(safe));
    }
    Ok(targets)
}

/// Creates a brand-new private file (`O_CREAT | O_EXCL`, mode `0600` on Unix) without
/// following symlinks and writes `bytes` to it.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

/// CLI entrypoint for `zxraw --file-chooser [--request <json>] [--response <json>]`.
/// Reads the request JSON from `--request <path>` (or stdin), shows the File Chooser window,
/// and writes the response JSON to `--response <path>` (or stdout).
pub fn run_cli(args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    let mut req_path: Option<PathBuf> = None;
    let mut resp_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--request") if i + 1 < args.len() => {
                req_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            Some("--response") if i + 1 < args.len() => {
                resp_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            _ => i += 1,
        }
    }

    let req_json = match req_path {
        Some(path) => std::fs::read_to_string(&path)?,
        None => {
            use std::io::Read as _;
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };
    let request: FileChooserRequest = serde_json::from_str(&req_json)?;
    let response = run_dialog(request)?;
    let out_json = serde_json::to_string_pretty(&response)?;
    match resp_path {
        Some(path) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            write_private_file(&path, out_json.as_bytes())?;
        }
        None => {
            println!("{out_json}");
        }
    }
    Ok(())
}

/// Opens the native ZXraw File Chooser window and blocks until the user accepts or cancels.
pub fn run_dialog(request: FileChooserRequest) -> anyhow::Result<FileChooserResponse> {
    let paths = Paths::resolve();
    let settings = load_json::<Settings>(&paths.config.join("settings.json"));

    let window_title = if request.title.trim().is_empty() {
        match request.mode {
            FileChooserMode::SaveFile => "Save file — ZXraw Explorer".to_string(),
            FileChooserMode::SaveFiles => "Save files — ZXraw Explorer".to_string(),
            FileChooserMode::OpenFile if request.directory => {
                "Select folder — ZXraw Explorer".to_string()
            }
            FileChooserMode::OpenFile => "Open file — ZXraw Explorer".to_string(),
        }
    } else {
        request.title.clone()
    };

    let result_slot = Arc::new(parking_lot::Mutex::new(None::<FileChooserResponse>));
    let result_for_app = result_slot.clone();

    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(&window_title)
        .with_inner_size([960.0, 620.0])
        .with_min_inner_size([640.0, 420.0])
        .with_icon(crate::app_icon::icon_data(*settings.app_icon));
    #[cfg(target_os = "linux")]
    {
        viewport = viewport.with_app_id("zxraw");
    }

    let preferred_backend = crate::startup::preferred_backend_by_default();
    let options = eframe::NativeOptions {
        viewport,
        persist_window: false,
        wgpu_options: crate::startup::wgpu_options_for(preferred_backend),
        ..Default::default()
    };

    let screenshot_path = cfg!(any(debug_assertions, feature = "automation"))
        .then(|| std::env::var_os("ZXRAW_SCREENSHOT"))
        .flatten()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    eframe::run_native(
        &window_title,
        options,
        Box::new(move |cc| {
            crate::fonts::install(&cc.egui_ctx);
            let dark = match *settings.theme {
                ThemeChoice::Dark => true,
                ThemeChoice::Light => false,
                ThemeChoice::System => cc
                    .egui_ctx
                    .system_theme()
                    .map(|t| t == egui::Theme::Dark)
                    .unwrap_or(true),
            };
            theme::apply(&cc.egui_ctx, dark, *settings.accent, settings.ui_scale);
            let app = ChooserApp::new(
                cc.egui_ctx.clone(),
                request,
                settings,
                result_for_app,
                screenshot_path,
            );
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("file chooser window failed: {e}"))?;

    let response = result_slot
        .lock()
        .take()
        .unwrap_or_else(FileChooserResponse::cancelled);
    Ok(response)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChooserView {
    Details,
    Grid,
}

enum ListingMsg {
    Batch {
        generation: u64,
        entries: Vec<FileEntry>,
    },
    Done {
        generation: u64,
        error: Option<String>,
    },
}

struct ChooserApp {
    request: FileChooserRequest,
    result_slot: Arc<parking_lot::Mutex<Option<FileChooserResponse>>>,

    // Navigation
    current_dir: PathBuf,
    back_stack: Vec<PathBuf>,
    forward_stack: Vec<PathBuf>,
    editing_path: Option<String>,
    focus_path_edit: bool,

    // Sidebar
    known_folders: Vec<(String, PathBuf)>,
    bookmarks: Vec<PathBuf>,
    drives: Vec<forge_win::DriveInfo>,
    drives_rx: Option<Receiver<Vec<forge_win::DriveInfo>>>,

    // Directory listing
    entries: Vec<FileEntry>,
    visible_indices: Vec<usize>,
    loading: bool,
    load_error: Option<String>,
    list_gen: u64,
    list_cancel: Option<CancelToken>,
    list_tx: crossbeam_channel::Sender<ListingMsg>,
    list_rx: Receiver<ListingMsg>,

    // View & sorting
    view: ChooserView,
    sort: SortSpec,
    show_hidden: bool,
    search_query: String,
    focus_search: bool,

    // Selection
    selected: HashSet<PathBuf>,
    anchor_idx: Option<usize>,
    cursor_idx: Option<usize>,

    // Filters & choices
    filters: Vec<FileFilter>,
    active_filter_idx: usize, // `filters.len()` means "All files" when we added a fallback
    has_all_files_fallback: bool,
    choices: Vec<ChooserChoice>,

    // Save filename & modals
    file_name: String,
    filename_initialized: bool,
    new_folder_open: bool,
    new_folder_name: String,
    new_folder_error: Option<String>,
    focus_new_folder: bool,
    overwrite_confirm: Option<Vec<PathBuf>>,
    status_error: Option<String>,

    // Headless screenshot hook (for automated UI verification under Xvfb)
    screenshot_path: Option<PathBuf>,
    screenshot_frames_after_load: u32,
    screenshot_requested: bool,
}

impl ChooserApp {
    fn new(
        ctx: egui::Context,
        request: FileChooserRequest,
        settings: Settings,
        result_slot: Arc<parking_lot::Mutex<Option<FileChooserResponse>>>,
        screenshot_path: Option<PathBuf>,
    ) -> Self {
        let home = forge_core::paths::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let initial_dir = request
            .initial_dir
            .clone()
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| home.clone());

        let file_name = request.initial_name.clone().unwrap_or_default();

        // Build filter list: if filters are supplied, determine initial active filter and
        // append an "All files" option unless one already matches `*`.
        let mut filters = request.filters.clone();
        let active_filter_idx = if let Some(ref cur) = request.current_filter {
            if let Some(pos) = filters.iter().position(|f| f == cur) {
                pos
            } else {
                filters.insert(0, cur.clone());
                0
            }
        } else {
            0
        };
        let has_wildcard = filters.iter().any(|f| {
            f.patterns.is_empty()
                || f.patterns.iter().any(|p| {
                    matches!(p, FilterPattern::Glob(g) if g == "*" || g == "*.*")
                        || matches!(p, FilterPattern::Mime(m) if m == "*/*")
                })
        });
        let has_all_files_fallback = !filters.is_empty() && !has_wildcard;

        let choices = request.choices.clone();
        let known_folders = forge_win::known_folders();
        let bookmarks = settings.bookmarks.clone();

        // Load drives asynchronously so the window renders immediately.
        let (drives_tx, drives_rx) = bounded(1);
        let repaint = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("chooser-drives".into())
            .spawn(move || {
                let drives = forge_win::list_drives();
                let _ = drives_tx.send(drives);
                repaint.request_repaint();
            });

        let (list_tx, list_rx) = unbounded();
        let mut app = Self {
            request,
            result_slot,
            current_dir: initial_dir.clone(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            editing_path: None,
            focus_path_edit: false,
            known_folders,
            bookmarks,
            drives: Vec::new(),
            drives_rx: Some(drives_rx),
            entries: Vec::new(),
            visible_indices: Vec::new(),
            loading: false,
            load_error: None,
            list_gen: 0,
            list_cancel: None,
            list_tx,
            list_rx,
            view: ChooserView::Details,
            sort: SortSpec {
                key: SortKey::Name,
                descending: false,
                dirs_first: true,
            },
            show_hidden: settings.show_hidden,
            search_query: String::new(),
            focus_search: false,
            selected: HashSet::new(),
            anchor_idx: None,
            cursor_idx: None,
            filters,
            active_filter_idx,
            has_all_files_fallback,
            choices,
            file_name,
            filename_initialized: false,
            new_folder_open: false,
            new_folder_name: String::new(),
            new_folder_error: None,
            focus_new_folder: false,
            overwrite_confirm: None,
            status_error: None,
            screenshot_path,
            screenshot_frames_after_load: 0,
            screenshot_requested: false,
        };
        app.start_listing(initial_dir, &ctx);
        app
    }

    fn active_filter(&self) -> Option<&FileFilter> {
        self.filters.get(self.active_filter_idx)
    }

    fn accept_button_label(&self) -> String {
        if let Some(ref custom) = self.request.accept_label {
            let cleaned = strip_mnemonic(custom);
            if !cleaned.trim().is_empty() {
                return cleaned;
            }
        }
        match self.request.mode {
            FileChooserMode::SaveFile => "Save".to_string(),
            FileChooserMode::SaveFiles => "Save here".to_string(),
            FileChooserMode::OpenFile if self.request.directory => "Select folder".to_string(),
            FileChooserMode::OpenFile => "Open".to_string(),
        }
    }

    fn navigate(&mut self, target: PathBuf, push_history: bool, ctx: &egui::Context) {
        if target == self.current_dir && !self.loading && self.load_error.is_none() {
            return;
        }
        if push_history {
            self.back_stack.push(self.current_dir.clone());
            self.forward_stack.clear();
        }
        self.current_dir = target.clone();
        self.editing_path = None;
        self.selected.clear();
        self.anchor_idx = None;
        self.cursor_idx = None;
        self.status_error = None;
        self.start_listing(target, ctx);
    }

    fn start_listing(&mut self, dir: PathBuf, ctx: &egui::Context) {
        if let Some(prev) = self.list_cancel.take() {
            prev.cancel();
        }
        self.list_gen = self.list_gen.wrapping_add(1);
        let generation = self.list_gen;
        let cancel = CancelToken::new();
        self.list_cancel = Some(cancel.clone());
        self.entries.clear();
        self.visible_indices.clear();
        self.loading = true;
        self.load_error = None;

        let tx = self.list_tx.clone();
        let repaint = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("chooser-list".into())
            .spawn(move || {
                let res = list_dir_streaming(&dir, 512, &cancel, |batch| {
                    let _ = tx.send(ListingMsg::Batch {
                        generation,
                        entries: batch,
                    });
                    repaint.request_repaint();
                });
                let error = match res {
                    Ok(_) => None,
                    Err(forge_core::CoreError::Cancelled) => return,
                    Err(e) => Some(e.to_string()),
                };
                let _ = tx.send(ListingMsg::Done { generation, error });
                repaint.request_repaint();
            });
    }

    fn drain_background(&mut self) {
        if let Some(rx) = &self.drives_rx
            && let Ok(drives) = rx.try_recv()
        {
            self.drives = drives;
            self.drives_rx = None;
        }
        let mut changed = false;
        while let Ok(msg) = self.list_rx.try_recv() {
            match msg {
                ListingMsg::Batch { generation, mut entries } if generation == self.list_gen => {
                    self.entries.append(&mut entries);
                    changed = true;
                }
                ListingMsg::Done { generation, error } if generation == self.list_gen => {
                    self.loading = false;
                    self.load_error = error;
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            sort_entries(&mut self.entries, self.sort);
            self.rebuild_visible();
        }
    }

    fn rebuild_visible(&mut self) {
        let query = self.search_query.trim().to_lowercase();
        let dir_only =
            self.request.mode == FileChooserMode::OpenFile && self.request.directory
                || self.request.mode == FileChooserMode::SaveFiles;
        let filter = self.active_filter().cloned();

        self.visible_indices.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            if !self.show_hidden && entry.hidden {
                continue;
            }
            let is_dir = is_entry_dir(entry);
            if dir_only && !is_dir {
                continue;
            }
            if let Some(ref f) = filter
                && !f.matches_entry(&entry.name, is_dir)
            {
                continue;
            }
            if !query.is_empty() && !entry.name.to_lowercase().contains(&query) {
                continue;
            }
            self.visible_indices.push(idx);
        }
    }

    fn finish(&mut self, response: FileChooserResponse, ctx: &egui::Context) {
        *self.result_slot.lock() = Some(response);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn cancel(&mut self, ctx: &egui::Context) {
        self.finish(FileChooserResponse::cancelled(), ctx);
    }

    fn try_accept(&mut self, ctx: &egui::Context) {
        self.status_error = None;
        match self.request.mode {
            FileChooserMode::SaveFile => {
                let completed = complete_save_filename(&self.file_name, self.active_filter());
                if completed.is_empty() {
                    self.status_error = Some("Enter a file name to save.".into());
                    return;
                }
                if let Err(err) = validate_save_file_name(&completed) {
                    self.status_error = Some(err);
                    return;
                }
                let target = self.current_dir.join(&completed);
                if target.is_dir() {
                    self.navigate(target, true, ctx);
                    return;
                }
                if target.exists() {
                    self.overwrite_confirm = Some(vec![target]);
                    return;
                }
                self.complete_with_paths(vec![target], ctx);
            }
            FileChooserMode::SaveFiles => {
                let dest_dir = self
                    .selected
                    .iter()
                    .find(|p| p.is_dir())
                    .cloned()
                    .unwrap_or_else(|| self.current_dir.clone());
                let targets = match resolve_save_files_targets(&dest_dir, &self.request.save_files)
                {
                    Ok(targets) => targets,
                    Err(err) => {
                        self.status_error = Some(err);
                        return;
                    }
                };
                let existing: Vec<PathBuf> = targets.iter().filter(|p| p.exists()).cloned().collect();
                if !existing.is_empty() {
                    self.overwrite_confirm = Some(targets);
                    return;
                }
                self.complete_with_paths(targets, ctx);
            }
            FileChooserMode::OpenFile => {
                if self.request.directory {
                    let chosen: Vec<PathBuf> = if self.selected.is_empty() {
                        vec![self.current_dir.clone()]
                    } else {
                        let dirs: Vec<PathBuf> = self
                            .selected
                            .iter()
                            .filter(|p| p.is_dir())
                            .cloned()
                            .collect();
                        if dirs.is_empty() {
                            vec![self.current_dir.clone()]
                        } else if self.request.multiple {
                            dirs
                        } else {
                            dirs.into_iter().take(1).collect()
                        }
                    };
                    self.complete_with_paths(chosen, ctx);
                } else {
                    // If a single directory is selected, open it instead of returning it.
                    if self.selected.len() == 1
                        && let Some(only) = self.selected.iter().next()
                        && only.is_dir()
                    {
                        self.navigate(only.clone(), true, ctx);
                        return;
                    }
                    let files: Vec<PathBuf> = self
                        .visible_indices
                        .iter()
                        .filter_map(|&idx| {
                            let e = &self.entries[idx];
                            if self.selected.contains(&e.path) && !is_entry_dir(e) {
                                Some(e.path.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    if files.is_empty() {
                        self.status_error = Some("Select a file to open.".into());
                        return;
                    }
                    let chosen = if self.request.multiple {
                        files
                    } else {
                        files.into_iter().take(1).collect()
                    };
                    self.complete_with_paths(chosen, ctx);
                }
            }
        }
    }

    fn complete_with_paths(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let uris: Vec<String> = paths.iter().map(|p| path_to_file_uri(p)).collect();
        let choices = self
            .choices
            .iter()
            .map(|c| (c.id.clone(), c.selected.clone()))
            .collect();
        let resp = FileChooserResponse {
            response: PORTAL_RESPONSE_OK,
            uris,
            current_filter: self.active_filter().cloned(),
            choices,
            writable: Some(true),
        };
        self.finish(resp, ctx);
    }

    fn create_new_folder(&mut self, ctx: &egui::Context) {
        let name = self.new_folder_name.trim().to_string();
        if name.is_empty() {
            self.new_folder_error = Some("Enter a folder name.".into());
            return;
        }
        if name.contains('/')
            || (cfg!(windows) && name.contains('\\'))
            || name == "."
            || name == ".."
        {
            self.new_folder_error = Some("Folder name cannot contain path separators.".into());
            return;
        }
        let target = self.current_dir.join(&name);
        match std::fs::create_dir(&target) {
            Ok(()) => {
                self.new_folder_open = false;
                self.new_folder_name.clear();
                self.new_folder_error = None;
                self.navigate(target, true, ctx);
            }
            Err(e) => {
                self.new_folder_error = Some(format!("Could not create folder: {e}"));
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let text_focused = ctx.egui_wants_keyboard_input();

        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.overwrite_confirm.is_some() {
                self.overwrite_confirm = None;
                return;
            }
            if self.new_folder_open {
                self.new_folder_open = false;
                self.new_folder_error = None;
                return;
            }
            if self.editing_path.is_some() {
                self.editing_path = None;
                return;
            }
            self.cancel(ctx);
            return;
        }

        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(Key::L)) {
            self.editing_path = Some(self.current_dir.to_string_lossy().into_owned());
            self.focus_path_edit = true;
            return;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(Key::F)) {
            self.focus_search = true;
            return;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(Key::H)) {
            self.show_hidden = !self.show_hidden;
            self.rebuild_visible();
            return;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(Key::N)) {
            self.new_folder_open = true;
            self.new_folder_name.clear();
            self.new_folder_error = None;
            self.focus_new_folder = true;
            return;
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(Key::ArrowUp)) {
            if let Some(parent) = self.current_dir.parent().map(Path::to_path_buf) {
                self.navigate(parent, true, ctx);
            }
            return;
        }

        if text_focused || self.overwrite_confirm.is_some() || self.new_folder_open {
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::Backspace)) {
            if let Some(parent) = self.current_dir.parent().map(Path::to_path_buf) {
                self.navigate(parent, true, ctx);
            }
            return;
        }

        let count = self.visible_indices.len();
        if count > 0 {
            if ctx.input(|i| i.key_pressed(Key::ArrowDown)) {
                let next = self.cursor_idx.map_or(0, |c| (c + 1).min(count - 1));
                self.select_single_visible(next);
            } else if ctx.input(|i| i.key_pressed(Key::ArrowUp)) {
                let prev = self.cursor_idx.map_or(0, |c| c.saturating_sub(1));
                self.select_single_visible(prev);
            } else if ctx.input(|i| i.key_pressed(Key::Enter)) {
                if let Some(vis) = self.cursor_idx
                    && let Some(&idx) = self.visible_indices.get(vis)
                {
                    let entry = self.entries[idx].clone();
                    if is_entry_dir(&entry) {
                        self.navigate(entry.path, true, ctx);
                        return;
                    }
                }
                self.try_accept(ctx);
            }
        }
    }

    fn select_single_visible(&mut self, vis_idx: usize) {
        if let Some(&entry_idx) = self.visible_indices.get(vis_idx) {
            let entry = &self.entries[entry_idx];
            self.selected.clear();
            self.selected.insert(entry.path.clone());
            self.cursor_idx = Some(vis_idx);
            self.anchor_idx = Some(vis_idx);
            if self.request.mode == FileChooserMode::SaveFile && !is_entry_dir(entry) {
                self.file_name = entry.name.clone();
            }
        }
    }

    fn click_visible(&mut self, vis_idx: usize, modifiers: Modifiers) {
        let Some(&entry_idx) = self.visible_indices.get(vis_idx) else {
            return;
        };
        let path = self.entries[entry_idx].path.clone();
        let name = self.entries[entry_idx].name.clone();
        let is_dir = is_entry_dir(&self.entries[entry_idx]);

        let multi = self.request.mode == FileChooserMode::OpenFile && self.request.multiple;
        if multi && modifiers.shift {
            let anchor = self.anchor_idx.unwrap_or(vis_idx);
            let (lo, hi) = (anchor.min(vis_idx), anchor.max(vis_idx));
            if !modifiers.ctrl {
                self.selected.clear();
            }
            for v in lo..=hi {
                if let Some(&ei) = self.visible_indices.get(v) {
                    self.selected.insert(self.entries[ei].path.clone());
                }
            }
            self.cursor_idx = Some(vis_idx);
        } else if multi && modifiers.ctrl {
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
            self.cursor_idx = Some(vis_idx);
            self.anchor_idx = Some(vis_idx);
        } else {
            self.selected.clear();
            self.selected.insert(path);
            self.cursor_idx = Some(vis_idx);
            self.anchor_idx = Some(vis_idx);
            if self.request.mode == FileChooserMode::SaveFile && !is_dir {
                self.file_name = name;
            }
        }
    }

    fn draw_toolbar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = theme::palette(ctx);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;

            let can_back = !self.back_stack.is_empty();
            if icons::button(ui, Icon::Back, "Back", false, can_back)
                .on_hover_text("Back")
                .clicked()
                && let Some(prev) = self.back_stack.pop()
            {
                self.forward_stack.push(self.current_dir.clone());
                self.navigate(prev, false, ctx);
            }

            let can_fwd = !self.forward_stack.is_empty();
            if icons::button(ui, Icon::Forward, "Forward", false, can_fwd)
                .on_hover_text("Forward")
                .clicked()
                && let Some(next) = self.forward_stack.pop()
            {
                self.back_stack.push(self.current_dir.clone());
                self.navigate(next, false, ctx);
            }

            let parent = self.current_dir.parent().map(Path::to_path_buf);
            if icons::button(ui, Icon::Up, "Up", false, parent.is_some())
                .on_hover_text("Up one folder (Alt+Up)")
                .clicked()
                && let Some(parent) = parent
            {
                self.navigate(parent, true, ctx);
            }

            if icons::button(ui, Icon::Refresh, "Refresh", false, true)
                .on_hover_text("Refresh")
                .clicked()
            {
                let cur = self.current_dir.clone();
                self.start_listing(cur, ctx);
            }

            ui.add_space(4.0);

            // Reserve right-side space for New Folder, View toggle, and Filter field.
            let right_controls_w = 276.0;
            let bar_w = (ui.available_width() - right_controls_w).max(160.0);
            ui.allocate_ui_with_layout(
                vec2(bar_w, 28.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    self.draw_breadcrumb_bar(ui, ctx, p);
                },
            );

            ui.add_space(4.0);

            // New folder button
            if icons::button(ui, Icon::Plus, "New folder", self.new_folder_open, true)
                .on_hover_text("New folder (Ctrl+Shift+N)")
                .clicked()
            {
                self.new_folder_open = !self.new_folder_open;
                self.new_folder_name.clear();
                self.new_folder_error = None;
                self.focus_new_folder = self.new_folder_open;
            }

            // Details / Grid segmented toggle
            if let Some(chosen) = icons::segmented(
                ui,
                [
                    (Icon::ViewDetails, "Details view", self.view == ChooserView::Details),
                    (Icon::ViewGrid, "Grid view", self.view == ChooserView::Grid),
                ],
            ) {
                self.view = if chosen == 0 {
                    ChooserView::Details
                } else {
                    ChooserView::Grid
                };
            }

            ui.add_space(4.0);

            // Filter box
            ui.scope(|ui| {
                theme::pill_field_style(ui);
                let resp = ui.add_sized(
                    vec2(ui.available_width().max(110.0), 26.0),
                    egui::TextEdit::singleline(&mut self.search_query)
                        .hint_text("Filter")
                        .margin(Margin::symmetric(8, 4)),
                );
                if self.focus_search {
                    resp.request_focus();
                    self.focus_search = false;
                }
                if resp.changed() {
                    self.rebuild_visible();
                }
            });
        });
    }

    fn draw_breadcrumb_bar(&mut self, ui: &mut Ui, ctx: &egui::Context, p: theme::Palette) {
        if let Some(mut text) = self.editing_path.take() {
            let mut keep_editing = true;
            ui.scope(|ui| {
                theme::pill_field_style(ui);
                let resp = ui.add_sized(
                    vec2(ui.available_width(), 26.0),
                    egui::TextEdit::singleline(&mut text).margin(Margin::symmetric(8, 4)),
                );
                if self.focus_path_edit {
                    resp.request_focus();
                    self.focus_path_edit = false;
                }
                if resp.lost_focus() {
                    if ui.input(|i| i.key_pressed(Key::Enter)) {
                        let candidate = forge_core::paths::normalize_user_path(text.trim());
                        if candidate.is_dir() {
                            self.navigate(candidate, true, ctx);
                            keep_editing = false;
                        } else {
                            self.status_error = Some(format!(
                                "Folder does not exist: {}",
                                candidate.display()
                            ));
                        }
                    } else {
                        keep_editing = false;
                    }
                }
            });
            if keep_editing {
                self.editing_path = Some(text);
            }
            return;
        }

        let mut nav_target: Option<PathBuf> = None;
        let mut start_edit = false;
        Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0, p.card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(22.0);
                let avail_w = (ui.available_width() - 24.0).max(80.0);
                let segs = crate::breadcrumb::segments(&self.current_dir);
                let font = FontId::proportional(13.0);
                let widths: Vec<f32> = segs
                    .iter()
                    .map(|(label, _)| {
                        ui.painter()
                            .layout_no_wrap(label.clone(), font.clone(), p.text)
                            .size()
                            .x
                            + 16.0
                    })
                    .collect();
                let hidden = crate::breadcrumb::elide_middle(&widths, avail_w, 14.0, 26.0);

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (idx, (label, target)) in segs.iter().enumerate() {
                        if let Some(ref range) = hidden {
                            if idx == range.start {
                                let (ch_rect, _) =
                                    ui.allocate_exact_size(vec2(12.0, 22.0), Sense::hover());
                                icons::paint(
                                    ui.painter(),
                                    ch_rect.center(),
                                    9.0,
                                    Icon::ChevronRight,
                                    p.text_muted,
                                );
                                ui.menu_button(RichText::new("…").color(p.text_muted), |ui| {
                                    for h in range.clone() {
                                        let (h_label, h_target) = &segs[h];
                                        if ui.button(h_label).clicked() {
                                            nav_target = Some(h_target.clone());
                                            ui.close();
                                        }
                                    }
                                });
                                continue;
                            } else if range.contains(&idx) {
                                continue;
                            }
                        }
                        if idx > 0 {
                            let (ch_rect, _) =
                                ui.allocate_exact_size(vec2(12.0, 22.0), Sense::hover());
                            icons::paint(
                                ui.painter(),
                                ch_rect.center(),
                                9.0,
                                Icon::ChevronRight,
                                p.text_muted,
                            );
                        }
                        let is_last = idx + 1 == segs.len();
                        let txt = if is_last {
                            RichText::new(label).color(p.text)
                        } else {
                            RichText::new(label).color(p.text_muted)
                        };
                        if ui
                            .add(
                                egui::Button::new(txt)
                                    .frame_when_inactive(false)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(vec2(0.0, 22.0)),
                            )
                            .clicked()
                        {
                            nav_target = Some(target.clone());
                        }
                    }

                    // Click empty trailing area to type a path directly.
                    let rest = ui.available_width().max(16.0);
                    let (_, resp) = ui.allocate_exact_size(vec2(rest, 22.0), Sense::click());
                    if resp.clicked() {
                        start_edit = true;
                    }
                });
            });

        if let Some(target) = nav_target {
            self.navigate(target, true, ctx);
        } else if start_edit {
            self.editing_path = Some(self.current_dir.to_string_lossy().into_owned());
            self.focus_path_edit = true;
        }
    }

    fn draw_sidebar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = theme::palette(ctx);
        let mut nav_target: Option<PathBuf> = None;

        egui::ScrollArea::vertical()
            .id_salt("chooser-sidebar")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("Quick access").small().color(p.text_muted));
                ui.add_space(4.0);

                let mut seen = HashSet::new();
                for (label, path) in &self.known_folders {
                    if !seen.insert(path.clone()) {
                        continue;
                    }
                    let icon = sidebar_icon_for_name(label);
                    let active = self.current_dir == *path;
                    if draw_sidebar_row(ui, p, icon, label, active) {
                        nav_target = Some(path.clone());
                    }
                }

                if !self.bookmarks.is_empty() {
                    ui.add_space(12.0);
                    ui.label(RichText::new("Bookmarks").small().color(p.text_muted));
                    ui.add_space(4.0);
                    for path in &self.bookmarks {
                        if !seen.insert(path.clone()) {
                            continue;
                        }
                        let label = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.to_string_lossy().into_owned());
                        let active = self.current_dir == *path;
                        if draw_sidebar_row(ui, p, Icon::Bookmark, &label, active) {
                            nav_target = Some(path.clone());
                        }
                    }
                }

                if !self.drives.is_empty() {
                    ui.add_space(12.0);
                    ui.label(RichText::new("Drives").small().color(p.text_muted));
                    ui.add_space(4.0);
                    for drive in &self.drives {
                        if !drive.mounted {
                            continue;
                        }
                        let icon = match drive.kind {
                            forge_win::DriveKind::Removable => Icon::Usb,
                            forge_win::DriveKind::Network => Icon::Network,
                            _ => Icon::Drive,
                        };
                        let label = if drive.label.is_empty() {
                            drive.root.to_string_lossy().into_owned()
                        } else {
                            drive.label.clone()
                        };
                        let active = self.current_dir == drive.root;
                        if draw_sidebar_row(ui, p, icon, &label, active) {
                            nav_target = Some(drive.root.clone());
                        }
                    }
                }
            });

        if let Some(target) = nav_target {
            self.navigate(target, true, ctx);
        }
    }

    fn draw_listing(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = theme::palette(ctx);

        if self.new_folder_open {
            Frame::new()
                .fill(p.header)
                .stroke(Stroke::new(1.0, p.card_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("New folder");
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.new_folder_name)
                                .hint_text("Folder name")
                                .desired_width(220.0),
                        );
                        if self.focus_new_folder {
                            resp.request_focus();
                            self.focus_new_folder = false;
                        }
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if enter || ui.add(theme::primary_button(ctx, "Create")).clicked() {
                            self.create_new_folder(ctx);
                        }
                        if ui.add(theme::secondary_button(ctx, "Cancel")).clicked() {
                            self.new_folder_open = false;
                            self.new_folder_error = None;
                        }
                    });
                    if let Some(ref err) = self.new_folder_error {
                        ui.label(RichText::new(err).small().color(ui.visuals().warn_fg_color));
                    }
                });
            ui.add_space(6.0);
        }

        if let Some(ref err) = self.load_error {
            let err = err.clone();
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(&err).color(ui.visuals().warn_fg_color));
                    ui.add_space(8.0);
                    if ui.add(theme::secondary_button(ctx, "Retry")).clicked() {
                        let cur = self.current_dir.clone();
                        self.start_listing(cur, ctx);
                    }
                });
            });
            return;
        }

        if self.loading && self.visible_indices.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Loading folder…").color(p.text_muted));
                });
            });
            return;
        }

        if self.visible_indices.is_empty() {
            let msg = if self.search_query.trim().is_empty() {
                "This folder is empty"
            } else {
                "No matching items"
            };
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(msg).color(p.text_muted));
            });
            return;
        }

        match self.view {
            ChooserView::Details => self.draw_details_view(ui, ctx, p),
            ChooserView::Grid => self.draw_grid_view(ui, ctx, p),
        }
    }

    fn draw_details_view(&mut self, ui: &mut Ui, ctx: &egui::Context, p: theme::Palette) {
        let total_w = ui.available_width().max(240.0);
        let size_w = 92.0;
        let date_w = 136.0;
        let name_w = (total_w - size_w - date_w - 16.0).max(120.0);

        // Column header strip
        let header_h = 26.0;
        let (header_rect, _) = ui.allocate_exact_size(vec2(total_w, header_h), Sense::hover());
        ui.painter()
            .rect_filled(header_rect, CornerRadius::same(6), p.header);

        let mut new_sort: Option<SortKey> = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(header_rect), |ui| {
            ui.horizontal_centered(|ui| {
                ui.add_space(8.0);
                if sort_header_btn(ui, "Name", name_w, self.sort, SortKey::Name, Align::LEFT) {
                    new_sort = Some(SortKey::Name);
                }
                if sort_header_btn(ui, "Size", size_w, self.sort, SortKey::Size, Align::RIGHT) {
                    new_sort = Some(SortKey::Size);
                }
                if sort_header_btn(
                    ui,
                    "Modified",
                    date_w,
                    self.sort,
                    SortKey::Modified,
                    Align::RIGHT,
                ) {
                    new_sort = Some(SortKey::Modified);
                }
            });
        });

        if let Some(col) = new_sort {
            if self.sort.key == col {
                self.sort.descending = !self.sort.descending;
            } else {
                self.sort.key = col;
                self.sort.descending = false;
            }
            sort_entries(&mut self.entries, self.sort);
            self.rebuild_visible();
        }

        ui.add_space(2.0);

        let row_h = 28.0;
        let count = self.visible_indices.len();
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut dbl_clicked: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt("chooser-details")
            .auto_shrink([false, false])
            .show_rows(ui, row_h, count, |ui, row_range| {
                for vis_idx in row_range {
                    let entry = &self.entries[self.visible_indices[vis_idx]];
                    let is_selected = self.selected.contains(&entry.path);
                    let is_cursor = self.cursor_idx == Some(vis_idx);
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());

                    let bg = if is_selected {
                        Some(p.selection)
                    } else if resp.hovered() {
                        Some(p.hover)
                    } else if vis_idx % 2 == 1 {
                        Some(p.stripe)
                    } else {
                        None
                    };
                    if let Some(fill) = bg {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(4), fill);
                    }
                    if is_cursor {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(4),
                            Stroke::new(1.0, p.focus.gamma_multiply(0.7)),
                            egui::StrokeKind::Inside,
                        );
                    }

                    let fg = if is_selected {
                        p.selection_text
                    } else {
                        p.text
                    };
                    let fg_muted = if is_selected {
                        p.selection_text.gamma_multiply(0.85)
                    } else {
                        p.text_muted
                    };

                    let icon = icons::for_entry(entry);
                    let icon_color = if is_selected {
                        p.selection_text
                    } else {
                        icons::color_for_entry(ctx, entry)
                    };
                    icons::paint(
                        ui.painter(),
                        pos2(rect.left() + 18.0, rect.center().y),
                        15.0,
                        icon,
                        icon_color,
                    );

                    // Name
                    let name_rect = egui::Rect::from_min_max(
                        pos2(rect.left() + 34.0, rect.top()),
                        pos2(rect.left() + name_w, rect.bottom()),
                    );
                    let name_galley = ui.painter().layout_no_wrap(
                        entry.name.clone(),
                        FontId::proportional(13.0),
                        fg,
                    );
                    ui.painter().with_clip_rect(name_rect).galley(
                        pos2(
                            name_rect.left(),
                            rect.center().y - name_galley.size().y * 0.5,
                        ),
                        name_galley,
                        fg,
                    );

                    // Size
                    let size_str = if is_entry_dir(entry) {
                        String::new()
                    } else {
                        format_size(entry.size)
                    };
                    if !size_str.is_empty() {
                        let g = ui.painter().layout_no_wrap(
                            size_str,
                            FontId::monospace(12.0),
                            fg_muted,
                        );
                        ui.painter().galley(
                            pos2(
                                rect.left() + name_w + size_w - g.size().x - 8.0,
                                rect.center().y - g.size().y * 0.5,
                            ),
                            g,
                            fg_muted,
                        );
                    }

                    // Modified
                    if let Some(modified) = entry.modified {
                        let dt = format_mtime(modified);
                        let g = ui.painter().layout_no_wrap(
                            dt,
                            FontId::monospace(11.5),
                            fg_muted,
                        );
                        ui.painter().galley(
                            pos2(
                                rect.right() - g.size().x - 10.0,
                                rect.center().y - g.size().y * 0.5,
                            ),
                            g,
                            fg_muted,
                        );
                    }

                    if resp.double_clicked() {
                        dbl_clicked = Some(vis_idx);
                    } else if resp.clicked() {
                        clicked = Some((vis_idx, ctx.input(|i| i.modifiers)));
                    }
                }
            });

        if let Some(vis_idx) = dbl_clicked {
            self.activate_visible(vis_idx, ctx);
        } else if let Some((vis_idx, mods)) = clicked {
            self.click_visible(vis_idx, mods);
        }
    }

    fn draw_grid_view(&mut self, ui: &mut Ui, ctx: &egui::Context, p: theme::Palette) {
        let tile_w = 112.0;
        let tile_h = 96.0;
        let gap = 8.0;
        let avail_w = ui.available_width().max(tile_w);
        let cols = ((avail_w + gap) / (tile_w + gap)).floor().max(1.0) as usize;
        let rows = self.visible_indices.len().div_ceil(cols);

        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut dbl_clicked: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt("chooser-grid")
            .auto_shrink([false, false])
            .show_rows(ui, tile_h + gap, rows, |ui, row_range| {
                for r in row_range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for c in 0..cols {
                            let vis_idx = r * cols + c;
                            if vis_idx >= self.visible_indices.len() {
                                break;
                            }
                            let entry = &self.entries[self.visible_indices[vis_idx]];
                            let is_selected = self.selected.contains(&entry.path);
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(tile_w, tile_h), Sense::click());

                            let fill = if is_selected {
                                p.accent_soft
                            } else if resp.hovered() {
                                p.hover
                            } else {
                                Color32::TRANSPARENT
                            };
                            if fill != Color32::TRANSPARENT {
                                ui.painter()
                                    .rect_filled(rect, CornerRadius::same(8), fill);
                            }
                            if is_selected {
                                ui.painter().rect_stroke(
                                    rect,
                                    CornerRadius::same(8),
                                    Stroke::new(1.5, p.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let icon = icons::for_entry(entry);
                            let icon_color = icons::color_for_entry(ctx, entry);
                            icons::paint(
                                ui.painter(),
                                pos2(rect.center().x, rect.top() + 34.0),
                                32.0,
                                icon,
                                icon_color,
                            );

                            let label = truncate_chars(&entry.name, 14);
                            let fg = if is_selected {
                                p.accent_soft_text
                            } else {
                                p.text
                            };
                            let g = ui.painter().layout_no_wrap(
                                label,
                                FontId::proportional(12.0),
                                fg,
                            );
                            ui.painter().galley(
                                pos2(
                                    rect.center().x - g.size().x * 0.5,
                                    rect.bottom() - 24.0,
                                ),
                                g,
                                fg,
                            );

                            if resp.double_clicked() {
                                dbl_clicked = Some(vis_idx);
                            } else if resp.clicked() {
                                clicked = Some((vis_idx, ctx.input(|i| i.modifiers)));
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });

        if let Some(vis_idx) = dbl_clicked {
            self.activate_visible(vis_idx, ctx);
        } else if let Some((vis_idx, mods)) = clicked {
            self.click_visible(vis_idx, mods);
        }
    }

    fn activate_visible(&mut self, vis_idx: usize, ctx: &egui::Context) {
        let Some(&entry_idx) = self.visible_indices.get(vis_idx) else {
            return;
        };
        let entry = self.entries[entry_idx].clone();
        if is_entry_dir(&entry) {
            self.navigate(entry.path, true, ctx);
        } else {
            self.select_single_visible(vis_idx);
            self.try_accept(ctx);
        }
    }

    fn draw_bottom_bar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = theme::palette(ctx);

        // Optional app-supplied choices (e.g., Chromium/GTK format options).
        if !self.choices.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                for choice in &mut self.choices {
                    if choice.options.is_empty() {
                        let mut checked = choice.selected == "true";
                        if ui.checkbox(&mut checked, &choice.label).changed() {
                            choice.selected = if checked { "true" } else { "false" }.to_string();
                        }
                    } else {
                        ui.label(RichText::new(&choice.label).color(p.text_muted));
                        let current_label = choice
                            .options
                            .iter()
                            .find(|(id, _)| *id == choice.selected)
                            .map(|(_, lbl)| lbl.as_str())
                            .unwrap_or(&choice.selected);
                        egui::ComboBox::from_id_salt(format!("choice-{}", choice.id))
                            .selected_text(current_label)
                            .show_ui(ui, |ui| {
                                for (opt_id, opt_label) in &choice.options {
                                    ui.selectable_value(
                                        &mut choice.selected,
                                        opt_id.clone(),
                                        opt_label,
                                    );
                                }
                            });
                    }
                }
            });
            ui.add_space(6.0);
        }

        // Save mode filename row or SaveFiles summary row.
        if self.request.mode == FileChooserMode::SaveFile {
            let mut enter_pressed = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("File name").color(p.text_muted));
                ui.scope(|ui| {
                    theme::pill_field_style(ui);
                    let id = egui::Id::new("chooser-filename-input");
                    let edit = egui::TextEdit::singleline(&mut self.file_name)
                        .id(id)
                        .desired_width(ui.available_width())
                        .margin(Margin::symmetric(8, 5));
                    let out = edit.show(ui);
                    if !self.filename_initialized {
                        out.response.request_focus();
                        let stem = save_stem_char_range(&self.file_name);
                        let mut state = out.state;
                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(stem.start),
                            egui::text::CCursor::new(stem.end),
                        )));
                        state.store(ctx, id);
                        self.filename_initialized = true;
                    }
                    if out.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        enter_pressed = true;
                    }
                });
            });
            ui.add_space(8.0);
            if enter_pressed {
                self.try_accept(ctx);
            }
        } else if self.request.mode == FileChooserMode::SaveFiles {
            let n = self.request.save_files.len();
            let summary = if n == 1 {
                format!("Saving {} into this folder", self.request.save_files[0])
            } else {
                format!("Saving {n} files into this folder")
            };
            ui.label(RichText::new(summary).color(p.text_muted));
            ui.add_space(6.0);
        }

        // Error line if any.
        if let Some(ref err) = self.status_error {
            ui.label(RichText::new(err).small().color(ui.visuals().warn_fg_color));
            ui.add_space(4.0);
        }

        // Bottom controls row: filter dropdown + hidden toggle on left, Cancel + Accept on right.
        ui.horizontal(|ui| {
            if !self.filters.is_empty() {
                let selected_label = self
                    .active_filter()
                    .map(|f| f.label.as_str())
                    .unwrap_or("All files");
                let prev = self.active_filter_idx;
                egui::ComboBox::from_id_salt("chooser-filter-combo")
                    .width(220.0)
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        for (idx, filter) in self.filters.iter().enumerate() {
                            ui.selectable_value(&mut self.active_filter_idx, idx, &filter.label);
                        }
                        if self.has_all_files_fallback {
                            ui.selectable_value(
                                &mut self.active_filter_idx,
                                self.filters.len(),
                                "All files",
                            );
                        }
                    });
                if self.active_filter_idx != prev {
                    self.rebuild_visible();
                }
            }

            if ui
                .checkbox(&mut self.show_hidden, "Show hidden")
                .changed()
            {
                self.rebuild_visible();
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let accept_label = self.accept_button_label();
                if ui.add(theme::primary_button(ctx, &accept_label)).clicked() {
                    self.try_accept(ctx);
                }
                if ui.add(theme::secondary_button(ctx, "Cancel")).clicked() {
                    self.cancel(ctx);
                }
            });
        });
    }

    fn draw_overwrite_modal(&mut self, ctx: &egui::Context) {
        let Some(targets) = self.overwrite_confirm.clone() else {
            return;
        };
        let p = theme::palette(ctx);
        egui::Window::new("Replace existing file")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(340.0);
                if targets.len() == 1 {
                    let name = targets[0]
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| targets[0].to_string_lossy().into_owned());
                    ui.label(format!("\"{name}\" already exists in this folder."));
                    ui.label(
                        RichText::new("Replacing it will overwrite its current contents.")
                            .color(p.text_muted),
                    );
                } else {
                    let existing_count = targets.iter().filter(|t| t.exists()).count();
                    ui.label(format!(
                        "{existing_count} file(s) with the same name already exist in this folder."
                    ));
                    ui.label(
                        RichText::new("Replacing them will overwrite their current contents.")
                            .color(p.text_muted),
                    );
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ui.add(theme::danger_button("Replace")).clicked() {
                        self.overwrite_confirm = None;
                        self.complete_with_paths(targets, ctx);
                    }
                    if ui.add(theme::secondary_button(ctx, "Cancel")).clicked() {
                        self.overwrite_confirm = None;
                    }
                });
            });
    }

    fn tick_screenshot_hook(&mut self, ctx: &egui::Context) {
        let Some(ref out_path) = self.screenshot_path else {
            return;
        };
        let saved = ctx.input(|i| {
            i.events.iter().find_map(|ev| match ev {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = saved {
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let raw: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            if let Some(buf) = image::RgbaImage::from_raw(
                img.width() as u32,
                img.height() as u32,
                raw,
            ) {
                let _ = buf.save(out_path);
            }
            self.cancel(ctx);
            return;
        }
        if !self.loading {
            self.screenshot_frames_after_load += 1;
            if self.screenshot_frames_after_load >= 15 && !self.screenshot_requested {
                self.screenshot_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
}

impl eframe::App for ChooserApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_background();
        self.handle_shortcuts(&ctx);

        egui::Panel::top("chooser-top")
            .frame(theme::chrome_frame(&ctx, Margin::symmetric(8, 8)))
            .show_separator_line(false)
            .show(ui, |ui| {
                self.draw_toolbar(ui, &ctx);
            });

        egui::Panel::bottom("chooser-bottom")
            .frame(theme::chrome_frame(
                &ctx,
                Margin {
                    left: 12,
                    right: 12,
                    top: 8,
                    bottom: 10,
                },
            ))
            .show_separator_line(false)
            .show(ui, |ui| {
                self.draw_bottom_bar(ui, &ctx);
            });

        egui::Panel::left("chooser-left")
            .resizable(true)
            .default_size(196.0)
            .size_range(148.0..=280.0)
            .frame(theme::sidebar_frame(&ctx))
            .show_separator_line(false)
            .show(ui, |ui| {
                self.draw_sidebar(ui, &ctx);
            });

        egui::CentralPanel::default()
            .frame(theme::content_frame(&ctx))
            .show(ui, |ui| {
                theme::card(ui, false, |ui| {
                    self.draw_listing(ui, &ctx);
                });
            });

        self.draw_overwrite_modal(&ctx);
        self.tick_screenshot_hook(&ctx);
    }
}

fn is_entry_dir(e: &FileEntry) -> bool {
    e.kind == EntryKind::Dir
        || (e.kind == EntryKind::Link && forge_core::listing::link_targets_dir(&e.path))
}

fn sidebar_icon_for_name(label: &str) -> Icon {
    match label {
        "Home" => Icon::Home,
        "Pictures" => Icon::Image,
        "Videos" => Icon::Video,
        "Music" => Icon::Audio,
        _ => Icon::Folder,
    }
}

fn draw_sidebar_row(
    ui: &mut Ui,
    p: theme::Palette,
    icon: Icon,
    label: &str,
    active: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    if active {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.nav_selected);
        theme::paint_indicator(ui, rect, true);
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.hover);
    }
    let fg = if active { p.text } else { p.text_muted };
    icons::paint(
        ui.painter(),
        pos2(rect.left() + 18.0, rect.center().y),
        15.0,
        icon,
        if active { p.accent } else { p.text_muted },
    );
    let g = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(13.0), fg);
    let text_rect = egui::Rect::from_min_max(pos2(rect.left() + 34.0, rect.top()), rect.max);
    ui.painter().with_clip_rect(text_rect).galley(
        pos2(text_rect.left(), rect.center().y - g.size().y * 0.5),
        g,
        fg,
    );
    resp.clicked()
}

fn sort_header_btn(
    ui: &mut Ui,
    label: &str,
    width: f32,
    sort: SortSpec,
    col: SortKey,
    align: Align,
) -> bool {
    let p = theme::palette(ui.ctx());
    let active = sort.key == col;
    let text = if active {
        if sort.descending {
            format!("{label} ▼")
        } else {
            format!("{label} ▲")
        }
    } else {
        label.to_string()
    };
    let fg = if active { p.text } else { p.text_muted };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 24.0), Sense::click());
    let g = ui
        .painter()
        .layout_no_wrap(text, FontId::proportional(12.0), fg);
    let x = match align {
        Align::RIGHT => rect.right() - g.size().x - 8.0,
        _ => rect.left() + 4.0,
    };
    ui.painter()
        .galley(pos2(x, rect.center().y - g.size().y * 0.5), g, fg);
    resp.clicked()
}

fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_mtime(time: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = time.into();
    dt.format("%Y-%m-%d %H:%M").to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_json_roundtrip() {
        let req = FileChooserRequest {
            mode: FileChooserMode::SaveFile,
            title: "Save photo".into(),
            accept_label: Some("_Save".into()),
            initial_dir: Some(PathBuf::from("/tmp/exports")),
            initial_name: Some("sunset.png".into()),
            multiple: false,
            directory: false,
            filters: vec![FileFilter {
                label: "PNG images".into(),
                patterns: vec![
                    FilterPattern::Glob("*.png".into()),
                    FilterPattern::Mime("image/png".into()),
                ],
            }],
            current_filter: None,
            choices: vec![ChooserChoice {
                id: "quality".into(),
                label: "Quality".into(),
                options: vec![
                    ("high".into(), "High".into()),
                    ("low".into(), "Low".into()),
                ],
                selected: "high".into(),
            }],
            save_files: Vec::new(),
            app_id: "org.chromium.Chromium".into(),
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: FileChooserRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, req);

        let resp = FileChooserResponse {
            response: PORTAL_RESPONSE_OK,
            uris: vec!["file:///tmp/exports/sunset.png".into()],
            current_filter: req.filters.first().cloned(),
            choices: vec![("quality".into(), "high".into())],
            writable: Some(true),
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        let resp_back: FileChooserResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(resp_back, resp);
    }

    #[test]
    fn file_uri_encode_and_decode_handles_spaces_percent_and_utf8() {
        let paths = [
            "/home/user/My Photos/Caf\u{00e9} 100% #2 [final].png",
            "/tmp/simple-file_01.txt",
            "/",
        ];
        for raw in paths {
            let p = Path::new(raw);
            let uri = path_to_file_uri(p);
            assert!(uri.starts_with("file:///"), "{uri}");
            assert!(!uri.contains(' '), "{uri}");
            assert!(!uri.contains('#'), "{uri}");
            assert_eq!(file_uri_to_path(&uri).as_deref(), Some(p));
        }
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/hello%20world.txt").as_deref(),
            Some(Path::new("/tmp/hello world.txt"))
        );
        assert_eq!(file_uri_to_path("https://example.com/a.png"), None);
    }

    #[test]
    fn glob_and_mime_filters_match_files_and_always_allow_dirs() {
        let png_filter = FileFilter {
            label: "PNG".into(),
            patterns: vec![FilterPattern::Glob("*.png".into())],
        };
        assert!(png_filter.matches_entry("shot.PNG", false));
        assert!(!png_filter.matches_entry("shot.jpg", false));
        assert!(png_filter.matches_entry("subfolder", true));

        let img_filter = FileFilter {
            label: "Images".into(),
            patterns: vec![FilterPattern::Mime("image/*".into())],
        };
        assert!(img_filter.matches_entry("photo.jpg", false));
        assert!(img_filter.matches_entry("raw.cr3", false));
        assert!(!img_filter.matches_entry("notes.txt", false));

        assert!(glob_matches_ci("*.tar.gz", "archive.TAR.GZ"));
        assert!(glob_matches_ci("IMG_????.JPG", "img_0042.jpg"));
        assert!(!glob_matches_ci("IMG_????.JPG", "img_42.jpg"));
    }

    #[test]
    fn save_filename_extension_completion_and_stem_selection() {
        let png = FileFilter {
            label: "PNG images".into(),
            patterns: vec![FilterPattern::Glob("*.png".into())],
        };
        let all = FileFilter {
            label: "All files".into(),
            patterns: vec![FilterPattern::Glob("*".into())],
        };
        assert_eq!(complete_save_filename("report", Some(&png)), "report.png");
        assert_eq!(complete_save_filename("report.jpg", Some(&png)), "report.jpg");
        assert_eq!(complete_save_filename("report", Some(&all)), "report");
        assert_eq!(complete_save_filename("report", None), "report");
        assert_eq!(complete_save_filename("  ", Some(&png)), "");

        assert_eq!(save_stem_char_range("invoice.pdf"), 0..7);
        assert_eq!(save_stem_char_range("caf\u{00e9}.png"), 0..4);
        assert_eq!(save_stem_char_range(".gitignore"), 0..10);
        assert_eq!(save_stem_char_range("README"), 0..6);
        assert_eq!(strip_mnemonic("_Save As"), "Save As");
        assert_eq!(strip_mnemonic("Save __now"), "Save _now");
    }

    #[test]
    fn save_files_rejects_path_traversal_and_separators() {
        let dest = Path::new("/tmp/exports");
        for bad in ["..", ".", "/", "foo/..", "a/b", "a\\b", "", "bad\0name"] {
            assert!(
                validate_save_file_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
            assert!(
                resolve_save_files_targets(dest, &["ok.png".into(), bad.into()]).is_err(),
                "expected SaveFiles list containing {bad:?} to be rejected"
            );
        }

        let ok = resolve_save_files_targets(dest, &["a.png".into(), "shot #2.jpg".into()]).unwrap();
        assert_eq!(ok, vec![dest.join("a.png"), dest.join("shot #2.jpg")]);
        assert_eq!(
            resolve_save_files_targets(dest, &[]).unwrap(),
            vec![dest.to_path_buf()]
        );
    }

    #[test]
    fn write_private_file_uses_exclusive_create_and_0600_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("response.json");

        write_private_file(&target, b"{\"response\":0}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"response\":0}");

        // Second write to the same path must fail (create_new / O_EXCL refuses overwrite and symlinks).
        let err = write_private_file(&target, b"clobber").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let victim = tmp.path().join("victim.txt");
            std::fs::write(&victim, b"untouched").unwrap();
            let link = tmp.path().join("symlink.json");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            let link_err = write_private_file(&link, b"pwned").unwrap_err();
            assert_eq!(link_err.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        }
    }
}
