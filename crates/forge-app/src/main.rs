#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod app;
mod app_icon;
mod archive_edit;
mod archive_extract;
mod archive_identity;
mod archive_out;
mod archive_ui;
mod batch_export;
mod batch_rename;
mod breadcrumb;
mod collections_ui;
mod columns_view;
mod clip_worker;
mod commands;
mod cut_watch;
mod crash;
mod default_app;
mod delivery_meta;
mod delivery_presets;
mod dialogs;
mod dnd;
mod dragout;
mod export_assoc;
mod extra_tools_ui;
mod ffmpeg_setup;
mod file_chooser;
mod folder_sizes;
mod fonts;
mod git_status;
mod gps_ui;
mod icons;
mod ingest_ui;
mod instance;
mod layouts;
mod library;
mod media_durations;
mod media_meta;
mod meta_edit;
mod meta_export;
mod modal;
mod notices;
mod ops_ui;
mod pane;
mod path_probe;
mod palette;
mod paste_key;
mod platform;
mod portal_daemon;
mod preview;
mod quicklook;
mod replace_ui;
mod search_ui;
mod selection;
mod tags_ui;
mod watermark;
mod terminal;
mod settings;
mod shell_actions;
mod shell_sync;
mod settings_ui;
mod sidebar;
mod similar;
mod startup;
// The automation hook exists only in debug builds or with the `automation` feature;
// release builds get an inert stub with the same surface.
#[cfg(any(debug_assertions, feature = "automation"))]
mod testhook;
#[cfg(not(any(debug_assertions, feature = "automation")))]
#[path = "testhook_off.rs"]
mod testhook;
mod theme;
mod thumbs;
mod tools_ui;
mod updater;
mod video_ui;
mod viewer;
mod viewer_host;
mod virtual_copy;
mod views;
mod watcher;
mod xwayland;

use tracing_subscriber::{EnvFilter, fmt, prelude::*};

/// Installer / uninstaller switches: each does its job and exits without opening a window.
fn run_switch(argument: &std::ffi::OsStr) -> Option<anyhow::Result<String>> {
    let exe = || std::env::current_exe().map_err(anyhow::Error::from);
    Some(match argument.to_str()? {
        "--register-context-menu" => exe()
            .and_then(|exe| forge_win::register_context_menu(exe).map_err(Into::into))
            .map(|()| "Explorer context menu registered.".into()),
        "--unregister-context-menu" => forge_win::unregister_context_menu()
            .map_err(Into::into)
            .map(|()| "Explorer context menu removed.".into()),
        "--unregister-default-folder" => forge_win::unregister_default_folder_handler()
            .map_err(Into::into)
            .map(|()| "Default folder and drive handlers restored.".into()),
        "--register-file-types" => exe()
            .and_then(|exe| {
                forge_win::register_file_types(exe, &default_app::file_types()).map_err(Into::into)
            })
            .map(|()| {
                "Photo file types registered; confirm the default in Settings > Default apps.".into()
            }),
        "--unregister-file-types" => forge_win::unregister_file_types()
            .map_err(Into::into)
            .map(|()| "Photo file types removed.".into()),
        "--register-archive-types" => exe()
            .and_then(|exe| {
                forge_win::register_archive_types(exe, &default_app::archive_file_types())
                    .map_err(Into::into)
            })
            .map(|()| {
                "Archive file types registered; confirm the default in Settings > Default apps."
                    .into()
            }),
        "--unregister-archive-types" => forge_win::unregister_archive_types()
            .map_err(Into::into)
            .map(|()| "Archive file types removed.".into()),
        "--register-archive-menu" => exe()
            .and_then(|exe| {
                forge_win::register_archive_menu(exe, &default_app::archive_extensions())
                    .map_err(Into::into)
            })
            .map(|()| "ZXraw menu added to Explorer's right-click menu.".into()),
        "--unregister-archive-menu" => forge_win::unregister_archive_menu()
            .map_err(Into::into)
            .map(|()| "ZXraw menu removed from Explorer's right-click menu.".into()),
        #[cfg(target_os = "linux")]
        "--make-default-everywhere" => {
            let paths = settings::Paths::resolve();
            default_app::linux::run(
                &paths.config,
                default_app::linux::LinuxAction::MakeDefaultEverywhere,
            )
            .map_err(anyhow::Error::msg)
        }
        #[cfg(target_os = "linux")]
        "--restore-all-defaults" => {
            let paths = settings::Paths::resolve();
            default_app::linux::run(
                &paths.config,
                default_app::linux::LinuxAction::RestoreAllDefaults,
            )
            .map_err(anyhow::Error::msg)
        }
        #[cfg(target_os = "linux")]
        "--enable-file-chooser-portal" => {
            let paths = settings::Paths::resolve();
            default_app::linux::run(
                &paths.config,
                default_app::linux::LinuxAction::FileChooserPortal(true),
            )
            .map_err(anyhow::Error::msg)
        }
        #[cfg(target_os = "linux")]
        "--disable-file-chooser-portal" => {
            let paths = settings::Paths::resolve();
            default_app::linux::run(
                &paths.config,
                default_app::linux::LinuxAction::FileChooserPortal(false),
            )
            .map_err(anyhow::Error::msg)
        }
        _ => return None,
    })
}

/// How long a process started by the Explorer menu waits for Explorer to drop the selection.
const MENU_DROP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The launch this process handles: the command line, or for a process COM started for the
/// Explorer menu (`--shell-verb <name> -Embedding`), the menu command on the items Explorer
/// dropped on it. `None`: the menu started it but nothing came, so there is nothing to do.
fn read_launch() -> Option<instance::Launch> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let Some(verb) = forge_win::shell_verb_server::verb_of_activation(&args) else {
        return Some(instance::Launch::from_env());
    };
    match forge_win::shell_verb_server::serve_drop(verb, MENU_DROP_WAIT) {
        Ok(dropped) if dropped.failure.is_some() => {
            let why = dropped.failure.unwrap_or_default();
            instance::report_error(&shell_actions::drop_failure_message(verb, &why));
            None
        }
        Ok(dropped) if !dropped.unresolved.is_empty() => {
            // Running on the other items alone would quietly make, say, an archive of only
            // part of the selection.
            instance::report_error(&shell_actions::unresolved_message(verb, &dropped.unresolved));
            None
        }
        Ok(dropped) if !dropped.paths.is_empty() => Some(instance::Launch {
            paths: dropped.paths.into_iter().map(Into::into).collect(),
            new_window: false,
            action: Some(verb),
        }),
        Ok(_) => None,

        Err(error) => {
            tracing::warn!("the Explorer menu command {} failed: {error}", verb.name());
            None
        }
    }
}

fn main() -> eframe::Result {
    startup::init_timing();
    let cli_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(first) = cli_args.first() {
        if first == "--file-chooser" {
            if let Err(error) = file_chooser::run_cli(&cli_args[1..]) {
                eprintln!("--file-chooser: {error}");
                std::process::exit(1);
            }
            return Ok(());
        }
        if first == "--portal" {
            let paths = settings::Paths::resolve();
            let file = tracing_appender::rolling::daily(&paths.logs, "zxraw-portal.log");
            let (writer, _log_guard) = tracing_appender::non_blocking(file);
            tracing_subscriber::registry()
                .with(EnvFilter::try_from_env("ZXRAW_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
                .with(fmt::layer().with_writer(writer).with_ansi(false))
                .with(fmt::layer().with_writer(std::io::stderr))
                .init();
            if let Err(error) = portal_daemon::run_daemon(&cli_args[1..]) {
                tracing::error!("portal daemon exited with error: {error}");
                eprintln!("--portal: {error}");
                std::process::exit(1);
            }
            return Ok(());
        }
        if let Some(result) = run_switch(first) {
            match result {
                Ok(message) => {
                    println!("{message}");
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("{}: {error}", first.to_string_lossy());
                    std::process::exit(1);
                }
            }
        }
    }

    let paths = settings::Paths::resolve();

    // Rolling daily log file; file paths are only logged at debug level.
    let file = tracing_appender::rolling::daily(&paths.logs, "zxraw.log");
    let (writer, log_guard) = tracing_appender::non_blocking(file);
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_env("ZXRAW_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer().with_writer(writer).with_ansi(false))
        .with(fmt::layer().with_writer(std::io::stderr))
        .init();

    // Read early: it decides whether this launch goes to a running window, and the window
    // opens with the chosen icon instead of switching after.
    let startup = settings::load_json::<settings::Settings>(&paths.config.join("settings.json"));
    let Some(launch) = read_launch() else {
        drop(log_guard);
        return Ok(());
    };
    instance::set_startup_launch(launch.clone());
    // A launch while ZXraw Explorer is running opens in that window (see `instance`). Before
    // anything else touches the registry or the profile, so a handed-over launch is quick.
    let (inbox, _instance_server) = match instance::startup(&launch, &startup) {
        instance::Decision::Exit(code) => {
            drop(log_guard);
            if code == 0 {
                return Ok(());
            }
            std::process::exit(code);
        }
        instance::Decision::Run { inbox, server } => (inbox, server),
    };

    #[cfg(windows)]
    if !testhook::env_requests_automation() {
        // Lets the installer see that the app is running (`AppMutex` in zxraw.iss).
        if let Err(error) = forge_win::process::hold_named_mutex(updater::APP_MUTEX) {
            tracing::warn!("could not create the app mutex: {error}");
        }
        match std::env::current_exe() {
            Ok(current_exe) => match forge_win::refresh_if_registered(&current_exe) {
                Ok(true) => tracing::info!("refreshed the Explorer context-menu command path"),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!("could not refresh the Explorer context-menu command: {error}")
                }
            },
            Err(error) => {
                tracing::warn!(
                    "could not determine the executable path for context-menu refresh: {error}"
                )
            }
        }
        default_app::refresh_registration();
        default_app::refresh_archive_registration();

        match std::env::current_exe() {
            Ok(current_exe) => match forge_win::refresh_default_folder_handler(&current_exe) {
                Ok(true) => tracing::info!("refreshed the default-folder command path"),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!("could not refresh the default-folder command: {error}")
                }
            },
            Err(error) => tracing::warn!(
                "could not determine the executable path for folder refresh: {error}"
            ),
        }
    }

    let default_hook = std::panic::take_hook();
    let crash_dir = paths.data.join("crashes");
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        let message = crash::panic_message(info.payload());
        let location = info.location().map(|location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        });
        crash::write_crash_report(
            &crash_dir,
            &message,
            location.as_deref(),
            &std::backtrace::Backtrace::force_capture(),
        );
        default_hook(info);
    }));
    tracing::info!("ZXraw Explorer {} starting", env!("CARGO_PKG_VERSION"));
    let pending_crash = crash::pending_crash_report(&paths);
    if let Some(report) = &pending_crash {
        tracing::warn!(
            "the previous session ended with a crash; report saved at {}",
            report.display()
        );
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("ZXraw Explorer")
        .with_inner_size([1360.0, 840.0])
        .with_min_inner_size([640.0, 400.0])
        .with_icon(app_icon::icon_data(*startup.app_icon))
        .with_drag_and_drop(true);
    // Wayland app id, matching packaging/linux/zxraw.desktop (X11 uses WM_CLASS `zxraw`, from
    // the binary name). Linux only: eframe also derives its storage folder from the app id.
    #[cfg(target_os = "linux")]
    {
        viewport = viewport.with_app_id("zxraw");
    }
    let hidden = testhook::hide_window();
    if hidden {
        // Automated runs open on a private desktop that is never shown, so nobody can see or
        // click them (see `testhook::hide_window`). Their geometry is not saved.
        let desktop = format!("zxraw-automation-{}", std::process::id());
        if let Err(e) = forge_win::desktop::move_thread_to_private_desktop(&desktop) {
            // Still usable: the window then just appears on the user's desktop.
            tracing::warn!("could not open the automation desktop: {e}");
        }
        viewport = viewport.with_active(false).with_taskbar(false);
    }
    // eframe stores viewport geometry separately from ZXraw's own settings. Keep it in the same
    // throwaway profile when UI automation or an explicit profile is active.
    let persistence_path = (cfg!(any(debug_assertions, feature = "automation"))
        && (testhook::env_requests_automation()
            || std::env::var_os("ZXRAW_PROFILE_DIR").is_some()))
    .then(|| paths.data.join("eframe.ron"));
    // Taken when the app is created, so a retry can tell whether the app started.
    let app_args = std::rc::Rc::new(std::cell::RefCell::new(Some((paths, pending_crash))));
    let run = |preferred_backend: Option<eframe::wgpu::Backends>| {
    // winit's X11 backend under Wayland, for drag and drop (see `xwayland`). Applied in the event
    // loop builder below. Read here, so a setting change takes effect at the next start.
    let use_x11 = xwayland::wanted(startup.use_xwayland);
    if use_x11 {
        tracing::info!("starting through XWayland (winit X11 backend) for drag and drop");
    }
        // A saved maximized state is applied after the window is created, not by winit, so the
        // hidden window never flashes on screen (see `startup`). Fresh for each attempt.
        let maximize = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let options = eframe::NativeOptions {
            // Sees Ctrl+V even when egui-winit drops it. See `paste_key`.
            event_loop_builder: Some(Box::new(move |builder| {
                #[cfg(windows)]
                {
                    use winit::platform::windows::EventLoopBuilderExtWindows;
                    builder.with_msg_hook(paste_key::msg_hook);
                }
                #[cfg(target_os = "linux")]
                if use_x11 {
                    use winit::platform::x11::EventLoopBuilderExtX11;
                    builder.with_x11();
                }
                #[cfg(not(any(windows, target_os = "linux")))]
                let _ = builder;
                #[cfg(not(target_os = "linux"))]
                let _ = use_x11;
            })),
            viewport: viewport.clone(),
            persistence_path: persistence_path.clone(),
            persist_window: !hidden,
            // Strips `maximized` from the builder so winit does not maximize the hidden window.
            // See `startup::defer_maximized`.
            window_builder: Some(Box::new({
                let maximize = maximize.clone();
                move |builder| {
                    let (builder, maximized) = startup::defer_maximized(builder);
                    maximize.store(maximized, std::sync::atomic::Ordering::Relaxed);
                    builder
                }
            })),
            // Narrowed platform backend skips loading unused drivers at startup.
            // See `startup::wgpu_options_for`.
            wgpu_options: startup::wgpu_options_for(preferred_backend),
            ..Default::default()
        };
        let app_args = app_args.clone();
        let inbox = inbox.clone();
        startup::mark_timing("before_run_native");
        eframe::run_native(
            "ZXraw Explorer",
            options,
            Box::new(move |cc| {
                startup::mark_timing("app_new_start");
                // Maximizes the hidden window while it is cloaked. See `startup::maximize_hidden`.
                if maximize.load(std::sync::atomic::Ordering::Relaxed) {
                    startup::maximize_hidden(cc);
                }
                startup::register_dialog_owner(cc);
                let (paths, pending_crash) = app_args
                    .borrow_mut()
                    .take()
                    .expect("the app is created once per run");
                let mut app = app::ZxrawApp::new(cc, paths, pending_crash);
                app.os_drop.handle = startup::register_drop_target(cc);
                if let Some(inbox) = &inbox {
                    instance::attach(cc, inbox, hidden);
                }
                app.instance = inbox.clone();
                startup::mark_timing("app_new_end");
                Ok(Box::new(app))
            }),
        )
    };
    let preferred_backend = startup::preferred_backend_by_default();
    let result = run(preferred_backend);
    if startup::retry_with_default_backends(
        preferred_backend.is_some(),
        app_args.borrow().is_none(),
        &result,
    ) {
        if let Err(error) = &result {
            tracing::warn!(
                "preferred graphics backend setup failed ({error}); relaunching with the default graphics backends"
            );
        }
        drop(_instance_server);
        drop(log_guard);
        match startup::relaunch_with_default_backends() {
            Ok(0) => return Ok(()),
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("could not relaunch with default graphics backends: {error}");
                return result;
            }
        }
    }
    // "Restart now" after an update: the new copy starts once this window has closed, its
    // settings are saved and its single-instance pipe is gone, so it opens its own window.
    drop(_instance_server);
    updater::relaunch_after_exit();
    result
}
