//! Modal shown when unmounting or ejecting a drive fails because the drive is in use.
//!
//! Lists the processes holding open files or working directories on the mount and lets the
//! user retry, gracefully close the blocking apps (escalating to force-close if any ignore
//! `SIGTERM`), or force-unmount the drive.

use std::path::PathBuf;

use egui::{Key, RichText};

use super::{Drive, DriveOpResult, start_unmount_action};
use crate::app::ZxrawApp;
use crate::theme;

/// How to execute an unmount attempt from [`start_unmount_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnmountAction {
    /// Normal safe unmount/eject.
    Normal,
    /// Close listed external PIDs (`SIGTERM`, or `SIGKILL` if `force_kill`) then safe unmount.
    CloseAndUnmount { pids: Vec<u32>, force_kill: bool },
    /// Force/lazy unmount (`udisksctl unmount --force` / `gio mount -f`).
    ForceUnmount,
    /// Re-scan blocking processes without unmounting.
    RefreshBlockers,
}

#[derive(Debug, Clone)]
pub struct UnmountBusyDialog {
    pub drive: Drive,
    pub label: String,
    pub eject: bool,
    pub blockers: Vec<forge_win::drives::MountBlocker>,
    pub message: String,
    /// In-progress status line while a worker thread is running.
    pub working: Option<String>,
    /// True after a graceful `SIGTERM` left at least one blocker running, so the next click
    /// offers escalating to `SIGKILL`.
    pub tried_graceful_close: bool,
}

impl UnmountBusyDialog {
    pub fn open_or_update(
        slot: &mut Option<Self>,
        drive: Drive,
        label: String,
        eject: bool,
        blockers: Vec<forge_win::drives::MountBlocker>,
        message: String,
        tried_graceful_close: bool,
    ) {
        let prev_tried = slot
            .as_ref()
            .filter(|d| d.drive.root == drive.root)
            .map(|d| d.tried_graceful_close)
            .unwrap_or(false);
        *slot = Some(Self {
            drive,
            label,
            eject,
            blockers,
            message,
            working: None,
            tried_graceful_close: prev_tried || tried_graceful_close,
        });
    }

    pub fn external_pids(&self) -> Vec<u32> {
        self.blockers
            .iter()
            .filter(|b| !b.is_self)
            .map(|b| b.pid)
            .collect()
    }
}

/// Applies the result of a background unmount / refresh-blockers action to `app`.
pub(crate) fn handle_unmount_result(
    app: &mut ZxrawApp,
    drive: Drive,
    label: String,
    eject: bool,
    blockers: Vec<forge_win::drives::MountBlocker>,
    tried_graceful_close: bool,
    result: Result<forge_win::drives::UnmountOutcome, String>,
) {
    app.sidebar.busy_drives.remove(&drive.root);
    let close_if_same = |slot: &mut Option<UnmountBusyDialog>, root: &PathBuf| {
        if slot.as_ref().is_some_and(|d| &d.drive.root == root) {
            *slot = None;
        }
    };
    match result {
        Ok(forge_win::drives::UnmountOutcome::Ejected) => {
            close_if_same(&mut app.sidebar.unmount_busy, &drive.root);
            app.toast(format!("Safely ejected {label}"));
            app.sidebar.refresh_drives_now();
        }
        Ok(forge_win::drives::UnmountOutcome::Unmounted) => {
            close_if_same(&mut app.sidebar.unmount_busy, &drive.root);
            app.toast(format!("Unmounted {label}"));
            app.sidebar.refresh_drives_now();
        }
        Err(e) => {
            let dialog_open_for_drive = app
                .sidebar
                .unmount_busy
                .as_ref()
                .is_some_and(|d| d.drive.root == drive.root);
            if forge_win::drives::is_unmount_busy_error(&e) || dialog_open_for_drive {
                UnmountBusyDialog::open_or_update(
                    &mut app.sidebar.unmount_busy,
                    drive,
                    label,
                    eject,
                    blockers,
                    e,
                    tried_graceful_close,
                );
            } else {
                app.toast_err(format!("Could not unmount {label}: {e}"));
            }
        }
    }
}

/// Applies the result of a blocker-only refresh to an open busy-unmount modal.
pub(crate) fn handle_blockers_refreshed(
    app: &mut ZxrawApp,
    root: PathBuf,
    blockers: Vec<forge_win::drives::MountBlocker>,
) {
    app.sidebar.busy_drives.remove(&root);
    if let Some(d) = app.sidebar.unmount_busy.as_mut()
        && d.drive.root == root
    {
        d.blockers = blockers;
        d.working = None;
        if d.blockers.iter().all(|b| b.is_self) {
            d.tried_graceful_close = false;
        }
    }
}

/// Renders the "Drive is in use" modal when open.
pub fn dialog(app: &mut ZxrawApp, ctx: &egui::Context) {
    let Some(dlg) = app.sidebar.unmount_busy.as_mut() else {
        return;
    };
    let esc = ctx.input(|i| i.key_pressed(Key::Escape));
    let mut trigger: Option<(Drive, bool, UnmountAction, String)> = None;
    let mut cancel = false;

    let verb = if dlg.eject { "eject" } else { "unmount" };
    let busy = dlg.working.is_some();
    let external_pids = dlg.external_pids();

    let resp = egui::Modal::new(egui::Id::new("drive-unmount-busy")).show(ctx, |ui| {
        ui.set_width(480.0);
        ui.heading(format!("Could not {verb} {}", dlg.label));
        ui.label(
            RichText::new(dlg.drive.root.display().to_string())
                .small()
                .color(theme::muted(ui)),
        );
        ui.add_space(6.0);
        ui.label(&dlg.message);
        ui.add_space(8.0);

        if dlg.blockers.is_empty() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(
                        "No user-owned processes were found holding this drive open. \
                         It may be in use by another user, a system service, or a pending write.",
                    )
                    .small()
                    .color(theme::muted(ui)),
                );
            });
        } else {
            let count = dlg.blockers.len();
            ui.label(
                RichText::new(format!(
                    "Open in {count} {}:",
                    if count == 1 { "process" } else { "processes" }
                ))
                .strong(),
            );
            ui.add_space(4.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .max_height(190.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for b in &dlg.blockers {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&b.name).strong());
                                ui.label(
                                    RichText::new(format!("PID {}", b.pid))
                                        .small()
                                        .color(theme::muted(ui)),
                                );
                                if b.is_self {
                                    ui.label(
                                        RichText::new("(ZXraw Explorer)")
                                            .small()
                                            .color(theme::muted(ui)),
                                    );
                                }
                            });
                            for p in &b.paths {
                                ui.label(
                                    RichText::new(format!("  {p}"))
                                        .small()
                                        .color(theme::muted(ui)),
                                );
                            }
                            ui.add_space(4.0);
                        }
                    });
            });
        }

        if let Some(status) = &dlg.working {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(status);
            });
        }

        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            if !external_pids.is_empty() {
                let force_kill = dlg.tried_graceful_close;
                let btn_label = if force_kill {
                    "Force close apps & unmount"
                } else {
                    "Close apps & unmount"
                };
                let tip = if force_kill {
                    "Sends SIGTERM then SIGKILL to the listed apps and retries unmounting."
                } else {
                    "Asks the listed apps to close cleanly (SIGTERM) and retries unmounting."
                };
                let btn = if force_kill {
                    egui::Button::new(RichText::new(btn_label).color(ui.visuals().error_fg_color))
                } else {
                    egui::Button::new(btn_label)
                };
                if ui
                    .add_enabled(!busy, btn)
                    .on_hover_text(tip)
                    .clicked()
                {
                    let status = if force_kill {
                        "Force closing blocking apps and unmounting…"
                    } else {
                        "Closing blocking apps and unmounting…"
                    };
                    trigger = Some((
                        dlg.drive.clone(),
                        dlg.eject,
                        UnmountAction::CloseAndUnmount {
                            pids: external_pids.clone(),
                            force_kill,
                        },
                        status.into(),
                    ));
                }
            }

            if ui.add_enabled(!busy, egui::Button::new("Retry")).clicked() {
                trigger = Some((
                    dlg.drive.clone(),
                    dlg.eject,
                    UnmountAction::Normal,
                    format!("Retrying {verb}…"),
                ));
            }

            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(
                        RichText::new("Force unmount").color(ui.visuals().error_fg_color),
                    ),
                )
                .on_hover_text(
                    "Unmounts immediately even while files are open (udisksctl --force / gio -f). \
                     Unsaved writes may be lost.",
                )
                .clicked()
            {
                trigger = Some((
                    dlg.drive.clone(),
                    dlg.eject,
                    UnmountAction::ForceUnmount,
                    "Force unmounting…".into(),
                ));
            }

            if ui
                .add_enabled(!busy, egui::Button::new("Refresh"))
                .on_hover_text("Re-scan which processes are using this drive")
                .clicked()
            {
                trigger = Some((
                    dlg.drive.clone(),
                    dlg.eject,
                    UnmountAction::RefreshBlockers,
                    "Scanning open files…".into(),
                ));
            }

            if ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked() || (!busy && esc) {
                cancel = true;
            }
        });
    });

    if let Some((drive, eject, action, status)) = trigger {
        if let Some(d) = app.sidebar.unmount_busy.as_mut() {
            d.working = Some(status);
        }
        start_unmount_action(app, drive, eject, action, ctx);
    } else if cancel || (!busy && resp.should_close()) {
        app.sidebar.unmount_busy = None;
    }
}

/// Runs the requested [`UnmountAction`] on a background thread and returns the [`DriveOpResult`].
pub(crate) fn run_unmount_action_bg(
    drive: Drive,
    label: String,
    eject: bool,
    action: UnmountAction,
) -> DriveOpResult {
    match action {
        UnmountAction::RefreshBlockers => {
            let blockers = forge_win::drives::find_mount_blockers(&drive.root);
            DriveOpResult::BlockersRefreshed {
                root: drive.root,
                blockers,
            }
        }
        UnmountAction::Normal => {
            let result = forge_win::drives::unmount_drive_with_options(
                &drive.root,
                drive.mount_uri.as_deref(),
                drive.device.as_deref(),
                eject,
                false,
            )
            .map_err(|e| match e {
                forge_win::WinError::Api { message, .. } => message,
                other => other.to_string(),
            });
            let blockers = match &result {
                Err(msg) if forge_win::drives::is_unmount_busy_error(msg) => {
                    forge_win::drives::find_mount_blockers(&drive.root)
                }
                _ => Vec::new(),
            };
            DriveOpResult::Unmounted {
                drive,
                label,
                eject,
                blockers,
                tried_graceful_close: false,
                result,
            }
        }
        UnmountAction::ForceUnmount => {
            let result = forge_win::drives::unmount_drive_with_options(
                &drive.root,
                drive.mount_uri.as_deref(),
                drive.device.as_deref(),
                eject,
                true,
            )
            .map_err(|e| match e {
                forge_win::WinError::Api { message, .. } => message,
                other => other.to_string(),
            });
            let blockers = if result.is_err() {
                forge_win::drives::find_mount_blockers(&drive.root)
            } else {
                Vec::new()
            };
            DriveOpResult::Unmounted {
                drive,
                label,
                eject,
                blockers,
                tried_graceful_close: false,
                result,
            }
        }
        UnmountAction::CloseAndUnmount { pids, force_kill } => {
            let close_report = forge_win::drives::close_mount_blockers(&pids, force_kill);
            let result = forge_win::drives::unmount_drive_with_options(
                &drive.root,
                drive.mount_uri.as_deref(),
                drive.device.as_deref(),
                eject,
                false,
            )
            .map_err(|e| match e {
                forge_win::WinError::Api { message, .. } => message,
                other => other.to_string(),
            });
            let blockers = if result.is_err() {
                forge_win::drives::find_mount_blockers(&drive.root)
            } else {
                Vec::new()
            };
            let result = match result {
                Ok(ok) => Ok(ok),
                Err(msg) if !close_report.still_running.is_empty() && !force_kill => Err(format!(
                    "{msg} Some apps ignored the close request — you can force close them or force unmount."
                )),
                Err(msg) => Err(msg),
            };
            DriveOpResult::Unmounted {
                drive,
                label,
                eject,
                blockers,
                tried_graceful_close: !force_kill,
                result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_drive(root: &str) -> Drive {
        Drive {
            root: PathBuf::from(root),
            label: "MSI DATAMAG".into(),
            kind: "Removable",
            total: 0,
            free: 0,
            available: true,
            remote: None,
            device: Some("/dev/sda1".into()),
            mount_uri: None,
            can_unmount: true,
            can_eject: true,
            mounted: true,
        }
    }

    #[test]
    fn external_pids_excludes_self_and_sticky_graceful_flag_preserves_escalation() {
        let mut slot = None;
        let blockers = vec![
            forge_win::drives::MountBlocker {
                pid: 4242,
                name: "antigravity".into(),
                paths: vec!["working folder (root)".into()],
                is_self: false,
            },
            forge_win::drives::MountBlocker {
                pid: 9999,
                name: "zxraw".into(),
                paths: vec!["clip.mp4".into()],
                is_self: true,
            },
        ];

        UnmountBusyDialog::open_or_update(
            &mut slot,
            sample_drive("/run/media/zuhu/MSI DATAMAG"),
            "MSI DATAMAG".into(),
            true,
            blockers.clone(),
            "The drive is in use.".into(),
            false,
        );
        let d = slot.as_ref().unwrap();
        assert_eq!(d.external_pids(), vec![4242]);
        assert!(!d.tried_graceful_close);

        // After a graceful close attempt leaves the drive busy, escalation flag turns on
        // and stays on across a subsequent Retry on the same drive.
        UnmountBusyDialog::open_or_update(
            &mut slot,
            sample_drive("/run/media/zuhu/MSI DATAMAG"),
            "MSI DATAMAG".into(),
            true,
            blockers.clone(),
            "Still busy.".into(),
            true,
        );
        assert!(slot.as_ref().unwrap().tried_graceful_close);

        UnmountBusyDialog::open_or_update(
            &mut slot,
            sample_drive("/run/media/zuhu/MSI DATAMAG"),
            "MSI DATAMAG".into(),
            true,
            blockers,
            "Still busy.".into(),
            false,
        );
        assert!(slot.as_ref().unwrap().tried_graceful_close);

        // Opening for a different drive resets the escalation flag.
        UnmountBusyDialog::open_or_update(
            &mut slot,
            sample_drive("/run/media/zuhu/OTHER"),
            "OTHER".into(),
            false,
            Vec::new(),
            "The drive is in use.".into(),
            false,
        );
        assert!(!slot.as_ref().unwrap().tried_graceful_close);
    }
}
