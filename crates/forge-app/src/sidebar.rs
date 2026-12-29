//! Navigation sidebar: quick access (known folders and pins), collections, network
//! locations, drives.

pub mod network;
mod pins;
#[path = "trash_ui.rs"]
pub mod trash_ui;
pub mod unmount_busy;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use egui::{RichText, Sense, Ui};
use parking_lot::Mutex;

use crate::app::ZxrawApp;
use crate::modal::{Modal, Prompt, PromptKind};
use crate::settings::Pin;
use crate::theme;
use crate::views::DragPaths;
use forge_core::model::EntryKind;
use forge_core::netpath::is_network_path;
use forge_core::paths::paths_equal;

use pins::{PinDrag, PinStatus, PinWatch, add_pins, move_pin, remove_pin, set_label};

#[derive(Clone, Debug)]
pub struct Drive {
    pub root: PathBuf,
    pub label: String,
    pub kind: &'static str,
    pub total: u64,
    /// Bytes free for the current user (GetDiskFreeSpaceExW's "available to caller", which is
    /// what Explorer shows and what can actually be written; quotas can make it less than the
    /// volume's free space).
    pub free: u64,
    pub available: bool,
    /// The share a mapped network drive points at, from Windows' table of connections
    /// (looked up on the drives thread), or the GVFS URI on Linux.
    pub remote: Option<PathBuf>,
    /// Underlying block device or source (`/dev/sdb1`, `//nas/share`), when known.
    pub device: Option<String>,
    /// GVFS mount URI (`smb://...`, `sftp://...`, `mtp://...`), when mounted via GVFS.
    pub mount_uri: Option<String>,
    /// True when the mount can be unmounted from the sidebar.
    pub can_unmount: bool,
    /// True when the drive supports safe eject / power-off.
    pub can_eject: bool,
    /// False for present-but-unmounted removable volumes (click to mount on Linux).
    pub mounted: bool,
}

/// Result of an async drive mount or unmount/eject action.
pub(crate) enum DriveOpResult {
    Unmounted {
        drive: Drive,
        label: String,
        eject: bool,
        blockers: Vec<forge_win::drives::MountBlocker>,
        tried_graceful_close: bool,
        result: Result<forge_win::drives::UnmountOutcome, String>,
    },
    BlockersRefreshed {
        root: PathBuf,
        blockers: Vec<forge_win::drives::MountBlocker>,
    },
    Mounted {
        root: PathBuf,
        label: String,
        result: Result<PathBuf, String>,
    },
}

pub struct SidebarState {
    pub drives: Arc<Mutex<Vec<Drive>>>,
    pub known: Vec<(String, PathBuf)>,
    pub cards: CardWatch,
    /// Existence checks for Quick access pins.
    pub pins: PinWatch,
    /// Saved network locations: status checks, the add dialog, "Connect…".
    pub network: network::NetworkState,
    /// Linux Trash browser & live sidebar badge summary.
    pub trash: trash_ui::TrashState,
    /// Linux XDG "Open with…" picker modal.
    pub open_with: Option<crate::shell_actions::OpenWithDialog>,
    /// Modal shown when unmounting/ejecting fails because the drive is in use.
    pub unmount_busy: Option<unmount_busy::UnmountBusyDialog>,
    /// Wake the background drives poller immediately after a mount or unmount.
    drives_wake: Sender<()>,
    /// Results of async mount / unmount / eject actions.
    drive_ops_tx: Sender<DriveOpResult>,
    drive_ops_rx: Receiver<DriveOpResult>,
    /// Roots currently being mounted or unmounted (to prevent double clicks).
    busy_drives: HashSet<PathBuf>,
}

/// Watches removable drives for inserted cards and decides which ones get an import prompt.
/// The suppression rules live here as plain bookkeeping so they can be tested without the OS;
/// the DCIM/PRIVATE check itself runs on a worker thread (see [`CardWatch::tick`]).
pub struct CardWatch {
    /// Removable roots seen on the previous observation.
    present: HashSet<PathBuf>,
    /// Roots the user dismissed ("Not now" or imported). Cleared when the card is removed.
    dismissed: HashSet<PathBuf>,
    /// Cards whose camera-folder check is running.
    pending: HashMap<PathBuf, (Drive, u64)>,
    next_generation: u64,
    results_tx: Sender<(PathBuf, u64, bool)>,
    results_rx: Receiver<(PathBuf, u64, bool)>,
    /// Cards that have a camera folder and are waiting for an answer.
    pub prompts: Vec<Drive>,
}

impl Default for CardWatch {
    fn default() -> Self {
        let (results_tx, results_rx) = mpsc::channel();
        Self {
            present: HashSet::new(),
            dismissed: HashSet::new(),
            pending: HashMap::new(),
            next_generation: 0,
            results_tx,
            results_rx,
            prompts: Vec::new(),
        }
    }
}

impl CardWatch {
    /// Feed the current removable, available drives. Returns the cards that just arrived and
    /// need a camera-folder check. Removal forgets the card, so re-inserting it prompts again.
    fn observe(&mut self, cards: &[Drive]) -> Vec<Drive> {
        let current: HashSet<PathBuf> = cards.iter().map(|d| d.root.clone()).collect();
        for gone in self.present.difference(&current) {
            self.dismissed.remove(gone);
            self.pending.remove(gone);
            self.prompts.retain(|p| &p.root != gone);
        }
        let arrived = cards
            .iter()
            .filter(|d| !self.present.contains(&d.root))
            .cloned()
            .collect::<Vec<_>>();
        for card in &arrived {
            self.next_generation = self.next_generation.wrapping_add(1);
            self.pending
                .insert(card.root.clone(), (card.clone(), self.next_generation));
        }
        self.present = current;
        arrived
    }

    /// Record a finished check. Only a card that is still present, has a camera folder and was
    /// not dismissed gets a prompt; results for removed cards are dropped.
    fn finish(&mut self, root: &Path, generation: u64, has_camera_folder: bool) {
        if !self
            .pending
            .get(root)
            .is_some_and(|(_, pending_generation)| *pending_generation == generation)
        {
            return;
        }
        let Some((card, _)) = self.pending.remove(root) else {
            return;
        };
        if has_camera_folder && self.present.contains(root) && !self.dismissed.contains(root) {
            self.prompts.push(card);
        }
    }

    /// Hide the prompt for `root` and stay quiet about it until the card is removed.
    pub fn dismiss(&mut self, root: &Path) {
        self.prompts.retain(|p| p.root != root);
        self.dismissed.insert(root.to_path_buf());
    }

    /// Start checks for newly arrived cards and apply finished ones. Never blocks: the
    /// directory reads happen on short-lived worker threads.
    pub fn tick(&mut self, drives: &[Drive], ctx: &egui::Context) {
        let cards: Vec<Drive> = drives
            .iter()
            .filter(|d| d.kind == "Removable" && d.available && d.mounted)
            .cloned()
            .collect();
        for card in self.observe(&cards) {
            let tx = self.results_tx.clone();
            let repaint = ctx.clone();
            let root = card.root.clone();
            let generation = self
                .pending
                .get(&root)
                .map(|(_, generation)| *generation)
                .expect("arrived card has a pending generation");
            let spawned = std::thread::Builder::new()
                .name("card-check".into())
                .spawn(move || {
                    let _ = tx.send((root.clone(), generation, has_camera_folder(&root)));
                    repaint.request_repaint();
                });
            if spawned.is_err() {
                self.pending.remove(&card.root);
            }
        }
        while let Ok((root, generation, has_camera_folder)) = self.results_rx.try_recv() {
            self.finish(&root, generation, has_camera_folder);
        }
    }
}

/// True when the card root holds a DCIM or PRIVATE folder (the usual camera layout).
pub fn has_camera_folder(root: &Path) -> bool {
    ["DCIM", "PRIVATE"]
        .iter()
        .any(|name| crate::ingest_ui::find_child_directory(root, name).is_some())
}

/// Whether a fresh drive list differs from the cached one in anything the sidebar shows.
fn drives_changed(old: &[Drive], new: &[Drive]) -> bool {
    old.len() != new.len()
        || old.iter().zip(new).any(|(a, b)| {
            a.root != b.root
                || a.label != b.label
                || a.kind != b.kind
                || a.available != b.available
                || a.free != b.free
                || a.total != b.total
                || a.mounted != b.mounted
                || a.can_unmount != b.can_unmount
                || a.can_eject != b.can_eject
                || a.mount_uri != b.mount_uri
        })
}

impl SidebarState {
    pub fn new(ctx: egui::Context) -> Self {
        let drives: Arc<Mutex<Vec<Drive>>> = Arc::new(Mutex::new(Vec::new()));
        let d = drives.clone();
        let repaint = ctx.clone();
        let trash = trash_ui::TrashState::new(ctx.clone());
        let trash_summary = Arc::clone(&trash.summary);
        let (drives_wake, wake_rx) = mpsc::channel::<()>();
        let (drive_ops_tx, drive_ops_rx) = mpsc::channel();
        // Drive enumeration can stall on disconnected network drives; it lives on its own
        // thread and refreshes periodically to pick up inserted cards / USB drives.
        let _ = std::thread::Builder::new()
            .name("drives".into())
            .spawn(move || {
                loop {
                    let list = crate::platform::drives();
                    // A timed-out drive query leaves its worker thread blocked in the OS;
                    // back off so a dead network share can't accumulate threads.
                    let any_hung = list
                        .iter()
                        .any(|d| !d.available && (d.kind == "Network" || d.mount_uri.is_some()));
                    let changed = {
                        let mut g = d.lock();
                        let changed = drives_changed(&g, &list);
                        *g = list;
                        changed
                    };
                    #[cfg(target_os = "linux")]
                    let trash_changed = {
                        let fresh = forge_win::recycle::trash_summary();
                        let mut guard = trash_summary.lock();
                        let diff = *guard != fresh;
                        *guard = fresh;
                        diff
                    };
                    #[cfg(not(target_os = "linux"))]
                    let trash_changed = {
                        let _ = &trash_summary;
                        false
                    };
                    if changed || trash_changed {
                        ctx.request_repaint();
                    }
                    let wait = Duration::from_secs(if any_hung { 60 } else { 3 });
                    let _ = wake_rx.recv_timeout(wait);
                    // Drain any extra wakeups coalesced during the sleep.
                    while wake_rx.try_recv().is_ok() {}
                }
            });
        Self {
            drives,
            known: crate::platform::known_folders(),
            cards: CardWatch::default(),
            pins: PinWatch::default(),
            network: network::NetworkState::new(repaint),
            trash,
            open_with: None,
            unmount_busy: None,
            drives_wake,
            drive_ops_tx,
            drive_ops_rx,
            busy_drives: HashSet::new(),
        }
    }

    /// Nudges the background drives & Trash poller to refresh immediately.
    pub fn refresh_drives_now(&self) {
        let _ = self.drives_wake.send(());
    }
}

/// Starts unmounting (or safely ejecting) `drive` on a background thread. If any open pane
/// is currently viewing a path inside `drive.root`, navigates it to the user's home folder
/// first so ZXraw does not hold the mount open.
pub(crate) fn start_unmount(app: &mut ZxrawApp, drive: Drive, eject: bool, ctx: &egui::Context) {
    start_unmount_action(app, drive, eject, unmount_busy::UnmountAction::Normal, ctx);
}

/// Runs a drive unmount / blocker-close / blocker-refresh action on a background thread.
pub(crate) fn start_unmount_action(
    app: &mut ZxrawApp,
    drive: Drive,
    eject: bool,
    action: unmount_busy::UnmountAction,
    ctx: &egui::Context,
) {
    if !app.sidebar.busy_drives.insert(drive.root.clone()) {
        return;
    }
    if !matches!(action, unmount_busy::UnmountAction::RefreshBlockers) {
        let home = crate::platform::home_dir();
        for tab in &mut app.tabs {
            if tab.left.path.starts_with(&drive.root) {
                tab.left.navigate(home.clone());
            }
            if let Some(right) = &mut tab.right
                && right.path.starts_with(&drive.root)
            {
                right.navigate(home.clone());
            }
        }
        // Release ZXraw's own working directory if it was launched from inside the drive.
        if let Ok(cwd) = std::env::current_dir()
            && cwd.starts_with(&drive.root)
        {
            let _ = std::env::set_current_dir(&home);
        }
    }
    let label = if drive.label.is_empty() {
        drive.root.display().to_string()
    } else {
        drive.label.clone()
    };
    let tx = app.sidebar.drive_ops_tx.clone();
    let repaint = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("drive-unmount".into())
        .spawn(move || {
            let res = unmount_busy::run_unmount_action_bg(drive, label, eject, action);
            let _ = tx.send(res);
            repaint.request_repaint();
        });
}

/// Starts mounting a present-but-unmounted removable volume on a background thread.
fn start_mount(app: &mut ZxrawApp, drive: Drive, ctx: &egui::Context) {
    if !app.sidebar.busy_drives.insert(drive.root.clone()) {
        return;
    }
    let label = if drive.label.is_empty() {
        drive.root.display().to_string()
    } else {
        drive.label.clone()
    };
    let tx = app.sidebar.drive_ops_tx.clone();
    let repaint = ctx.clone();
    let op_root = drive.root.clone();
    let _ = std::thread::Builder::new()
        .name("drive-mount".into())
        .spawn(move || {
            let result = forge_win::drives::mount_drive(
                drive.device.as_deref(),
                drive.mount_uri.as_deref(),
            )
            .map_err(|e| match e {
                forge_win::WinError::Api { message, .. } => message,
                other => other.to_string(),
            });
            let _ = tx.send(DriveOpResult::Mounted {
                root: op_root,
                label,
                result,
            });
            repaint.request_repaint();
        });
}

fn poll_drive_ops(app: &mut ZxrawApp) {
    let mut results = Vec::new();
    while let Ok(res) = app.sidebar.drive_ops_rx.try_recv() {
        results.push(res);
    }
    if results.is_empty() {
        return;
    }
    for res in results {
        match res {
            DriveOpResult::Unmounted {
                drive,
                label,
                eject,
                blockers,
                tried_graceful_close,
                result,
            } => unmount_busy::handle_unmount_result(
                app,
                drive,
                label,
                eject,
                blockers,
                tried_graceful_close,
                result,
            ),
            DriveOpResult::BlockersRefreshed { root, blockers } => {
                unmount_busy::handle_blockers_refreshed(app, root, blockers);
            }
            DriveOpResult::Mounted {
                root,
                label,
                result,
            } => {
                app.sidebar.busy_drives.remove(&root);
                match result {
                    Ok(path) => {
                        app.toast(format!("Mounted {label}"));
                        app.sidebar.refresh_drives_now();
                        app.navigate(path);
                    }
                    Err(e) => app.toast_err(format!("Could not mount {label}: {e}")),
                }
            }
        }
    }
}

fn nav_item(
    app: &mut ZxrawApp,
    ui: &mut Ui,
    icon: &str,
    label: &str,
    path: &PathBuf,
    sub: Option<String>,
) -> egui::Response {
    let current = &app.pane().path == path;
    let text = match &sub {
        Some(s) => format!("{icon}  {label}   {s}"),
        None => format!("{icon}  {label}"),
    };
    // The current folder gets a quiet fill and an accent bar rather than the full selection
    // colour, so the sidebar stays calm next to the file list's selection.
    let button = if current {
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
    if current {
        theme::paint_indicator(ui, r.rect, true);
    }
    let r = r.on_hover_text(path.to_string_lossy());
    if r.clicked() {
        app.navigate(path.clone());
    }
    if r.middle_clicked() {
        app.run(crate::commands::Cmd::NewTab, &ui.ctx().clone());
        app.navigate(path.clone());
    }
    // Sidebar entries accept drops, from the app and from other applications.
    folder_drop(app, ui, &r, path);
    r
}

/// A sidebar folder as a drop target (`dnd::folder_drop`): items move within a volume and
/// copy across volumes, and the row is outlined while something is held over it.
fn folder_drop(app: &mut ZxrawApp, ui: &Ui, r: &egui::Response, folder: &Path) {
    let (hovering, transfer) = crate::dnd::folder_drop(r, folder);
    if hovering {
        ui.painter().rect_stroke(
            r.rect,
            4.0,
            egui::Stroke::new(1.5, theme::accent(ui.ctx())),
            egui::StrokeKind::Inside,
        );
    }
    if let Some((paths, copy)) = transfer {
        crate::actions::transfer(app, paths, folder.to_path_buf(), copy);
    }
}

pub fn show(app: &mut ZxrawApp, ui: &mut Ui) {
    let network_roots: Vec<PathBuf> = app
        .sidebar
        .drives
        .lock()
        .iter()
        .filter(|d| d.kind == "Network")
        .map(|d| d.root.clone())
        .collect();
    app.sidebar
        .pins
        .tick(&app.settings.pins, &network_roots, ui.ctx());
    network::tick(app, ui.ctx());
    poll_drive_ops(app);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(4.0);
            quick_access_section(app, ui);

            ui.add_space(6.0);
            crate::layouts::sidebar_section(app, ui);

            ui.add_space(6.0);
            collections_section(app, ui);

            // Saved shares are UNC paths on Windows and GVfs-mounted SMB shares on Linux.
            ui.add_space(6.0);
            network::section(app, ui);

            ui.add_space(6.0);
            drives_section(app, ui);
        });
}

/// Known folders, then the user's pins. Files released anywhere in this section that no
/// folder row took are pinned.
fn quick_access_section(app: &mut ZxrawApp, ui: &mut Ui) {
    let area = ui.scope(|ui| {
        section(ui, "Quick access");
        for (name, path) in app.sidebar.known.clone() {
            nav_item(app, ui, "★", &name, &path, None);
        }
        #[cfg(target_os = "linux")]
        trash_ui::sidebar_row(app, ui);
        pins_list(app, ui);
    });
    let released = ui.ctx().input(|i| i.pointer.any_released());
    if released && ui.rect_contains_pointer(area.response.rect) {
        if let Some(payload) = egui::DragAndDrop::take_payload::<DragPaths>(ui.ctx()) {
            pin_dropped(app, payload.0.clone(), payload.1.clone());
        }
    }
}

/// A change requested from a pin row this frame. Applied after the list is drawn.
enum PinEdit {
    Open(usize),
    OpenFolder(usize),
    Rename(usize),
    ResetName(usize),
    /// Moves the pin at the first index to the second.
    Move(usize, usize),
    Unpin(usize),
    Locate(usize),
}

fn pins_list(app: &mut ZxrawApp, ui: &mut Ui) {
    let pins = app.settings.pins.clone();
    if pins.is_empty() {
        ui.add(
            egui::Label::new(
                RichText::new("Drop files or folders here to pin them")
                    .weak()
                    .small(),
            )
            .wrap(),
        );
        return;
    }
    let current = app.pane().path.clone();
    let mut edit = None;
    for (i, pin) in pins.iter().enumerate() {
        let status = pin_status(app, &pin.path);
        let missing = status == PinStatus::Missing;
        let is_current = !pin.file && paths_equal(&current, &pin.path);
        let r = pin_row(ui, i, pin, status, is_current);
        crate::testhook::note_pin_rect(ui, &pin.path, r.rect);

        if r.clicked() {
            activate_pin(app, i);
        }
        if r.middle_clicked() && !pin.file && !missing {
            app.run(crate::commands::Cmd::NewTab, &ui.ctx().clone());
            activate_pin(app, i);
        }
        // Folder pins take drops like the known folders (copy or move into that folder).
        if !pin.file && !missing {
            folder_drop(app, ui, &r, &pin.path);
        }
        if let Some(p) = r.dnd_release_payload::<PinDrag>() {
            edit = Some(PinEdit::Move(p.0, i));
        }

        r.context_menu(|ui| {
            if missing {
                if ui.button("Locate…").clicked() {
                    edit = Some(PinEdit::Locate(i));
                    ui.close();
                }
                if ui.button("Rename…").clicked() {
                    edit = Some(PinEdit::Rename(i));
                    ui.close();
                }
                if ui.button("Remove").clicked() {
                    edit = Some(PinEdit::Unpin(i));
                    ui.close();
                }
                return;
            }
            if ui.button("Open").clicked() {
                edit = Some(PinEdit::Open(i));
                ui.close();
            }
            if ui.button("Open containing folder").clicked() {
                edit = Some(PinEdit::OpenFolder(i));
                ui.close();
            }
            ui.separator();
            if ui.button("Rename…").clicked() {
                edit = Some(PinEdit::Rename(i));
                ui.close();
            }
            if pin.label.is_some() && ui.button("Reset name").clicked() {
                edit = Some(PinEdit::ResetName(i));
                ui.close();
            }
            ui.separator();
            if i > 0 && ui.button("Move up").clicked() {
                edit = Some(PinEdit::Move(i, i - 1));
                ui.close();
            }
            if i + 1 < pins.len() && ui.button("Move down").clicked() {
                edit = Some(PinEdit::Move(i, i + 1));
                ui.close();
            }
            ui.separator();
            if ui.button("Unpin").clicked() {
                edit = Some(PinEdit::Unpin(i));
                ui.close();
            }
        });
    }
    match edit {
        Some(PinEdit::Open(i)) => activate_pin(app, i),
        Some(PinEdit::OpenFolder(i)) => open_containing_folder(app, i),
        Some(PinEdit::Rename(i)) => start_rename(app, i),
        Some(PinEdit::ResetName(i)) => {
            if let Some(pin) = app.settings.pins.get_mut(i) {
                pin.label = None;
            }
        }
        Some(PinEdit::Move(from, to)) => move_pin(&mut app.settings.pins, from, to),
        Some(PinEdit::Unpin(i)) => remove_pin(&mut app.settings.pins, i),
        Some(PinEdit::Locate(i)) => locate(app, i),
        None => {}
    }
}

/// One pin row: a drag source for reordering, drawn muted when its target is missing.
fn pin_row(ui: &mut Ui, index: usize, pin: &Pin, status: PinStatus, current: bool) -> egui::Response {
    let missing = matches!(status, PinStatus::Missing | PinStatus::Unreachable);
    let icon = if pin.file { "📄" } else { "🔖" };
    let text = RichText::new(format!("{icon}  {}", pin_label(pin)));
    let text = if missing {
        text.color(theme::muted(ui))
    } else {
        text
    };
    let button = if current {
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
    let width = ui.available_width();
    let r = ui
        .dnd_drag_source(egui::Id::new(("sidebar_pin", index)), PinDrag(index), |ui| {
            ui.add(button.min_size(egui::vec2(width, 0.0)))
        })
        .inner;
    if current {
        theme::paint_indicator(ui, r.rect, true);
    }
    let tip = match status {
        PinStatus::Missing => format!("Not found: {}", pin.path.display()),
        PinStatus::Unreachable => format!("Not reachable right now: {}", pin.path.display()),
        _ => pin.path.to_string_lossy().into_owned(),
    };
    r.on_hover_text(tip)
}

fn open_containing_folder(app: &mut ZxrawApp, index: usize) {
    let Some(pin) = app.settings.pins.get(index).cloned() else {
        return;
    };
    // Navigating to a file selects it in its folder.
    if pin.file {
        app.navigate(pin.path);
    } else if let Some(parent) = pin.path.parent() {
        app.navigate(parent.to_path_buf());
    }
}

fn start_rename(app: &mut ZxrawApp, index: usize) {
    let Some(pin) = app.settings.pins.get(index) else {
        return;
    };
    let prompt = Prompt::new(
        PromptKind::RenamePin {
            path: pin.path.clone(),
        },
        "Rename pin",
        pin.label.clone().unwrap_or_default(),
    );
    app.ops.modal = Some(Modal::Prompt(prompt));
}

/// Picks a replacement for a missing pin. The label is kept; the file or folder kind stays as
/// it was, matching the dialog that was shown.
fn locate(app: &mut ZxrawApp, index: usize) {
    let Some(pin) = app.settings.pins.get(index) else {
        return;
    };
    let file = pin.file;
    let picked = if file {
        crate::dialogs::pick_file(rfd::FileDialog::new())
    } else {
        crate::dialogs::pick_folder(rfd::FileDialog::new())
    };
    let Some(path) = picked else {
        return;
    };
    let duplicate = app
        .settings
        .pins
        .iter()
        .enumerate()
        .any(|(j, p)| j != index && paths_equal(&p.path, &path));
    if duplicate {
        app.toast("Already in Quick access");
        return;
    }
    if let Some(pin) = app.settings.pins.get_mut(index) {
        pin.path = path;
    }
}

fn collections_section(app: &mut ZxrawApp, ui: &mut Ui) {
    let collections = app.ops.collections_ui.sidebar_collections().to_vec();
    let open = collapsible_header(
        app,
        ui,
        "collections",
        "Collections",
        !collections.is_empty(),
        "Collection actions",
        |app, ui| {
            menu_explainer(
                ui,
                "A collection is a named group of files you pick from any folders in your \
                 library. Files are never moved or copied: a collection only remembers where \
                 they are. A smart collection fills itself from a search instead. Click one to \
                 open it.",
            );
            if menu_item(
                ui,
                "New collection…",
                "Create an empty collection, one from the selected files, or a smart collection \
                 that fills itself from a search",
            ) {
                crate::collections_ui::open_new_collection(app);
            }
            if menu_item(
                ui,
                "Manage collections…",
                "Browse, rename and delete collections and saved searches; reorder items \
                 within a collection",
            ) {
                app.ops.collections_ui.open = true;
            }
        },
    );
    if !open {
        return;
    }
    if collections.is_empty() {
        ui.add(egui::Label::new(RichText::new("No collections yet").weak().small()).wrap());
        return;
    }
    for collection in collections.iter().take(8) {
        let marker = match collection.kind {
            forge_db::CollectionKind::Manual => "▤",
            forge_db::CollectionKind::Smart => "⌕",
        };
        if ui
            .add(egui::Button::selectable(false, format!("{marker}  {}", collection.name)).truncate())
            .on_hover_text(&collection.name)
            .clicked()
        {
            crate::collections_ui::open_collection(app, collection.id);
        }
    }
    if collections.len() > 8 {
        ui.label(
            RichText::new(format!("+ {} more", collections.len() - 8))
                .weak()
                .small(),
        );
    }
}

fn drives_section(app: &mut ZxrawApp, ui: &mut Ui) {
    section(ui, "Drives");
    let drives = app.sidebar.drives.lock().clone();
    let ctx = ui.ctx().clone();
    let mut action_unmount: Option<(Drive, bool)> = None;
    let mut action_mount: Option<Drive> = None;
    let mut action_new_tab: Option<PathBuf> = None;

    // Network drives are listed in the Network section, with their status and unmount action.
    for d in drives.into_iter().filter(|d| d.kind != "Network") {
        let root_display = d.root.display().to_string();
        let label = if d.label.is_empty() {
            format!("{} ({root_display})", d.kind)
        } else if cfg!(windows) {
            format!("{} ({})", d.label, root_display.trim_end_matches('\\'))
        } else if d.root == Path::new("/") || !d.mounted || d.mount_uri.is_some() {
            d.label.clone()
        } else {
            d.label.clone()
        };
        let icon = match d.kind {
            "Removable" => "💾",
            "Network" => "🖧",
            "Optical" => "💿",
            _ => "🖴",
        };
        let is_busy = app.sidebar.busy_drives.contains(&d.root);

        if !d.mounted {
            let text = RichText::new(format!("{icon}  {label}")).color(theme::muted(ui));
            let r = ui
                .add_enabled(
                    !is_busy,
                    egui::Button::new(text)
                        .truncate()
                        .frame_when_inactive(false)
                        .min_size(egui::vec2(ui.available_width(), 0.0)),
                )
                .on_hover_text(format!("Click to mount {label}"));
            if r.clicked() {
                action_mount = Some(d.clone());
            }
            r.context_menu(|ui| {
                if ui.button("Mount").clicked() {
                    action_mount = Some(d.clone());
                    ui.close();
                }
                if d.can_eject && ui.button("Safely remove / Eject").clicked() {
                    action_unmount = Some((d.clone(), true));
                    ui.close();
                }
            });
            continue;
        }

        if !d.available {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{icon}  {label}  (unavailable)"))
                        .color(theme::muted(ui)),
                )
                .truncate(),
            )
            .on_hover_text(&root_display);
            continue;
        }

        let show_eject = d.can_eject || d.can_unmount;
        let row_resp = if show_eject {
            let tip = if d.can_eject {
                format!("Safely eject {label}")
            } else {
                format!("Unmount {label}")
            };
            let (r, eject_clicked) =
                row_with_trailing_button(ui, !is_busy, "⏏", &tip, |ui, main_w| {
                    let current = app.pane().path == d.root;
                    let text = format!("{icon}  {label}");
                    let button = if current {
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
                    let r = ui.add(button.min_size(egui::vec2(main_w, 0.0)));
                    if current {
                        theme::paint_indicator(ui, r.rect, true);
                    }
                    let r = r.on_hover_text(&root_display);
                    if r.clicked() {
                        app.navigate(d.root.clone());
                    }
                    if r.middle_clicked() {
                        action_new_tab = Some(d.root.clone());
                    }
                    folder_drop(app, ui, &r, &d.root);
                    r
                });
            if eject_clicked {
                action_unmount = Some((d.clone(), d.can_eject));
            }
            r
        } else {
            nav_item(app, ui, icon, &label, &d.root, None)
        };

        row_resp.context_menu(|ui| {
            if ui.button("Open").clicked() {
                app.navigate(d.root.clone());
                ui.close();
            }
            if ui.button("Open in new tab").clicked() {
                action_new_tab = Some(d.root.clone());
                ui.close();
            }
            if d.can_eject || d.can_unmount {
                ui.separator();
            }
            if d.can_eject
                && ui
                    .add_enabled(!is_busy, egui::Button::new("Safely remove / Eject"))
                    .clicked()
            {
                action_unmount = Some((d.clone(), true));
                ui.close();
            }
            if d.can_unmount
                && ui
                    .add_enabled(!is_busy, egui::Button::new("Unmount"))
                    .clicked()
            {
                action_unmount = Some((d.clone(), false));
                ui.close();
            }
        });

        if let Some(text) = free_space_label(d.free, d.total) {
            let used = 1.0 - d.free as f32 / d.total as f32;
            // A slim track with an accent gradient (red when nearly full).
            let (rect, bar) = ui.allocate_exact_size(
                egui::vec2((ui.available_width() - 8.0).max(0.0), 4.0),
                Sense::hover(),
            );
            let painter = ui.painter();
            painter.rect_filled(rect, 2.0, ui.visuals().widgets.inactive.bg_fill);
            let filled = egui::Rect::from_min_size(
                rect.min,
                egui::vec2(rect.width() * used.clamp(0.0, 1.0), rect.height()),
            );
            let (from, to) = if used > 0.9 {
                let red = ui.visuals().error_fg_color;
                (red, red)
            } else {
                (
                    theme::accent(ui.ctx()),
                    theme::accent_gradient_end(ui.ctx()),
                )
            };
            theme::paint_hgradient(&painter.with_clip_rect(filled), rect, from, to);
            bar.on_hover_text(&text);
            ui.add_space(-ui.spacing().item_spacing.y * 0.5);
            ui.add(egui::Label::new(RichText::new(&text).small().weak()).truncate())
                .on_hover_text(&text);
        }
    }

    if let Some(path) = action_new_tab {
        app.run(crate::commands::Cmd::NewTab, &ctx);
        app.navigate(path);
    }
    if let Some((drive, eject)) = action_unmount {
        start_unmount(app, drive, eject, &ctx);
    }
    if let Some(drive) = action_mount {
        start_mount(app, drive, &ctx);
    }
}

/// The small text under a drive's usage bar, e.g. "142 GB free of 476 GB": the space free
/// for the current user (see [`Drive::free`]) and the volume's size. `None` when the drive
/// reports no size.
fn free_space_label(free: u64, total: u64) -> Option<String> {
    (total > 0).then(|| {
        format!(
            "{} free of {}",
            forge_core::model::format_size(free.min(total)),
            forge_core::model::format_size(total)
        )
    })
}

/// A plain section header (no arrow, no button).
pub(crate) fn section(ui: &mut Ui, title: &str) {
    header_row(ui, title, None, None);
}

/// What was clicked on a section header this frame.
pub(crate) struct Header {
    /// The title (and the disclosure arrow, when there is one).
    pub title: egui::Response,
    /// The small button at the right end of the row, when there is one.
    pub button: Option<egui::Response>,
}

/// Height of a section header row: the height of the ghost button, so headers with and without
/// a button take the same space.
const HEADER_HEIGHT: f32 = 24.0;

/// Lays out a sidebar row with a trailing icon button (such as eject / unmount) strictly
/// within `ui.available_width()`. The trailing button is placed from the right first so its
/// actual width is subtracted before laying out `main`, preventing long labels or wide icons
/// from pushing the button off-screen or ratcheting the sidebar wider.
pub(crate) fn row_with_trailing_button<R>(
    ui: &mut Ui,
    trailing_enabled: bool,
    trailing_icon: &str,
    trailing_tip: &str,
    main: impl FnOnce(&mut Ui, f32) -> R,
) -> (R, bool) {
    const GAP: f32 = 4.0;
    let total_w = ui.available_width();
    let row_h = ui.spacing().interact_size.y.max(28.0);
    ui.allocate_ui_with_layout(
        egui::vec2(total_w, row_h),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            let clicked = ui
                .add_enabled(trailing_enabled, theme::ghost_button(trailing_icon))
                .on_hover_text(trailing_tip)
                .clicked();
            let main_w = ui.available_width().max(1.0);
            let main_h = ui.spacing().interact_size.y;
            let main_resp = ui
                .allocate_ui_with_layout(
                    egui::vec2(main_w, main_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_max_width(main_w);
                        main(ui, main_w)
                    },
                )
                .inner;
            (main_resp, clicked)
        },
    )
    .inner
}

/// One section header row, used by every sidebar section so they line up the same way: the
/// title in small muted capitals, a disclosure arrow after it when `open` is given, and an
/// optional ghost `button` (an icon such as "+" or "⋯") at the right end. Everything is centred
/// vertically on the row. The title senses clicks; plain sections ignore them.
pub(crate) fn header_row(
    ui: &mut Ui,
    title: &str,
    open: Option<bool>,
    button: Option<&str>,
) -> Header {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        egui::vec2(width, HEADER_HEIGHT),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.set_min_size(egui::vec2(width, HEADER_HEIGHT));
            let button = button.map(|icon| ui.add(theme::ghost_button(icon)));
            let title_w = ui.available_width().max(1.0);
            let title = ui
                .allocate_ui_with_layout(
                    egui::vec2(title_w, HEADER_HEIGHT),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let mut title = ui.add(
                            egui::Label::new(
                                RichText::new(title.to_uppercase())
                                    .small()
                                    .strong()
                                    .color(theme::muted(ui)),
                            )
                            .truncate()
                            .selectable(false)
                            .sense(Sense::click()),
                        );
                        if let Some(open) = open {
                            let (_, arrow) =
                                ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::click());
                            egui::collapsing_header::paint_default_icon(
                                ui,
                                if open { 1.0 } else { 0.0 },
                                &arrow,
                            );
                            title = title.union(arrow);
                            title = title.on_hover_cursor(egui::CursorIcon::PointingHand);
                        }
                        title
                    },
                )
                .inner;
            Header { title, button }
        },
    )
    .inner
}

/// Whether the collapsible section `key` is shown open: the user's last choice for it, else
/// open exactly when it has items (so an empty section starts collapsed).
pub(crate) fn section_open(app: &ZxrawApp, key: &str, has_items: bool) -> bool {
    app.settings
        .sidebar_sections
        .get(key)
        .copied()
        .unwrap_or(has_items)
}

/// A collapsible section header with a "⋯" menu button. A click on the title or arrow toggles
/// the section and remembers the choice in the settings; the button opens a popup menu drawn
/// by `menu`. Returns whether the section is open.
pub(crate) fn collapsible_header(
    app: &mut ZxrawApp,
    ui: &mut Ui,
    key: &str,
    title: &str,
    has_items: bool,
    menu_hover: &str,
    menu: impl FnOnce(&mut ZxrawApp, &mut Ui),
) -> bool {
    let open = section_open(app, key, has_items);
    let header = header_row(ui, title, Some(open), Some("⋯"));
    let header_title = header.title.on_hover_text(if open {
        "Click to collapse"
    } else {
        "Click to expand"
    });
    crate::testhook::note_control_rect(ui, &format!("sidebar-{key}"), header_title.rect);
    let open = if header_title.clicked() {
        app.settings.sidebar_sections.insert(key.to_string(), !open);
        !open
    } else {
        open
    };
    if let Some(button) = header.button {
        crate::testhook::note_control_rect(ui, &format!("sidebar-{key}-menu"), button.rect);
        let button = button.on_hover_text(menu_hover);
        egui::Popup::menu(&button).show(|ui| {
            ui.set_max_width(260.0);
            menu(app, ui);
        });
    }
    open
}

/// One action in a section's menu, with its tooltip. Returns whether it was clicked (the menu
/// closes then).
pub(crate) fn menu_item(ui: &mut Ui, label: &str, hover: &str) -> bool {
    let response = ui.button(label);
    crate::testhook::note_menu_rect(ui, label, response.rect);
    let clicked = response.on_hover_text(hover).clicked();
    if clicked {
        ui.close();
    }
    clicked
}

/// The short explanation at the top of a section's menu.
pub(crate) fn menu_explainer(ui: &mut Ui, text: &str) {
    // Menus lay out justified, which would spread the words of a wrapped label apart.
    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.add(egui::Label::new(RichText::new(text).weak().small()).wrap());
    });
    ui.separator();
}

/// The name shown for a pin: its label, else the file or folder name, else the full path.
pub(crate) fn pin_label(pin: &Pin) -> String {
    if let Some(label) = pin
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        return label.to_string();
    }
    pin.path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| pin.path.to_string_lossy().into_owned())
}

/// Last known existence status of a pinned path (`Unknown` until its first check).
pub(crate) fn pin_status(app: &ZxrawApp, path: &Path) -> PinStatus {
    app.sidebar.pins.status(path)
}

/// What a click on pin `index` does. A missing target is not opened; the user is told instead.
pub(crate) fn activate_pin(app: &mut ZxrawApp, index: usize) {
    let Some(pin) = app.settings.pins.get(index).cloned() else {
        return;
    };
    if pin_status(app, &pin.path) == PinStatus::Missing {
        app.toast(format!("{} is not available", pin_label(&pin)));
        return;
    }
    if pin.file {
        crate::actions::open_file(app, &pin.path);
    } else {
        app.navigate(pin.path);
    }
}

/// The kind a path has in either pane's listing, `None` if neither pane lists it. No disk call.
fn listed_kind(app: &ZxrawApp, path: &Path) -> Option<EntryKind> {
    let tab = app.tab();
    std::iter::once(tab.focused())
        .chain(tab.other())
        .flat_map(|pane| pane.entries.iter())
        .find(|e| e.path.as_path() == path)
        .map(|e| e.kind)
}

/// Whether a pinned path is a file. `carried` is the kind the pane listed when the drag
/// started, `listed` the kind in the current listing. A folder pin is made for an unknown
/// kind on a network path, so `local_probe` (a disk call) only runs for local paths.
fn pin_is_file(
    carried: Option<EntryKind>,
    listed: Option<EntryKind>,
    network: bool,
    local_probe: impl FnOnce() -> bool,
) -> bool {
    match carried.or(listed) {
        Some(kind) => kind == EntryKind::File,
        // A folder pin that is really a file still works: activating it falls back to
        // opening the file's location.
        None if network => false,
        None => local_probe(),
    }
}

/// Files or folders released on the Quick access section, with the kind each had in the
/// pane listing when the drag started.
fn pin_dropped(app: &mut ZxrawApp, paths: Vec<PathBuf>, kinds: Vec<Option<EntryKind>>) {
    let items: Vec<(PathBuf, bool)> = paths
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let carried = kinds.get(i).copied().flatten();
            let listed = listed_kind(app, &p);
            let network = is_network_path(&p);
            let file = pin_is_file(carried, listed, network, || !p.is_dir());
            (p, file)
        })
        .collect();
    pin_paths(app, items);
}

/// Pins paths to Quick access; `true` marks a file. Already pinned paths are skipped.
pub fn pin_paths(app: &mut ZxrawApp, paths: Vec<(PathBuf, bool)>) {
    if paths.is_empty() {
        return;
    }
    if add_pins(&mut app.settings.pins, paths) > 0 {
        app.toast("Pinned to Quick access");
    } else {
        app.toast("Already in Quick access");
    }
}

/// `PinToQuickAccess`: pins the selected entries, or the current folder if none.
pub fn pin_selection(app: &mut ZxrawApp) {
    let (targets, kinds, folder) = {
        let pane = app.pane();
        let targets = pane.action_targets();
        let kinds = pane.kinds_of(&targets);
        (targets, kinds, pane.path.clone())
    };
    let items: Vec<(PathBuf, bool)> = if targets.is_empty() {
        vec![(folder, false)]
    } else {
        targets
            .into_iter()
            .zip(kinds)
            .map(|(p, kind)| {
                let network = is_network_path(&p);
                let file = pin_is_file(None, kind, network, || !p.is_dir());
                (p, file)
            })
            .collect()
    };
    pin_paths(app, items);
}

/// Applies an accepted `RenamePin` prompt. Blank text clears the label.
pub fn accept_label(app: &mut ZxrawApp, p: Prompt) -> Option<Modal> {
    if let PromptKind::RenamePin { path } = &p.kind {
        set_label(&mut app.settings.pins, path, &p.text);
    }
    None
}

#[cfg(test)]
mod card_tests {
    use super::*;

    fn card(root: &str) -> Drive {
        Drive {
            root: PathBuf::from(root),
            label: "CARD".into(),
            kind: "Removable",
            total: 0,
            free: 0,
            available: true,
            remote: None,
            device: None,
            mount_uri: None,
            can_unmount: false,
            can_eject: false,
            mounted: true,
        }
    }

    fn roots(cards: &[Drive]) -> Vec<PathBuf> {
        cards.iter().map(|c| c.root.clone()).collect()
    }

    fn finish_current(watch: &mut CardWatch, root: &Path, has_camera_folder: bool) {
        let generation = watch.pending.get(root).unwrap().1;
        watch.finish(root, generation, has_camera_folder);
    }

    #[test]
    fn arrival_requests_one_check() {
        let mut watch = CardWatch::default();
        let e = card(r"E:\");
        assert_eq!(
            roots(&watch.observe(std::slice::from_ref(&e))),
            vec![e.root.clone()]
        );
        assert!(watch.observe(std::slice::from_ref(&e)).is_empty());
    }

    #[test]
    fn camera_folder_prompts_and_plain_card_does_not() {
        let mut watch = CardWatch::default();
        let (e, f) = (card(r"E:\"), card(r"F:\"));
        watch.observe(&[e.clone(), f.clone()]);
        finish_current(&mut watch, &e.root, true);
        finish_current(&mut watch, &f.root, false);
        assert_eq!(roots(&watch.prompts), vec![e.root]);
    }

    #[test]
    fn dismissed_card_stays_quiet_until_removed() {
        let mut watch = CardWatch::default();
        let e = card(r"E:\");
        watch.observe(std::slice::from_ref(&e));
        finish_current(&mut watch, &e.root, true);
        watch.dismiss(&e.root);
        assert!(watch.prompts.is_empty());

        // Still inserted: no new check, so no prompt even if a late result arrives.
        assert!(watch.observe(std::slice::from_ref(&e)).is_empty());
        assert!(watch.prompts.is_empty());

        // Removed, then inserted again: it is a new card and prompts again.
        assert!(watch.observe(&[]).is_empty());
        assert_eq!(
            roots(&watch.observe(std::slice::from_ref(&e))),
            vec![e.root.clone()]
        );
        finish_current(&mut watch, &e.root, true);
        assert_eq!(roots(&watch.prompts), vec![e.root]);
    }

    #[test]
    fn removed_and_reinserted_card_discards_the_old_generation() {
        let mut watch = CardWatch::default();
        let e = card(r"E:\");
        watch.observe(std::slice::from_ref(&e));
        let old_generation = watch.pending.get(&e.root).unwrap().1;

        watch.observe(&[]);
        watch.observe(std::slice::from_ref(&e));
        let new_generation = watch.pending.get(&e.root).unwrap().1;
        assert_ne!(new_generation, old_generation);

        watch.finish(&e.root, old_generation, true);
        assert!(watch.prompts.is_empty());
        assert_eq!(watch.pending.get(&e.root).unwrap().1, new_generation);

        watch.finish(&e.root, new_generation, true);
        assert_eq!(roots(&watch.prompts), vec![e.root]);
    }

    #[test]
    fn removal_before_check_finishes_drops_the_prompt() {
        let mut watch = CardWatch::default();
        let e = card(r"E:\");
        watch.observe(std::slice::from_ref(&e));
        let generation = watch.pending.get(&e.root).unwrap().1;
        assert!(watch.observe(&[]).is_empty());
        watch.finish(&e.root, generation, true);
        assert!(watch.prompts.is_empty());
    }

    #[test]
    fn removal_clears_an_open_prompt() {
        let mut watch = CardWatch::default();
        let e = card(r"E:\");
        watch.observe(std::slice::from_ref(&e));
        finish_current(&mut watch, &e.root, true);
        assert_eq!(watch.prompts.len(), 1);
        watch.observe(&[]);
        assert!(watch.prompts.is_empty());
    }

    #[test]
    fn dismissing_one_card_leaves_others_prompting() {
        let mut watch = CardWatch::default();
        let (e, f) = (card(r"E:\"), card(r"F:\"));
        watch.observe(&[e.clone(), f.clone()]);
        finish_current(&mut watch, &e.root, true);
        finish_current(&mut watch, &f.root, true);
        watch.dismiss(&e.root);
        assert_eq!(roots(&watch.prompts), vec![f.root]);
    }
}

#[cfg(test)]
mod free_space_tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn no_size_gives_no_label() {
        assert_eq!(free_space_label(0, 0), None);
        assert_eq!(free_space_label(5, 0), None);
    }

    #[test]
    fn formats_free_of_total() {
        assert_eq!(
            free_space_label(142 * GIB, 476 * GIB),
            Some("142 GB free of 476 GB".into())
        );
    }

    #[test]
    fn empty_drive_reads_free_equals_total() {
        assert_eq!(
            free_space_label(16 * GIB, 16 * GIB),
            Some("16.0 GB free of 16.0 GB".into())
        );
    }

    #[test]
    fn a_change_in_total_alone_counts_as_a_change() {
        let drive = |total| Drive {
            root: PathBuf::from(r"E:\"),
            label: "CARD".into(),
            kind: "Removable",
            total,
            free: GIB,
            available: true,
            remote: None,
            device: None,
            mount_uri: None,
            can_unmount: false,
            can_eject: false,
            mounted: true,
        };
        assert!(!drives_changed(&[drive(16 * GIB)], &[drive(16 * GIB)]));
        assert!(drives_changed(&[drive(16 * GIB)], &[drive(32 * GIB)]));
    }

    #[test]
    fn free_above_total_is_clamped() {
        assert_eq!(
            free_space_label(20 * GIB, 16 * GIB),
            Some("16.0 GB free of 16.0 GB".into())
        );
    }
}

#[cfg(test)]
mod pin_tests {
    use super::*;

    #[test]
    fn carried_kind_decides_without_probing() {
        let never = || -> bool { panic!("disk probed") };
        assert!(pin_is_file(Some(EntryKind::File), None, false, never));
        assert!(!pin_is_file(Some(EntryKind::Dir), None, false, never));
        assert!(!pin_is_file(Some(EntryKind::Link), None, false, never));
        // A carried kind wins over the current listing.
        assert!(!pin_is_file(
            Some(EntryKind::Dir),
            Some(EntryKind::File),
            false,
            never
        ));
    }

    #[test]
    fn listed_kind_is_used_when_nothing_was_carried() {
        let never = || -> bool { panic!("disk probed") };
        assert!(pin_is_file(None, Some(EntryKind::File), false, never));
        assert!(!pin_is_file(None, Some(EntryKind::Dir), true, never));
    }

    #[test]
    fn network_path_with_unknown_kind_never_probes_the_disk() {
        let pinned_as_file = pin_is_file(None, None, true, || -> bool {
            panic!("network path must not be probed")
        });
        assert!(!pinned_as_file);
    }

    #[test]
    fn local_path_with_unknown_kind_asks_the_disk() {
        assert!(pin_is_file(None, None, false, || true));
        assert!(!pin_is_file(None, None, false, || false));
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::settings::Accent;

    fn run_sidebar_frame(
        ctx: &egui::Context,
        raw_input: egui::RawInput,
        clip: bool,
    ) -> (egui::Rect, f32, f32) {
        let mut panel_rect = egui::Rect::NOTHING;
        let mut content_max_x = 0.0_f32;
        let mut scroll_inner_right = 0.0_f32;

        let mut output = ctx.run_ui(raw_input, |ui| {
            let panel = egui::Panel::left("sidebar")
                .frame(theme::sidebar_frame(ctx))
                .show_separator_line(false)
                .resizable(true)
                .default_size(210.0)
                .size_range(140.0..=420.0)
                .show(ui, |ui| {
                    let mut draw = |ui: &mut Ui| {
                        let out = egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                header_row(ui, "Quick access", None, None);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new("Drop files or folders here to pin them")
                                            .weak()
                                            .small(),
                                    )
                                    .wrap(),
                                );
                                header_row(ui, "Collections", Some(false), Some("⋯"));
                                header_row(ui, "Network", None, Some("+"));
                                row_with_trailing_button(
                                    ui,
                                    true,
                                    "⏏",
                                    "Unmount NAS",
                                    |ui, main_w| {
                                        ui.add(
                                            egui::Button::new(
                                                "   🖧  extremely-long-network-share-name on server.local",
                                            )
                                            .truncate()
                                            .frame_when_inactive(false)
                                            .min_size(egui::vec2(main_w, 0.0)),
                                        )
                                    },
                                );
                                header_row(ui, "Drives", None, None);
                                row_with_trailing_button(
                                    ui,
                                    true,
                                    "⏏",
                                    "Safely eject drive",
                                    |ui, main_w| {
                                        ui.add(
                                            egui::Button::new(
                                                "💾  Samsung Portable SSD T7 Shield 2TB Backup Volume",
                                            )
                                            .truncate()
                                            .frame_when_inactive(false)
                                            .min_size(egui::vec2(main_w, 0.0)),
                                        )
                                    },
                                );
                                content_max_x = ui.min_rect().right();
                            });
                        scroll_inner_right = out.inner_rect.right();
                    };
                    if clip {
                        theme::clip_to_width(ui, draw);
                    } else {
                        draw(ui);
                    }
                });
            panel_rect = panel.response.rect;
            egui::CentralPanel::default().show(ui, |_ui| {});
        });
        output.textures_delta.clear();
        (panel_rect, content_max_x, scroll_inner_right)
    }

    fn base_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        }
    }

    fn drag_sidebar_to(ctx: &egui::Context, start_x: f32, target_x: f32) -> egui::Rect {
        let y = 300.0;
        let hover = |x: f32| {
            let mut input = base_input();
            input.events.push(egui::Event::PointerMoved(egui::pos2(x, y)));
            input
        };
        let _ = run_sidebar_frame(ctx, hover(start_x), true);

        let mut down = base_input();
        down.events.push(egui::Event::PointerMoved(egui::pos2(start_x, y)));
        down.events.push(egui::Event::PointerButton {
            pos: egui::pos2(start_x, y),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_sidebar_frame(ctx, down, true);

        for step in 1..=5 {
            let x = start_x + (target_x - start_x) * (step as f32 / 5.0);
            let mut move_in = base_input();
            move_in.events.push(egui::Event::PointerMoved(egui::pos2(x, y)));
            let _ = run_sidebar_frame(ctx, move_in, true);
        }

        let mut up = base_input();
        up.events.push(egui::Event::PointerMoved(egui::pos2(target_x, y)));
        up.events.push(egui::Event::PointerButton {
            pos: egui::pos2(target_x, y),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let (rect, _, _) = run_sidebar_frame(ctx, up, true);
        rect
    }

    #[test]
    fn sidebar_rows_with_eject_buttons_do_not_ratchet_panel_wider() {
        let ctx = egui::Context::default();
        theme::apply(&ctx, true, Accent::Blue, 1.0);

        // Even without clip_to_width, rows with trailing eject buttons and long labels must
        // stay within the panel's inner width instead of growing +8px/frame to 420px.
        let mut last_rect = egui::Rect::NOTHING;
        for _ in 0..25 {
            let (rect, content_right, inner_right) = run_sidebar_frame(&ctx, base_input(), false);
            assert!(
                content_right <= inner_right + 1.0,
                "sidebar content ({content_right}) overflowed scroll area inner right ({inner_right})"
            );
            last_rect = rect;
        }
        assert!(
            (last_rect.width() - 210.0).abs() <= 1.0,
            "sidebar ratcheted away from default width 210: got {}",
            last_rect.width()
        );
    }

    #[test]
    fn sidebar_resize_stays_at_dragged_width_narrower_and_wider() {
        let ctx = egui::Context::default();
        theme::apply(&ctx, true, Accent::Blue, 1.0);

        let (initial, _, _) = run_sidebar_frame(&ctx, base_input(), true);
        assert!((initial.width() - 210.0).abs() <= 1.0);

        // Shrink the sidebar to 160px and confirm it stays there over many subsequent frames.
        let _ = drag_sidebar_to(&ctx, initial.right(), 160.0);
        let mut settled_narrow = egui::Rect::NOTHING;
        for _ in 0..20 {
            let (rect, content_right, inner_right) = run_sidebar_frame(&ctx, base_input(), true);
            assert!(
                content_right <= inner_right + 1.0,
                "narrow sidebar content ({content_right}) overflowed inner right ({inner_right})"
            );
            settled_narrow = rect;
        }
        assert!(
            (settled_narrow.width() - 160.0).abs() <= 2.0,
            "sidebar failed to stay shrunk at 160px: got {}",
            settled_narrow.width()
        );

        // Widen the sidebar to 290px and confirm it stays there too.
        let _ = drag_sidebar_to(&ctx, settled_narrow.right(), 290.0);
        let mut settled_wide = egui::Rect::NOTHING;
        for _ in 0..20 {
            let (rect, _, _) = run_sidebar_frame(&ctx, base_input(), true);
            settled_wide = rect;
        }
        assert!(
            (settled_wide.width() - 290.0).abs() <= 2.0,
            "sidebar failed to stay widened at 290px: got {}",
            settled_wide.width()
        );
    }
}
