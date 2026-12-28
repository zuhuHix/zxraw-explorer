//! The Explorer menu's commands and their command-line forms, run in the window:
//! `zxraw.exe --extract-here <archives>`, `--extract-to`, `--extract-dialog`,
//! `--open-archive`, `--add-dialog`, `--add-zip` and `--add-7z` `<files and folders>`.
//!
//! They arrive from the menu's COM server (`forge_win::shell_verb_server`), from a command
//! line, or from another launch over the instance pipe (see `instance`), always with the
//! whole selection at once, and run the same jobs as the app's own commands: Extract here
//! uses the in-app smart-folder rule and asks about existing files the same way, and the
//! progress and errors show in this window.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use egui::{Key, RichText};
use forge_core::archive::{self, ArchiveFormat};
use forge_win::MenuVerb;
use forge_win::xdg_apps::DesktopApp;

use crate::app::ZxrawApp;
use crate::archive_extract::{ExtractRequest, Place};
use crate::theme;

/// The verb a command-line switch names (`--extract-here` …), if any.
pub fn verb_of_switch(argument: &std::ffi::OsStr) -> Option<MenuVerb> {
    MenuVerb::from_name(argument.to_str()?.strip_prefix("--")?)
}

/// `names` as "a", "a and b", "a, b and c", or "a, b, c and N more".
pub fn names_text(names: &[String]) -> String {
    const SHOWN: usize = 3;
    let quoted: Vec<String> = names.iter().take(SHOWN).map(|n| format!("\"{n}\"")).collect();
    match (quoted.len(), names.len().saturating_sub(SHOWN)) {
        (0, _) => String::new(),
        (1, 0) => quoted[0].clone(),
        (n, 0) => format!("{} and {}", quoted[..n - 1].join(", "), quoted[n - 1]),
        (_, more) => format!("{} and {more} more", quoted.join(", ")),
    }
}

/// Why a menu command did not run: some selected items have no file system path.
pub fn unresolved_message(verb: MenuVerb, names: &[String]) -> String {
    format!(
        "\"{}\" did not run: {} {} not a file or folder on disk. Nothing was changed; select only files and folders and try again.",
        verb.label(),
        names_text(names),
        if names.len() == 1 { "is" } else { "are" },
    )
}

/// Why a menu command did not run: Explorer's selection could not be read (`why`).
pub fn drop_failure_message(verb: MenuVerb, why: &str) -> String {
    format!(
        "\"{}\" did not run: {why}. Nothing was changed; select the items again and try once more.",
        verb.label()
    )
}

/// Why a menu command did not run: some items are gone (or, for the extract commands, are
/// not archives). `None` when all are usable.
fn refusal(verb: MenuVerb, paths: &[PathBuf]) -> Option<String> {
    let name = |p: &PathBuf| forge_core::paths::name_of(p);
    let missing: Vec<String> = paths.iter().filter(|p| !p.exists()).map(name).collect();
    if !missing.is_empty() {
        return Some(format!(
            "\"{}\" did not run: {} no longer {}. Nothing was changed.",
            verb.label(),
            names_text(&missing),
            if missing.len() == 1 { "exists" } else { "exist" },
        ));
    }
    if verb.on_everything() {
        return None;
    }
    let other: Vec<String> = paths
        .iter()
        .filter(|p| !(archive::is_archive_name(p) && p.is_file()))
        .map(name)
        .collect();
    (!other.is_empty()).then(|| {
        format!(
            "\"{}\" did not run: {} {} not an archive ZXraw can open. Nothing was changed.",
            verb.label(),
            names_text(&other),
            if other.len() == 1 { "is" } else { "are" },
        )
    })
}

/// Runs `verb` on `paths` (absolute, as Explorer or the pipe hands them over). The whole
/// selection or nothing: an item that is gone (or not an archive, for the extract
/// commands) refuses the command with a message naming it, rather than running it on the
/// rest.
pub fn run(app: &mut ZxrawApp, ctx: &egui::Context, verb: MenuVerb, paths: Vec<PathBuf>) {
    tracing::info!("running {} on {} item(s)", verb.name(), paths.len());
    if paths.is_empty() {
        return;
    }
    if let Some(why) = refusal(verb, &paths) {
        tracing::warn!("{why}");
        app.toast_err(why);
        return;
    }
    match verb {
        MenuVerb::Open => {
            for path in paths {
                app.open_launch_path(ctx, path.as_os_str());
            }
        }
        MenuVerb::ExtractHere | MenuVerb::ExtractToFolder => {
            let place = if verb == MenuVerb::ExtractHere { Place::Smart } else { Place::Named };
            for archive in paths {
                let parent = parent_of(&archive);
                extract(app, archive, parent, place);
            }
        }
        MenuVerb::ExtractDialog => {
            let found = paths;
            let Some(first) = found.first() else {
                return;
            };
            let picked = crate::dialogs::pick_folder(
                rfd::FileDialog::new()
                    .set_title("Extract to")
                    .set_directory(parent_of(first)),
            );
            let Some(folder) = picked else {
                return;
            };
            for archive in found {
                extract(app, archive, folder.clone(), Place::Into);
            }
        }
        MenuVerb::AddDialog | MenuVerb::AddZip | MenuVerb::Add7z => {
            let sources = paths;
            let (directory, stem) = archive_place(&sources);
            match verb {
                MenuVerb::AddDialog => crate::extra_tools_ui::open_create_dialog(
                    app,
                    sources,
                    directory,
                    format!("{stem}.zip"),
                ),
                MenuVerb::AddZip => crate::extra_tools_ui::quick_create_archive(
                    app,
                    sources,
                    directory,
                    format!("{stem}.zip"),
                    ArchiveFormat::Zip,
                ),
                _ => crate::extra_tools_ui::quick_create_archive(
                    app,
                    sources,
                    directory,
                    format!("{stem}.7z"),
                    ArchiveFormat::SevenZip,
                ),
            }
        }
    }
}

fn extract(app: &mut ZxrawApp, archive: PathBuf, parent: PathBuf, place: Place) {
    crate::archive_extract::start_extract(
        app,
        ExtractRequest {
            archive,
            parent,
            place,
            selection: None,
            policy: None,
            allow_unchecked: false,
            then_remove: None,
        },
    );
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new(".")).to_path_buf()
}

/// Where "Add to <name>.zip" puts the archive and its name without extension: next to the
/// first item; named after the item when there is one (a file without its extension), else
/// after the folder the items are in ("Archive" at a drive root).
pub fn archive_place(sources: &[PathBuf]) -> (PathBuf, String) {
    let first = &sources[0];
    let directory = parent_of(first);
    let stem = if sources.len() == 1 {
        let is_dir = first.is_dir();
        let name = forge_core::paths::name_of(first);
        if is_dir {
            name
        } else {
            match name.rsplit_once('.') {
                Some((stem, _)) if !stem.is_empty() => stem.to_string(),
                _ => name,
            }
        }
    } else {
        directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Archive".to_string())
    };
    (directory, stem)
}

// ---------------------------------------------------------------------------------------
// Linux XDG "Open With..." picker (backed by `forge_win::xdg_apps`)
// ---------------------------------------------------------------------------------------

/// State of the in-app Linux "Open With…" dialog.
pub struct OpenWithDialog {
    pub target: PathBuf,
    mime: String,
    apps: Vec<DesktopApp>,
    loading: bool,
    filter: String,
    show_all: bool,
    make_default: bool,
    selected_id: Option<String>,
    focused: bool,
    rx: Receiver<(String, Vec<DesktopApp>)>,
}

/// Opens the XDG "Open With…" picker for `target`, discovering installed desktop apps off the
/// UI thread so the dialog opens immediately.
pub fn open_with_picker(app: &mut ZxrawApp, target: PathBuf, ctx: egui::Context) {
    let (tx, rx) = mpsc::channel();
    let probe_path = target.clone();
    let _ = std::thread::Builder::new()
        .name("xdg-open-with".into())
        .spawn(move || {
            let result = forge_win::xdg_apps::apps_for_file(&probe_path);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    app.sidebar.open_with = Some(OpenWithDialog {
        target,
        mime: String::new(),
        apps: Vec::new(),
        loading: true,
        filter: String::new(),
        show_all: false,
        make_default: false,
        selected_id: None,
        focused: false,
        rx,
    });
}

/// Draws the Linux "Open With…" dialog when open.
pub fn open_with_window(app: &mut ZxrawApp, ctx: &egui::Context) {
    let Some(dlg) = app.sidebar.open_with.as_mut() else {
        return;
    };
    if let Ok((mime, apps)) = dlg.rx.try_recv() {
        dlg.loading = false;
        dlg.mime = mime;
        dlg.selected_id = apps
            .iter()
            .find(|a| a.handles_mime)
            .or_else(|| apps.first())
            .map(|a| a.desktop_id.clone());
        dlg.apps = apps;
    }

    let enter = ctx.input(|i| i.key_pressed(Key::Enter));
    let esc = ctx.input(|i| i.key_pressed(Key::Escape));
    let mut launch_app: Option<DesktopApp> = None;
    let mut use_portal = false;
    let mut close = false;

    let file_name = dlg
        .target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dlg.target.display().to_string());

    let resp = egui::Modal::new(egui::Id::new("linux-open-with-modal")).show(ctx, |ui| {
        ui.set_width(440.0);
        ui.heading(format!("Open \"{file_name}\" with…"));
        if !dlg.mime.is_empty() {
            ui.label(RichText::new(&dlg.mime).small().color(theme::muted(ui)));
        }
        ui.add_space(6.0);

        let search = ui.add(
            egui::TextEdit::singleline(&mut dlg.filter)
                .hint_text("Filter applications…")
                .desired_width(f32::INFINITY),
        );
        if !dlg.focused {
            search.request_focus();
            dlg.focused = true;
        }
        ui.add_space(6.0);

        let mut visible_ids: Vec<String> = Vec::new();
        if dlg.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Finding installed applications…");
            });
        } else {
            let needle = dlg.filter.trim().to_ascii_lowercase();
            let filtering = !needle.is_empty();
            let recommended: Vec<&DesktopApp> = dlg
                .apps
                .iter()
                .filter(|a| {
                    a.handles_mime
                        && (needle.is_empty()
                            || a.name.to_ascii_lowercase().contains(&needle)
                            || a.desktop_id.to_ascii_lowercase().contains(&needle))
                })
                .collect();
            let others: Vec<&DesktopApp> = dlg
                .apps
                .iter()
                .filter(|a| {
                    !a.handles_mime
                        && (needle.is_empty()
                            || a.name.to_ascii_lowercase().contains(&needle)
                            || a.desktop_id.to_ascii_lowercase().contains(&needle))
                })
                .collect();
            let show_others = filtering || dlg.show_all || recommended.is_empty();
            visible_ids.extend(recommended.iter().map(|a| a.desktop_id.clone()));
            if show_others {
                visible_ids.extend(others.iter().map(|a| a.desktop_id.clone()));
            }
            if search.changed()
                || dlg
                    .selected_id
                    .as_ref()
                    .is_some_and(|id| !visible_ids.contains(id))
            {
                dlg.selected_id = visible_ids.first().cloned();
            }

            egui::ScrollArea::vertical()
                .max_height(260.0)
                .show(ui, |ui| {
                    if !recommended.is_empty() {
                        ui.label(
                            RichText::new("RECOMMENDED")
                                .small()
                                .strong()
                                .color(theme::muted(ui)),
                        );
                        for a in &recommended {
                            let sel = dlg.selected_id.as_deref() == Some(a.desktop_id.as_str());
                            let label = if a.is_default {
                                format!("{}  (default)", a.name)
                            } else {
                                a.name.clone()
                            };
                            let r = ui.selectable_label(sel, label);
                            if let Some(c) = &a.comment {
                                r.clone().on_hover_text(c);
                            }
                            if r.clicked() {
                                dlg.selected_id = Some(a.desktop_id.clone());
                            }
                            if r.double_clicked() {
                                launch_app = Some((*a).clone());
                            }
                        }
                    } else if !filtering {
                        ui.label(
                            RichText::new("No recommended apps for this file type.")
                                .small()
                                .color(theme::muted(ui)),
                        );
                    }

                    if !others.is_empty() {
                        ui.add_space(6.0);
                        if !filtering && !recommended.is_empty() {
                            if ui
                                .small_button(if dlg.show_all {
                                    "Hide other applications"
                                } else {
                                    "Show other applications…"
                                })
                                .clicked()
                            {
                                dlg.show_all = !dlg.show_all;
                            }
                        }
                        if show_others {
                            ui.label(
                                RichText::new("OTHER APPLICATIONS")
                                    .small()
                                    .strong()
                                    .color(theme::muted(ui)),
                            );
                            for a in &others {
                                let sel =
                                    dlg.selected_id.as_deref() == Some(a.desktop_id.as_str());
                                let r = ui.selectable_label(sel, &a.name);
                                if r.clicked() {
                                    dlg.selected_id = Some(a.desktop_id.clone());
                                }
                                if r.double_clicked() {
                                    launch_app = Some((*a).clone());
                                }
                            }
                        }
                    }
                });

            if !dlg.mime.is_empty() {
                ui.add_space(6.0);
                ui.checkbox(
                    &mut dlg.make_default,
                    format!("Always use for {}", dlg.mime),
                );
            }
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let chosen = dlg
                .selected_id
                .as_deref()
                .filter(|id| visible_ids.iter().any(|v| v == id))
                .and_then(|id| dlg.apps.iter().find(|a| a.desktop_id == id))
                .cloned();
            if (ui
                .add_enabled(chosen.is_some(), egui::Button::new("Open"))
                .clicked()
                || (enter && chosen.is_some()))
                && launch_app.is_none()
            {
                launch_app = chosen;
            }
            if ui
                .button("System chooser…")
                .on_hover_text("Ask the desktop portal for its application chooser")
                .clicked()
            {
                use_portal = true;
            }
            if ui.button("Cancel").clicked() || esc {
                close = true;
            }
        });
    });

    if let Some(chosen) = launch_app {
        let target = dlg.target.clone();
        let mime = dlg.mime.clone();
        let make_default = dlg.make_default;
        app.sidebar.open_with = None;
        app.ops.spawn_shell("Open with", move || {
            if make_default
                && let Some(dirs) = forge_win::xdg_apps::XdgDirs::from_env()
                && let Err(e) =
                    forge_win::xdg_apps::set_default_app_for_mime(&dirs, &mime, &chosen.desktop_id)
            {
                tracing::warn!("could not save default app: {e}");
            }
            forge_win::xdg_apps::launch_desktop_app(&chosen, &target)
        });
    } else if use_portal {
        let target = dlg.target.clone();
        app.sidebar.open_with = None;
        app.ops
            .spawn_shell("Open with", move || forge_win::open_with_dialog(&target));
    } else if close || resp.should_close() {
        app.sidebar.open_with = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_name_the_menu_verbs() {
        assert_eq!(verb_of_switch("--extract-here".as_ref()), Some(MenuVerb::ExtractHere));
        assert_eq!(verb_of_switch("--add-7z".as_ref()), Some(MenuVerb::Add7z));
        assert_eq!(verb_of_switch("extract-here".as_ref()), None);
        assert_eq!(verb_of_switch("--new-window".as_ref()), None);
    }

    #[test]
    fn a_selection_with_a_missing_or_unusable_item_is_refused_whole() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let zip = dir.path().join("pack.zip");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&zip, b"x").unwrap();
        let gone = dir.path().join("gone.txt");
        assert_eq!(refusal(MenuVerb::AddZip, &[a.clone(), zip.clone()]), None);
        let why = refusal(MenuVerb::AddZip, &[a.clone(), gone.clone()]).unwrap();
        assert!(why.contains("\"gone.txt\" no longer exists"), "{why}");
        assert!(why.contains("Nothing was changed"), "{why}");
        assert_eq!(refusal(MenuVerb::ExtractHere, &[zip.clone()]), None);
        let why = refusal(MenuVerb::ExtractHere, &[zip.clone(), a.clone()]).unwrap();
        assert!(why.contains("\"a.txt\" is not an archive"), "{why}");
        let why = refusal(MenuVerb::ExtractDialog, &[gone.clone(), zip]).unwrap();
        assert!(why.contains("no longer exists"), "{why}");
    }

    #[test]
    fn unresolved_items_are_named_in_the_message() {
        let names = |n: usize| (1..=n).map(|i| format!("Item {i}")).collect::<Vec<_>>();
        assert_eq!(names_text(&names(1)), "\"Item 1\"");
        assert_eq!(names_text(&names(2)), "\"Item 1\" and \"Item 2\"");
        assert_eq!(names_text(&names(3)), "\"Item 1\", \"Item 2\" and \"Item 3\"");
        assert_eq!(names_text(&names(5)), "\"Item 1\", \"Item 2\", \"Item 3\" and 2 more");
        let text = unresolved_message(MenuVerb::AddZip, &["This PC".into()]);
        assert!(text.contains("\"This PC\" is not a file or folder on disk"), "{text}");
        assert!(text.starts_with("\"Add to \"<name>.zip\"\" did not run"), "{text}");
        let text = drop_failure_message(MenuVerb::ExtractHere, "Explorer passed an empty selection");
        assert_eq!(
            text,
            "\"Extract here\" did not run: Explorer passed an empty selection. Nothing was changed; select the items again and try once more."
        );
    }

    #[test]
    fn add_names_follow_the_item_or_its_folder() {

        let dir = tempfile::tempdir().unwrap();
        let shoot = dir.path().join("Shoot 2026");
        std::fs::create_dir_all(shoot.join("raw")).unwrap();
        std::fs::write(shoot.join("a.tar.gz"), b"x").unwrap();
        std::fs::write(shoot.join("photo.jpg"), b"x").unwrap();
        std::fs::write(shoot.join(".hidden"), b"x").unwrap();

        assert_eq!(archive_place(&[shoot.join("photo.jpg")]), (shoot.clone(), "photo".into()));
        assert_eq!(archive_place(&[shoot.join("a.tar.gz")]), (shoot.clone(), "a.tar".into()));
        assert_eq!(archive_place(&[shoot.join(".hidden")]), (shoot.clone(), ".hidden".into()));
        assert_eq!(archive_place(&[shoot.join("raw")]), (shoot.clone(), "raw".into()));
        assert_eq!(
            archive_place(&[shoot.join("photo.jpg"), shoot.join("raw")]),
            (shoot.clone(), "Shoot 2026".into())
        );
        assert_eq!(
            archive_place(&[PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\b.txt")]).1,
            "Archive"
        );
    }
}
