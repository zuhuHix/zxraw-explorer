//! Pure-Rust D-Bus portal backend (`org.freedesktop.impl.portal.FileChooser`) and
//! `org.freedesktop.FileManager1` daemon launched via `zxraw --portal`.
//!
//! Uses `zbus` (already in `Cargo.lock`, zero C `libdbus` headers) so CI compiles cleanly
//! without extra system `-dev` packages. Spawns `zxraw --file-chooser` for each portal
//! dialog request, exports `org.freedesktop.impl.portal.Request` so calling apps can abort
//! an open chooser via `Close()`, and forwards `FileManager1` calls (`ShowFolders`,
//! `ShowItems`, `ShowItemProperties`) to the running ZXraw Explorer window or launches it.

#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", test))]
use crate::file_chooser::file_uri_to_path;

/// Resolves a list of `file://` URIs (or plain paths) passed to `org.freedesktop.FileManager1`.
/// When `folders_only` is true (`ShowFolders`), any path pointing to an existing regular file
/// is mapped to its parent directory.
#[cfg(any(target_os = "linux", test))]
pub fn resolve_file_manager_uris(uris: &[String], folders_only: bool) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(uris.len());
    for raw in uris {
        let Some(path) = file_uri_to_path(raw) else {
            continue;
        };
        let resolved = if folders_only && path.is_file() {
            path.parent().map(Path::to_path_buf).unwrap_or(path)
        } else {
            path
        };
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// Decodes a NUL-terminated D-Bus byte array (`ay`) into a [`PathBuf`].
#[cfg(any(target_os = "linux", test))]
pub fn decode_dbus_path_bytes(bytes: &[u8]) -> Option<PathBuf> {
    let trimmed = match bytes.iter().position(|&b| b == 0) {
        Some(pos) => &bytes[..pos],
        None => bytes,
    };
    if trimmed.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(trimmed.to_vec())))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8_lossy(trimmed).into_owned()))
    }
}

/// Decodes a NUL-terminated D-Bus byte array (`ay`) into a UTF-8 filename string,
/// rejecting empty values and interior NUL bytes.
#[cfg(any(target_os = "linux", test))]
pub fn decode_dbus_name_bytes(bytes: &[u8]) -> Option<String> {
    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if trimmed.is_empty() || trimmed.contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(trimmed).into_owned())
}

/// Decodes and validates the `files` (`aay`) option for `SaveFiles`, rejecting empty entries,
/// `.` / `..`, path separators, and interior NUL bytes.
#[cfg(any(target_os = "linux", test))]
pub fn parse_save_files_option(raw: &[Vec<u8>]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(raw.len());
    for bytes in raw {
        let name = decode_dbus_name_bytes(bytes)
            .ok_or_else(|| "SaveFiles entry cannot be empty or contain NUL bytes".to_string())?;
        crate::file_chooser::validate_save_file_name(&name)?;
        out.push(name);
    }
    Ok(out)
}

/// RAII guard for a private (`0700` on Unix), unguessable per-request IPC directory.
#[cfg(any(target_os = "linux", test))]
struct PrivateIpcDir {
    path: PathBuf,
}

#[cfg(any(target_os = "linux", test))]
impl PrivateIpcDir {
    fn create_in(base: &Path, counter: u64) -> std::io::Result<Self> {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        let pid = std::process::id();
        for attempt in 0..32u32 {
            let mut h1 = RandomState::new().build_hasher();
            h1.write_u32(pid);
            h1.write_u64(counter);
            h1.write_u32(attempt);
            let r1 = h1.finish();
            let mut h2 = RandomState::new().build_hasher();
            h2.write_u64(r1);
            let r2 = h2.finish();
            let candidate = base.join(format!("zxraw-chooser-{pid}-{r1:016x}{r2:016x}"));

            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create unique private chooser IPC directory",
        ))
    }

    fn create(counter: u64) -> std::io::Result<Self> {
        let base = runtime_ipc_base();
        Self::create_in(&base, counter)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(any(target_os = "linux", test))]
impl Drop for PrivateIpcDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Prefers `$XDG_RUNTIME_DIR` (user-private `0700` tmpfs on Linux) when it is an existing
/// absolute directory, falling back to `std::env::temp_dir()`.
#[cfg(any(target_os = "linux", test))]
fn runtime_ipc_base() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
    {
        return dir;
    }
    std::env::temp_dir()
}

#[cfg(target_os = "linux")]
pub fn run_daemon(args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    let force_file_manager = args.iter().any(|a| a == "--file-manager");
    futures_lite::future::block_on(linux_impl::serve(force_file_manager))
}

#[cfg(not(target_os = "linux"))]
pub fn run_daemon(_args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    anyhow::bail!("--portal is only supported on Linux")
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use forge_win::linux_portal::{self, FILE_MANAGER_BUS_NAME, PORTAL_BUS_NAME};
    use forge_win::xdg_apps::XdgDirs;
    use zbus::fdo::RequestNameFlags;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
    use zbus::{ObjectServer, interface};

    use super::{
        PrivateIpcDir, decode_dbus_path_bytes, parse_save_files_option, resolve_file_manager_uris,
    };
    use crate::file_chooser::{
        ChooserChoice, FileChooserMode, FileChooserRequest, FileChooserResponse, FileFilter,
        FilterPattern, PORTAL_RESPONSE_CANCELLED, PORTAL_RESPONSE_OTHER,
    };

    static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    /// Tracks one spawned `zxraw --file-chooser` child process so `Request::Close()` can
    /// terminate only that exact child cleanly.
    struct ActiveDialog {
        cancelled: AtomicBool,
        child: Mutex<Option<std::process::Child>>,
    }

    impl ActiveDialog {
        fn new() -> Self {
            Self {
                cancelled: AtomicBool::new(false),
                child: Mutex::new(None),
            }
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
            if let Ok(mut guard) = self.child.lock()
                && let Some(ref mut child) = *guard
            {
                let _ = child.kill();
            }
        }
    }

    struct PortalRequest {
        active: Arc<ActiveDialog>,
    }

    #[interface(name = "org.freedesktop.impl.portal.Request")]
    impl PortalRequest {
        async fn close(&self) {
            tracing::info!("portal Request.Close() received; cancelling chooser dialog");
            self.active.cancel();
        }
    }

    struct FileChooserPortal;

    #[interface(name = "org.freedesktop.impl.portal.FileChooser")]
    impl FileChooserPortal {
        async fn open_file(
            &self,
            #[zbus(object_server)] object_server: &ObjectServer,
            handle: OwnedObjectPath,
            app_id: String,
            _parent_window: String,
            title: String,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
            let req = build_request(FileChooserMode::OpenFile, app_id, title, &options)
                .map_err(zbus::fdo::Error::InvalidArgs)?;
            run_portal_request(object_server, handle, req).await
        }

        async fn save_file(
            &self,
            #[zbus(object_server)] object_server: &ObjectServer,
            handle: OwnedObjectPath,
            app_id: String,
            _parent_window: String,
            title: String,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
            let req = build_request(FileChooserMode::SaveFile, app_id, title, &options)
                .map_err(zbus::fdo::Error::InvalidArgs)?;
            run_portal_request(object_server, handle, req).await
        }

        async fn save_files(
            &self,
            #[zbus(object_server)] object_server: &ObjectServer,
            handle: OwnedObjectPath,
            app_id: String,
            _parent_window: String,
            title: String,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
            let req = build_request(FileChooserMode::SaveFiles, app_id, title, &options)
                .map_err(zbus::fdo::Error::InvalidArgs)?;
            run_portal_request(object_server, handle, req).await
        }
    }

    struct FileManagerService;

    #[interface(name = "org.freedesktop.FileManager1")]
    impl FileManagerService {
        async fn show_folders(
            &self,
            uris: Vec<String>,
            _startup_id: String,
        ) -> zbus::fdo::Result<()> {
            let paths = resolve_file_manager_uris(&uris, true);
            tracing::info!("FileManager1.ShowFolders: {} path(s)", paths.len());
            open_in_zxraw(&paths);
            Ok(())
        }

        async fn show_items(
            &self,
            uris: Vec<String>,
            _startup_id: String,
        ) -> zbus::fdo::Result<()> {
            let paths = resolve_file_manager_uris(&uris, false);
            tracing::info!("FileManager1.ShowItems: {} path(s)", paths.len());
            open_in_zxraw(&paths);
            Ok(())
        }

        async fn show_item_properties(
            &self,
            uris: Vec<String>,
            _startup_id: String,
        ) -> zbus::fdo::Result<()> {
            let paths = resolve_file_manager_uris(&uris, false);
            tracing::info!("FileManager1.ShowItemProperties: {} path(s)", paths.len());
            open_in_zxraw(&paths);
            Ok(())
        }

        async fn sort_order_for_url(&self, _url: String) -> zbus::fdo::Result<(String, String)> {
            Ok(("name".to_string(), "ascending".to_string()))
        }
    }

    pub async fn serve(force_file_manager: bool) -> anyhow::Result<()> {
        let conn = zbus::connection::Builder::session()?
            .name(PORTAL_BUS_NAME)?
            .serve_at("/org/freedesktop/portal/desktop", FileChooserPortal)?
            .serve_at("/org/freedesktop/FileManager1", FileManagerService)?
            .build()
            .await?;

        tracing::info!("ZXraw portal daemon registered {PORTAL_BUS_NAME}");

        let want_fm = force_file_manager
            || XdgDirs::from_env()
                .is_some_and(|dirs| linux_portal::is_file_manager_service_installed(&dirs));
        if want_fm {
            let flags = RequestNameFlags::AllowReplacement
                | RequestNameFlags::ReplaceExisting
                | RequestNameFlags::DoNotQueue;
            match conn.request_name_with_flags(FILE_MANAGER_BUS_NAME, flags).await {
                Ok(reply) => {
                    tracing::info!("ZXraw claimed {FILE_MANAGER_BUS_NAME} ({reply:?})");
                }
                Err(e) => {
                    tracing::warn!(
                        "could not claim {FILE_MANAGER_BUS_NAME} (another file manager may hold it): {e}"
                    );
                }
            }
        }

        // Wait forever until terminated by systemd/session exit.
        std::future::pending::<()>().await;
        Ok(())
    }

    async fn run_portal_request(
        object_server: &ObjectServer,
        handle: OwnedObjectPath,
        request: FileChooserRequest,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let active = Arc::new(ActiveDialog::new());
        let req_iface = PortalRequest {
            active: active.clone(),
        };
        if let Err(e) = object_server.at(&handle, req_iface).await {
            tracing::warn!("could not export portal Request at {handle}: {e}");
        }

        let (tx, rx) = async_oneshot();
        let active_worker = active.clone();
        std::thread::Builder::new()
            .name("portal-chooser".into())
            .spawn(move || {
                let outcome = spawn_chooser_and_wait(&request, &active_worker);
                tx.send(outcome);
            })
            .ok();

        let response = rx.recv().await.unwrap_or_else(|| FileChooserResponse {
            response: PORTAL_RESPONSE_OTHER,
            uris: Vec::new(),
            current_filter: None,
            choices: Vec::new(),
            writable: None,
        });

        let _ = object_server.remove::<PortalRequest, _>(&handle).await;

        if active.cancelled.load(Ordering::SeqCst) {
            return Ok((PORTAL_RESPONSE_CANCELLED, HashMap::new()));
        }
        Ok((response.response, response_to_vardict(&response)))
    }

    fn spawn_chooser_and_wait(
        request: &FileChooserRequest,
        active: &ActiveDialog,
    ) -> FileChooserResponse {
        let id = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let ipc_dir = match PrivateIpcDir::create(id) {
            Ok(dir) => dir,
            Err(e) => {
                tracing::warn!("could not create private chooser IPC directory: {e}");
                return FileChooserResponse {
                    response: PORTAL_RESPONSE_OTHER,
                    ..FileChooserResponse::cancelled()
                };
            }
        };
        let req_path = ipc_dir.path().join("request.json");
        let resp_path = ipc_dir.path().join("response.json");

        let Ok(req_json) = serde_json::to_vec(request) else {
            return FileChooserResponse {
                response: PORTAL_RESPONSE_OTHER,
                ..FileChooserResponse::cancelled()
            };
        };
        if let Err(e) = crate::file_chooser::write_private_file(&req_path, &req_json) {
            tracing::warn!("could not write chooser request file: {e}");
            return FileChooserResponse {
                response: PORTAL_RESPONSE_OTHER,
                ..FileChooserResponse::cancelled()
            };
        }

        let exe = match resolve_self_exe() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("could not locate current exe for chooser: {e}");
                return FileChooserResponse {
                    response: PORTAL_RESPONSE_OTHER,
                    ..FileChooserResponse::cancelled()
                };
            }
        };

        let spawned = Command::new(&exe)
            .arg("--file-chooser")
            .arg("--request")
            .arg(&req_path)
            .arg("--response")
            .arg(&resp_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn();

        let child = match spawned {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("could not spawn zxraw --file-chooser: {e}");
                return FileChooserResponse {
                    response: PORTAL_RESPONSE_OTHER,
                    ..FileChooserResponse::cancelled()
                };
            }
        };

        {
            let mut guard = active.child.lock().unwrap_or_else(|p| p.into_inner());
            if active.cancelled.load(Ordering::SeqCst) {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                return FileChooserResponse::cancelled();
            }
            *guard = Some(child);
        }

        // Poll wait cleanly so Request.Close() can acquire the mutex and kill the child.
        loop {
            std::thread::sleep(std::time::Duration::from_millis(25));
            let mut guard = active.child.lock().unwrap_or_else(|p| p.into_inner());
            match guard.as_mut().map(|c| c.try_wait()) {
                Some(Ok(Some(_status))) => {
                    *guard = None;
                    break;
                }
                Some(Ok(None)) => {
                    if active.cancelled.load(Ordering::SeqCst)
                        && let Some(ref mut c) = *guard
                    {
                        let _ = c.kill();
                    }
                }
                Some(Err(_)) | None => {
                    *guard = None;
                    break;
                }
            }
        }

        let parsed = std::fs::read_to_string(&resp_path)
            .ok()
            .and_then(|text| serde_json::from_str::<FileChooserResponse>(&text).ok());
        drop(ipc_dir);

        if active.cancelled.load(Ordering::SeqCst) {
            return FileChooserResponse::cancelled();
        }
        parsed.unwrap_or_else(FileChooserResponse::cancelled)
    }

    fn build_request(
        mode: FileChooserMode,
        app_id: String,
        title: String,
        options: &HashMap<String, OwnedValue>,
    ) -> Result<FileChooserRequest, String> {
        let accept_label = options
            .get("accept_label")
            .and_then(|v| String::try_from(v.clone()).ok());
        let multiple = options
            .get("multiple")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(false);
        let directory = options
            .get("directory")
            .and_then(|v| bool::try_from(v.clone()).ok())
            .unwrap_or(false);
        let mut initial_dir = options
            .get("current_folder")
            .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
            .and_then(|b| decode_dbus_path_bytes(&b));
        let mut initial_name = options
            .get("current_name")
            .and_then(|v| String::try_from(v.clone()).ok());

        if let Some(current_file) = options
            .get("current_file")
            .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
            .and_then(|b| decode_dbus_path_bytes(&b))
        {
            if initial_dir.is_none() {
                initial_dir = current_file.parent().map(PathBuf::from);
            }
            if initial_name.is_none() {
                initial_name = current_file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
            }
        }

        let save_files = match options.get("files") {
            Some(v) => {
                let raw = Vec::<Vec<u8>>::try_from(v.clone())
                    .map_err(|e| format!("invalid 'files' option in SaveFiles: {e}"))?;
                parse_save_files_option(&raw)?
            }
            None => Vec::new(),
        };

        let filters = options
            .get("filters")
            .and_then(|v| Vec::<(String, Vec<(u32, String)>)>::try_from(v.clone()).ok())
            .map(|list| list.into_iter().map(parse_dbus_filter).collect())
            .unwrap_or_default();

        let current_filter = options
            .get("current_filter")
            .and_then(|v| <(String, Vec<(u32, String)>)>::try_from(v.clone()).ok())
            .map(parse_dbus_filter);

        let choices = options
            .get("choices")
            .and_then(|v| {
                Vec::<(String, String, Vec<(String, String)>, String)>::try_from(v.clone()).ok()
            })
            .map(|list| {
                list.into_iter()
                    .map(|(id, label, opts, selected)| ChooserChoice {
                        id,
                        label,
                        options: opts,
                        selected,
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(FileChooserRequest {
            mode,
            title,
            accept_label,
            initial_dir,
            initial_name,
            multiple,
            directory,
            filters,
            current_filter,
            choices,
            save_files,
            app_id,
        })
    }

    fn parse_dbus_filter((label, raw_patterns): (String, Vec<(u32, String)>)) -> FileFilter {
        let patterns = raw_patterns
            .into_iter()
            .map(|(kind, val)| {
                if kind == 1 {
                    FilterPattern::Mime(val)
                } else {
                    FilterPattern::Glob(val)
                }
            })
            .collect();
        FileFilter { label, patterns }
    }

    fn filter_to_dbus_tuple(f: &FileFilter) -> (String, Vec<(u32, String)>) {
        let pats = f
            .patterns
            .iter()
            .map(|p| match p {
                FilterPattern::Glob(g) => (0u32, g.clone()),
                FilterPattern::Mime(m) => (1u32, m.clone()),
            })
            .collect();
        (f.label.clone(), pats)
    }

    fn response_to_vardict(resp: &FileChooserResponse) -> HashMap<String, OwnedValue> {
        let mut out = HashMap::new();
        if resp.response != 0 {
            return out;
        }
        if let Ok(uris_val) = OwnedValue::try_from(Value::from(resp.uris.clone())) {
            out.insert("uris".to_string(), uris_val);
        }
        if let Some(ref filter) = resp.current_filter
            && let Ok(val) = OwnedValue::try_from(Value::from(filter_to_dbus_tuple(filter)))
        {
            out.insert("current_filter".to_string(), val);
        }
        if !resp.choices.is_empty()
            && let Ok(val) = OwnedValue::try_from(Value::from(resp.choices.clone()))
        {
            out.insert("choices".to_string(), val);
        }
        if let Some(writable) = resp.writable {
            out.insert("writable".to_string(), OwnedValue::from(writable));
        }
        out
    }

    /// Resolves the ZXraw executable to spawn even if the running daemon binary was replaced
    /// atomically in place (`/proc/self/exe` ending with `" (deleted)"`).
    fn resolve_self_exe() -> std::io::Result<PathBuf> {
        let exe = std::env::current_exe()?;
        if exe.is_file() {
            return Ok(exe);
        }
        if let Some(raw) = exe.to_str()
            && let Some(stripped) = raw.strip_suffix(" (deleted)")
        {
            let candidate = PathBuf::from(stripped);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        if let forge_win::xdg_apps::Launcher::Path(p) = forge_win::xdg_apps::launcher()
            && p.is_file()
        {
            return Ok(p);
        }
        Ok(exe)
    }

    /// Hands paths off to a running ZXraw Explorer window or launches ZXraw with them.
    fn open_in_zxraw(paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        // Spawn `zxraw <paths...>`; ZXraw's own single-instance logic forwards cleanly to
        // any running window (or starts a new one if none is running).
        let exe = match resolve_self_exe() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("FileManager1: could not locate zxraw executable: {e}");
                return;
            }
        };
        let mut cmd = Command::new(exe);
        for p in paths {
            cmd.arg(p);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                let _ = std::thread::Builder::new()
                    .name("reap-fm1-zxraw".into())
                    .spawn(move || {
                        let _ = child.wait();
                    });
            }
            Err(e) => tracing::warn!("FileManager1: could not launch zxraw: {e}"),
        }
    }

    /// Minimal async oneshot channel built on `std::sync::Mutex` + `Waker` (zero extra deps).
    struct OneshotState<T> {
        value: Option<T>,
        closed: bool,
        waker: Option<std::task::Waker>,
    }

    struct OneshotTx<T>(Arc<Mutex<OneshotState<T>>>);
    struct OneshotRx<T>(Arc<Mutex<OneshotState<T>>>);

    fn async_oneshot<T>() -> (OneshotTx<T>, OneshotRx<T>) {
        let state = Arc::new(Mutex::new(OneshotState {
            value: None,
            closed: false,
            waker: None,
        }));
        (OneshotTx(state.clone()), OneshotRx(state))
    }

    impl<T> OneshotTx<T> {
        fn send(self, val: T) {
            let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
            g.value = Some(val);
            if let Some(w) = g.waker.take() {
                w.wake();
            }
        }
    }

    impl<T> Drop for OneshotTx<T> {
        fn drop(&mut self) {
            let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
            g.closed = true;
            if let Some(w) = g.waker.take() {
                w.wake();
            }
        }
    }

    impl<T> OneshotRx<T> {
        async fn recv(self) -> Option<T> {
            futures_lite::future::poll_fn(|cx| {
                let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(v) = g.value.take() {
                    std::task::Poll::Ready(Some(v))
                } else if g.closed {
                    std::task::Poll::Ready(None)
                } else {
                    g.waker = Some(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_manager_uri_resolution_decodes_and_maps_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let subdir = tmp.path().join("My Photos");
        std::fs::create_dir_all(&subdir).unwrap();
        let file = subdir.join("shot #1.jpg");
        std::fs::write(&file, b"img").unwrap();

        let file_uri = crate::file_chooser::path_to_file_uri(&file);
        let dir_uri = crate::file_chooser::path_to_file_uri(&subdir);

        // ShowItems keeps the exact file path so ZXraw selects it.
        let items = resolve_file_manager_uris(
            &[file_uri.clone(), "https://ignored.example/x".into()],
            false,
        );
        assert_eq!(items, vec![file.clone()]);

        // ShowFolders maps regular files to their parent folder and deduplicates.
        let folders = resolve_file_manager_uris(&[file_uri, dir_uri], true);
        assert_eq!(folders, vec![subdir]);
    }

    #[test]
    fn dbus_null_terminated_path_and_name_decoding() {
        assert_eq!(
            decode_dbus_path_bytes(b"/home/zuhu/Downloads\0").as_deref(),
            Some(Path::new("/home/zuhu/Downloads"))
        );
        assert_eq!(decode_dbus_path_bytes(b"\0"), None);
        assert_eq!(decode_dbus_path_bytes(b""), None);
        assert_eq!(
            decode_dbus_name_bytes(b"report.pdf\0").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(decode_dbus_name_bytes(b"\0"), None);
        assert_eq!(decode_dbus_name_bytes(b"a\0b\0"), None);
    }

    #[test]
    fn save_files_option_rejects_traversal_and_invalid_entries() {
        for bad in [
            b"..\0".as_slice(),
            b".\0",
            b"/\0",
            b"foo/..\0",
            b"a/b\0",
            b"a\\b\0",
            b"\0",
            b"",
            b"a\0b\0",
        ] {
            let err = parse_save_files_option(&[b"good.png\0".to_vec(), bad.to_vec()]);
            assert!(err.is_err(), "expected {bad:?} to be rejected");
        }

        let valid = parse_save_files_option(&[b"a.png\0".to_vec(), b"b.jpg\0".to_vec()]).unwrap();
        assert_eq!(valid, vec!["a.png".to_string(), "b.jpg".to_string()]);
    }

    #[test]
    fn private_ipc_dir_is_unique_0700_and_cleaned_up_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let d1 = PrivateIpcDir::create_in(root.path(), 1).unwrap();
        let d2 = PrivateIpcDir::create_in(root.path(), 1).unwrap();
        assert_ne!(d1.path(), d2.path());
        assert!(d1.path().is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(d1.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        let req_file = d1.path().join("request.json");
        crate::file_chooser::write_private_file(&req_file, b"{}").unwrap();
        assert!(req_file.is_file());

        let p1 = d1.path().to_path_buf();
        drop(d1);
        assert!(!p1.exists(), "private IPC dir should be removed on drop");

        // Exercise default base resolution as well.
        let d3 = PrivateIpcDir::create(2).unwrap();
        let p3 = d3.path().to_path_buf();
        assert!(p3.is_dir());
        drop(d3);
        assert!(!p3.exists());
    }
}
