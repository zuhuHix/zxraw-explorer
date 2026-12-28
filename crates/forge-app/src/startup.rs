//! Startup window, graphics backend fast-path, and optional timing probe.
//!
//! Two things made the first launch slow and ugly:
//! - eframe creates the window hidden. When the saved state is maximized, winit maximizes it
//!   while it is still hidden with `ShowWindow(SW_MAXIMIZE)` and hides it again, so a blank
//!   window flashed on screen several times. We keep `maximized` away from winit and maximize
//!   the hidden window ourselves, cloaked (see [`maximize_hidden`]).
//! - eframe's default wgpu setup probes every graphics backend (Vulkan + DX12 + GL/EGL),
//!   loading unused drivers on cold starts. We narrow to a single fast default backend per
//!   platform — DX12 on Windows, Vulkan on Linux (see [`preferred_backend_by_default`] and
//!   [`wgpu_options_for`]). If that setup fails before the app starts, main retries with
//!   eframe's default backends (see [`retry_with_default_backends`]).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu::Backends;
use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};

static STARTUP_T0: OnceLock<Option<Instant>> = OnceLock::new();
static FIRST_FRAME_MARKED: AtomicBool = AtomicBool::new(false);

/// Records the process start instant when `ZXRAW_STARTUP_TIMING=1` is set.
pub fn init_timing() {
    let _ = STARTUP_T0.get_or_init(|| {
        std::env::var_os("ZXRAW_STARTUP_TIMING")
            .is_some_and(|v| v == "1")
            .then(Instant::now)
    });
}

/// Logs elapsed milliseconds since [`init_timing`] when `ZXRAW_STARTUP_TIMING=1` is active.
pub fn mark_timing(stage: &str) {
    if let Some(Some(t0)) = STARTUP_T0.get() {
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        tracing::info!("startup timing: {stage} at {ms:.1} ms");
        eprintln!("[zxraw-startup] {stage}: {ms:.1} ms");
    }
}

/// Logs the first painted frame once when `ZXRAW_STARTUP_TIMING=1` is active.
pub fn mark_first_frame() {
    if !FIRST_FRAME_MARKED.swap(true, Ordering::Relaxed) {
        mark_timing("first_frame");
    }
}

/// Takes `maximized` out of the builder so winit does not maximize the hidden window.
///
/// Returns the builder without it, and `true` when the window should be maximized later with
/// [`maximize_hidden`].
pub fn defer_maximized(mut builder: egui::ViewportBuilder) -> (egui::ViewportBuilder, bool) {
    if builder.maximized == Some(true) {
        builder.maximized = None;
        (builder, true)
    } else {
        (builder, false)
    }
}

/// Maximizes the hidden main window while it is cloaked, so the first shown frame is already
/// maximized. Falls back to egui's own maximize command when the native call is not possible.
pub fn maximize_hidden(cc: &eframe::CreationContext<'_>) {
    if !cfg!(windows) {
        return maximize_through_egui(cc);
    }
    let hwnd = match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        Ok(_) => {
            tracing::warn!("window is not a Win32 window; maximizing through egui instead");
            return maximize_through_egui(cc);
        }
        Err(error) => {
            tracing::warn!("could not read the window handle ({error}); maximizing through egui");
            return maximize_through_egui(cc);
        }
    };
    if let Err(error) = forge_win::window::maximize_hidden(hwnd) {
        tracing::warn!("could not maximize the hidden window ({error}); trying to uncloak it");
        if let Err(error) = forge_win::window::uncloak(hwnd) {
            tracing::warn!("could not uncloak the window ({error}); window may stay invisible");
        }
        maximize_through_egui(cc);
    }
}

/// Makes the main window the owner of the shell dialogs ZXraw still shows (the
/// administrator permission prompt of a delete), so they open in front of it.
pub fn register_dialog_owner(cc: &eframe::CreationContext<'_>) {
    if !cfg!(windows) {
        return;
    }
    match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => forge_win::set_dialog_owner(handle.hwnd.get()),
        _ => tracing::warn!("no Win32 window handle; shell dialogs will open without an owner"),
    }
}

fn maximize_through_egui(cc: &eframe::CreationContext<'_>) {
    cc.egui_ctx
        .send_viewport_cmd(egui::ViewportCommand::Maximized(true));
}

/// Sentinel set when relaunching after a narrowed single-backend wgpu setup fails,
/// avoiding winit's `EventLoopError::RecreationAttempt` in the same process.
pub const WGPU_DEFAULT_ENV: &str = "ZXRAW_WGPU_DEFAULT";

/// Platform-default single wgpu backend to skip multi-driver probing on cold starts.
/// Returns `None` when `WGPU_BACKEND` or [`WGPU_DEFAULT_ENV`] is set so eframe uses its
/// default backends.
///
/// - Windows: DX12 (hardware adapter preferred, WARP fallback, relaunch with defaults on error).
/// - Linux: Vulkan on real displays (skips GL/EGL probing; relaunches with eframe's default
///   backends via [`relaunch_with_default_backends`] if Vulkan is unavailable), and GL under
///   headless `Xvfb` (`ZXRAW_PRIVATE_DISPLAY`) where DRI3/Vulkan surfaces are absent.
pub fn preferred_backend_by_default() -> Option<Backends> {
    preferred_backend_with_env(
        std::env::var_os("WGPU_BACKEND").as_deref(),
        std::env::var_os(WGPU_DEFAULT_ENV).as_deref(),
        std::env::var_os("ZXRAW_PRIVATE_DISPLAY").is_some(),
    )
}

fn preferred_backend_with_env(
    wgpu_backend_env: Option<&std::ffi::OsStr>,
    wgpu_default_env: Option<&std::ffi::OsStr>,
    private_display: bool,
) -> Option<Backends> {
    if wgpu_backend_env.is_some() || wgpu_default_env.is_some() {
        return None;
    }
    if cfg!(windows) {
        Some(Backends::DX12)
    } else if cfg!(target_os = "linux") {
        Some(if private_display {
            Backends::GL
        } else {
            Backends::VULKAN
        })
    } else {
        None
    }
}

/// Relaunches the current executable with [`WGPU_DEFAULT_ENV`] set so winit gets a fresh
/// event loop instead of failing with `EventLoopError::RecreationAttempt`.
///
/// Call only after releasing the single-instance lock/socket. On Unix this replaces the
/// current process via `exec` (never returning on success); on Windows it spawns and waits
/// for the child and returns its exit code.
pub fn relaunch_with_default_backends() -> std::io::Result<i32> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .env(WGPU_DEFAULT_ENV, "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec())
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// The wgpu configuration for the main window: eframe's defaults, narrowed to `preferred`
/// when given so unused graphics drivers are not loaded at startup.
pub fn wgpu_options_for(preferred: Option<Backends>) -> WgpuConfiguration {
    let mut options = WgpuConfiguration::default();
    if let Some(backends) = preferred {
        let mut setup = WgpuSetupCreateNew::without_display_handle();
        setup.instance_descriptor.backends = backends;
        options.wgpu_setup = WgpuSetup::CreateNew(setup);
    }
    options
}

/// Whether main should run the app again with eframe's default backends. That is only useful
/// when the narrowed single-backend setup failed before the app started, so nothing was shown
/// or done yet.
pub fn retry_with_default_backends(
    used_preferred: bool,
    app_started: bool,
    result: &eframe::Result,
) -> bool {
    used_preferred && !app_started && matches!(result, Err(eframe::Error::Wgpu(_)))
}

/// Puts our own drop target on the main window in place of winit's (see `dnd::external`):
/// on Windows an OLE drop target, so drags that carry no file paths (items of a zip folder)
/// can drop too; on X11 an XDND target behind an `XdndProxy` window, so the drop goes to the
/// folder under the pointer with copy or move told to the source.
pub fn register_drop_target(
    cc: &eframe::CreationContext<'_>,
) -> Option<forge_win::drop_target::DropTargetHandle> {
    let window = if cfg!(windows) {
        let Ok(RawWindowHandle::Win32(handle)) = cc.window_handle().map(|handle| handle.as_raw())
        else {
            tracing::warn!("no Win32 window handle; drag and drop from other apps stays winit's");
            return None;
        };
        handle.hwnd.get()
    } else if cfg!(target_os = "linux") {
        // Wayland: winit has no drag and drop there (see the XWayland setting).
        isize::try_from(x11_window(cc)?).ok()?
    } else {
        return None;
    };
    let ctx = cc.egui_ctx.clone();
    match forge_win::drop_target::register(window, Box::new(move || ctx.request_repaint())) {
        Ok(target) => Some(target),
        Err(error) => {
            tracing::warn!("could not register the drop target ({error}); keeping winit's");
            None
        }
    }
}

/// The X11 id of the main window when winit runs on X11 (also XWayland), else `None`.
pub fn x11_window(cc: &eframe::CreationContext<'_>) -> Option<u32> {
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
        RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defer_maximized_takes_maximized_true_out_of_the_builder() {
        let builder = egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 840.0])
            .with_maximized(true);
        let (builder, deferred) = defer_maximized(builder);
        assert!(deferred);
        assert_eq!(builder.maximized, None);
        assert_eq!(builder.inner_size, Some(egui::vec2(1360.0, 840.0)));
    }

    #[test]
    fn defer_maximized_leaves_other_values_alone() {
        let unmaximized = egui::ViewportBuilder::default().with_maximized(false);
        let (builder, deferred) = defer_maximized(unmaximized);
        assert!(!deferred);
        assert_eq!(builder.maximized, Some(false));

        let unset = egui::ViewportBuilder::default().with_inner_size([640.0, 400.0]);
        let (builder, deferred) = defer_maximized(unset);
        assert!(!deferred);
        assert_eq!(builder.maximized, None);
        assert_eq!(builder.inner_size, Some(egui::vec2(640.0, 400.0)));
    }

    #[test]
    fn preferred_backend_respects_env_and_platform_default() {
        assert_eq!(
            preferred_backend_with_env(Some(std::ffi::OsStr::new("gl")), None, false),
            None
        );
        assert_eq!(
            preferred_backend_with_env(None, Some(std::ffi::OsStr::new("1")), false),
            None
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                preferred_backend_with_env(None, None, false),
                Some(Backends::VULKAN)
            );
            assert_eq!(
                preferred_backend_with_env(None, None, true),
                Some(Backends::GL)
            );
        }
        #[cfg(windows)]
        assert_eq!(
            preferred_backend_with_env(None, None, false),
            Some(Backends::DX12)
        );
    }

    fn no_surface_formats() -> eframe::Result {
        Err(eframe::Error::Wgpu(
            eframe::egui_wgpu::WgpuError::NoSurfaceFormatsAvailable,
        ))
    }

    #[test]
    fn retries_with_default_backends_when_preferred_setup_fails_before_the_app_starts() {
        assert!(retry_with_default_backends(
            true,
            false,
            &no_surface_formats()
        ));
    }

    #[test]
    fn does_not_retry_once_the_app_has_started() {
        assert!(!retry_with_default_backends(
            true,
            true,
            &no_surface_formats()
        ));
    }

    #[test]
    fn does_not_retry_when_already_using_default_backends() {
        assert!(!retry_with_default_backends(
            false,
            false,
            &no_surface_formats()
        ));
    }

    #[test]
    fn does_not_retry_on_success() {
        assert!(!retry_with_default_backends(true, false, &Ok(())));
    }

    #[test]
    fn does_not_retry_on_other_errors() {
        let error = eframe::Error::AppCreation("x".into());
        assert!(!retry_with_default_backends(true, false, &Err(error)));
    }
}
