//! Settings > Default app on Linux: folders, photos and archives through the freedesktop
//! MIME Apps mechanism (`forge_win::xdg_apps`), plus rootless XDG FileChooser portal
//! ("System Save & Open dialogs") and `org.freedesktop.FileManager1` ("Show in folder")
//! registration (`forge_win::linux_portal`).

use std::path::{Path, PathBuf};

use egui::RichText;
use forge_win::linux_portal::{self, PortalStatus};
use forge_win::xdg_apps::{self, Launcher, MenuEntry, XdgDirs};

use super::{Action, State, brief_error};
use crate::app::ZxrawApp;
use crate::theme;

/// The folder type.
pub const FOLDER_MIME_TYPES: &[&str] = &["inode/directory"];

/// The photo and RAW types the viewer opens (`file_types()`), by their shared-mime-info
/// names. Extensions with no shared-mime-info type are left out. The same list is in
/// `packaging/linux/zxraw.desktop`.
pub const PHOTO_MIME_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/tiff",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/heic",
    "image/heif",
    "image/avif",
    "image/x-canon-cr2",
    "image/x-canon-cr3",
    "image/x-nikon-nef",
    "image/x-nikon-nrw",
    "image/x-sony-arw",
    "image/x-sony-srf",
    "image/x-sony-sr2",
    "image/x-fuji-raf",
    "image/x-olympus-orf",
    "image/x-panasonic-rw2",
    "image/x-adobe-dng",
    "image/x-pentax-pef",
];

/// `(extension, type)` for the archive extensions (`ARCHIVE_EXTENSIONS`) that have a
/// shared-mime-info type. `.br` has none.
pub const ARCHIVE_MIME_TYPES: &[(&str, &str)] = &[
    ("zip", "application/zip"),
    ("7z", "application/x-7z-compressed"),
    ("rar", "application/vnd.rar"),
    ("tar", "application/x-tar"),
    ("tgz", "application/x-compressed-tar"),
    ("tbz2", "application/x-bzip2-compressed-tar"),
    ("tbz", "application/x-bzip1-compressed-tar"),
    ("txz", "application/x-xz-compressed-tar"),
    ("tzst", "application/x-zstd-compressed-tar"),
    ("tlz4", "application/x-lz4-compressed-tar"),
    ("gz", "application/gzip"),
    ("bz2", "application/x-bzip2"),
    ("xz", "application/x-xz"),
    ("zst", "application/zstd"),
    ("lz4", "application/x-lz4"),
];

/// Every type the menu entry lists (its `MimeType`), in the packaged entry's order.
pub fn menu_mime_types() -> Vec<&'static str> {
    PHOTO_MIME_TYPES
        .iter()
        .copied()
        .chain(ARCHIVE_MIME_TYPES.iter().map(|(_, mime)| *mime))
        .chain(FOLDER_MIME_TYPES.iter().copied())
        .collect()
}

/// A MIME-based switch on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Folders,
    Photos,
    Archives,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Folders, Group::Photos, Group::Archives];

    pub fn mime_types(self) -> Vec<&'static str> {
        match self {
            Group::Folders => FOLDER_MIME_TYPES.to_vec(),
            Group::Photos => PHOTO_MIME_TYPES.to_vec(),
            Group::Archives => ARCHIVE_MIME_TYPES.iter().map(|(_, mime)| *mime).collect(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Group::Folders => "Open folders with ZXraw",
            Group::Photos => "Open photos and RAW files with ZXraw",
            Group::Archives => "Open archives with ZXraw",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Group::Folders => {
                "Apps that ask the desktop which app opens folders (mounted drives, desktop folders, xdg-open) open ZXraw Explorer."
            }
            Group::Photos => {
                "JPEG, PNG, TIFF, WebP, HEIC, AVIF and the camera RAW types the viewer opens."
            }
            Group::Archives => {
                ".zip, .7z, .rar, .tar and compressed tarballs, .gz, .bz2, .xz, .zst, .lz4. An archive opens as a folder in a tab."
            }
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Group::Folders => "Folders",
            Group::Photos => "Photos and RAW files",
            Group::Archives => "Archives",
        }
    }
}

/// What the user asked for on the Linux page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxAction {
    /// Turn a MIME switch on (true) or off.
    Group(Group, bool),
    /// Enable (true) or disable the XDG File Chooser portal backend.
    FileChooserPortal(bool),
    /// Enable (true) or disable the `org.freedesktop.FileManager1` D-Bus service.
    FileManagerService(bool),
    /// One-click: menu entry (if needed) + Folders + Photos + Archives + File Chooser portal + FileManager1.
    MakeDefaultEverywhere,
    /// One-click: restore all MIME defaults, portal config, and FileManager1 service.
    RestoreAllDefaults,
    /// Write (or rewrite, after a move) the applications menu entry (and refresh portal services).
    AddMenuEntry,
    /// Restore every default, disable portal/FileManager1, then remove the menu entry.
    RemoveMenuEntry,
}

/// One type and the app that opens it.
#[derive(Debug, Clone)]
pub struct TypeStatus {
    pub mime: &'static str,
    pub app: Option<String>,
    pub ours: bool,
}

#[derive(Debug, Clone)]
pub struct LinuxStatus {
    pub menu: MenuEntry,
    /// Where the entry should point: the AppImage file, else this executable.
    pub launcher: Launcher,
    /// One per [`Group::ALL`].
    pub groups: Vec<Vec<TypeStatus>>,
    /// Portal & `FileManager1` registration status.
    pub portal: PortalStatus,
}

impl LinuxStatus {
    pub fn check() -> Option<Self> {
        let dirs = XdgDirs::from_env()?;
        let launcher = xdg_apps::launcher();
        // With no usable path, any entry of ours counts as out of date.
        let exe = match &launcher {
            Launcher::Path(exe) => exe.as_path(),
            Launcher::AppImageGone(_) | Launcher::Unknown => Path::new(""),
        };
        let menu = xdg_apps::menu_entry(&dirs, exe);
        let groups = Group::ALL
            .iter()
            .map(|group| {
                let mimes = group.mime_types();
                xdg_apps::defaults_for(&dirs, &mimes)
                    .into_iter()
                    .zip(mimes)
                    .map(|(handler, mime)| TypeStatus {
                        mime,
                        ours: handler.as_ref().is_some_and(|h| h.is_zxraw()),
                        app: handler.map(|h| h.name),
                    })
                    .collect()
            })
            .collect();
        let portal = linux_portal::status(&dirs, exe);
        Some(Self {
            menu,
            launcher,
            groups,
            portal,
        })
    }

    fn group(&self, group: Group) -> &[TypeStatus] {
        let index = Group::ALL.iter().position(|g| *g == group).unwrap_or(0);
        self.groups.get(index).map(Vec::as_slice).unwrap_or(&[])
    }

    /// A switch is on when every type in it opens with ZXraw Explorer.
    pub fn is_on(&self, group: Group) -> bool {
        let types = self.group(group);
        !types.is_empty() && types.iter().all(|t| t.ours)
    }

    /// True when every default (Folders, Photos, Archives, File Chooser portal, FileManager1) is active.
    pub fn all_enabled(&self) -> bool {
        Group::ALL.iter().all(|&g| self.is_on(g))
            && self.portal.file_chooser_enabled
            && self.portal.file_manager_enabled
    }

    /// True when at least one default or system integration is currently active.
    pub fn any_enabled(&self) -> bool {
        Group::ALL
            .iter()
            .any(|&g| self.group(g).iter().any(|t| t.ours))
            || self.portal.file_chooser_enabled
            || self.portal.file_manager_enabled
    }
}

/// The Linux Default app controls: one-click "Make ZXraw default everywhere", menu entry
/// management when needed, MIME switches, and System Save/Open + FileManager1 toggles.
pub fn controls(ui: &mut egui::Ui, state: &mut State, compact: bool, action: &mut Option<Action>) {
    let ctx = ui.ctx().clone();
    let p = theme::palette(&ctx);
    let Some(status) = state.current(&ctx) else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Checking current defaults…");
        });
        return;
    };
    let Some(status) = &status.linux else {
        ui.label("The desktop's default apps could not be read here (no home folder).");
        return;
    };
    let mut send = |a: LinuxAction| *action = Some(Action::Linux(a));
    // The AppImage moved while running: the new path is unknown until it is started again.
    let moved_while_running = matches!(status.launcher, Launcher::AppImageGone(_));
    let warn = |ui: &mut egui::Ui, text: &str| {
        ui.label(RichText::new(text).color(ui.visuals().warn_fg_color));
    };

    // Summary + primary one-click action row.
    let summary = if status.all_enabled() {
        "ZXraw Explorer is set as the default for folders, photos, archives, system dialogs and Show in folder."
    } else if status.any_enabled() {
        "Some ZXraw Explorer defaults are active."
    } else {
        "Set ZXraw Explorer as your default file manager, viewer and system file chooser."
    };
    ui.label(summary);
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let can_enable_all = !moved_while_running && !status.all_enabled();
        let primary_label = if status.all_enabled() {
            "ZXraw is default everywhere"
        } else {
            "Make ZXraw default everywhere"
        };
        if ui
            .add_enabled(
                can_enable_all,
                theme::primary_button(&ctx, primary_label),
            )
            .on_hover_text(
                "Enables folders, photos and RAW files, archives, System Save and Open dialogs (XDG portal), and Show in folder (FileManager1).",
            )
            .clicked()
        {
            send(LinuxAction::MakeDefaultEverywhere);
        }

        if status.any_enabled()
            && ui
                .add(theme::secondary_button(&ctx, "Restore all defaults"))
                .on_hover_text(
                    "Restores previous default apps in mimeapps.list and removes ZXraw's portal and FileManager1 overrides.",
                )
                .clicked()
        {
            send(LinuxAction::RestoreAllDefaults);
        }
    });
    ui.add_space(12.0);

    // Menu entry status / refresh notice when running from AppImage or build folder.
    let stale_services = (status.portal.file_chooser_enabled
        && !status.portal.file_chooser_service_current)
        || (status.portal.file_manager_enabled && !status.portal.file_manager_service_current);

    match &status.menu {
        MenuEntry::Missing => {
            ui.label(
                RichText::new(
                    "ZXraw Explorer is not in the applications menu yet. Add it first (or click Make ZXraw default everywhere above).",
                )
                .color(p.text_muted),
            );
            if moved_while_running {
                warn(ui, MOVED_WHILE_RUNNING);
            }
            ui.add_space(4.0);
            if ui
                .add_enabled(
                    !moved_while_running,
                    theme::secondary_button(&ctx, "Add ZXraw to the applications menu"),
                )
                .on_hover_text(
                    "Writes ~/.local/share/applications/zxraw.desktop and the icon. It starts this copy of ZXraw Explorer.",
                )
                .clicked()
            {
                send(LinuxAction::AddMenuEntry);
            }
            ui.add_space(8.0);
        }
        MenuEntry::Ours { path, current } => {
            if moved_while_running {
                warn(ui, MOVED_WHILE_RUNNING);
            } else if !current || stale_services {
                warn(ui, "ZXraw moved; update the launcher paths");
            }
            ui.horizontal(|ui| {
                if (!current || stale_services)
                    && ui
                        .add_enabled(
                            !moved_while_running,
                            theme::secondary_button(&ctx, "Update launcher paths"),
                        )
                        .clicked()
                {
                    send(LinuxAction::AddMenuEntry);
                }
                if !compact
                    && ui
                        .add(theme::secondary_button(
                            &ctx,
                            "Remove from the applications menu",
                        ))
                        .on_hover_text(format!(
                            "Restores previous defaults and removes {}.",
                            path.display()
                        ))
                        .clicked()
                {
                    send(LinuxAction::RemoveMenuEntry);
                }
            });
            if let (true, Launcher::Path(launcher)) =
                (*current && !stale_services && !compact, &status.launcher)
            {
                ui.label(
                    RichText::new(format!(
                        "Menu entry points at {}",
                        launcher.display()
                    ))
                    .small()
                    .color(p.text_muted),
                );
            }
            ui.add_space(8.0);
        }
        MenuEntry::Installed(_) => {
            if stale_services && !moved_while_running {
                warn(ui, "Portal service launcher path changed; update it below");
                if ui
                    .add(theme::secondary_button(&ctx, "Update portal launcher"))
                    .clicked()
                {
                    send(LinuxAction::AddMenuEntry);
                }
                ui.add_space(8.0);
            }
        }
    }

    // Section 1: File & folder defaults (mimeapps.list).
    ui.label(RichText::new("File and folder handlers").strong());
    ui.add_space(4.0);
    let ready = !matches!(status.menu, MenuEntry::Missing);
    for group in Group::ALL {
        let on = status.is_on(group);
        let mut checked = on;
        let types = status.group(group);
        let ours = types.iter().filter(|t| t.ours).count();
        ui.horizontal(|ui| {
            let response = ui
                .add_enabled(ready, egui::Checkbox::new(&mut checked, group.label()))
                .on_hover_text(group.hint());
            if response.changed() && checked != on {
                send(LinuxAction::Group(group, checked));
            }
            if !on && ours > 0 {
                ui.label(
                    RichText::new(format!("{ours}/{} types", types.len()))
                        .small()
                        .color(p.text_muted),
                );
            }
        });
    }

    ui.add_space(12.0);

    // Section 2: System dialogs & desktop integration (XDG portal + FileManager1).
    ui.label(RichText::new("System dialogs and desktop integration").strong());
    ui.add_space(4.0);

    let portal_on = status.portal.file_chooser_enabled;
    let mut portal_checked = portal_on;
    let portal_resp = ui
        .add_enabled(
            !moved_while_running,
            egui::Checkbox::new(
                &mut portal_checked,
                "System Save & Open dialogs (XDG File Chooser portal)",
            ),
        )
        .on_hover_text(
            "Registers ZXraw Explorer as the XDG FileChooser portal backend and sets GTK_USE_PORTAL=1 in user space (~/.local/share and ~/.config). Fully reversible.",
        );
    if portal_resp.changed() && portal_checked != portal_on {
        send(LinuxAction::FileChooserPortal(portal_checked));
    }

    let fm_on = status.portal.file_manager_enabled;
    let mut fm_checked = fm_on;
    let fm_resp = ui
        .add_enabled(
            !moved_while_running,
            egui::Checkbox::new(
                &mut fm_checked,
                "\"Show in folder\" (FileManager1 D-Bus service)",
            ),
        )
        .on_hover_text(
            "Registers ~/.local/share/dbus-1/services/org.freedesktop.FileManager1.service so browsers and Electron apps open and highlight items in ZXraw Explorer.",
        );
    if fm_resp.changed() && fm_checked != fm_on {
        send(LinuxAction::FileManagerService(fm_checked));
    }

    if !compact {
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Running apps such as browsers or Electron apps may need a restart to pick up GTK_USE_PORTAL=1.",
            )
            .small()
            .color(p.text_muted),
        );
        if status.portal.desktop_uses_nemo_desktop || status.portal.file_manager_enabled {
            ui.label(
                RichText::new(
                    "On Cinnamon, nemo-desktop may continue holding org.freedesktop.FileManager1 until the next session if it does not allow bus replacement.",
                )
                .small()
                .color(p.text_muted),
            );
        }
        ui.add_space(8.0);
        for group in Group::ALL {
            type_list(ui, group, status.group(group));
        }
    }
}

fn type_list(ui: &mut egui::Ui, group: Group, types: &[TypeStatus]) {
    let id = format!("default-app-linux-{group:?}");
    egui::CollapsingHeader::new(format!("{} ({})", group.noun(), types.len()))
        .id_salt(&id)
        .show(ui, |ui| {
            egui::Grid::new(format!("{id}-grid"))
                .num_columns(2)
                .spacing([16.0, 2.0])
                .striped(true)
                .show(ui, |ui| {
                    for t in types {
                        ui.label(RichText::new(t.mime).monospace());
                        let app = t.app.as_deref().unwrap_or("System default");
                        if t.ours {
                            ui.label(RichText::new(app).strong());
                        } else {
                            ui.label(RichText::new(app).weak());
                        }
                        ui.end_row();
                    }
                });
        });
}

/// Where the previous MIME defaults are kept until a switch is turned off.
pub fn record_path(config: &Path) -> PathBuf {
    config.join("linux-default-apps.tsv")
}

/// Where the previous portal configuration is kept until the portal switch is turned off.
pub fn portal_record_path(config: &Path) -> PathBuf {
    config.join("linux-portal-backup.tsv")
}

/// Shown when `$APPIMAGE` no longer exists.
const MOVED_WHILE_RUNNING: &str =
    "ZXraw was moved while running: start it again from its new location, then update launcher paths";

/// The toast for a record file that was refused (`xdg_apps::is_damaged_record`).
const DAMAGED_RECORD: &str = "Can't restore previous defaults; set them in System Settings";

/// The icon sizes in `packaging/linux/icons/hicolor`.
#[cfg(test)]
const ICON_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

fn icons() -> Vec<(u32, &'static [u8])> {
    macro_rules! icon {
        ($n:literal) => {
            include_bytes!(concat!(
                "../../../packaging/linux/icons/hicolor/",
                $n,
                "x",
                $n,
                "/apps/zxraw.png"
            ))
            .as_slice()
        };
    }
    vec![
        (16, icon!("16")),
        (24, icon!("24")),
        (32, icon!("32")),
        (48, icon!("48")),
        (64, icon!("64")),
        (128, icon!("128")),
        (256, icon!("256")),
    ]
}

fn current_launcher_path() -> Result<PathBuf, String> {
    match xdg_apps::launcher() {
        Launcher::Path(path) => Ok(path),
        Launcher::AppImageGone(_) => Err(MOVED_WHILE_RUNNING.into()),
        Launcher::Unknown => Err("Could not find this program's path".into()),
    }
}

/// Carries out a [`LinuxAction`]. When `reload_runtime` is false (automated sandboxed tests),
/// only isolated XDG files are written and host systemd/portal services are never touched.
pub fn run_with_options(
    config: &Path,
    action: LinuxAction,
    reload_runtime: bool,
) -> Result<String, String> {
    let dirs = XdgDirs::from_env().ok_or("The desktop's default apps could not be read here")?;
    let record = record_path(config);
    let portal_record = portal_record_path(config);
    // The full error goes to the log (see `apply`); these are what the user reads.
    let explain = |what: &str| {
        let what = what.to_string();
        move |error: forge_win::WinError| {
            tracing::warn!("{what}: {error}");
            if xdg_apps::is_damaged_record(&error) {
                DAMAGED_RECORD.to_string()
            } else if xdg_apps::is_changed_by_another_program(&error) {
                "Settings changed by another program; try again".to_string()
            } else {
                format!("{what}: {error}")
            }
        }
    };
    match action {
        LinuxAction::Group(group, true) => {
            xdg_apps::set_defaults(&dirs, &group.mime_types(), &record)
                .map_err(explain("Could not set the default"))?;
            Ok(format!("{} now open with ZXraw Explorer", group.noun()))
        }
        LinuxAction::Group(group, false) => {
            xdg_apps::restore_defaults(&dirs, &group.mime_types(), &record)
                .map_err(explain("Could not restore the previous app"))?;
            Ok(format!("{}: previous apps restored", group.noun()))
        }
        LinuxAction::FileChooserPortal(true) => {
            let launcher = current_launcher_path()?;
            linux_portal::enable_file_chooser_portal_files(&dirs, &launcher, &portal_record)
                .map_err(explain("Could not enable System Save & Open dialogs"))?;
            let mut msg = "System Save & Open dialogs now use ZXraw Explorer".to_string();
            if reload_runtime {
                let notes = linux_portal::reload_portal_runtime(Some(true), None);
                if let Some(note) = notes.first() {
                    msg.push_str(&format!(" ({note})"));
                }
            }
            Ok(msg)
        }
        LinuxAction::FileChooserPortal(false) => {
            linux_portal::disable_file_chooser_portal_files(&dirs, &portal_record)
                .map_err(explain("Could not restore System Save & Open dialogs"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(Some(false), None);
            }
            Ok("System Save & Open dialogs restored".into())
        }
        LinuxAction::FileManagerService(true) => {
            let launcher = current_launcher_path()?;
            linux_portal::enable_file_manager_files(&dirs, &launcher)
                .map_err(explain("Could not enable Show in folder service"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(None, Some(true));
            }
            Ok("Show in folder (FileManager1) now uses ZXraw Explorer".into())
        }
        LinuxAction::FileManagerService(false) => {
            linux_portal::disable_file_manager_files(&dirs)
                .map_err(explain("Could not restore Show in folder service"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(None, Some(false));
            }
            Ok("Show in folder (FileManager1) restored".into())
        }
        LinuxAction::MakeDefaultEverywhere => {
            let launcher = current_launcher_path()?;
            // Install menu entry first if missing or outdated.
            match xdg_apps::menu_entry(&dirs, &launcher) {
                MenuEntry::Missing | MenuEntry::Ours { current: false, .. } => {
                    xdg_apps::install_menu_entry(&dirs, &launcher, &menu_mime_types(), &icons())
                        .map_err(explain("Could not add the menu entry"))?;
                }
                MenuEntry::Installed(_) | MenuEntry::Ours { current: true, .. } => {}
            }
            xdg_apps::set_defaults(&dirs, &menu_mime_types(), &record)
                .map_err(explain("Could not set file and folder defaults"))?;
            linux_portal::enable_file_chooser_portal_files(&dirs, &launcher, &portal_record)
                .map_err(explain("Could not enable System Save & Open dialogs"))?;
            linux_portal::enable_file_manager_files(&dirs, &launcher)
                .map_err(explain("Could not enable Show in folder service"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(Some(true), Some(true));
            }
            Ok("ZXraw Explorer is now default everywhere; restart running apps to pick up portal dialogs".into())
        }
        LinuxAction::RestoreAllDefaults => {
            xdg_apps::restore_defaults(&dirs, &menu_mime_types(), &record)
                .map_err(explain("Could not restore file and folder defaults"))?;
            linux_portal::disable_file_chooser_portal_files(&dirs, &portal_record)
                .map_err(explain("Could not restore System Save & Open dialogs"))?;
            linux_portal::disable_file_manager_files(&dirs)
                .map_err(explain("Could not restore Show in folder service"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(Some(false), Some(false));
            }
            Ok("All defaults restored".into())
        }
        LinuxAction::AddMenuEntry => {
            let launcher = current_launcher_path()?;
            if matches!(
                xdg_apps::menu_entry(&dirs, &launcher),
                MenuEntry::Missing | MenuEntry::Ours { .. }
            ) {
                xdg_apps::install_menu_entry(&dirs, &launcher, &menu_mime_types(), &icons())
                    .map_err(explain("Could not add the menu entry"))?;
            }
            let st = linux_portal::status(&dirs, &launcher);
            let mut refreshed_portal = false;
            let mut refreshed_fm = false;
            if st.file_chooser_enabled && !st.file_chooser_service_current {
                linux_portal::enable_file_chooser_portal_files(&dirs, &launcher, &portal_record)
                    .map_err(explain("Could not update portal launcher path"))?;
                refreshed_portal = true;
            }
            if st.file_manager_enabled && !st.file_manager_service_current {
                linux_portal::enable_file_manager_files(&dirs, &launcher)
                    .map_err(explain("Could not update FileManager1 launcher path"))?;
                refreshed_fm = true;
            }
            if reload_runtime && (refreshed_portal || refreshed_fm) {
                let _ = linux_portal::reload_portal_runtime(
                    refreshed_portal.then_some(true),
                    refreshed_fm.then_some(true),
                );
            }
            Ok("ZXraw Explorer launcher paths updated".into())
        }
        LinuxAction::RemoveMenuEntry => {
            // Nothing may be left pointing at the entry about to go.
            xdg_apps::restore_defaults(&dirs, &menu_mime_types(), &record)
                .map_err(explain("Could not restore the previous apps"))?;
            linux_portal::disable_file_chooser_portal_files(&dirs, &portal_record)
                .map_err(explain("Could not restore System Save & Open dialogs"))?;
            linux_portal::disable_file_manager_files(&dirs)
                .map_err(explain("Could not restore Show in folder service"))?;
            xdg_apps::remove_menu_entry(&dirs, &icons())
                .map_err(explain("Could not remove the menu entry"))?;
            if reload_runtime {
                let _ = linux_portal::reload_portal_runtime(Some(false), Some(false));
            }
            Ok("ZXraw Explorer removed from the applications menu; previous apps restored".into())
        }
    }
}

/// Carries out a [`LinuxAction`] (reloading live portal services when appropriate).
#[allow(dead_code)]
pub fn run(config: &Path, action: LinuxAction) -> Result<String, String> {
    run_with_options(config, action, true)
}

/// Automated runs change defaults only when both XDG homes are inside the test's sandbox, so
/// a test can never touch the user's real `mimeapps.list`, applications menu, or portals.
pub fn automation_may_change_defaults() -> bool {
    let Some(sandbox) = std::env::var_os("ZXRAW_SCRIPT_SANDBOX").map(PathBuf::from) else {
        return false;
    };
    let Ok(sandbox) = std::fs::canonicalize(&sandbox) else {
        return false;
    };
    ["XDG_CONFIG_HOME", "XDG_DATA_HOME"].iter().all(|name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .and_then(|dir| {
                std::fs::create_dir_all(&dir).ok()?;
                std::fs::canonicalize(dir).ok()
            })
            .is_some_and(|dir| dir.starts_with(&sandbox))
    })
}

pub(super) fn apply(app: &mut ZxrawApp, action: LinuxAction) {
    let reload_runtime = !app.testhook.active();
    match run_with_options(&app.paths.config, action, reload_runtime) {
        Ok(message) => app.toast(message),
        Err(error) => {
            tracing::warn!("default app update failed: {error}");
            app.toast_err(brief_error(&[error]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_entry_lists_the_same_types() {
        let entry = include_str!("../../../packaging/linux/zxraw.desktop");
        let line = entry
            .lines()
            .find_map(|l| l.strip_prefix("MimeType="))
            .expect("MimeType line");
        let packaged: Vec<&str> = line.split(';').filter(|m| !m.is_empty()).collect();
        assert_eq!(packaged, menu_mime_types());
        // The generated entry carries everything the packaged one has, except Exec and Icon.
        let generated =
            xdg_apps::desktop_entry_text(Path::new("/x/ZXraw.AppImage"), &menu_mime_types());
        for line in entry.lines().filter(|l| l.contains('=') && !l.starts_with('#')) {
            // Exec is the AppImage's path; Icon is ZXraw's own name, never a package's `zxraw`.
            if !line.starts_with("Exec=") && !line.starts_with("Icon=") {
                assert!(
                    generated.lines().any(|g| g == line),
                    "{line} missing from the generated entry"
                );
            }
        }
    }

    #[test]
    fn archive_types_are_offered_archive_extensions_that_open() {
        for (extension, _) in ARCHIVE_MIME_TYPES {
            assert!(
                super::super::ARCHIVE_EXTENSIONS.contains(extension),
                "{extension}"
            );
            let name = PathBuf::from(format!("x.{extension}"));
            assert!(
                forge_core::archive::is_archive_name(&name),
                "{extension} opens"
            );
        }
    }

    #[test]
    fn icons_cover_every_size() {
        let sizes: Vec<u32> = icons().iter().map(|(size, _)| *size).collect();
        assert_eq!(sizes, ICON_SIZES);
        assert!(icons().iter().all(|(_, png)| png.starts_with(b"\x89PNG")));
    }

    #[test]
    fn packaged_portal_file_matches_constants() {
        let portal = include_str!("../../../packaging/linux/zxraw.portal");
        assert!(portal.contains(&format!("DBusName={}", linux_portal::PORTAL_BUS_NAME)));
        assert!(portal.contains(&format!(
            "Interfaces={};",
            linux_portal::FILE_CHOOSER_IFACE
        )));
        assert!(portal.contains("UseIn=*"));
    }
}
