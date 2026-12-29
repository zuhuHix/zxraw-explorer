//! Windows shell integration for ZXraw Explorer.
//!
//! Every public function compiles on every platform. Linux has real backends for the
//! Recycle Bin (freedesktop.org Trash), shell open/reveal/properties, drives and file ids,
//! processes, single instance, HTTP and the file clipboard; see "Platform layer on Linux" in
//! docs/ARCHITECTURE.md. Elsewhere, and for the Windows-only integration modules, the
//! fallible functions return [`WinError::Unsupported`] and the infallible ones return an
//! empty result, so the rest of the workspace can call them unconditionally.
//!
//! * [`shell`] — Recycle Bin, ShellExecute open / Open-with / Properties, Explorer reveal,
//!   known folders.
//! * [`drives`] — drive enumeration with per-drive timeouts, [`DriveWatcher`] polling.
//! * [`files`] — attributes, hard-link count, volume serial, removable check.
//! * [`restart`] — which processes hold a file open (Restart Manager).
//! * [`process`] — launching external tools without a shell.
//! * [`http`] — HTTPS downloads through WinHTTP (the optional FFmpeg download and the
//!   update check).
//! * [`network`] — connecting to network shares through Windows' own sign-in dialog.
//! * [`desktop`] — a private, invisible desktop for automated UI runs.
//! * [`window`] — window placement that never flashes on screen (hidden maximize).
//! * [`xdg_apps`] — Linux default apps (`mimeapps.list`) and the applications menu entry.
//! * `xdnd` (Linux only) — X11 drag and drop: the drop target behind [`drop_target`], the
//!   pointer query for hovers, and the drag-out source.
//! * Opt-in per-user integration: the folder context menu and photo file types
//!   ("Open with" / Settings > Default apps).

use std::path::PathBuf;

use thiserror::Error;

pub mod archive_menu;
mod clipboard;
#[cfg(all(test, windows))]
mod clipboard_test_support;
pub mod desktop;
pub mod dragout;
pub mod drop_target;
pub mod drives;
pub mod ext_search;
pub mod file_descriptor;
mod file_types;
pub mod files;
pub mod http;
mod integration;
pub mod linux_portal;
pub mod network;
pub mod process;
pub mod recycle;
pub mod restart;
pub mod shell;
pub mod shell_notify;
pub mod shell_verb_server;
pub mod single_instance;
mod user_choice;
pub mod virtual_files;
pub mod virtual_source;
pub mod watch;
pub mod window;
pub mod xdg_apps;
#[cfg(target_os = "linux")]
#[path = "xdnd_linux.rs"]
pub mod xdnd;

pub use clipboard::{
    ClipboardEffect, ClipboardRead, ClipboardToken, clear_if_owned_files, clear_if_token, clipboard_has_text,
    clipboard_sequence, get_files, get_files_and_owner, is_paste_keydown, replace_files_if_token, set_files_if_unchanged,
    set_files, set_files_without_text,
};
pub use archive_menu::{
    MenuVerb, archive_menu_registered, refresh_archive_menu_if_registered, register_archive_menu,
    unregister_archive_menu,
};
pub use drives::{DriveInfo, DriveKind, list_drives};
pub use file_types::{
    DefaultApp, FileType, archive_types_registered, default_app, file_types_registered,
    open_default_apps_settings, refresh_archive_types_if_registered,
    refresh_file_types_if_registered, register_archive_types, register_file_types,
    unregister_archive_types, unregister_file_types,
};
pub use files::{
    file_id, hard_link_count, is_removable, physical_disks, set_attributes, volume_serial,
};
pub use integration::{
    default_folder_handler_enabled, is_registered, refresh_default_folder_handler,
    refresh_if_registered, register_context_menu, register_default_folder_handler,
    unregister_context_menu, unregister_default_folder_handler,
};
pub use process::launch;
pub use recycle::{
    DeleteFailure, DeleteObserver, DeleteProgress, DeleteReport, DeleteStage, ItemIdentity, TELL_EVERY,
    delete_confirmed_items, delete_items_permanently, recycle_items, set_dialog_owner,
};
pub use restart::{file_locking_processes, processes_using};
pub use shell::{
    is_openable_url, known_folders, open_default, open_folder_in_explorer, open_url,
    open_with_dialog, recycle, recycle_result,
    recycle_sandbox_active, recycle_to_sandbox, reveal_in_explorer, set_recycle_sandbox,
    set_shortcut_icon, show_properties,
};
pub use user_choice::{
    FileTypeDefaultReport, FileTypeDefaultResult, restore_file_type_defaults,
    set_file_type_defaults,
};
pub use watch::{DriveEvent, DriveWatcher, drive_change_watcher};

/// Errors from Windows shell calls.
#[derive(Debug, Error)]
pub enum WinError {
    /// The operation only exists on Windows.
    #[error("not supported on this platform")]
    Unsupported,
    /// A Win32 / COM call failed. `code` is the HRESULT or Win32 error code.
    #[error("{op} failed (0x{code:08X}): {message}")]
    Api {
        op: &'static str,
        code: u32,
        message: String,
    },
    /// A filesystem or process operation failed for a specific path.
    #[error("{op} failed for {}: {source}", path.display())]
    Io {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The shell reported that the user or system aborted part of the operation.
    #[error("{op}: the operation was aborted or only partly completed")]
    Aborted { op: &'static str },
    /// Some items were not deleted; the message names the first and why.
    #[error("not deleted: {0}")]
    NotDeleted(String),
    /// The argument is not usable for this operation.
    #[error("invalid argument: {0}")]
    Invalid(String),
}

pub type Result<T, E = WinError> = std::result::Result<T, E>;

/// Encodes a path as NUL-terminated UTF-16 for Win32 calls.
#[cfg(windows)]
pub(crate) fn to_wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Converts a Win32 error into [`WinError::Api`].
#[cfg(windows)]
pub(crate) fn api_err(op: &'static str, e: windows::core::Error) -> WinError {
    WinError::Api {
        op,
        code: e.code().0 as u32,
        message: e.message(),
    }
}

/// Last OS error for `path`, as [`WinError::Io`].
#[cfg(windows)]
pub(crate) fn last_io_err(op: &'static str, path: &std::path::Path) -> WinError {
    WinError::Io {
        op,
        path: path.to_path_buf(),
        source: std::io::Error::last_os_error(),
    }
}
