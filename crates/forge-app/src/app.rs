//! Application shell: tabs, panes, sidebar, toolbar, status bar, command dispatch.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{Align, Key, Layout, RichText, Ui};
use forge_core::model::format_size;

use crate::commands::Cmd;
use crate::folder_sizes::FolderSize;
use crate::icons::{self, Icon};
use crate::pane::{LoadState, Pane};
use crate::settings::{self, Paths, Session, Settings, TabSession, ThemeChoice, ViewMode};
use crate::theme;
use crate::views::{self, ViewEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

pub struct Tab {
    pub left: Pane,
    pub right: Option<Pane>,
    pub focus: Side,
    /// The tab as opened from the session or a layout, kept only while it holds values or
    /// fields this version doesn't know, so saving writes them back (see [`Tab::session`]).
    pub stored: Option<Box<TabSession>>,
}

impl Tab {
    /// Opens `t` with panes made by `new_pane` (folder, view).
    fn from_session(t: &TabSession, new_pane: impl Fn(&PathBuf, ViewMode) -> Pane) -> Tab {
        let pane = |path: &PathBuf, view: ViewMode, sort: Option<forge_core::listing::SortSpec>| {
            let mut p = new_pane(path, view);
            if let Some(sort) = sort {
                p.sort = sort;
            }
            p
        };
        let mut left = pane(&t.left, *t.view, *t.sort);
        let mut right = t.right.as_ref().map(|r| {
            pane(r, t.right_view.unwrap_or(*t.view), t.right_sort.or(*t.sort))
        });
        for pane in std::iter::once(&mut left).chain(right.as_mut()) {
            pane.expanded.extend(t.expanded.iter().cloned());
        }
        let mut tab = Tab {
            left,
            right,
            focus: Side::Left,
            stored: None,
        };
        // Compared later with the tab as it is then, so the values are the ones opened here.
        let mut stored = tab.to_session();
        stored.adopt_unknown(t);
        tab.stored = stored.has_unknown().then(|| Box::new(stored));
        tab
    }

    /// The tab as the session file and layouts store it, with what it was opened from that
    /// this version doesn't know and the user hasn't changed.
    pub fn session(&self) -> TabSession {
        let mut s = self.to_session();
        if let Some(stored) = &self.stored {
            s.keep_unknown_from(stored);
        }
        s
    }

    /// The tab as the session file and layouts store it, without values this version doesn't
    /// know.
    fn to_session(&self) -> TabSession {
        TabSession {
            extra: Default::default(),
            left: self.left.path.clone(),
            right: self.right.as_ref().map(|r| r.path.clone()),
            view: self.left.view.into(),
            sort: Some(self.left.sort).into(),
            right_view: self.right.as_ref().map(|r| r.view).into(),
            right_sort: self.right.as_ref().map(|r| r.sort).into(),
            expanded: std::iter::once(&self.left)
                .chain(self.right.as_ref())
                .flat_map(|p| p.expanded.iter().cloned())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }

    /// Drops the unknown stored values of the fields the user has changed since, so changing
    /// one and back again saves the user's choice.
    pub fn forget_changed_unknowns(&mut self) {
        if self.stored.as_ref().is_some_and(|s| s.has_unknown_values()) {
            let now = self.to_session();
            if let Some(stored) = &mut self.stored {
                stored.forget_changed(&now);
            }
        }
    }

    pub fn focused(&self) -> &Pane {
        match (self.focus, &self.right) {
            (Side::Right, Some(r)) => r,
            _ => &self.left,
        }
    }
    pub fn focused_mut(&mut self) -> &mut Pane {
        match (self.focus, &mut self.right) {
            (Side::Right, Some(r)) => r,
            _ => &mut self.left,
        }
    }
    /// The non-focused pane in dual-pane mode.
    pub fn other(&self) -> Option<&Pane> {
        match self.focus {
            Side::Left => self.right.as_ref(),
            Side::Right => Some(&self.left),
        }
    }
    pub fn other_mut(&mut self) -> Option<&mut Pane> {
        match self.focus {
            Side::Left => self.right.as_mut(),
            Side::Right => Some(&mut self.left),
        }
    }
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub until: Instant,
}

pub struct ZxrawApp {
    pub paths: Paths,
    pub settings: Settings,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub show_sidebar: bool,
    pub show_preview: bool,
    /// When the window is too narrow for both sidebar and preview alongside the file pane,
    /// this panel gets priority while the other temporarily defers without mutating saved state.
    pub(crate) narrow_panel_priority: NarrowPanelPriority,
    /// Tracks whether the compact search button expanded the inline filter on a narrow window.
    filter_expanded_narrow: bool,
    pub toasts: Vec<Toast>,
    pub palette: Option<crate::palette::Palette>,
    pub sidebar: crate::sidebar::SidebarState,
    /// "Load layout" and "Manage layouts" windows.
    pub layouts: crate::layouts::LayoutsUi,
    pub focus_address: bool,
    pub focus_filter: bool,
    pub ops: crate::actions::Actions,
    pub testhook: crate::testhook::TestHook,
    /// The window's own OLE drop target (see `dnd::external`).
    pub os_drop: crate::dnd::external::OsDrop,
    pub viewer: Option<crate::viewer::Viewer>,
    pub quicklook: crate::quicklook::QuickLook,
    /// The XDND drag-out running on Linux (see `dragout`); the UI keeps running meanwhile.
    #[cfg(target_os = "linux")]
    pub drag_out: Option<crate::dragout::LinuxDragOut>,
    pub notices: crate::notices::Notices,
    /// A photo passed on the command line (a double-click when ZXraw Explorer is the default
    /// app): shown in the viewer once its folder has loaded. `confirm` is set for a network
    /// path, which is never probed on this thread: the viewer opens only if the listing shows
    /// a file there (a folder named `x.jpg` is just listed).
    launch_photo: Option<LaunchPhoto>,
    /// Launches handed over by other processes (see `instance`); `None` when this window
    /// takes no part.
    pub instance: Option<std::sync::Arc<forge_win::single_instance::Inbox>>,
    applied_theme: Option<(bool, settings::Accent, f32)>,
    /// Icon the window was opened with or last switched to (`main.rs` sets it at startup).
    applied_icon: settings::AppIcon,
    /// Whether the restored window size has been checked (see [`window_size_fix`]).
    window_size_checked: bool,
    type_ahead: (String, Instant),
    last_session_save: Instant,
    selection_summary: SelectionSummary,
}

/// Most selected folders checked for "still measuring" each frame. A selection of tens of
/// thousands of folders would otherwise cost a lock per folder every frame; past the cap
/// the rest count as measured.
const MEASURING_CHECK_CAP: usize = 2_000;

/// The status bar's "N selected (size)". Walking every listed entry each frame cost
/// ~200 ms per frame in a 50,000-entry folder (debug build) while anything was selected,
/// so the visible entries are indexed once per listing revision and a selection change
/// costs time proportional to the selection, not the folder.
#[derive(Default)]
struct SelectionSummary {
    listing: Option<u64>,
    /// Visible entry path → size, modification time, whether it's a video or audio file,
    /// and whether it's a folder.
    index: std::collections::HashMap<PathBuf, (u64, Option<std::time::SystemTime>, bool, bool)>,
    selection: Option<u64>,
    count: usize,
    size: u64,
    /// Selected video and audio files, for the running-time total.
    media: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    /// Selected folders, whose sizes may still be measured (see `measuring`).
    folders: Vec<PathBuf>,
    durations: crate::media_durations::MediaDurations,
}

impl SelectionSummary {
    fn get(&mut self, p: &crate::pane::Pane) -> (usize, u64) {
        let listing = p.listing_rev();
        if self.listing != Some(listing) {
            self.index = p
                .visible
                .iter()
                .map(|&i| {
                    let e = &p.entries[i];
                    // Nothing inside an archive is a file to probe or a folder to measure.
                    let real = !p.in_archive();
                    let media = real
                        && !e.is_dir()
                        && matches!(
                            forge_core::model::media_kind_for_ext(&e.ext),
                            forge_core::model::MediaKind::Video | forge_core::model::MediaKind::Audio
                        );
                    (e.path.clone(), (e.size, e.modified, media, real && e.is_dir()))
                })
                .collect();
            self.listing = Some(listing);
            self.selection = None;
        }
        // The selection's revision moves on every change to it, so one comparison per frame
        // sees any change, whatever the selection's size.
        let selection = p.selected.revision();
        if self.selection != Some(selection) {
            let mut count = 0;
            let mut size = 0u64;
            self.media.clear();
            self.folders.clear();
            for path in p.selected.iter() {
                if let Some(&(bytes, modified, media, dir)) = self.index.get(path) {
                    count += 1;
                    size = size.saturating_add(bytes);
                    if media {
                        self.media.push((path.clone(), modified));
                    }
                    if dir {
                        self.folders.push(path.clone());
                    }
                }
            }
            self.media.sort();
            (self.count, self.size) = (count, size);
            self.selection = Some(selection);
        }
        (self.count, self.size)
    }

    /// Whether a selected folder's size is still being measured, so the total is only so
    /// far. Asked every frame, so it stops at the first one found and checks at most
    /// `MEASURING_CHECK_CAP` folders; past the cap the unchecked ones may still be measuring,
    /// so a selection that large always says "so far".
    fn measuring(&self, sizes: &crate::folder_sizes::FolderSizes) -> bool {
        self.folders.len() > MEASURING_CHECK_CAP
            || self
                .folders
                .iter()
                .any(|path| matches!(sizes.get(path), FolderSize::Pending { .. }))
    }
}

/// The size shown in the status bar's "N selected (…)": `1.20 GB`, or `1.20 GB so far…`
/// while a selected folder is still being measured.
fn selection_size_text(bytes: u64, measuring: bool) -> String {
    let mut size = format_size(bytes);
    // The sum saturates: past that it is only a lower bound, marked "+" as folder totals are.
    if bytes == u64::MAX {
        size.push('+');
    }
    if measuring {
        format!("{size} so far…")
    } else {
        size
    }
}

impl ZxrawApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        paths: Paths,
        pending_crash: Option<PathBuf>,
    ) -> Self {
        crate::fonts::install(&cc.egui_ctx);
        // Temp copies of archive entries opened in earlier sessions.
        std::thread::spawn(|| {
            forge_core::archive::prune_temp(std::time::Duration::from_secs(24 * 3600));
        });
        let mut settings: Settings = settings::load_json(&paths.config.join("settings.json"));
        settings.migrate();
        let session: Session = if settings.restore_session {
            settings::load_json(&paths.config.join("session.json"))
        } else {
            Session::default()
        };
        let mut app = Self {
            ops: crate::actions::Actions::new(&paths, &settings, cc.egui_ctx.clone()),
            paths,
            tabs: Vec::new(),
            active: 0,
            show_sidebar: true,
            show_preview: false,
            narrow_panel_priority: NarrowPanelPriority::Sidebar,
            filter_expanded_narrow: false,
            toasts: Vec::new(),
            palette: None,
            sidebar: crate::sidebar::SidebarState::new(cc.egui_ctx.clone()),
            layouts: Default::default(),
            focus_address: false,
            focus_filter: false,
            applied_theme: None,
            applied_icon: *settings.app_icon,
            window_size_checked: false,
            type_ahead: (String::new(), Instant::now()),
            last_session_save: Instant::now(),
            selection_summary: SelectionSummary::default(),
            testhook: crate::testhook::TestHook::from_env(),
            os_drop: crate::dnd::external::OsDrop::new(crate::startup::x11_window(cc)),
            #[cfg(target_os = "linux")]
            drag_out: None,
            viewer: None,
            quicklook: crate::quicklook::QuickLook::default(),
            notices: Default::default(),
            launch_photo: None,
            instance: None,
            settings,
        };
        app.notices = crate::notices::Notices::new(
            &app.paths.config,
            pending_crash,
            app.testhook.active(),
        );
        if app.testhook.active() {
            // Automated runs never show native dialogs or touch the real Recycle Bin.
            crate::dialogs::set_automated();
            forge_win::set_recycle_sandbox(Some(app.paths.data.join("recycle-sandbox")));
        }
        app.restore_session(session);
        if app.applied_icon != Default::default() && !app.testhook.active() {
            // Re-applied each start: reinstalling recreates the shortcuts with the default.
            crate::app_icon::apply_to_shortcuts(*app.settings.app_icon);
        }
        crate::instance::open_startup_launch(&mut app, &cc.egui_ctx);
        app
    }

    /// Opens a path from a command line, a cold start's or one another launch handed over
    /// (see `instance`). `zxraw.exe <folder>` opens that folder in a new tab;
    /// `zxraw.exe <photo>` opens its folder with the photo selected and shows it in the viewer.
    pub(crate) fn open_launch_path(&mut self, ctx: &egui::Context, arg: &std::ffi::OsStr) {
        let p = forge_core::paths::normalize_user_path(&arg.to_string_lossy());
        let kind = forge_core::model::media_kind_for_ext(
            &p.extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default(),
        );
        // A network path is not probed here: an offline share would hold the window
        // before it first appears. A media extension means a file and anything else a
        // folder; the listing sorts out a wrong guess (see `navigate`).
        let network = forge_core::netpath::is_network_path(&p);
        let is_file = if network {
            matches!(
                kind,
                forge_core::MediaKind::Image
                    | forge_core::MediaKind::Raw
                    | forge_core::MediaKind::Video
                    | forge_core::MediaKind::Audio
            )
        } else {
            p.is_file()
        };
        // An archive (a double-click on a .zip, "Open in ZXraw") opens as a folder.
        let is_file = is_file && !forge_core::archive::is_archive_name(&p);
        let folder = if is_file { p.parent().map(Path::to_path_buf) } else { Some(p.clone()) };

        if let Some(folder) = folder.filter(|folder| network || folder.exists()) {
            // Reuse a restored tab already showing this folder instead of piling up tabs.
            let existing = self
                .tabs
                .iter()
                .position(|t| forge_core::paths::paths_equal(&t.left.path, &folder));
            match existing {
                Some(i) => self.active = i,
                None => self.run(Cmd::NewTab, ctx),
            }
            if is_file {
                self.tab_mut().focus = Side::Left;
                if matches!(kind, forge_core::MediaKind::Image | forge_core::MediaKind::Raw) {
                    self.launch_photo = Some(LaunchPhoto {
                        path: p.clone(),
                        confirm: network,
                    });
                }
                self.navigate(p);
            } else if existing.is_none() {
                self.navigate(p);
            }
        }
    }

    fn home() -> PathBuf {
        crate::platform::home_dir()
    }

    /// Folder for a new window without a restored session. Automated runs start in an
    /// empty folder inside their profile so they never list the user's real home folder.
    pub(crate) fn start_folder(&self) -> PathBuf {
        if self.testhook.active() {
            let dir = self.paths.data.join("start");
            if std::fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
        Self::home()
    }

    pub(crate) fn new_pane(&self, path: PathBuf, view: ViewMode) -> Pane {
        let mut p = Pane::new(path, *self.settings.default_sort, view);
        p.show_hidden = self.settings.show_hidden;
        p.show_system = self.settings.show_system;
        p.grid_group_by = *self.settings.grid_group_by;
        p
    }

    /// Builds a tab from a saved session or layout. Never touches the disk: listings load in
    /// the background, and the caller checks which folders still exist (see `layouts`).
    pub(crate) fn tab_from_session(&self, t: &TabSession) -> Tab {
        Tab::from_session(t, |path, view| self.new_pane(path.clone(), view))
    }

    fn restore_session(&mut self, s: Session) {
        // The tabs open at once; folders that have vanished or are offline are switched to the
        // start folder when the background check answers (see `layouts::tick`).
        for t in &s.tabs {
            let tab = self.tab_from_session(t);
            self.tabs.push(tab);
        }
        if self.tabs.is_empty() {
            let left = self.new_pane(self.start_folder(), *self.settings.default_view);
            self.tabs.push(Tab {
                left,
                right: None,
                focus: Side::Left,
                stored: None,
            });
            self.show_sidebar = true;
        } else {
            self.show_sidebar = s.show_sidebar;
            self.show_preview = s.show_preview;
            crate::layouts::check_restored(self);
        }
        self.active = s.active_tab.min(self.tabs.len() - 1);
    }

    pub fn session(&self) -> Session {
        Session {
            tabs: self.tabs.iter().map(Tab::session).collect(),
            active_tab: self.active,
            show_preview: self.show_preview,
            show_sidebar: self.show_sidebar,
        }
    }

    pub fn save_all(&self) {
        if let Err(e) = settings::save_json(&self.paths.config.join("session.json"), &self.session()) {
            tracing::warn!("saving session failed: {e}");
        }
        if let Err(e) = settings::save_json(&self.paths.config.join("settings.json"), &self.settings) {
            tracing::warn!("saving settings failed: {e}");
        }
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
    pub fn pane(&self) -> &Pane {
        self.tab().focused()
    }
    pub fn pane_mut(&mut self) -> &mut Pane {
        self.tab_mut().focused_mut()
    }

    /// Number of selected entries the focused pane still lists, from the same cache as the
    /// status bar: cheap enough to call every frame, even in a 50,000-entry folder.
    pub(crate) fn selected_listed_count(&mut self) -> usize {
        let mut summary = std::mem::take(&mut self.selection_summary);
        let count = if self.pane().selected.is_empty() {
            0
        } else {
            summary.get(self.pane()).0
        };
        self.selection_summary = summary;
        count
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.testhook.record_toast(&text, false);
        self.toasts.push(Toast {
            text,
            error: false,
            until: Instant::now() + Duration::from_secs(4),
        });
    }
    pub fn toast_err(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.testhook.record_toast(&text, true);
        self.toasts.push(Toast {
            text,
            error: true,
            until: Instant::now() + Duration::from_secs(8),
        });
    }

    pub fn navigate(&mut self, path: PathBuf) {
        let path = forge_core::paths::normalize_user_path(&path.to_string_lossy());
        // A network path is never probed here: an offline share would block the UI thread.
        // It is listed as a folder, and if it turns out to be a file the listing worker says
        // so and the pane opens its folder with the file selected (see `Pane::poll`).
        if !forge_core::netpath::is_network_path(&path)
            && path.is_file()
            && !forge_core::archive::is_archive_name(&path)
        {
            // Navigating to a file opens its folder and selects it (an archive is browsed).
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                let name = name.to_string_lossy().into_owned();
                let pane = self.pane_mut();
                pane.navigate(parent.to_path_buf());
                pane.editing_path = None;
                pane.set_pending_select(name);
            }
            return;
        }
        self.pane_mut().navigate(path);
    }

    pub fn refresh_all_showing(&mut self, dir: &Path) {
        // Exports may have appeared or gone; their associations are re-scanned on demand.
        crate::export_assoc::invalidate_cache();
        for t in &mut self.tabs {
            for pane in std::iter::once(&mut t.left).chain(t.right.as_mut()) {
                // A pane in an archive is refreshed when the archive's folder changes (the
                // archive may have; its index is read again only if it did).
                let archive_dir = pane.archive.as_ref().and_then(|a| a.archive.parent());
                if pane.path == dir || archive_dir == Some(dir) {
                    pane.refresh();
                } else if pane.shows_children_of(dir) {
                    // A folder opened in place.
                    pane.reload_children(dir);
                }
            }
        }
    }

    /// `targets` are about to leave their folders (deleted or moved): each pane that has them
    /// selected selects the next item once they are gone.
    pub fn expect_removal(&mut self, targets: &[PathBuf]) {
        for t in &mut self.tabs {
            for pane in std::iter::once(&mut t.left).chain(t.right.as_mut()) {
                pane.expect_removal(targets);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Command dispatch
    // -----------------------------------------------------------------------

    pub fn run(&mut self, cmd: Cmd, ctx: &egui::Context) {
        use Cmd::*;
        match cmd {
            Back => self.pane_mut().back(),
            Forward => self.pane_mut().forward(),
            Up => self.pane_mut().up(),
            Refresh => {
                // The user asked for fresh numbers: totals below the folder are measured again.
                let dir = self.pane().path.clone();
                self.ops.folder_sizes.invalidate_tree(&dir);
                self.pane_mut().refresh();
            }
            Open => self.open_cursor(),
            NewTab => {
                let p = self.pane().path.clone();
                let view = self.pane().view;
                let pane = self.new_pane(p, view);
                self.tabs.insert(
                    self.active + 1,
                    Tab {
                        left: pane,
                        right: None,
                        focus: Side::Left,
                        stored: None,
                    },
                );
                self.active += 1;
            }
            CloseTab => self.close_tab(self.active, ctx),
            NextTab => self.active = (self.active + 1) % self.tabs.len(),
            PrevTab => self.active = (self.active + self.tabs.len() - 1) % self.tabs.len(),
            ToggleDualPane => {
                let (p, v) = (self.pane().path.clone(), self.pane().view);
                let fresh = self.new_pane(p, v);
                let t = self.tab_mut();
                if t.right.is_some() {
                    t.right = None;
                    t.focus = Side::Left;
                } else {
                    t.right = Some(fresh);
                }
            }
            SwitchPane => {
                let t = self.tab_mut();
                if t.right.is_some() {
                    t.focus = if t.focus == Side::Left { Side::Right } else { Side::Left };
                }
            }
            FocusAddress => self.focus_address = true,
            FocusFilter => self.focus_filter = true,
            SelectAll => self.pane_mut().select_all(),
            SelectNone => self.pane_mut().clear_selection(),
            InvertSelection => self.pane_mut().invert_selection(),
            ToggleHidden => {
                self.settings.show_hidden = !self.settings.show_hidden;
                let h = self.settings.show_hidden;
                for t in &mut self.tabs {
                    for p in std::iter::once(&mut t.left).chain(t.right.as_mut()) {
                        p.show_hidden = h;
                        p.rebuild_visible();
                    }
                }
            }
            TogglePreview => {
                let viewport_w = ctx.content_rect().width();
                let budget = compute_panel_budget(
                    viewport_w,
                    self.show_sidebar,
                    self.show_preview,
                    self.tab().right.is_some(),
                    self.narrow_panel_priority,
                );
                if self.show_preview && budget.preview_deferred {
                    self.narrow_panel_priority = NarrowPanelPriority::Preview;
                } else {
                    self.show_preview = !self.show_preview;
                    if self.show_preview {
                        self.narrow_panel_priority = NarrowPanelPriority::Preview;
                    }
                }
            }
            QuickLook => {
                if self.viewer.is_some()
                    || self.palette.is_some()
                    || crate::actions::modal_open(self)
                {
                    return;
                }
                let mut ql = std::mem::take(&mut self.quicklook);
                ql.toggle(self.pane_mut());
                self.quicklook = ql;
            }
            ToggleSidebar => {
                let viewport_w = ctx.content_rect().width();
                let budget = compute_panel_budget(
                    viewport_w,
                    self.show_sidebar,
                    self.show_preview,
                    self.tab().right.is_some(),
                    self.narrow_panel_priority,
                );
                if self.show_sidebar && budget.sidebar_deferred {
                    self.narrow_panel_priority = NarrowPanelPriority::Sidebar;
                } else {
                    self.show_sidebar = !self.show_sidebar;
                    if self.show_sidebar {
                        self.narrow_panel_priority = NarrowPanelPriority::Sidebar;
                    }
                }
            }
            ViewDetails => self.pane_mut().view = ViewMode::Details,
            ViewGrid => self.pane_mut().view = ViewMode::Grid,
            ViewColumns => {
                let pane = self.pane_mut();
                pane.view = ViewMode::Columns;
                pane.columns_scroll_to_end = true;
            }
            ThumbsBigger => self.settings.thumb_size = (self.settings.thumb_size * 1.2).min(512.0),
            ThumbsSmaller => self.settings.thumb_size = (self.settings.thumb_size / 1.2).max(64.0),
            CommandPalette => self.palette = Some(crate::palette::Palette::default()),
            CullMode | CompareImages | BookmarkFolder | PinToQuickAccess | AddToNetwork
                if crate::archive_ui::block_in_archive(self, cmd.label()) => {}
            CullMode => crate::viewer_host::open(self, crate::viewer::ViewerMode::Cull),
            CompareImages => crate::viewer_host::open(self, crate::viewer::ViewerMode::Compare),
            BookmarkFolder => {
                let p = self.pane().path.clone();
                crate::sidebar::pin_paths(self, vec![(p, false)]);
            }
            PinToQuickAccess => crate::sidebar::pin_selection(self),
            AddToNetwork => crate::sidebar::network::add_from_selection(self),
            SaveLayout | LoadLayout | ManageLayouts => crate::layouts::run(self, cmd),
            CopyPath => {
                let t: Vec<String> = self
                    .pane()
                    .action_targets()
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let text = if t.is_empty() {
                    self.pane().path.to_string_lossy().into_owned()
                } else {
                    t.join("\r\n")
                };
                ctx.copy_text(text);
                self.toast("Path copied");
            }
            ToggleTheme => {
                let theme = match *self.settings.theme {
                    ThemeChoice::Dark => ThemeChoice::Light,
                    _ => ThemeChoice::Dark,
                };
                self.settings.theme.set(theme);
            }
            ZoomIn => self.settings.ui_scale = (self.settings.ui_scale + 0.1).min(3.0),
            ZoomOut => self.settings.ui_scale = (self.settings.ui_scale - 0.1).max(0.5),
            ZoomReset => self.settings.ui_scale = 1.0,
            other => crate::actions::run(self, other, ctx),
        }
    }

    fn close_tab(&mut self, i: usize, ctx: &egui::Context) {
        if self.tabs.len() <= 1 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.tabs.remove(i);
        if self.active >= self.tabs.len() || self.active > i {
            self.active = self.active.saturating_sub(1);
        }
    }

    pub fn open_cursor(&mut self) {
        let Some(e) = self.pane().cursor_entry().cloned() else {
            return;
        };
        self.open_entry(&e);
    }

    pub fn open_entry(&mut self, e: &forge_core::FileEntry) {
        use forge_core::EntryKind;
        // A file inside an archive is extracted to temp first.
        if e.kind != EntryKind::Dir && self.pane().archive.is_some() {
            return crate::archive_ui::open_entry(self, e, crate::archive_ui::OpenHow::Default);
        }
        match e.kind {
            EntryKind::Dir => self.pane_mut().navigate(e.path.clone()),
            // An archive opens like a folder; "Open with…" still offers its apps.
            EntryKind::File if forge_core::archive::is_archive_name(&e.path) => {
                self.pane_mut().navigate(e.path.clone())
            }
            EntryKind::Link if forge_core::listing::link_targets_dir(&e.path) => {
                // Explicit user action: following a junction/symlink is fine here.
                self.pane_mut().navigate(e.path.clone())
            }
            // Photos open in the built-in viewer (Esc returns); other files use their
            // default Windows app. "Open with…" is always available for photos too.
            _ if matches!(e.media_kind(), forge_core::MediaKind::Image | forge_core::MediaKind::Raw) => {
                self.pane_mut().set_pending_select(e.name.clone());
                crate::viewer_host::open(self, crate::viewer::ViewerMode::Single);
            }
            _ => crate::actions::open_file(self, &e.path),
        }
    }

    // -----------------------------------------------------------------------
    // Keyboard
    // -----------------------------------------------------------------------

    fn handle_keys(&mut self, ctx: &egui::Context) {
        // While the settings page is capturing a new shortcut, the keys belong to it.
        if self.viewer.is_some()
            || self.quicklook.open
            || self.palette.is_some()
            || crate::actions::modal_open(self)
            || self.ops.settings_ui.capture.is_some()
        {
            return;
        }
        // Who has keyboard focus decides who gets the keys:
        // - a text field (filter, address, a prompt): it does, apart from a few safe commands;
        // - a row or tile of a file list: that view's own key handler (`views.rs`);
        // - any other widget (a toolbar or sidebar button that was clicked) or nothing: the
        //   file list. A clicked button keeps egui focus, and egui would otherwise move that
        //   focus between buttons with the arrow keys instead of moving the file cursor.
        let mut focused = ctx.memory(|m| m.focused());
        // A row of the other pane can keep egui focus after the active pane changed (Tab, a
        // click, a command). Only the active pane's list handles keys, so that stale focus
        // would swallow them: drop it, and the active pane's cursor row takes focus.
        let inactive = egui::Id::new(("pane", self.active, self.tab().focus != Side::Right));
        if views::list_has_focus(ctx, inactive) {
            if let Some(id) = focused.take() {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        }
        let list_focus = views::list_has_focus(ctx, self.pane_view_id());
        let text_focus = ctx.text_edit_focused() || list_focus;
        // A focused button still answers Tab, Enter and Space itself (keyboard access).
        let widget_focus = focused.is_some() && !text_focus;
        let mut cmds = Vec::new();
        let overrides = &self.settings.keybindings;
        let typing_filters = *self.settings.list_typing == crate::settings::ListTyping::Filter;
        ctx.input_mut(|i| {
            for &c in Cmd::ALL {
                if let Some(sc) = c.binding(overrides) {
                    // While typing, keys belong to the text field: only commands that cannot
                    // touch files or the selection are allowed through.
                    if text_focus && !allowed_while_typing(c) {
                        continue;
                    }
                    if widget_focus && is_widget_key(&sc) {
                        continue;
                    }
                    if should_skip_quicklook_space(c, &sc, typing_filters) {
                        continue;
                    }
                    if consume_exact(i, &sc) {
                        if c == Cmd::QuickLook
                            && sc.modifiers.is_none()
                            && sc.logical_key == Key::Space
                        {
                            strip_one_space_text(i);
                        }
                        cmds.push(c);
                    }
                }
            }
        });
        // egui translates Ctrl+C/X/V into Copy/Cut/Paste events rather than key presses.
        if !text_focus {
            ctx.input(|i| {
                for ev in &i.events {
                    match ev {
                        egui::Event::Copy => cmds.push(Cmd::Copy),
                        egui::Event::Cut => cmds.push(Cmd::Cut),
                        // Once per fresh Ctrl+V or Shift+Insert press. See `paste_key`.
                        egui::Event::Paste(_) if crate::paste_key::take_file_paste() => {
                            cmds.push(Cmd::Paste)
                        }
                        _ => {}
                    }
                }
            });
        }
        // Ctrl+C etc. can arrive both as a key shortcut and as a clipboard event.
        let mut seen = Vec::new();
        cmds.retain(|c| {
            let dup = seen.contains(c);
            seen.push(*c);
            !dup
        });
        for c in cmds {
            self.run(c, ctx);
        }
        if text_focus {
            return;
        }

        // Cursor navigation.
        let grid_cols = if self.pane().view == ViewMode::Grid {
            views::grid_columns(ctx, self.pane_view_id()) as isize
        } else {
            1
        };
        let (m, keys, text) = ctx.input_mut(|i| {
            let keys: Vec<Key> = [
                Key::ArrowUp,
                Key::ArrowDown,
                Key::ArrowLeft,
                Key::ArrowRight,
                Key::PageUp,
                Key::PageDown,
                Key::Home,
                Key::End,
                Key::Enter,
                Key::Backspace,
                Key::Space,
                Key::Escape,
            ]
            .into_iter()
            .filter(|k| !(widget_focus && matches!(k, Key::Enter | Key::Space)))
            .filter(|k| i.key_pressed(*k))
            .collect();
            // Taken here, so no widget acts on the same press.
            let modifiers = i.modifiers;
            for k in &keys {
                i.consume_key(modifiers, *k);
            }
            let text: String = i
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            (i.modifiers, keys, text)
        });
        if m.alt {
            return;
        }
        if keys.iter().any(|k| is_navigation_key(*k)) {
            // The file cursor moves; egui must not also move focus to a neighbouring widget,
            // and a clicked button gives focus back so the list's rows can take it.
            ctx.memory_mut(|mem| {
                mem.move_focus(egui::FocusDirection::None);
                if let Some(id) = focused.filter(|_| widget_focus) {
                    mem.surrender_focus(id);
                }
            });
        }
        let page = 20;
        for k in keys {
            let pane = self.pane_mut();
            match k {
                Key::ArrowDown => pane.move_cursor(grid_cols, m.shift, m.command),
                Key::ArrowUp => pane.move_cursor(-grid_cols, m.shift, m.command),
                Key::ArrowRight if grid_cols > 1 => pane.move_cursor(1, m.shift, m.command),
                Key::ArrowLeft if grid_cols > 1 => pane.move_cursor(-1, m.shift, m.command),
                Key::ArrowRight if !m.shift && !m.command => {
                    if pane.view == ViewMode::Columns {
                        pane.columns_right();
                    } else {
                        pane.tree_right();
                    }
                }
                Key::ArrowLeft if !m.shift && !m.command => {
                    if pane.view == ViewMode::Columns {
                        pane.columns_left();
                    } else {
                        pane.tree_left();
                    }
                }
                Key::PageDown => pane.move_cursor(page, m.shift, m.command),
                Key::PageUp => pane.move_cursor(-page, m.shift, m.command),
                Key::Home => pane.move_cursor(-(1 << 30), m.shift, m.command),
                Key::End => pane.move_cursor(1 << 30, m.shift, m.command),
                Key::Space if m.command => {
                    if let Some(c) = pane.cursor {
                        pane.click(c, true, false);
                    }
                }
                Key::Enter => self.open_cursor(),
                Key::Backspace => {
                    let filtering = *self.settings.list_typing == crate::settings::ListTyping::Filter;
                    if !(filtering && self.pane_mut().filter_backspace()) {
                        self.pane_mut().up();
                    }
                }
                Key::Escape => self.pane_mut().escape(),
                _ => {}
            }
        }
        // Type-to-filter, or type-ahead find.
        if *self.settings.list_typing == crate::settings::ListTyping::Filter {
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            if !text.is_empty() && !m.command {
                self.pane_mut().type_filter(&text);
            }
            return;
        }
        let text: String = text.chars().filter(|c| !c.is_control() && *c != ' ').collect();
        if !text.is_empty() && !m.command {
            let (buf, at) = &mut self.type_ahead;
            if at.elapsed() > Duration::from_millis(900) {
                buf.clear();
            }
            buf.push_str(&text);
            *at = Instant::now();
            let prefix = buf.clone();
            self.pane_mut().type_ahead(&prefix);
        }
    }

    pub fn pane_view_id(&self) -> egui::Id {
        egui::Id::new(("pane", self.active, self.tab().focus == Side::Right))
    }

    // -----------------------------------------------------------------------
    // Layout
    // -----------------------------------------------------------------------

    fn tab_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let mut close = None;
            let mut select = None;
            let p = theme::palette(ui.ctx());
            for (i, t) in self.tabs.iter().enumerate() {
                let title = match &t.right {
                    Some(r) => format!("{} | {}", t.left.title(), r.title()),
                    None => t.left.title(),
                };
                let title: String = if title.chars().count() > 28 {
                    title.chars().take(27).chain(std::iter::once('…')).collect()
                } else {
                    title
                };
                let selected = i == self.active;
                // Active tab sits in the content card surface with a quiet hairline & accent bar.
                let r = if selected {
                    let text = RichText::new(title).color(p.text);
                    let button = egui::Button::new(text)
                        .selected(true)
                        .fill(p.content)
                        .stroke(egui::Stroke::new(1.0, p.card_border));
                    let r = ui.add(button.corner_radius(8).min_size(egui::vec2(0.0, 26.0)));
                    theme::paint_indicator(ui, r.rect, false);
                    r
                } else {
                    let text = RichText::new(title).color(p.text_muted);
                    ui.add(
                        egui::Button::new(text)
                            .selected(false)
                            .frame_when_inactive(false)
                            .corner_radius(8)
                            .min_size(egui::vec2(0.0, 26.0)),
                    )
                };
                if r.clicked() {
                    select = Some(i);
                }
                if r.middle_clicked() {
                    close = Some(i);
                }
                r.context_menu(|ui| {
                    if ui.button("Close tab").clicked() {
                        close = Some(i);
                        ui.close();
                    }
                });
                if selected
                    && self.tabs.len() > 1
                    && icons::button(ui, Icon::Close, "Close tab", false, true)
                        .on_hover_text("Close tab")
                        .clicked()
                {
                    close = Some(i);
                }
            }
            if let Some(i) = select {
                self.active = i;
            }
            if let Some(i) = close {
                self.close_tab(i, ui.ctx());
            }
            if icons::button(ui, Icon::Plus, "New tab", false, true)
                .on_hover_text(crate::commands::tooltip(
                    "New tab",
                    Cmd::NewTab,
                    &self.settings.keybindings,
                ))
                .clicked()
            {
                self.run(Cmd::NewTab, &ui.ctx().clone());
            }
        });
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let palette = theme::palette(&ctx);
        ui.horizontal(|ui| {
            let p = self.pane();
            let (cb, cf) = (p.can_back(), p.can_forward());
            ui.spacing_mut().item_spacing.x = 4.0;
            if icons::button(ui, Icon::Back, "Back", false, cb)
                .on_hover_text(crate::commands::tooltip(
                    "Back",
                    Cmd::Back,
                    &self.settings.keybindings,
                ))
                .clicked()
            {
                self.run(Cmd::Back, &ctx);
            }
            if icons::button(ui, Icon::Forward, "Forward", false, cf)
                .on_hover_text(crate::commands::tooltip(
                    "Forward",
                    Cmd::Forward,
                    &self.settings.keybindings,
                ))
                .clicked()
            {
                self.run(Cmd::Forward, &ctx);
            }
            if icons::button(ui, Icon::Up, "Up one level", false, true)
                .on_hover_text(crate::commands::tooltip(
                    "Up",
                    Cmd::Up,
                    &self.settings.keybindings,
                ))
                .clicked()
            {
                self.run(Cmd::Up, &ctx);
            }
            if icons::button(ui, Icon::Refresh, "Refresh", false, true)
                .on_hover_text(crate::commands::tooltip(
                    "Refresh",
                    Cmd::Refresh,
                    &self.settings.keybindings,
                ))
                .clicked()
            {
                self.run(Cmd::Refresh, &ctx);
            }
            ui.add_space(4.0);

            // Right-aligned controls first so the address bar gets the remaining width.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if icons::button(ui, Icon::Settings, "Settings", false, true)
                    .on_hover_text(crate::commands::tooltip(
                        "Settings",
                        Cmd::Settings,
                        &self.settings.keybindings,
                    ))
                    .clicked()
                {
                    self.run(Cmd::Settings, &ctx);
                }
                if icons::button(ui, Icon::CommandPalette, "Command palette", false, true)
                    .on_hover_text(crate::commands::tooltip(
                        "Command palette",
                        Cmd::CommandPalette,
                        &self.settings.keybindings,
                    ))
                    .clicked()
                {
                    self.run(Cmd::CommandPalette, &ctx);
                }
                ui.add_space(4.0);

                // Segmented view switcher: Details | Grid | Columns.
                let view = self.pane().view;
                let tip_det = crate::commands::tooltip(
                    "Details",
                    Cmd::ViewDetails,
                    &self.settings.keybindings,
                );
                let tip_grid = crate::commands::tooltip(
                    "Thumbnails",
                    Cmd::ViewGrid,
                    &self.settings.keybindings,
                );
                let tip_cols = crate::commands::tooltip(
                    "Columns",
                    Cmd::ViewColumns,
                    &self.settings.keybindings,
                );
                if let Some(chosen) = icons::segmented(
                    ui,
                    [
                        (Icon::ViewDetails, tip_det.as_str(), view == ViewMode::Details),
                        (Icon::ViewGrid, tip_grid.as_str(), view == ViewMode::Grid),
                        (Icon::ViewColumns, tip_cols.as_str(), view == ViewMode::Columns),
                    ],
                ) {
                    match chosen {
                        0 => self.run(Cmd::ViewDetails, &ctx),
                        1 => self.run(Cmd::ViewGrid, &ctx),
                        2 => self.run(Cmd::ViewColumns, &ctx),
                        _ => {}
                    }
                }
                ui.add_space(4.0);

                let dual = self.tab().right.is_some();
                if icons::toggle_button(ui, Icon::DualPane, "Dual pane", dual, true)
                    .on_hover_text(crate::commands::tooltip(
                        "Dual pane",
                        Cmd::ToggleDualPane,
                        &self.settings.keybindings,
                    ))
                    .clicked()
                {
                    self.run(Cmd::ToggleDualPane, &ctx);
                }
                let viewport_w = ctx.content_rect().width();
                let budget = compute_panel_budget(
                    viewport_w,
                    self.show_sidebar,
                    self.show_preview,
                    dual,
                    self.narrow_panel_priority,
                );
                if icons::toggle_button(
                    ui,
                    Icon::PreviewPanel,
                    "Preview panel",
                    budget.show_preview,
                    true,
                )
                    .on_hover_text(crate::commands::tooltip(
                        "Preview panel",
                        Cmd::TogglePreview,
                        &self.settings.keybindings,
                    ))
                    .clicked()
                {
                    self.run(Cmd::TogglePreview, &ctx);
                }
                if icons::toggle_button(
                    ui,
                    Icon::QuickLook,
                    "Quick Look",
                    self.quicklook.open,
                    true,
                )
                    .on_hover_text(crate::commands::tooltip(
                        "Quick Look",
                        Cmd::QuickLook,
                        &self.settings.keybindings,
                    ))
                    .clicked()
                {
                    self.run(Cmd::QuickLook, &ctx);
                }
                ui.add_space(4.0);

                // With the preview open on desktop widths, the filter starts where the preview
                // card does (last frame's panel edge), so the address bar ends in line with the
                // listing. On narrow windows, keep the address bar readable and collapse an
                // idle filter into a compact search button.
                let preview_left = budget
                    .show_preview
                    .then(|| egui::PanelState::load(&ctx, egui::Id::new("preview")))
                    .flatten()
                    .map(|s| s.outer_rect.left());
                let mut filter = self.pane().filter_text.clone();
                let err = self.pane().filter_error.clone();
                let filter_active =
                    !filter.is_empty() || self.focus_filter || self.filter_expanded_narrow;
                let avail_w = ui.available_width();
                let filter_layout = toolbar_filter_layout(
                    viewport_w,
                    preview_left,
                    ui.available_rect_before_wrap().right(),
                    avail_w,
                    filter_active,
                );
                match filter_layout {
                    ToolbarFilterLayout::CollapsedButton => {
                        if icons::button(ui, Icon::Search, "Filter folder", false, true)
                            .on_hover_text(crate::commands::tooltip(
                                "Filter folder",
                                Cmd::FocusFilter,
                                &self.settings.keybindings,
                            ))
                            .clicked()
                        {
                            self.filter_expanded_narrow = true;
                            self.focus_filter = true;
                        }
                        ui.add_space(4.0);
                    }
                    ToolbarFilterLayout::Inline {
                        width: filter_width,
                        gap,
                    } => {
                        let mut clear_filter = false;
                        let fr = egui::Frame::new()
                            .fill(palette.field)
                            .stroke(egui::Stroke::new(1.0, palette.card_border))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.set_width((filter_width - 16.0).max(48.0));
                                ui.set_height(24.0);
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let (ir, _) = ui.allocate_exact_size(
                                        egui::vec2(14.0, 14.0),
                                        egui::Sense::hover(),
                                    );
                                    icons::paint(
                                        ui.painter(),
                                        ir.center(),
                                        13.0,
                                        Icon::Search,
                                        palette.text_muted,
                                    );
                                    let clear_w = if filter.is_empty() { 0.0 } else { 18.0 };
                                    let text_w = (ui.available_width() - clear_w).max(28.0);
                                    let r = ui.add(
                                        egui::TextEdit::singleline(&mut filter)
                                            .frame(egui::Frame::NONE)
                                            .hint_text("Filter")
                                            .desired_width(text_w),
                                    );
                                    if !filter.is_empty() {
                                        let (cr, cresp) = ui.allocate_exact_size(
                                            egui::vec2(16.0, 16.0),
                                            egui::Sense::click(),
                                        );
                                        icons::paint(
                                            ui.painter(),
                                            cr.center(),
                                            10.0,
                                            Icon::Close,
                                            if cresp.hovered() {
                                                palette.text
                                            } else {
                                                palette.text_muted
                                            },
                                        );
                                        if cresp.on_hover_text("Clear filter (Esc)").clicked() {
                                            clear_filter = true;
                                        }
                                    }
                                    r
                                })
                                .inner
                            })
                            .inner;
                        ui.add_space(gap);
                        let fr = match &err {
                            Some(e) => fr.on_hover_text(format!(
                                "Query error (using plain text match):\n{e}"
                            )),
                            None => fr.on_hover_text("Filter folder (e.g. ext:cr3 size:>20mb)"),
                        };
                        if self.focus_filter {
                            fr.request_focus();
                            self.focus_filter = false;
                        }
                        if clear_filter {
                            self.pane_mut().set_filter(String::new());
                            self.filter_expanded_narrow = false;
                        } else if fr.changed() {
                            self.pane_mut().set_filter(filter);
                        }
                        if fr.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                            self.pane_mut().escape();
                            fr.surrender_focus();
                            self.filter_expanded_narrow = false;
                        } else if !fr.has_focus()
                            && self.pane().filter_text.is_empty()
                            && !self.focus_filter
                        {
                            self.filter_expanded_narrow = false;
                        }
                    }
                }
                // Address / breadcrumb takes the rest.
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    // A long path must not paint over the filter and view buttons.
                    ui.shrink_clip_rect(ui.max_rect());
                    crate::breadcrumb::address_bar(self, ui);
                });
            });
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let mut summary = std::mem::take(&mut self.selection_summary);
        let palette = theme::palette(ui.ctx());
        let viewport_w = ui.ctx().content_rect().width();
        let mut end_sticky = false;
        // Allocate right-side Operations widgets first so left-side summary clips cleanly
        // into the remaining width instead of colliding on narrow windows.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            crate::actions::status_widgets(self, ui);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.shrink_clip_rect(ui.max_rect());
                let p = self.pane();
                let n = p.visible.len();
                let total = p.entries.len();
                let prop = egui::text::TextFormat::simple(
                    egui::FontId::proportional(11.5),
                    palette.text_muted,
                );
                let mono = egui::text::TextFormat::simple(
                    egui::FontId::monospace(11.5),
                    palette.text_muted,
                );
                let mut job = egui::text::LayoutJob::default();
                job.append(&n.to_string(), 0.0, mono.clone());
                if n == total {
                    job.append(" items", 0.0, prop.clone());
                } else {
                    job.append(" of ", 0.0, prop.clone());
                    job.append(&total.to_string(), 0.0, mono.clone());
                    job.append(" items", 0.0, prop.clone());
                }
                // Count only selected entries that are still listed: a move or an outside
                // change can leave names in the selection set that are no longer there.
                if !p.selected.is_empty() {
                    let (sel, size) = summary.get(p);
                    if sel > 0 {
                        let measuring = summary.measuring(&self.ops.folder_sizes);
                        job.append("  ·  ", 0.0, prop.clone());
                        job.append(&sel.to_string(), 0.0, mono.clone());
                        job.append(" selected (", 0.0, prop.clone());
                        job.append(&selection_size_text(size, measuring), 0.0, mono.clone());
                        job.append(")", 0.0, prop.clone());
                        if !summary.media.is_empty() {
                            let total = summary.durations.total(
                                &summary.media,
                                self.settings.ffmpeg_dir.as_deref(),
                                ui.ctx(),
                            );
                            job.append(&crate::media_durations::status_text(&total), 0.0, mono);
                        }
                    }
                }
                ui.label(job);
                if !p.filter_text.is_empty() {
                    let (ir, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 14.0), egui::Sense::hover());
                    icons::paint(ui.painter(), ir.center(), 11.0, Icon::Search, palette.accent);
                    let text = RichText::new(format!("Filtered: \"{}\"", p.filter_text.trim()))
                        .small()
                        .color(palette.accent);
                    ui.label(text)
                        .on_hover_text("Only names matching the filter are listed. Esc clears it.");
                }
                if p.sticky {
                    let text = RichText::new("Sticky selection").small().color(palette.accent);
                    end_sticky = ui
                        .selectable_label(true, text)
                        .on_hover_text(crate::commands::tooltip(
                            "A click adds or removes an item. Esc or this button turns it off",
                            Cmd::ToggleStickySelection,
                            &self.settings.keybindings,
                        ))
                        .clicked();
                }
                match &p.load {
                    LoadState::Loading { since }
                        if since.elapsed() > Duration::from_millis(200) =>
                    {
                        ui.spinner();
                        let text = match crate::archive_ui::listing_progress(&p.path) {
                            Some(done) => format!("Reading archive… {:.0}%", done * 100.0),
                            None => "Loading…".to_owned(),
                        };
                        ui.label(RichText::new(text).small().color(palette.text_muted));
                        ui.ctx().request_repaint_after(Duration::from_millis(250));
                    }
                    LoadState::Ready { errors } if *errors > 0 => {
                        let (ir, _) =
                            ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                        icons::paint(
                            ui.painter(),
                            ir.center(),
                            12.0,
                            Icon::Warning,
                            ui.visuals().warn_fg_color,
                        );
                        ui.label(
                            RichText::new(format!("{errors} entries could not be read"))
                                .small()
                                .color(ui.visuals().warn_fg_color),
                        );
                    }
                    LoadState::Failed(e) => {
                        let (ir, _) =
                            ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                        icons::paint(
                            ui.painter(),
                            ir.center(),
                            12.0,
                            Icon::Warning,
                            ui.visuals().error_fg_color,
                        );
                        ui.label(
                            RichText::new(e.as_str())
                                .small()
                                .color(ui.visuals().error_fg_color),
                        );
                    }
                    _ => {}
                }
                if viewport_w >= 760.0
                    && let Some(branch) = self
                        .ops
                        .git
                        .repo_for(&p.path)
                        .and_then(|r| r.branch.as_deref())
                {
                    ui.label(
                        RichText::new(format!("·  Git: {branch}"))
                            .small()
                            .monospace()
                            .color(palette.text_muted),
                    );
                }
            });
        });
        if end_sticky {
            self.pane_mut().sticky = false;
        }
        self.selection_summary = summary;
    }

    fn pane_ui(&mut self, ui: &mut Ui, side: Side) {
        let dual = self.tab().right.is_some();
        let focused = !dual || self.tab().focus == side;
        let id = egui::Id::new(("pane", self.active, side == Side::Right));
        let events = {
            let Self {
                tabs,
                active,
                ops,
                settings,
                ..
            } = self;
            let tab = &mut tabs[*active];
            let pane = match side {
                Side::Left => &mut tab.left,
                Side::Right => tab.right.as_mut().expect("right pane"),
            };
            let prev_group_by = pane.grid_group_by;
            if dual {
                // Single-line header reserving the focus dot slot on both panes so titles align,
                // with middle-elided secondary path and full-path hover tooltip.
                let pal = theme::palette(ui.ctx());
                let title = pane.title();
                let full_path = pane.path.to_string_lossy().into_owned();
                let display_path = crate::quicklook::elide_path_middle(&full_path, 52);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(6.0, 16.0), egui::Sense::hover());
                    if focused {
                        ui.painter().circle_filled(dot.center(), 3.0, pal.accent);
                    }
                    ui.label(
                        RichText::new(title)
                            .small()
                            .color(if focused { pal.text } else { pal.text_muted }),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&display_path)
                                .small()
                                .monospace()
                                .color(pal.text_muted),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&full_path);
                });
                ui.add_space(4.0);
            }
            let failed = match &pane.load {
                LoadState::Failed(e) if pane.entries.is_empty() => Some(e.clone()),
                _ => None,
            };
            match failed {
                Some(e) => {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("This folder can't be opened").heading());
                        ui.add_space(4.0);
                        ui.label(RichText::new(e).color(theme::muted(ui)));
                        ui.add_space(12.0);
                        if ui.add(theme::secondary_button(ui.ctx(), "Retry")).clicked() {
                            pane.refresh();
                        }
                    });
                    Vec::new()
                }
                // Nothing inside an archive is a file the Git or size services could read;
                // small images get thumbnails from temp copies.
                None if pane.in_archive() => {
                    let mut none = crate::archive_ui::NoFileServices;
                    match (pane.view, pane.archive.clone()) {
                        (ViewMode::Details, _) => views::details(ui, pane, focused, id, &none),
                        (ViewMode::Grid, Some(view)) => {
                            let mut thumbs = crate::archive_ui::ArchiveThumbs {
                                thumbs: &mut ops.thumbs,
                                archive: &mut ops.archive,
                                view,
                            };
                            let ev = views::grid(
                                ui,
                                pane,
                                focused,
                                id,
                                &mut settings.thumb_size,
                                &mut thumbs,
                            );
                            if pane.grid_group_by != prev_group_by {
                                settings.grid_group_by.set(pane.grid_group_by);
                            }
                            ev
                        }
                        (ViewMode::Grid, None) => {
                            let ev = views::grid(
                                ui,
                                pane,
                                focused,
                                id,
                                &mut settings.thumb_size,
                                &mut none,
                            );
                            if pane.grid_group_by != prev_group_by {
                                settings.grid_group_by.set(pane.grid_group_by);
                            }
                            ev
                        }
                        (ViewMode::Columns, _) => {
                            let mut preview_ctx = crate::columns_view::ColumnsPreviewCtx {
                                text_preview: &mut ops.text_preview,
                                meta: &mut ops.meta,
                            };
                            crate::columns_view::columns(
                                ui,
                                pane,
                                focused,
                                id,
                                &mut none,
                                &mut preview_ctx,
                            )
                        }
                    }
                }
                None => match pane.view {
                    ViewMode::Details => {
                        views::details(ui, pane, focused, id, &ops.grid_provider())
                    }
                    ViewMode::Grid => {
                        let ev = views::grid(
                            ui,
                            pane,
                            focused,
                            id,
                            &mut settings.thumb_size,
                            &mut ops.grid_provider(),
                        );
                        if pane.grid_group_by != prev_group_by {
                            settings.grid_group_by.set(pane.grid_group_by);
                        }
                        ev
                    }
                    ViewMode::Columns => {
                        let (mut thumbs, mut preview_ctx) = ops.columns_providers();
                        crate::columns_view::columns(
                            ui,
                            pane,
                            focused,
                            id,
                            &mut thumbs,
                            &mut preview_ctx,
                        )
                    }
                },
            }
        };
        for ev in events {
            match ev {
                ViewEvent::Focus => self.tab_mut().focus = side,
                ViewEvent::Activate(vis) => {
                    self.tab_mut().focus = side;
                    if let Some(e) = self.pane().entry_at(vis).cloned() {
                        self.open_entry(&e);
                    }
                }
                ViewEvent::Command(c) => {
                    self.tab_mut().focus = side;
                    self.run(c, &ui.ctx().clone());
                }
                ViewEvent::Drop { paths, target, copy } => {
                    crate::actions::transfer(self, paths, target, copy);
                }
            }
        }
    }
}

impl eframe::App for ZxrawApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        crate::testhook::raw_input(self, raw_input);
        crate::paste_key::restore_dropped(raw_input);
        let from_os = !self.testhook.active();
        crate::dnd::external::raw_input(ctx, raw_input, from_os, &mut self.os_drop);
        // Esc during a drag-out cancels the drag (the XDND source reads the keyboard itself);
        // it must not also clear the selection or close a panel here.
        #[cfg(target_os = "linux")]
        if self.drag_out.is_some() {
            raw_input.events.retain(|event| {
                !matches!(event, egui::Event::Key { key: egui::Key::Escape, .. })
            });
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::commands::publish_key_state(
            ctx,
            &self.settings.keybindings,
            self.ops.settings_ui.capture.is_some(),
        );
        crate::pane::publish_typing_filters(
            ctx,
            *self.settings.list_typing == crate::settings::ListTyping::Filter,
        );
        let mut changed = false;
        for t in &mut self.tabs {
            changed |= t.left.poll();
            if let Some(r) = &mut t.right {
                changed |= r.poll();
            }
            t.forget_changed_unknowns();
        }
        changed |= crate::actions::poll(self);
        crate::updater::tick(self);
        crate::layouts::tick(self, ctx);
        crate::instance::tick(self, ctx);
        if !self.pane().is_loading()
            && let Some(photo) = self.launch_photo.take()
            && (!photo.confirm || launch_confirmed(self.pane(), &photo.path))
        {
            crate::viewer_host::open_launched(self, photo.path);
        }
        let busy = self
            .tabs
            .iter()
            .any(|t| t.left.is_busy() || t.right.as_ref().is_some_and(Pane::is_busy));
        if changed || self.ops.thumbs.busy() || busy {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        if self.last_session_save.elapsed() > Duration::from_secs(30) {
            self.save_all();
            self.last_session_save = Instant::now();
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        crate::startup::mark_first_frame();
        let ctx = ui.ctx().clone();
        let dark = match *self.settings.theme {
            ThemeChoice::Dark => true,
            ThemeChoice::Light => false,
            ThemeChoice::System => ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark),
        };
        let look = (dark, *self.settings.accent, self.settings.ui_scale);
        if self.applied_theme != Some(look) {
            theme::apply(&ctx, dark, *self.settings.accent, self.settings.ui_scale);
            self.applied_theme = Some(look);
        }
        if !self.window_size_checked {
            let viewport = ctx.input(|i| i.viewport().clone());
            if self.testhook.active() || viewport.minimized == Some(true) {
                self.window_size_checked = true;
            } else if let (Some(inner), Some(monitor)) = (viewport.inner_rect, viewport.monitor_size) {
                self.window_size_checked = true;
                if let Some(size) = window_size_fix(inner.size(), monitor) {
                    tracing::info!("restored window was {:?}; resizing to {size:?}", inner.size());
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                        ((monitor - size) / 2.0).to_pos2(),
                    ));
                }
            }
        }
        let icon = *self.settings.app_icon;
        if self.applied_icon != icon {
            self.applied_icon = icon;
            crate::app_icon::apply_to_window(&ctx, icon);
            if !self.testhook.active() {
                crate::app_icon::apply_to_shortcuts(icon);
            }
        }

        // Files dragged in from other applications drop into the folder under the pointer
        // (`views::handle_drop`); frames keep coming while they hover so the target lights up.
        if crate::dnd::external::active(&ctx) {
            ctx.request_repaint();
        }

        self.handle_keys(&ctx);
        crate::dragout::tick(self, &ctx);

        if crate::viewer_host::show(self, ui) {
            crate::actions::modals(self, ui);
            // The palette must be drawn here too: an open palette blocks the viewer's keys,
            // so if it were not shown it could never be closed.
            self.palette_ui(&ctx);
            self.toasts_ui(&ctx);
            self.unclaimed_external_drop(&ctx);
            crate::testhook::tick(self, &ctx);
            return;
        }
        let title = format!("{} — ZXraw Explorer", self.pane().path.display());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));

        // The tab strip, toolbar, sidebar and status bar are one continuous chrome surface;
        // the listing and the preview float on it as raised cards.
        egui::Panel::top("tabs")
            .frame(theme::chrome_frame(&ctx, egui::Margin { left: 8, right: 8, top: 6, bottom: 2 }))
            .show_separator_line(false)
            .show(ui, |ui| self.tab_bar(ui));
        egui::Panel::top("toolbar")
            .frame(theme::chrome_frame(&ctx, egui::Margin::symmetric(8, 4)))
            .show_separator_line(false)
            .show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status")
            .frame(theme::chrome_frame(&ctx, egui::Margin { left: 12, right: 12, top: 0, bottom: 4 }))
            .show_separator_line(false)
            .show(ui, |ui| self.status_bar(ui));
        let viewport_w = ctx.content_rect().width();
        let dual_pane = self.tab().right.is_some();
        let budget = compute_panel_budget(
            viewport_w,
            self.show_sidebar,
            self.show_preview,
            dual_pane,
            self.narrow_panel_priority,
        );
        let mut actual_sidebar_w = 0.0_f32;
        if budget.show_sidebar {
            let panel = egui::Panel::left("sidebar")
                .frame(theme::sidebar_frame(&ctx))
                .show_separator_line(false)
                .resizable(true)
                .default_size(budget.sidebar_default)
                .size_range(budget.sidebar_min..=budget.sidebar_max)
                .show(ui, |ui| {
                    theme::clip_to_width(ui, |ui| crate::sidebar::show(self, ui))
                });
            actual_sidebar_w = panel.response.rect.width();
        }
        if budget.show_preview {
            let preview_max = preview_max_with_sidebar(viewport_w, dual_pane, &budget, actual_sidebar_w);
            let preview_default = budget.preview_default.min(preview_max);
            egui::Panel::right("preview")
                .frame(theme::content_side_frame(&ctx))
                .show_separator_line(false)
                .resizable(true)
                .default_size(preview_default)
                .size_range(budget.preview_min..=preview_max)
                .show(ui, |ui| {
                    theme::card(ui, false, |ui| {
                        theme::clip_to_width(ui, |ui| crate::actions::preview_panel(self, ui))
                    })
                });
        }
        egui::CentralPanel::default().frame(theme::content_frame(&ctx)).show(ui, |ui| {
            if self.tab().right.is_some() {
                let gap = 8.0;
                let w = ui.available_width();
                let h = ui.available_height();
                let half_w = ((w - gap) * 0.5).max(1.0);
                let focus = self.tab().focus;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(egui::vec2(half_w, h), Layout::top_down(Align::Min), |ui| {
                        ui.set_min_size(egui::vec2(half_w, h));
                        theme::card(ui, focus == Side::Left, |ui| {
                            theme::clip_to_width(ui, |ui| self.pane_ui(ui, Side::Left))
                        });
                    });
                    ui.allocate_ui_with_layout(egui::vec2(half_w, h), Layout::top_down(Align::Min), |ui| {
                        ui.set_min_size(egui::vec2(half_w, h));
                        theme::card(ui, focus == Side::Right, |ui| {
                            theme::clip_to_width(ui, |ui| self.pane_ui(ui, Side::Right))
                        });
                    });
                });
            } else {
                theme::card(ui, false, |ui| {
                    theme::clip_to_width(ui, |ui| self.pane_ui(ui, Side::Left))
                });
            }
        });

        crate::layouts::show(self, &ctx);
        crate::quicklook::QuickLook::show(self, &ctx);
        crate::actions::modals(self, ui);
        crate::notices::show(self, &ctx);
        self.palette_ui(&ctx);
        self.toasts_ui(&ctx);
        self.unclaimed_external_drop(&ctx);
        crate::testhook::tick(self, &ctx);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.save_all();
    }

    fn on_exit(&mut self) {
        crate::instance::close(self);
        self.save_all();
        crate::actions::shutdown(self);
    }
}

impl ZxrawApp {
    /// Files from another application dropped where no file list took them (the viewer, the
    /// toolbar, a dialog) go into the focused pane's folder.
    /// Also reports links that any drop this frame refused.
    fn unclaimed_external_drop(&mut self, ctx: &egui::Context) {
        let mut refused = crate::dnd::take_refused(ctx);
        let fallback = self.pane().path.clone();
        self.os_drop.frame(ctx, &fallback);
        if let Some((drop, target)) = crate::dnd::external::take_claimed(ctx) {
            self.virtual_drop(&drop, target);
        }
        let drop = crate::dnd::external::take(ctx).filter(|d| !d.refused_to_source());
        if let Some(drop) = drop.as_ref().filter(|d| d.virtual_files.is_some()) {
            self.virtual_drop(drop, fallback);
            return;
        }
        let mut transfer = None;
        if let Some(drop) = drop {
            let target = self.pane().path.clone();
            let (paths, links) = crate::dnd::drop_sources(&drop.paths, &target);
            refused += links;
            transfer = Some((drop, target, paths));
        }
        if refused > 0 {
            self.toast_err(crate::dnd::refused_message(refused));
        }
        let Some((drop, target, paths)) = transfer else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let (ctrl, shift) = drop.keys(ctx);
        let copy = crate::dnd::drop_is_copy(&paths, &target, ctrl, shift);
        crate::actions::transfer(self, paths, target, copy);
    }

    /// Copies dropped virtual files (items of a zip folder) into `target`.
    fn virtual_drop(&mut self, drop: &crate::dnd::external::External, target: PathBuf) {
        let Some(files) = &drop.virtual_files else {
            return;
        };
        if let Some(source) = files.take_source() {
            crate::virtual_copy::start(self, source, target, Some(files.count));
        }
    }

    fn palette_ui(&mut self, ctx: &egui::Context) {
        if let Some(mut pal) = self.palette.take() {
            let mut jumps = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut push_jump = |label: String, path: PathBuf, icon: Icon| {
                if seen.insert(path.clone()) {
                    jumps.push(crate::palette::JumpTarget { label, path, icon });
                }
            };
            push_jump("Home".into(), Self::home(), Icon::Home);
            for pin in &self.settings.pins {
                if !pin.file {
                    let label = pin.label.clone().unwrap_or_else(|| {
                        pin.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| pin.path.display().to_string())
                    });
                    push_jump(label, pin.path.clone(), Icon::Pin);
                }
            }
            for net in &self.settings.network_locations {
                let label = net
                    .name
                    .clone()
                    .unwrap_or_else(|| net.path.display().to_string());
                push_jump(label, net.path.clone(), Icon::Network);
            }
            for tab in &self.tabs {
                push_jump(tab.left.title(), tab.left.path.clone(), Icon::Folder);
                if let Some(r) = &tab.right {
                    push_jump(r.title(), r.path.clone(), Icon::Folder);
                }
            }
            match pal.show(ctx, &self.settings.keybindings, &jumps) {
                Some(crate::palette::PaletteAction::Command(cmd)) => self.run(cmd, ctx),
                Some(crate::palette::PaletteAction::Navigate(path)) => self.navigate(path),
                None if pal.open => self.palette = Some(pal),
                None => {}
            }
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|t| t.until > Instant::now());
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -36.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for t in self.toasts.iter().rev().take(5) {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_max_width(420.0);
                        let col = if t.error { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                        ui.label(RichText::new(&t.text).color(col));
                    });
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

/// Which side panel keeps priority when the window is too narrow for both alongside the
/// central file listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NarrowPanelPriority {
    Sidebar,
    Preview,
}

/// Responsive panel visibility and width caps derived from the current viewport width.
/// Never mutates the user's saved `show_sidebar` / `show_preview` preferences.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PanelBudget {
    pub show_sidebar: bool,
    pub sidebar_default: f32,
    pub sidebar_min: f32,
    pub sidebar_max: f32,
    pub show_preview: bool,
    pub preview_default: f32,
    pub preview_min: f32,
    pub preview_max: f32,
    pub sidebar_deferred: bool,
    pub preview_deferred: bool,
}

const SIDEBAR_MIN_WIDTH: f32 = 140.0;
const SIDEBAR_DEFAULT_WIDTH: f32 = 210.0;
const SIDEBAR_MAX_WIDTH: f32 = 420.0;
const PREVIEW_MIN_DESKTOP: f32 = 220.0;
const PREVIEW_MIN_NARROW: f32 = 200.0;
const PREVIEW_DEFAULT_WIDTH: f32 = 340.0;
const PREVIEW_MAX_WIDTH: f32 = 900.0;
const MIN_CENTER_SINGLE: f32 = 300.0;
const MIN_CENTER_DUAL: f32 = 420.0;

fn floor_grid_4(v: f32) -> f32 {
    (v / 4.0).floor() * 4.0
}

pub(crate) fn compute_panel_budget(
    viewport_w: f32,
    want_sidebar: bool,
    want_preview: bool,
    dual_pane: bool,
    priority: NarrowPanelPriority,
) -> PanelBudget {
    let min_center = if dual_pane {
        MIN_CENTER_DUAL
    } else {
        MIN_CENTER_SINGLE
    };
    let sidebar_min = SIDEBAR_MIN_WIDTH;
    let preview_min = if viewport_w < 960.0 {
        PREVIEW_MIN_NARROW
    } else {
        PREVIEW_MIN_DESKTOP
    };

    // Threshold where both sidebar + central listing + preview fit cleanly without overlap.
    let both_min_w = if dual_pane { 820.0 } else { 720.0 };
    let mut show_sidebar = want_sidebar;
    let mut show_preview = want_preview;
    let mut sidebar_deferred = false;
    let mut preview_deferred = false;

    if show_sidebar && show_preview && viewport_w < both_min_w {
        match priority {
            NarrowPanelPriority::Sidebar => {
                show_preview = false;
                preview_deferred = true;
            }
            NarrowPanelPriority::Preview => {
                show_sidebar = false;
                sidebar_deferred = true;
            }
        }
    }
    if show_sidebar && viewport_w < min_center + sidebar_min {
        show_sidebar = false;
        sidebar_deferred = true;
    }
    if show_preview && viewport_w < min_center + preview_min {
        show_preview = false;
        preview_deferred = true;
    }

    let sidebar_max = if viewport_w >= 1100.0 {
        SIDEBAR_MAX_WIDTH
            .min((viewport_w - min_center - if show_preview { preview_min } else { 0.0 }).max(sidebar_min))
    } else if show_preview {
        floor_grid_4(viewport_w * 0.23).clamp(sidebar_min, SIDEBAR_DEFAULT_WIDTH)
    } else {
        floor_grid_4(viewport_w * 0.28).clamp(sidebar_min, SIDEBAR_DEFAULT_WIDTH)
    };
    let sidebar_default = SIDEBAR_DEFAULT_WIDTH.min(sidebar_max);

    let reserved_sidebar = if show_sidebar { sidebar_max } else { 0.0 };
    let preview_max = if viewport_w >= 1100.0 {
        PREVIEW_MAX_WIDTH.min((viewport_w - min_center - reserved_sidebar).max(preview_min))
    } else if show_sidebar {
        let cap_by_center = (viewport_w - min_center - reserved_sidebar).max(preview_min);
        floor_grid_4((viewport_w * 0.34).min(cap_by_center)).clamp(preview_min, PREVIEW_DEFAULT_WIDTH)
    } else {
        let cap_by_center = (viewport_w - min_center).max(preview_min);
        floor_grid_4((viewport_w * 0.40).min(cap_by_center)).clamp(preview_min, PREVIEW_DEFAULT_WIDTH)
    };
    let preview_default = PREVIEW_DEFAULT_WIDTH.min(preview_max);

    PanelBudget {
        show_sidebar,
        sidebar_default,
        sidebar_min,
        sidebar_max,
        show_preview,
        preview_default,
        preview_min,
        preview_max,
        sidebar_deferred,
        preview_deferred,
    }
}

pub(crate) fn preview_max_with_sidebar(
    viewport_w: f32,
    dual_pane: bool,
    budget: &PanelBudget,
    actual_sidebar_w: f32,
) -> f32 {
    let min_center = if dual_pane {
        MIN_CENTER_DUAL
    } else {
        MIN_CENTER_SINGLE
    };
    let remaining = (viewport_w - min_center - actual_sidebar_w).max(budget.preview_min);
    budget.preview_max.min(remaining).max(budget.preview_min)
}

/// Top toolbar filter presentation for the current viewport width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ToolbarFilterLayout {
    /// Collapsed to a single search icon button on narrow windows when idle.
    CollapsedButton,
    /// Inline filter text field with computed width and trailing gap.
    Inline { width: f32, gap: f32 },
}

pub(crate) fn toolbar_filter_layout(
    viewport_w: f32,
    preview_left: Option<f32>,
    avail_right: f32,
    avail_w: f32,
    filter_active: bool,
) -> ToolbarFilterLayout {
    if viewport_w < 740.0 {
        if !filter_active {
            return ToolbarFilterLayout::CollapsedButton;
        }
        let max_w = (avail_w - 116.0).clamp(88.0, 128.0);
        return ToolbarFilterLayout::Inline {
            width: max_w,
            gap: 6.0,
        };
    }
    if viewport_w < 960.0 {
        let max_w = (avail_w - 180.0).clamp(108.0, 160.0);
        return ToolbarFilterLayout::Inline {
            width: max_w,
            gap: 6.0,
        };
    }
    let max_desktop = (avail_w - 220.0).max(120.0);
    let width = match preview_left {
        Some(left) => (avail_right - left).clamp(120.0, max_desktop),
        None => 208.0_f32.min(max_desktop),
    };
    ToolbarFilterLayout::Inline { width, gap: 8.0 }
}

/// Commands that stay active while a text field has keyboard focus. Everything else
/// (ratings, delete, copy/paste of files, selection) would act on the file list behind the
/// field the user is typing in.
/// Keys that move the file cursor.
/// A photo from the command line waiting for its folder to load.
struct LaunchPhoto {
    path: PathBuf,
    /// Open it only if the listing confirms a file is there (see `ZxrawApp::launch_photo`).
    confirm: bool,
}

/// Did the listing confirm `photo` as a file? After a network file path is listed, the
/// pane shows its folder with the file at the cursor (see `Pane::open_file_location`).
fn launch_confirmed(pane: &Pane, photo: &Path) -> bool {
    pane.cursor_entry().is_some_and(|e| {
        e.kind == forge_core::EntryKind::File && forge_core::paths::paths_equal(&e.path, photo)
    })
}

fn is_navigation_key(key: Key) -> bool {
    matches!(
        key,
        Key::ArrowUp
            | Key::ArrowDown
            | Key::ArrowLeft
            | Key::ArrowRight
            | Key::PageUp
            | Key::PageDown
            | Key::Home
            | Key::End
    )
}

/// A shortcut a focused button handles itself: Tab and Shift+Tab move focus, Enter and Space
/// press the button.
fn is_widget_key(sc: &egui::KeyboardShortcut) -> bool {
    let plain = sc.modifiers.is_none() || sc.modifiers == egui::Modifiers::SHIFT;
    plain && matches!(sc.logical_key, Key::Tab | Key::Enter | Key::Space)
}

fn allowed_while_typing(c: Cmd) -> bool {
    matches!(
        c,
        Cmd::CommandPalette
            | Cmd::NewTab
            | Cmd::CloseTab
            | Cmd::NextTab
            | Cmd::PrevTab
            | Cmd::Refresh
            | Cmd::FocusAddress
            | Cmd::FocusFilter
            | Cmd::Search
            | Cmd::Settings
            | Cmd::ShowJobs
            | Cmd::ToggleDualPane
            | Cmd::TogglePreview
            | Cmd::ZoomIn
            | Cmd::ZoomOut
            | Cmd::ZoomReset
    )
}

/// When `ListTyping::Filter` is active, plain `Space` belongs to typing into the filter box
/// rather than triggering `Cmd::QuickLook`.
fn should_skip_quicklook_space(
    c: Cmd,
    sc: &egui::KeyboardShortcut,
    typing_filters: bool,
) -> bool {
    c == Cmd::QuickLook
        && typing_filters
        && sc.modifiers.is_none()
        && sc.logical_key == Key::Space
}

/// Removes one `Event::Text(" ")` from `input.events` after `Cmd::QuickLook` consumes plain
/// `Space`, so type-to-filter or type-ahead cannot also consume it on the same frame.
fn strip_one_space_text(i: &mut egui::InputState) {
    let mut stripped = false;
    i.events.retain(|e| match e {
        egui::Event::Text(t) if !stripped && t == " " => {
            stripped = true;
            false
        }
        _ => true,
    });
}

/// Like `InputState::consume_shortcut`, but Shift/Alt must match exactly: egui's logical
/// matching would let Shift+F6 (move) trigger F6 (copy), or Shift+Delete trigger Delete.
/// Keys that need Shift on common layouts (`+`) keep logical matching.
fn consume_exact(i: &mut egui::InputState, sc: &egui::KeyboardShortcut) -> bool {
    if matches!(sc.logical_key, Key::Plus | Key::Equals | Key::Minus) {
        return i.consume_shortcut(sc);
    }
    let mut hit = false;
    i.events.retain(|e| match e {
        egui::Event::Key { key, pressed: true, modifiers, .. }
            if !hit && *key == sc.logical_key && modifiers.matches_exact(sc.modifiers) =>
        {
            hit = true;
            false
        }
        _ => true,
    });
    hit
}

#[cfg(test)]
mod key_tests {
    use super::*;

    fn press(key: Key, modifiers: egui::Modifiers) -> egui::InputState {
        let mut i = egui::InputState::default();
        i.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        i.modifiers = modifiers;
        i
    }

    #[test]
    fn shift_variants_do_not_trigger_plain_shortcuts() {
        let copy = Cmd::CopyToOtherPane.shortcut().unwrap();
        let mv = Cmd::MoveToOtherPane.shortcut().unwrap();
        let mut i = press(Key::F6, egui::Modifiers::SHIFT);
        assert!(!consume_exact(&mut i, &copy));
        assert!(consume_exact(&mut i, &mv));

        let recycle = Cmd::Recycle.shortcut().unwrap();
        let perm = Cmd::DeletePermanently.shortcut().unwrap();
        let mut i = press(Key::Delete, egui::Modifiers::SHIFT);
        assert!(!consume_exact(&mut i, &recycle));
        assert!(consume_exact(&mut i, &perm));

        let reject = Cmd::MarkReject.shortcut().unwrap();
        let mut i = press(Key::Delete, egui::Modifiers::COMMAND);
        assert!(!consume_exact(&mut i, &recycle));
        assert!(consume_exact(&mut i, &reject));
    }

    #[test]
    fn file_commands_are_blocked_while_typing() {
        for c in [Cmd::Rate1, Cmd::Recycle, Cmd::DeletePermanently, Cmd::Copy, Cmd::Paste, Cmd::SelectAll, Cmd::MarkReject, Cmd::Undo, Cmd::Rename] {
            assert!(!allowed_while_typing(c), "{c:?} must not fire while typing");
        }
        assert!(allowed_while_typing(Cmd::CommandPalette));
    }

    #[test]
    fn quicklook_space_is_skipped_in_filter_typing_and_strips_text_event() {
        let ql = Cmd::QuickLook.shortcut().unwrap();
        assert!(should_skip_quicklook_space(Cmd::QuickLook, &ql, true));
        assert!(!should_skip_quicklook_space(Cmd::QuickLook, &ql, false));
        let custom = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, Key::Space);
        assert!(!should_skip_quicklook_space(Cmd::QuickLook, &custom, true));

        let mut i = press(Key::Space, egui::Modifiers::NONE);
        i.events.push(egui::Event::Text(" ".into()));
        assert!(consume_exact(&mut i, &ql));
        strip_one_space_text(&mut i);
        assert!(i.events.is_empty(), "space text event should be stripped");
    }

    #[test]
    fn shortcuts_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for c in Cmd::ALL {
            if let Some(sc) = c.shortcut() {
                assert!(seen.insert((sc.logical_key, sc.modifiers.shift, sc.modifiers.alt, sc.modifiers.command)), "duplicate shortcut for {c:?}");
            }
        }
    }
}

#[cfg(test)]
mod selection_summary_tests {
    use super::*;
    use forge_core::listing::SortSpec;
    use forge_core::model::{EntryKind, FileEntry};

    fn file(dir: &Path, name: &str, size: u64) -> FileEntry {
        FileEntry {
            path: dir.join(name),
            name: name.into(),
            kind: EntryKind::File,
            size,
            modified: None,
            created: None,
            hidden: false,
            readonly: false,
            system: false,
            online_only: false,
            ext: "txt".into(),
        }
    }

    fn pane(names: &[(&str, u64)]) -> Pane {
        let dir = Path::new(r"C:\fixture");
        let mut p = Pane::new(dir.to_path_buf(), SortSpec::default(), ViewMode::Details);
        p.entries = names.iter().map(|(n, s)| file(dir, n, *s)).collect();
        p.load = LoadState::Ready { errors: 0 };
        p.rebuild_visible();
        p
    }

    #[test]
    fn counts_only_selected_entries_that_are_still_listed() {
        let mut p = pane(&[("a.txt", 10), ("b.txt", 20)]);
        p.selected.insert(p.path.join("a.txt"));
        p.selected.insert(p.path.join("gone.txt"));
        let mut summary = SelectionSummary::default();
        assert_eq!(summary.get(&p), (1, 10));
    }

    #[test]
    fn follows_selection_changes_of_the_same_length_and_listing_changes() {
        let mut p = pane(&[("a.txt", 10), ("b.txt", 20)]);
        let mut summary = SelectionSummary::default();
        p.selected.insert(p.path.join("a.txt"));
        assert_eq!(summary.get(&p), (1, 10));
        // Another single file: same selection length, different content.
        p.selected.clear();
        p.selected.insert(p.path.join("b.txt"));
        assert_eq!(summary.get(&p), (1, 20));
        // The selected file disappears from the listing.
        p.entries.retain(|e| e.name != "b.txt");
        p.rebuild_visible();
        assert_eq!(summary.get(&p), (0, 0));
    }

    #[test]
    fn a_same_size_swap_of_a_large_selection_is_noticed() {
        let names: Vec<(String, u64)> = (0..600).map(|i| (format!("f{i:03}.txt"), i)).collect();
        let refs: Vec<(&str, u64)> = names.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        let mut p = pane(&refs);
        let mut summary = SelectionSummary::default();
        p.selected.replace((0..300).map(|i| p.path.join(format!("f{i:03}.txt"))).collect());
        let first = summary.get(&p);
        p.selected.replace((300..600).map(|i| p.path.join(format!("f{i:03}.txt"))).collect());
        let second = summary.get(&p);
        assert_eq!(first, (300, (0..300).sum()));
        assert_eq!(second, (300, (300..600).sum()));
    }

    #[test]
    fn a_swap_past_the_first_64_of_a_large_selection_is_noticed() {
        let names: Vec<(String, u64)> = (0..300).map(|i| (format!("f{i:03}.txt"), i)).collect();
        let refs: Vec<(&str, u64)> = names.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        let mut p = pane(&refs);
        let mut summary = SelectionSummary::default();
        p.selected.replace((0..200).map(|i| p.path.join(format!("f{i:03}.txt"))).collect());
        assert_eq!(summary.get(&p), (200, (0..200).sum()));
        // Swap a selected file the set iterates past the first 64 for an unselected one.
        let victim = p.selected.iter().nth(64).cloned().unwrap();
        let victim_size = p.entries.iter().find(|e| e.path == victim).unwrap().size;
        p.selected.remove(&victim);
        p.selected.insert(p.path.join("f250.txt"));
        assert_eq!(summary.get(&p), (200, (0..200).sum::<u64>() - victim_size + 250));
    }

    #[test]
    fn collects_selected_video_and_audio_files_for_the_duration_total() {
        let mut p = pane(&[("a.txt", 10), ("clip.mp4", 20), ("song.mp3", 30)]);
        for e in &mut p.entries {
            e.ext = e.name.rsplit('.').next().unwrap().into();
        }
        p.rebuild_visible();
        let mut summary = SelectionSummary::default();
        p.selected.insert(p.path.join("a.txt"));
        p.selected.insert(p.path.join("clip.mp4"));
        p.selected.insert(p.path.join("song.mp3"));
        assert_eq!(summary.get(&p), (3, 60));
        let names: Vec<_> = summary.media.iter().map(|(path, _)| path.file_name().unwrap()).collect();
        assert_eq!(names, ["clip.mp4", "song.mp3"]);
        p.selected.remove(&p.path.join("clip.mp4"));
        summary.get(&p);
        assert_eq!(summary.media.len(), 1);
    }

    #[test]
    fn sorting_in_place_keeps_sizes_attached_to_their_files() {
        let mut p = pane(&[("a.txt", 10), ("b.txt", 20), ("c.txt", 30)]);
        let mut summary = SelectionSummary::default();
        p.selected.insert(p.path.join("c.txt"));
        assert_eq!(summary.get(&p), (1, 30));
        p.entries.reverse();
        p.rebuild_visible();
        p.selected.insert(p.path.join("a.txt"));
        assert_eq!(summary.get(&p), (2, 40));
    }

    #[test]
    fn a_selected_folder_adds_its_measured_total_and_says_so_while_it_is_measured() {
        let mut p = pane(&[("a.txt", 10)]);
        let folder = p.path.join("photos");
        p.entries.push(FileEntry {
            kind: EntryKind::Dir,
            ..file(&p.path, "photos", 5000)
        });
        p.rebuild_visible();
        let sizes = crate::folder_sizes::FolderSizes::new(egui::Context::default());
        let mut summary = SelectionSummary::default();

        p.selected.insert(p.path.join("a.txt"));
        assert_eq!(summary.get(&p), (1, 10));
        assert!(!summary.measuring(&sizes), "no folder selected, nothing to measure");

        p.selected.insert(folder.clone());
        assert_eq!(summary.get(&p), (2, 5010));
        assert!(summary.measuring(&sizes), "a folder with no total yet is being measured");
        assert_eq!(
            selection_size_text(5010, summary.measuring(&sizes)),
            format!("{} so far…", format_size(5010))
        );
    }

    #[test]
    fn a_selection_past_the_check_cap_says_so_far_even_when_the_checked_folders_are_done() {
        let mut sizes = crate::folder_sizes::FolderSizes::new(egui::Context::default());
        // Off: every folder reads as settled, so only the cap can make it "so far".
        sizes.configure(false, false);
        let mut summary = SelectionSummary::default();
        summary.folders = (0..MEASURING_CHECK_CAP)
            .map(|i| PathBuf::from(format!(r"C:\x\{i}")))
            .collect();
        assert!(!summary.measuring(&sizes));
        summary.folders.push(PathBuf::from(r"C:\x\last"));
        assert!(summary.measuring(&sizes), "unchecked folders may still be measuring");
    }

    #[test]
    fn selection_size_says_so_far_only_while_measuring() {
        assert_eq!(selection_size_text(1500, false), format_size(1500));
        assert_eq!(selection_size_text(1500, true), format!("{} so far…", format_size(1500)));
        assert!(selection_size_text(u64::MAX, false).ends_with('+'));
    }

    #[test]
    fn a_launch_photo_opens_only_when_the_listing_shows_a_file_there() {
        let mut p = pane(&[("x.jpg", 10)]);
        let photo = p.path.join("x.jpg");
        // No cursor yet: nothing confirmed.
        assert!(!launch_confirmed(&p, &photo));
        p.cursor = Some(0);
        assert!(launch_confirmed(&p, &photo));
        // A folder named like a photo is not a file.
        p.entries[0].kind = EntryKind::Dir;
        assert!(!launch_confirmed(&p, &photo));
        // The pane is inside the folder `x.jpg` (the guess was wrong): nothing to open.
        let inside = pane(&[("a.jpg", 10)]);
        assert!(!launch_confirmed(&inside, Path::new(r"C:\fixture")));
    }
}

/// The window size to switch to when the size restored from the last session is too small to
/// use (it can come back tiny after closing while minimised, or after a DPI change), or `None`
/// to keep it. The default is 1360x840, shrunk to fit 90% of the monitor.
fn window_size_fix(inner: egui::Vec2, monitor: egui::Vec2) -> Option<egui::Vec2> {
    let fit = (monitor * 0.9).min(egui::vec2(1360.0, 840.0));
    let usable = egui::vec2(900.0, 560.0).min(fit);
    (inner.x < usable.x || inner.y < usable.y).then_some(fit)
}

#[cfg(test)]
mod window_size_tests {
    use super::window_size_fix;
    use egui::vec2;

    #[test]
    fn tiny_restored_windows_are_enlarged_to_fit_the_monitor() {
        let monitor = vec2(1920.0, 1080.0);
        assert_eq!(window_size_fix(vec2(320.0, 200.0), monitor), Some(vec2(1360.0, 840.0)));
        assert_eq!(window_size_fix(vec2(1200.0, 400.0), monitor), Some(vec2(1360.0, 840.0)));
        assert_eq!(window_size_fix(vec2(1000.0, 700.0), monitor), None);
        // A small screen gets a window that fits it, and is not "fixed" again every launch.
        let small = vec2(1024.0, 600.0);
        let fixed = window_size_fix(vec2(300.0, 200.0), small).unwrap();
        assert_eq!(fixed, vec2(921.6, 540.0));
        assert_eq!(window_size_fix(fixed, small), None);
    }
}

#[cfg(test)]
mod tab_session_tests {
    use super::*;
    use forge_core::listing::SortSpec;

    fn open(json: &str) -> Tab {
        let t: TabSession = serde_json::from_str(json).unwrap();
        Tab::from_session(&t, |path, view| Pane::new(path.clone(), SortSpec::default(), view))
    }

    #[test]
    fn unknown_tab_values_survive_session_saves_until_the_user_changes_them() {
        let mut tab = open(
            r#"{"left": "C:/Shoots", "right": "C:/Picks", "view": "Filmstrip",
                "sort": {"key": "Colour"}, "right_view": "Timeline", "zoom": 2,
                "expanded": ["C:/Shoots/2024"]}"#,
        );
        assert_eq!(tab.left.view, ViewMode::Details);
        // Frames pass and the autosave runs twice: nothing changed, so nothing is lost.
        for _ in 0..2 {
            tab.forget_changed_unknowns();
            let saved = serde_json::to_value(tab.session()).unwrap();
            assert_eq!(saved["view"], "Filmstrip");
            assert_eq!(saved["sort"]["key"], "Colour");
            assert_eq!(saved["right_view"], "Timeline");
            assert_eq!(saved["zoom"], 2);
        }
        // The user switches to the grid and back: their choice is saved, the rest stays.
        tab.left.view = ViewMode::Grid;
        tab.forget_changed_unknowns();
        tab.left.view = ViewMode::Details;
        tab.forget_changed_unknowns();
        // A change saved before the next frame (on exit) is saved as well.
        tab.right.as_mut().unwrap().view = ViewMode::Grid;
        let saved = serde_json::to_value(tab.session()).unwrap();
        assert_eq!(saved["view"], "Details");
        assert_eq!(saved["right_view"], "Grid");
        assert_eq!(saved["expanded"][0], "C:/Shoots/2024");
        assert_eq!(saved["sort"]["key"], "Colour");
        assert_eq!(saved["zoom"], 2);
    }

    #[test]
    fn a_tab_with_only_known_values_keeps_nothing() {
        let tab = open(r#"{"left": "C:/Shoots", "view": "Grid"}"#);
        assert!(tab.stored.is_none());
    }
}

#[cfg(test)]
mod responsive_layout_tests {
    use super::*;

    #[test]
    fn panel_budget_preserves_desktop_ranges_and_center_minimum() {
        let b = compute_panel_budget(1360.0, true, true, false, NarrowPanelPriority::Sidebar);
        assert!(b.show_sidebar && b.show_preview);
        assert!(!b.sidebar_deferred && !b.preview_deferred);
        assert_eq!(b.sidebar_default, 210.0);
        assert_eq!(b.sidebar_max, 420.0);
        assert_eq!(b.preview_default, 340.0);
        assert!(b.preview_max >= 600.0);
        let pmax = preview_max_with_sidebar(1360.0, false, &b, 210.0);
        assert!(1360.0 - 210.0 - pmax >= MIN_CENTER_SINGLE);
    }

    #[test]
    fn panel_budget_at_900_and_760_shrinks_side_panels_so_center_never_crushes() {
        for vw in [900.0, 780.0, 760.0] {
            let b = compute_panel_budget(vw, true, true, false, NarrowPanelPriority::Sidebar);
            assert!(b.show_sidebar && b.show_preview, "both fit at {vw}");
            assert!(!b.sidebar_deferred && !b.preview_deferred);
            let pmax = preview_max_with_sidebar(vw, false, &b, b.sidebar_max);
            let center = vw - b.sidebar_max - pmax;
            assert!(
                center >= MIN_CENTER_SINGLE,
                "at {vw}px center {center} < {MIN_CENTER_SINGLE} (sidebar={}, preview={})",
                b.sidebar_max,
                pmax
            );
        }
    }

    #[test]
    fn panel_budget_at_640_defers_non_priority_panel_without_losing_user_intent() {
        let sb_prio = compute_panel_budget(640.0, true, true, false, NarrowPanelPriority::Sidebar);
        assert!(sb_prio.show_sidebar);
        assert!(!sb_prio.show_preview);
        assert!(sb_prio.preview_deferred);
        assert!(!sb_prio.sidebar_deferred);
        assert!(640.0 - sb_prio.sidebar_max >= MIN_CENTER_SINGLE);

        let pv_prio = compute_panel_budget(640.0, true, true, false, NarrowPanelPriority::Preview);
        assert!(!pv_prio.show_sidebar);
        assert!(pv_prio.show_preview);
        assert!(pv_prio.sidebar_deferred);
        assert!(!pv_prio.preview_deferred);
        assert!(640.0 - pv_prio.preview_max >= MIN_CENTER_SINGLE);
    }

    #[test]
    fn panel_budget_dual_pane_reserves_wider_center() {
        let b = compute_panel_budget(780.0, true, true, true, NarrowPanelPriority::Sidebar);
        assert!(b.show_sidebar);
        assert!(!b.show_preview);
        assert!(b.preview_deferred);
        assert!(780.0 - b.sidebar_max >= MIN_CENTER_DUAL);
    }

    #[test]
    fn toolbar_filter_collapses_when_narrow_and_idle() {
        assert_eq!(
            toolbar_filter_layout(640.0, None, 380.0, 240.0, false),
            ToolbarFilterLayout::CollapsedButton
        );
        match toolbar_filter_layout(640.0, None, 380.0, 240.0, true) {
            ToolbarFilterLayout::Inline { width, .. } => {
                assert!((88.0..=128.0).contains(&width));
            }
            other => panic!("expected compact inline filter when active, got {other:?}"),
        }
        match toolbar_filter_layout(780.0, None, 520.0, 384.0, false) {
            ToolbarFilterLayout::Inline { width, .. } => {
                assert!((108.0..=160.0).contains(&width));
            }
            other => panic!("expected inline filter at 780px, got {other:?}"),
        }
        match toolbar_filter_layout(1360.0, None, 1100.0, 964.0, false) {
            ToolbarFilterLayout::Inline { width, gap } => {
                assert_eq!(width, 208.0);
                assert_eq!(gap, 8.0);
            }
            other => panic!("expected desktop inline filter at 1360px, got {other:?}"),
        }
    }
}
