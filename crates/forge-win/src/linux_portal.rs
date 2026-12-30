//! Rootless, reversible Linux XDG Desktop Portal (`FileChooser`) and `org.freedesktop.FileManager1`
//! registration in user space (`$XDG_CONFIG_HOME` and `$XDG_DATA_HOME`).
//!
//! Every file mutation takes an [`XdgDirs`] and a backup record path so automated tests run
//! completely isolated in temp directories and never touch the user's real `~/.config`,
//! `~/.local/share`, or running `systemd --user` / `xdg-desktop-portal` services.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::xdg_apps::{KeyFile, XdgDirs, is_safe_desktop, write_atomic};
use crate::{Result, WinError};

/// D-Bus name exported by `zxraw --portal` for the XDG FileChooser portal backend.
pub const PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.zxraw";
/// D-Bus name exported by `zxraw --portal` for "Show in folder" (`FileManager1`).
pub const FILE_MANAGER_BUS_NAME: &str = "org.freedesktop.FileManager1";
/// XDG portal interface implemented by ZXraw.
pub const FILE_CHOOSER_IFACE: &str = "org.freedesktop.impl.portal.FileChooser";
/// Portal short name used in `portals.conf` and `zxraw.portal`.
pub const PORTAL_NAME: &str = "zxraw";

const SYSTEMD_UNIT_NAME: &str = "zxraw-portal.service";
const PORTAL_DROPIN_NAME: &str = "10-zxraw-portal.conf";
const ENV_D_FILE_NAME: &str = "60-zxraw-portal.conf";
const GENERATED_MARKER: &str = "# X-ZXraw-Generated=true";
const XPROFILE_BEGIN: &str = "# BEGIN ZXraw Explorer portal (managed by ZXraw Explorer)";
const XPROFILE_END: &str = "# END ZXraw Explorer portal";
const BACKUP_HEADER: &str = "# ZXraw Explorer: linux portal backup, version 1";

/// Current state of ZXraw's Linux portal and `FileManager1` registrations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortalStatus {
    /// True when the active `portals.conf` routes `FileChooser=zxraw`, the D-Bus service
    /// exists, and `zxraw.portal` is discoverable by `xdg-desktop-portal`.
    pub file_chooser_enabled: bool,
    /// True when the user D-Bus service file's `Exec=` points at the running launcher.
    pub file_chooser_service_current: bool,
    /// True when ZXraw's user `org.freedesktop.FileManager1.service` is installed.
    pub file_manager_enabled: bool,
    /// True when `org.freedesktop.FileManager1.service`'s `Exec=` points at the running launcher.
    pub file_manager_service_current: bool,
    /// True when `/usr/share/xdg-desktop-portal/portals/zxraw.portal` (or another system
    /// `XDG_DATA_DIRS` copy from `.deb`) is installed.
    pub system_portal_installed: bool,
    /// True when `GTK_USE_PORTAL=1` is written in `environment.d/60-zxraw-portal.conf`.
    pub gtk_use_portal_configured: bool,
    /// True on Cinnamon desktops where `nemo-desktop` may already own `FileManager1`.
    pub desktop_uses_nemo_desktop: bool,
}

/// User D-Bus service path for the ZXraw FileChooser portal backend.
pub fn portal_dbus_service_path(dirs: &XdgDirs) -> PathBuf {
    dirs.data_home
        .join("dbus-1/services")
        .join(format!("{PORTAL_BUS_NAME}.service"))
}

/// User D-Bus service path for `org.freedesktop.FileManager1`.
pub fn file_manager_dbus_service_path(dirs: &XdgDirs) -> PathBuf {
    dirs.data_home
        .join("dbus-1/services")
        .join(format!("{FILE_MANAGER_BUS_NAME}.service"))
}

/// User systemd service path for `zxraw-portal.service`.
pub fn systemd_unit_path(dirs: &XdgDirs) -> PathBuf {
    dirs.config_home
        .join("systemd/user")
        .join(SYSTEMD_UNIT_NAME)
}

/// User systemd drop-in path that points `xdg-desktop-portal` at the user's portals directory.
pub fn portal_dropin_path(dirs: &XdgDirs) -> PathBuf {
    dirs.config_home
        .join("systemd/user/xdg-desktop-portal.service.d")
        .join(PORTAL_DROPIN_NAME)
}

/// User portals directory containing symlinks to system `.portal` files plus `zxraw.portal`.
pub fn user_portals_dir(dirs: &XdgDirs) -> PathBuf {
    dirs.data_home.join("xdg-desktop-portal/portals")
}

/// User `environment.d` drop-in that sets `GTK_USE_PORTAL=1`.
pub fn env_d_path(dirs: &XdgDirs) -> PathBuf {
    dirs.config_home
        .join("environment.d")
        .join(ENV_D_FILE_NAME)
}

/// User `~/.xprofile` path when `dirs.config_home` is a standard `<home>/.config` directory.
/// LightDM/X11 sessions (such as Cinnamon, XFCE, and MATE) source `~/.xprofile` rather than
/// `environment.d`, so writing a reversible managed block here ensures `GTK_USE_PORTAL=1`
/// applies to GUI apps started from the desktop menu after login.
pub fn xprofile_path(dirs: &XdgDirs) -> Option<PathBuf> {
    if dirs.config_home.file_name() == Some(std::ffi::OsStr::new(".config")) {
        dirs.config_home.parent().map(|home| home.join(".xprofile"))
    } else {
        None
    }
}

/// Checks whether a system-installed `zxraw.portal` exists under `dirs.data_dirs`.
pub fn system_portal_installed(dirs: &XdgDirs) -> bool {
    dirs.data_dirs
        .iter()
        .any(|d| d.join("xdg-desktop-portal/portals/zxraw.portal").is_file())
}

/// Returns whether ZXraw's user `org.freedesktop.FileManager1.service` is currently enabled.
pub fn is_file_manager_service_installed(dirs: &XdgDirs) -> bool {
    let path = file_manager_dbus_service_path(dirs);
    path.is_file() && is_generated(&path)
}

/// Probes the current portal and `FileManager1` state for `dirs` and `launcher`.
pub fn status(dirs: &XdgDirs, launcher: &Path) -> PortalStatus {
    let sys_portal = system_portal_installed(dirs);
    let portal_svc = portal_dbus_service_path(dirs);
    let fm_svc = file_manager_dbus_service_path(dirs);

    let portal_svc_present = portal_svc.is_file();
    let expected_portal_exec = portal_exec_line(launcher);
    let file_chooser_service_current = !launcher.as_os_str().is_empty()
        && fs::read_to_string(&portal_svc)
            .ok()
            .and_then(|t| KeyFile::parse(&t).get("D-BUS Service", "Exec"))
            .is_some_and(|exec| exec.trim() == expected_portal_exec);

    let primary_conf = primary_portals_conf_path(dirs);
    let primary_conf_name = primary_conf
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("portals.conf");
    let portal_discoverable = sys_portal
        || (user_portals_dir(dirs).join("zxraw.portal").is_file()
            && user_portals_dir(dirs).join(primary_conf_name).is_file()
            && portal_dropin_path(dirs).is_file());

    let conf_routes_zxraw = fs::read_to_string(&primary_conf)
        .ok()
        .and_then(|t| KeyFile::parse(&t).get("preferred", FILE_CHOOSER_IFACE))
        .is_some_and(|val| first_portal_token(&val) == Some(PORTAL_NAME));

    let file_chooser_enabled = portal_svc_present && portal_discoverable && conf_routes_zxraw;

    let file_manager_enabled = fm_svc.is_file() && is_generated(&fm_svc);
    let expected_fm_exec = file_manager_exec_line(launcher);
    let file_manager_service_current = !launcher.as_os_str().is_empty()
        && fs::read_to_string(&fm_svc)
            .ok()
            .and_then(|t| KeyFile::parse(&t).get("D-BUS Service", "Exec"))
            .is_some_and(|exec| exec.trim() == expected_fm_exec);

    let gtk_use_portal_configured = env_d_path(dirs).is_file();
    let desktop_uses_nemo_desktop = dirs
        .desktops
        .iter()
        .any(|d| d == "x-cinnamon" || d == "cinnamon");

    PortalStatus {
        file_chooser_enabled,
        file_chooser_service_current,
        file_manager_enabled,
        file_manager_service_current,
        system_portal_installed: sys_portal,
        gtk_use_portal_configured,
        desktop_uses_nemo_desktop,
    }
}

/// Quotes an executable path safely for both D-Bus `Exec=` and systemd `ExecStart=`.
pub fn quote_service_exec_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let safe = !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+')
        });
    if safe {
        return raw.into_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for c in raw.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Quotes a value inside a systemd `Environment="KEY=VALUE"` assignment.
fn quote_systemd_env_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn portal_exec_line(launcher: &Path) -> String {
    format!("{} --portal", quote_service_exec_path(launcher))
}

fn file_manager_exec_line(launcher: &Path) -> String {
    format!("{} --portal --file-manager", quote_service_exec_path(launcher))
}

fn render_portal_dbus_service(launcher: &Path) -> String {
    format!(
        "{GENERATED_MARKER}\n\
         [D-BUS Service]\n\
         Name={PORTAL_BUS_NAME}\n\
         Exec={}\n\
         SystemdService={SYSTEMD_UNIT_NAME}\n",
        portal_exec_line(launcher)
    )
}

fn render_file_manager_dbus_service(launcher: &Path) -> String {
    format!(
        "{GENERATED_MARKER}\n\
         [D-BUS Service]\n\
         Name={FILE_MANAGER_BUS_NAME}\n\
         Exec={}\n\
         SystemdService={SYSTEMD_UNIT_NAME}\n",
        file_manager_exec_line(launcher)
    )
}

fn render_systemd_unit(launcher: &Path) -> String {
    format!(
        "{GENERATED_MARKER}\n\
         [Unit]\n\
         Description=ZXraw Explorer File Chooser Portal and FileManager1 Service\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=dbus\n\
         BusName={PORTAL_BUS_NAME}\n\
         ExecStart={}\n\
         Restart=on-failure\n",
        portal_exec_line(launcher)
    )
}

fn render_zxraw_portal() -> String {
    format!(
        "{GENERATED_MARKER}\n\
         [portal]\n\
         DBusName={PORTAL_BUS_NAME}\n\
         Interfaces={FILE_CHOOSER_IFACE};\n\
         UseIn=*\n"
    )
}

fn render_portal_dropin(portals_dir: &Path) -> String {
    format!(
        "{GENERATED_MARKER}\n\
         [Service]\n\
         Environment=\"XDG_DESKTOP_PORTAL_DIR={}\"\n",
        quote_systemd_env_value(&portals_dir.to_string_lossy())
    )
}

fn render_env_d() -> String {
    format!("{GENERATED_MARKER}\nGTK_USE_PORTAL=1\n")
}

/// First portal name in a semicolon-separated `portals.conf` preference value.
fn first_portal_token(value: &str) -> Option<&str> {
    value
        .split(';')
        .map(str::trim)
        .find(|tok| !tok.is_empty())
}

/// The highest-priority `portals.conf` file `xdg-desktop-portal` consults for this session.
fn primary_portals_conf_path(dirs: &XdgDirs) -> PathBuf {
    let base = dirs.config_home.join("xdg-desktop-portal");
    if let Some(desktop) = dirs.desktops.iter().find(|d| is_safe_desktop(d)) {
        base.join(format!("{desktop}-portals.conf"))
    } else {
        base.join("portals.conf")
    }
}

/// All user `portals.conf` files to update: each safe desktop's `<desktop>-portals.conf`
/// plus the fallback `portals.conf`.
fn target_portals_conf_paths(dirs: &XdgDirs) -> Vec<(String, PathBuf)> {
    let base = dirs.config_home.join("xdg-desktop-portal");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for desktop in dirs.desktops.iter().filter(|d| is_safe_desktop(d)) {
        let name = format!("{desktop}-portals.conf");
        if seen.insert(name.clone()) {
            out.push((name.clone(), base.join(name)));
        }
    }
    if seen.insert("portals.conf".to_string()) {
        out.push(("portals.conf".to_string(), base.join("portals.conf")));
    }
    out
}

/// Searches system XDG directories for an existing `xdg-desktop-portal/<file_name>`.
fn find_system_portals_conf(dirs: &XdgDirs, file_name: &str) -> Option<String> {
    for dir in dirs.config_dirs.iter().chain(&dirs.data_dirs) {
        let candidate = dir.join("xdg-desktop-portal").join(file_name);
        if let Ok(text) = fs::read_to_string(&candidate) {
            return Some(text);
        }
    }
    None
}

/// Finds the inherited system `default=` value for the active desktop(s), if any.
fn find_system_default_portal(dirs: &XdgDirs) -> Option<String> {
    for desktop in dirs.desktops.iter().filter(|d| is_safe_desktop(d)) {
        let name = format!("{desktop}-portals.conf");
        if let Some(text) = find_system_portals_conf(dirs, &name)
            && let Some(def) = KeyFile::parse(&text).get("preferred", "default")
            && !def.trim().is_empty()
        {
            return Some(def);
        }
    }
    if let Some(text) = find_system_portals_conf(dirs, "portals.conf")
        && let Some(def) = KeyFile::parse(&text).get("preferred", "default")
        && !def.trim().is_empty()
    {
        return Some(def);
    }
    None
}

fn is_generated(path: &Path) -> bool {
    fs::read_to_string(path)
        .is_ok_and(|text| text.lines().any(|line| line.trim() == GENERATED_MARKER))
}

/// Reversible backup record tracking every file/key created or edited by ZXraw's portal setup.
#[derive(Debug, Default, Clone)]
struct PortalBackup {
    portals_confs: Vec<PortalsConfRecord>,
    portal_symlinks: Vec<PathBuf>,
    set_gtk_env: bool,
    xprofile: Option<(PathBuf, bool)>,
}

#[derive(Debug, Clone)]
struct PortalsConfRecord {
    path: PathBuf,
    file_existed: bool,
    previous_value: Option<String>,
}

impl PortalBackup {
    fn load(record_path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(record_path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(WinError::Io {
                    op: "read linux portal backup",
                    path: record_path.to_path_buf(),
                    source,
                });
            }
        };
        let mut lines = text.lines();
        if lines.next() != Some(BACKUP_HEADER) {
            return Err(WinError::Invalid(format!(
                "linux portal backup record {} has an unexpected header",
                record_path.display()
            )));
        }
        let mut backup = Self::default();
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["portals_conf", path, existed, prev] => {
                    let file_existed = match *existed {
                        "1" => true,
                        "0" => false,
                        _ => continue,
                    };
                    let previous_value = match *prev {
                        "!" => None,
                        val => val.strip_prefix('=').map(str::to_string),
                    };
                    backup.portals_confs.push(PortalsConfRecord {
                        path: PathBuf::from(path),
                        file_existed,
                        previous_value,
                    });
                }
                ["portal_symlink", path] => {
                    backup.portal_symlinks.push(PathBuf::from(path));
                }
                ["set_gtk_env", "1"] => {
                    backup.set_gtk_env = true;
                }
                ["xprofile", path, existed] => {
                    let file_existed = match *existed {
                        "1" => true,
                        "0" => false,
                        _ => continue,
                    };
                    backup.xprofile = Some((PathBuf::from(path), file_existed));
                }
                _ => {}
            }
        }
        Ok(backup)
    }

    fn save(&self, record_path: &Path) -> Result<()> {
        if self.portals_confs.is_empty()
            && self.portal_symlinks.is_empty()
            && !self.set_gtk_env
            && self.xprofile.is_none()
        {
            return match fs::remove_file(record_path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(WinError::Io {
                    op: "remove linux portal backup",
                    path: record_path.to_path_buf(),
                    source,
                }),
            };
        }
        let mut out = format!("{BACKUP_HEADER}\n");
        for conf in &self.portals_confs {
            let existed = if conf.file_existed { "1" } else { "0" };
            let prev = match &conf.previous_value {
                Some(v) => format!("={v}"),
                None => "!".to_string(),
            };
            out.push_str(&format!(
                "portals_conf\t{}\t{existed}\t{prev}\n",
                conf.path.display()
            ));
        }
        for link in &self.portal_symlinks {
            out.push_str(&format!("portal_symlink\t{}\n", link.display()));
        }
        if self.set_gtk_env {
            out.push_str("set_gtk_env\t1\n");
        }
        if let Some((path, existed)) = &self.xprofile {
            let flag = if *existed { "1" } else { "0" };
            out.push_str(&format!("xprofile\t{}\t{flag}\n", path.display()));
        }
        write_atomic(record_path, out.as_bytes())
    }

    fn has_portals_conf(&self, path: &Path) -> bool {
        self.portals_confs.iter().any(|c| c.path == path)
    }
}

/// Validates that `launcher` is an absolute path without control characters.
fn validate_launcher(launcher: &Path) -> Result<()> {
    let raw = launcher.to_string_lossy();
    if !launcher.is_absolute()
        || raw.is_empty()
        || raw.chars().any(|c| c == '\n' || c == '\r' || c == '\0')
    {
        return Err(WinError::Invalid(format!(
            "invalid ZXraw launcher path: {}",
            launcher.display()
        )));
    }
    Ok(())
}

/// Writes all user-space files required to register ZXraw as the XDG FileChooser portal
/// backend. Pure filesystem work (no `systemctl` or `dbus-update-activation-environment`).
pub fn enable_file_chooser_portal_files(
    dirs: &XdgDirs,
    launcher: &Path,
    record_path: &Path,
) -> Result<()> {
    validate_launcher(launcher)?;
    let mut backup = PortalBackup::load(record_path)?;

    // 1. D-Bus service & systemd user unit.
    let dbus_svc = portal_dbus_service_path(dirs);
    write_atomic(&dbus_svc, render_portal_dbus_service(launcher).as_bytes())?;
    let unit = systemd_unit_path(dirs);
    write_atomic(&unit, render_systemd_unit(launcher).as_bytes())?;

    // 2. Rootless portal discovery dir + symlinks + systemd drop-in unless .deb installed it.
    if !system_portal_installed(dirs) {
        let portals_dir = user_portals_dir(dirs);
        fs::create_dir_all(&portals_dir).map_err(|source| WinError::Io {
            op: "create user portals directory",
            path: portals_dir.clone(),
            source,
        })?;
        symlink_system_portals(dirs, &portals_dir, &mut backup)?;
        let zxraw_portal = portals_dir.join("zxraw.portal");
        write_atomic(&zxraw_portal, render_zxraw_portal().as_bytes())?;

        let dropin = portal_dropin_path(dirs);
        write_atomic(&dropin, render_portal_dropin(&portals_dir).as_bytes())?;
    }

    // 3. Update <desktop>-portals.conf and portals.conf while preserving system defaults.
    for (file_name, conf_path) in target_portals_conf_paths(dirs) {
        let existed = conf_path.is_file();
        let mut keys = if existed {
            let text = fs::read_to_string(&conf_path).map_err(|source| WinError::Io {
                op: "read portals.conf",
                path: conf_path.clone(),
                source,
            })?;
            let kf = KeyFile::parse(&text);
            if !backup.has_portals_conf(&conf_path) {
                backup.portals_confs.push(PortalsConfRecord {
                    path: conf_path.clone(),
                    file_existed: true,
                    previous_value: kf.get("preferred", FILE_CHOOSER_IFACE),
                });
            }
            kf
        } else {
            if !backup.has_portals_conf(&conf_path) {
                backup.portals_confs.push(PortalsConfRecord {
                    path: conf_path.clone(),
                    file_existed: false,
                    previous_value: None,
                });
            }
            let seeded = find_system_portals_conf(dirs, &file_name);
            let mut kf = seeded
                .as_deref()
                .map(KeyFile::parse)
                .unwrap_or_default();
            if kf.get("preferred", "default").is_none()
                && let Some(sys_default) = find_system_default_portal(dirs)
            {
                kf.set("preferred", "default", Some(&sys_default));
            }
            kf
        };

        keys.set("preferred", FILE_CHOOSER_IFACE, Some(PORTAL_NAME));
        // Save backup before writing portals.conf so a crash mid-edit stays reversible.
        backup.save(record_path)?;
        write_atomic(&conf_path, keys.render().as_bytes())?;

        // When XDG_DESKTOP_PORTAL_DIR is set (rootless install without system zxraw.portal),
        // xdg-desktop-portal looks for <desktop>-portals.conf and portals.conf ONLY inside
        // XDG_DESKTOP_PORTAL_DIR rather than $XDG_CONFIG_HOME/xdg-desktop-portal/. Symlink
        // each managed config file into user_portals_dir so portals.conf stays the single
        // source of truth and xdg-desktop-portal routes FileChooser to zxraw.
        if !system_portal_installed(dirs) {
            let link_path = user_portals_dir(dirs).join(&file_name);
            symlink_portal_conf(&conf_path, &link_path, &mut backup)?;
        }
    }

    // 4. Write environment.d drop-in for GTK_USE_PORTAL=1 (Wayland / systemd sessions) and
    // a reversible managed block in ~/.xprofile (LightDM / X11 sessions like Cinnamon).
    let env_file = env_d_path(dirs);
    if !env_file.exists() || is_generated(&env_file) {
        write_atomic(&env_file, render_env_d().as_bytes())?;
        backup.set_gtk_env = true;
    }
    if let Some(xprofile) = xprofile_path(dirs) {
        let existed = xprofile.is_file();
        if backup.xprofile.is_none() {
            backup.xprofile = Some((xprofile.clone(), existed));
            backup.save(record_path)?;
        }
        ensure_xprofile_block(&xprofile)?;
    }

    backup.save(record_path)?;
    Ok(())
}

fn ensure_xprofile_block(path: &Path) -> Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(WinError::Io {
                op: "read .xprofile",
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if existing.lines().any(|l| l.trim() == XPROFILE_BEGIN) {
        return Ok(());
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(XPROFILE_BEGIN);
    out.push('\n');
    out.push_str("export GTK_USE_PORTAL=1\n");
    out.push_str(XPROFILE_END);
    out.push('\n');
    write_atomic(path, out.as_bytes())
}

fn remove_xprofile_block(path: &Path, file_existed: bool) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let text = fs::read_to_string(path).map_err(|source| WinError::Io {
        op: "read .xprofile for restore",
        path: path.to_path_buf(),
        source,
    })?;
    if !text.lines().any(|l| l.trim() == XPROFILE_BEGIN) {
        return Ok(());
    }
    let mut kept = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == XPROFILE_BEGIN {
            inside = true;
            continue;
        }
        if inside {
            if trimmed == XPROFILE_END {
                inside = false;
            }
            continue;
        }
        kept.push(line);
    }
    // Trim a single trailing blank line left behind if we appended a separator before our block.
    while kept.last().is_some_and(|l| l.is_empty()) {
        kept.pop();
    }
    if kept.is_empty() && !file_existed {
        let _ = fs::remove_file(path);
    } else {
        let mut rendered = kept.join("\n");
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        write_atomic(path, rendered.as_bytes())?;
    }
    Ok(())
}

/// Symlinks a user `portals.conf` file into `user_portals_dir` when `XDG_DESKTOP_PORTAL_DIR`
/// is active, never overwriting a non-symlink regular file.
fn symlink_portal_conf(
    target: &Path,
    link_path: &Path,
    backup: &mut PortalBackup,
) -> Result<()> {
    match fs::symlink_metadata(link_path) {
        Ok(md) if !md.file_type().is_symlink() => return Ok(()),
        Ok(_) => {
            if fs::read_link(link_path).ok().as_deref() == Some(target) {
                if !backup.portal_symlinks.contains(&link_path.to_path_buf()) {
                    backup.portal_symlinks.push(link_path.to_path_buf());
                }
                return Ok(());
            }
            let _ = fs::remove_file(link_path);
        }
        Err(_) => {}
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path).map_err(|source| WinError::Io {
            op: "symlink portals.conf into user portals directory",
            path: link_path.to_path_buf(),
            source,
        })?;
        if !backup.portal_symlinks.contains(&link_path.to_path_buf()) {
            backup.portal_symlinks.push(link_path.to_path_buf());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link_path, &backup);
    }
    Ok(())
}

/// Symlinks every `*.portal` file from system `data_dirs/xdg-desktop-portal/portals` into
/// `user_portals_dir`, skipping `zxraw.portal` and any existing file/symlink.
fn symlink_system_portals(
    dirs: &XdgDirs,
    user_dir: &Path,
    backup: &mut PortalBackup,
) -> Result<()> {
    let mut seen_names = BTreeSet::new();
    for data_dir in &dirs.data_dirs {
        let sys_dir = data_dir.join("xdg-desktop-portal/portals");
        let Ok(entries) = fs::read_dir(&sys_dir) else {
            continue;
        };
        let mut sorted: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|ent| {
                let name = ent.file_name().to_str()?.to_string();
                if name.ends_with(".portal") && name != "zxraw.portal" {
                    Some((name, ent.path()))
                } else {
                    None
                }
            })
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, target) in sorted {
            if !seen_names.insert(name.clone()) {
                continue;
            }
            let link_path = user_dir.join(&name);
            // Never overwrite an existing regular file or user symlink.
            if fs::symlink_metadata(&link_path).is_ok() {
                continue;
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &link_path).map_err(|source| WinError::Io {
                    op: "symlink system portal file",
                    path: link_path.clone(),
                    source,
                })?;
                if !backup.portal_symlinks.contains(&link_path) {
                    backup.portal_symlinks.push(link_path);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (target, link_path, &backup);
            }
        }
    }
    Ok(())
}

/// Reverses every file change made by [`enable_file_chooser_portal_files`].
/// Pure filesystem work (no `systemctl` calls).
pub fn disable_file_chooser_portal_files(dirs: &XdgDirs, record_path: &Path) -> Result<()> {
    let mut backup = PortalBackup::load(record_path)?;

    // 1. Restore all recorded portals.conf files.
    let mut handled_confs = BTreeSet::new();
    for rec in std::mem::take(&mut backup.portals_confs) {
        handled_confs.insert(rec.path.clone());
        restore_portals_conf(dirs, &rec)?;
    }

    // Also clear any active target portals.conf still pointing at zxraw even without a record.
    for (_, conf_path) in target_portals_conf_paths(dirs) {
        if handled_confs.contains(&conf_path) || !conf_path.is_file() {
            continue;
        }
        let rec = PortalsConfRecord {
            path: conf_path,
            file_existed: true,
            previous_value: None,
        };
        restore_portals_conf(dirs, &rec)?;
    }

    // 2. Remove D-Bus service file if generated.
    remove_if_generated(&portal_dbus_service_path(dirs))?;

    // 3. Remove user systemd drop-in and empty drop-in dir.
    let dropin = portal_dropin_path(dirs);
    remove_if_generated(&dropin)?;
    if let Some(dir) = dropin.parent() {
        let _ = fs::remove_dir(dir);
    }

    // 4. Remove generated zxraw.portal and only symlinks we created.
    let portals_dir = user_portals_dir(dirs);
    remove_if_generated(&portals_dir.join("zxraw.portal"))?;
    for link in std::mem::take(&mut backup.portal_symlinks) {
        if let Ok(md) = fs::symlink_metadata(&link)
            && md.file_type().is_symlink()
        {
            let _ = fs::remove_file(&link);
        }
    }
    let _ = fs::remove_dir(&portals_dir);

    // 5. Remove environment.d drop-in if generated, and strip managed ~/.xprofile block.
    remove_if_generated(&env_d_path(dirs))?;
    backup.set_gtk_env = false;
    if let Some((xprofile, existed)) = backup.xprofile.take() {
        remove_xprofile_block(&xprofile, existed)?;
    } else if let Some(xprofile) = xprofile_path(dirs) {
        remove_xprofile_block(&xprofile, true)?;
    }

    // 6. Remove systemd unit only if FileManager1 is not still using it.
    if !is_file_manager_service_installed(dirs) {
        remove_if_generated(&systemd_unit_path(dirs))?;
    }

    backup.save(record_path)?;
    Ok(())
}

fn restore_portals_conf(dirs: &XdgDirs, rec: &PortalsConfRecord) -> Result<()> {
    if !rec.path.is_file() {
        return Ok(());
    }
    let text = fs::read_to_string(&rec.path).map_err(|source| WinError::Io {
        op: "read portals.conf for restore",
        path: rec.path.clone(),
        source,
    })?;
    let mut keys = KeyFile::parse(&text);
    // If the user explicitly changed FileChooser to another portal, leave their choice intact.
    if keys
        .get("preferred", FILE_CHOOSER_IFACE)
        .as_deref()
        .and_then(first_portal_token)
        != Some(PORTAL_NAME)
    {
        return Ok(());
    }

    if rec.file_existed {
        keys.set("preferred", FILE_CHOOSER_IFACE, rec.previous_value.as_deref());
        write_atomic(&rec.path, keys.render().as_bytes())?;
    } else {
        keys.set("preferred", FILE_CHOOSER_IFACE, None);
        // If removing our FileChooser entry leaves the file identical to what we seeded from
        // the system config (or empty), remove the user override file altogether so system
        // updates stay live.
        let file_name = rec
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("portals.conf");
        let mut expected_seeded = find_system_portals_conf(dirs, file_name)
            .as_deref()
            .map(KeyFile::parse)
            .unwrap_or_default();
        if expected_seeded.get("preferred", "default").is_none()
            && let Some(sys_default) = find_system_default_portal(dirs)
        {
            expected_seeded.set("preferred", "default", Some(&sys_default));
        }
        let remaining = keys.render();
        let seeded_rendered = expected_seeded.render();
        let only_empty_header = remaining
            .lines()
            .all(|l| l.trim().is_empty() || l.trim() == "[preferred]");
        if remaining.trim() == seeded_rendered.trim() || only_empty_header {
            let _ = fs::remove_file(&rec.path);
        } else {
            write_atomic(&rec.path, remaining.as_bytes())?;
        }
    }
    Ok(())
}

/// Enables ZXraw's user-space `org.freedesktop.FileManager1` D-Bus service.
/// Pure filesystem work (no `systemctl` calls).
pub fn enable_file_manager_files(dirs: &XdgDirs, launcher: &Path) -> Result<()> {
    validate_launcher(launcher)?;
    let fm_svc = file_manager_dbus_service_path(dirs);
    if fm_svc.exists() && !is_generated(&fm_svc) {
        return Err(WinError::Invalid(format!(
            "{} exists and was not written by ZXraw Explorer",
            fm_svc.display()
        )));
    }
    write_atomic(&fm_svc, render_file_manager_dbus_service(launcher).as_bytes())?;
    // Ensure the shared systemd unit exists and points at this launcher.
    let unit = systemd_unit_path(dirs);
    if !unit.exists() || is_generated(&unit) {
        write_atomic(&unit, render_systemd_unit(launcher).as_bytes())?;
    }
    Ok(())
}

/// Disables ZXraw's user-space `org.freedesktop.FileManager1` D-Bus service.
/// Pure filesystem work (no `systemctl` calls).
pub fn disable_file_manager_files(dirs: &XdgDirs) -> Result<()> {
    remove_if_generated(&file_manager_dbus_service_path(dirs))?;
    if !portal_dbus_service_path(dirs).is_file() {
        remove_if_generated(&systemd_unit_path(dirs))?;
    }
    Ok(())
}

fn remove_if_generated(path: &Path) -> Result<()> {
    if !path.is_file() || !is_generated(path) {
        return Ok(());
    }
    fs::remove_file(path).map_err(|source| WinError::Io {
        op: "remove generated portal file",
        path: path.to_path_buf(),
        source,
    })
}

/// Applies live session environment / systemd / portal reloads after enabling or disabling
/// the FileChooser portal or `FileManager1`. Best-effort with short timeouts; never runs in
/// tests or when `ZXRAW_PORTAL_NO_SYSTEMD=1` is set.
#[cfg(target_os = "linux")]
pub fn reload_portal_runtime(
    portal_enabled: Option<bool>,
    file_manager_enabled: Option<bool>,
) -> Vec<String> {
    if std::env::var_os("ZXRAW_PORTAL_NO_SYSTEMD").is_some_and(|v| v == "1") {
        return Vec::new();
    }
    let mut notes = Vec::new();
    let timeout = std::time::Duration::from_secs(4);
    let run = |program: &str, args: &[&str]| -> bool {
        match crate::drives::linux::run_cmd_timeout(program, args, timeout) {
            Ok((true, _, _)) => true,
            Ok((false, _, stderr)) => {
                tracing::debug!("{program} {args:?} failed: {}", stderr.trim());
                false
            }
            Err(e) => {
                tracing::debug!("{program} {args:?} error: {e}");
                false
            }
        }
    };

    let reload_dbus = || {
        // dbus-broker does not watch newly created ~/.local/share/dbus-1/services directories
        // until ReloadConfig is called; without this, xdg-desktop-portal cannot activate
        // org.freedesktop.impl.portal.desktop.zxraw until the next login.
        if !run(
            "busctl",
            &[
                "--user",
                "call",
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ReloadConfig",
            ],
        ) {
            let _ = run("systemctl", &["--user", "reload", "dbus.service"]);
        }
    };

    if let Some(on) = portal_enabled {
        if on {
            let _ = run("systemctl", &["--user", "set-environment", "GTK_USE_PORTAL=1"]);
            let _ = run(
                "dbus-update-activation-environment",
                &["--systemd", "GTK_USE_PORTAL=1"],
            );
        } else {
            let _ = run("systemctl", &["--user", "unset-environment", "GTK_USE_PORTAL"]);
        }
    }

    if portal_enabled.is_some() || file_manager_enabled.is_some() {
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        reload_dbus();
    }

    // Keep zxraw-portal.service in sync with whether FileChooser or FileManager1 is enabled.
    // Start/restart zxraw-portal.service BEFORE restarting xdg-desktop-portal.service when
    // enabling so org.freedesktop.impl.portal.desktop.zxraw is already live on the session bus.
    let dirs = XdgDirs::from_env();
    let any_active = dirs.as_ref().is_some_and(|d| {
        portal_dbus_service_path(d).is_file() || is_file_manager_service_installed(d)
    });

    if portal_enabled == Some(true) {
        if any_active && !run("systemctl", &["--user", "restart", SYSTEMD_UNIT_NAME]) {
            notes.push("Could not start zxraw-portal.service automatically; log out and back in to apply.".into());
        }
        if !run("systemctl", &["--user", "restart", "xdg-desktop-portal.service"]) {
            notes.push("Could not restart xdg-desktop-portal automatically; log out and back in to apply.".into());
        }
    } else if portal_enabled == Some(false) {
        if !run("systemctl", &["--user", "restart", "xdg-desktop-portal.service"]) {
            notes.push("Could not restart xdg-desktop-portal automatically; log out and back in to apply.".into());
        }
        if any_active {
            let _ = run("systemctl", &["--user", "try-restart", SYSTEMD_UNIT_NAME]);
        } else {
            let _ = run("systemctl", &["--user", "stop", SYSTEMD_UNIT_NAME]);
        }
    } else if file_manager_enabled.is_some() {
        if any_active {
            let _ = run("systemctl", &["--user", "restart", SYSTEMD_UNIT_NAME]);
        } else {
            let _ = run("systemctl", &["--user", "stop", SYSTEMD_UNIT_NAME]);
        }
    }
    notes
}

#[cfg(not(target_os = "linux"))]
pub fn reload_portal_runtime(
    _portal_enabled: Option<bool>,
    _file_manager_enabled: Option<bool>,
) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEnv {
        _root: tempfile::TempDir,
        dirs: XdgDirs,
        record: PathBuf,
        launcher: PathBuf,
    }

    fn setup(desktops: &[&str]) -> TestEnv {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let dirs = XdgDirs {
            config_home: p.join("config"),
            config_dirs: vec![p.join("etc-xdg")],
            data_home: p.join("data"),
            data_dirs: vec![p.join("usr-local-share"), p.join("usr-share")],
            desktops: desktops.iter().map(|d| d.to_string()).collect(),
        };
        let record = p.join("profile/linux-portal-backup.tsv");
        let launcher = p.join("bin/zxraw");
        TestEnv {
            _root: root,
            dirs,
            record,
            launcher,
        }
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn enable_and_restore_inherits_system_defaults_and_cleans_up_completely() {
        let env = setup(&["x-cinnamon"]);
        let sys_share = &env.dirs.data_dirs[1];

        // Populate fake system portals and Cinnamon portals.conf.
        write_file(
            &sys_share.join("xdg-desktop-portal/x-cinnamon-portals.conf"),
            "[preferred]\ndefault=xapp;gtk;\norg.freedesktop.impl.portal.Secret=gnome-keyring;oo7-portal;\n",
        );
        write_file(
            &sys_share.join("xdg-desktop-portal/portals/xapp.portal"),
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.xapp\n",
        );
        write_file(
            &sys_share.join("xdg-desktop-portal/portals/gtk.portal"),
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.gtk\n",
        );
        write_file(
            &sys_share.join("xdg-desktop-portal/portals/gnome-keyring.portal"),
            "[portal]\nDBusName=org.freedesktop.secrets\n",
        );

        let before = status(&env.dirs, &env.launcher);
        assert!(!before.file_chooser_enabled);
        assert!(!before.system_portal_installed);
        assert!(before.desktop_uses_nemo_desktop);

        enable_file_chooser_portal_files(&env.dirs, &env.launcher, &env.record).unwrap();

        let after = status(&env.dirs, &env.launcher);
        assert!(after.file_chooser_enabled);
        assert!(after.file_chooser_service_current);
        assert!(after.gtk_use_portal_configured);
        assert!(!after.file_manager_enabled);

        // Verify x-cinnamon-portals.conf kept default=xapp;gtk; and Secret=... AND added FileChooser=zxraw.
        let cin_conf = fs::read_to_string(
            env.dirs
                .config_home
                .join("xdg-desktop-portal/x-cinnamon-portals.conf"),
        )
        .unwrap();
        let kf = KeyFile::parse(&cin_conf);
        assert_eq!(kf.get("preferred", "default").as_deref(), Some("xapp;gtk;"));
        assert_eq!(
            kf.get("preferred", "org.freedesktop.impl.portal.Secret")
                .as_deref(),
            Some("gnome-keyring;oo7-portal;")
        );
        assert_eq!(
            kf.get("preferred", FILE_CHOOSER_IFACE).as_deref(),
            Some("zxraw")
        );

        // Verify fallback portals.conf also got default=xapp;gtk; + FileChooser=zxraw.
        let fallback_conf = fs::read_to_string(
            env.dirs.config_home.join("xdg-desktop-portal/portals.conf"),
        )
        .unwrap();
        let fkf = KeyFile::parse(&fallback_conf);
        assert_eq!(fkf.get("preferred", "default").as_deref(), Some("xapp;gtk;"));
        assert_eq!(
            fkf.get("preferred", FILE_CHOOSER_IFACE).as_deref(),
            Some("zxraw")
        );

        // Verify symlinks for all system portals + zxraw.portal + systemd drop-in + env.d.
        let portals_dir = user_portals_dir(&env.dirs);
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(portals_dir.join("xapp.portal")).unwrap().file_type().is_symlink());
            assert!(fs::symlink_metadata(portals_dir.join("gtk.portal")).unwrap().file_type().is_symlink());
            assert!(fs::symlink_metadata(portals_dir.join("gnome-keyring.portal")).unwrap().file_type().is_symlink());
            assert!(fs::symlink_metadata(portals_dir.join("x-cinnamon-portals.conf")).unwrap().file_type().is_symlink());
            assert!(fs::symlink_metadata(portals_dir.join("portals.conf")).unwrap().file_type().is_symlink());
        }
        assert!(portals_dir.join("zxraw.portal").is_file());
        let dropin = fs::read_to_string(portal_dropin_path(&env.dirs)).unwrap();
        assert!(dropin.contains("XDG_DESKTOP_PORTAL_DIR="));
        assert!(dropin.contains(&quote_systemd_env_value(&portals_dir.to_string_lossy())));
        assert!(env_d_path(&env.dirs).is_file());
        assert!(portal_dbus_service_path(&env.dirs).is_file());
        assert!(systemd_unit_path(&env.dirs).is_file());

        // Now disable and verify complete clean restoration.
        disable_file_chooser_portal_files(&env.dirs, &env.record).unwrap();

        let restored = status(&env.dirs, &env.launcher);
        assert!(!restored.file_chooser_enabled);
        assert!(!restored.gtk_use_portal_configured);
        assert!(!env.dirs.config_home.join("xdg-desktop-portal/x-cinnamon-portals.conf").exists());
        assert!(!env.dirs.config_home.join("xdg-desktop-portal/portals.conf").exists());
        assert!(!portal_dbus_service_path(&env.dirs).exists());
        assert!(!portal_dropin_path(&env.dirs).exists());
        assert!(!portals_dir.join("zxraw.portal").exists());
        assert!(!portals_dir.join("gtk.portal").exists());
        assert!(!portals_dir.join("x-cinnamon-portals.conf").exists());
        assert!(!portals_dir.join("portals.conf").exists());
        assert!(!env_d_path(&env.dirs).exists());
        assert!(!systemd_unit_path(&env.dirs).exists());
        assert!(!env.record.exists());
    }

    #[test]
    fn existing_user_portals_conf_restores_exact_previous_value() {
        let env = setup(&["gnome"]);
        let user_conf = env.dirs.config_home.join("xdg-desktop-portal/gnome-portals.conf");
        write_file(
            &user_conf,
            "# User custom comment\n[preferred]\ndefault=gnome\norg.freedesktop.impl.portal.FileChooser=gtk\n",
        );

        enable_file_chooser_portal_files(&env.dirs, &env.launcher, &env.record).unwrap();
        let edited = fs::read_to_string(&user_conf).unwrap();
        assert!(edited.contains("# User custom comment"));
        assert_eq!(
            KeyFile::parse(&edited).get("preferred", FILE_CHOOSER_IFACE).as_deref(),
            Some("zxraw")
        );

        disable_file_chooser_portal_files(&env.dirs, &env.record).unwrap();
        let restored = fs::read_to_string(&user_conf).unwrap();
        assert!(restored.contains("# User custom comment"));
        let kf = KeyFile::parse(&restored);
        assert_eq!(kf.get("preferred", "default").as_deref(), Some("gnome"));
        assert_eq!(kf.get("preferred", FILE_CHOOSER_IFACE).as_deref(), Some("gtk"));
    }

    #[test]
    fn system_installed_zxraw_portal_skips_dropin_and_symlink_dir() {
        let env = setup(&["kde"]);
        let sys_share = &env.dirs.data_dirs[1];
        write_file(
            &sys_share.join("xdg-desktop-portal/portals/zxraw.portal"),
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.zxraw\nInterfaces=org.freedesktop.impl.portal.FileChooser;\nUseIn=*\n",
        );

        enable_file_chooser_portal_files(&env.dirs, &env.launcher, &env.record).unwrap();
        let st = status(&env.dirs, &env.launcher);
        assert!(st.system_portal_installed);
        assert!(st.file_chooser_enabled);
        assert!(!portal_dropin_path(&env.dirs).exists());
        assert!(!user_portals_dir(&env.dirs).exists());
    }

    #[test]
    fn file_manager_and_portal_toggle_independently_and_quote_paths_with_spaces() {
        let mut env = setup(&["x-cinnamon"]);
        env.launcher = env._root.path().join("My Apps/ZXraw Explorer.AppImage");

        enable_file_chooser_portal_files(&env.dirs, &env.launcher, &env.record).unwrap();
        enable_file_manager_files(&env.dirs, &env.launcher).unwrap();

        let st = status(&env.dirs, &env.launcher);
        assert!(st.file_chooser_enabled);
        assert!(st.file_chooser_service_current);
        assert!(st.file_manager_enabled);
        assert!(st.file_manager_service_current);

        let fm_text = fs::read_to_string(file_manager_dbus_service_path(&env.dirs)).unwrap();
        assert!(fm_text.contains("\""));
        assert!(fm_text.contains("--portal --file-manager"));

        // Disable FileChooser: FileManager1 and the shared systemd unit stay intact.
        disable_file_chooser_portal_files(&env.dirs, &env.record).unwrap();
        let st2 = status(&env.dirs, &env.launcher);
        assert!(!st2.file_chooser_enabled);
        assert!(st2.file_manager_enabled);
        assert!(systemd_unit_path(&env.dirs).is_file());

        // Disable FileManager1: now the shared systemd unit is also removed.
        disable_file_manager_files(&env.dirs).unwrap();
        let st3 = status(&env.dirs, &env.launcher);
        assert!(!st3.file_manager_enabled);
        assert!(!systemd_unit_path(&env.dirs).exists());
    }

    #[test]
    fn restore_respects_user_override_to_another_portal_and_keeps_user_files() {
        let env = setup(&["x-cinnamon"]);
        let sys_share = &env.dirs.data_dirs[1];
        write_file(
            &sys_share.join("xdg-desktop-portal/portals/gtk.portal"),
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.gtk\n",
        );
        // Pre-existing regular user file in portals dir must never be replaced or deleted.
        let custom_portal = user_portals_dir(&env.dirs).join("gtk.portal");
        write_file(&custom_portal, "[portal]\nDBusName=custom.user.gtk\n");

        enable_file_chooser_portal_files(&env.dirs, &env.launcher, &env.record).unwrap();
        assert!(!fs::symlink_metadata(&custom_portal).unwrap().file_type().is_symlink());
        assert!(fs::read_to_string(&custom_portal).unwrap().contains("custom.user.gtk"));

        // User manually switches FileChooser to kde; disable must not clobber it.
        let conf_path = env
            .dirs
            .config_home
            .join("xdg-desktop-portal/x-cinnamon-portals.conf");
        write_file(
            &conf_path,
            "[preferred]\ndefault=xapp;gtk;\norg.freedesktop.impl.portal.FileChooser=kde\n",
        );

        disable_file_chooser_portal_files(&env.dirs, &env.record).unwrap();
        let after_conf = fs::read_to_string(&conf_path).unwrap();
        assert_eq!(
            KeyFile::parse(&after_conf)
                .get("preferred", FILE_CHOOSER_IFACE)
                .as_deref(),
            Some("kde")
        );
        assert!(custom_portal.is_file());
    }

    #[test]
    fn xprofile_managed_block_is_added_idempotently_and_restored_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let dirs = XdgDirs {
            config_home: home.join(".config"),
            config_dirs: vec![home.join("etc-xdg")],
            data_home: home.join(".local/share"),
            data_dirs: vec![home.join("usr-share")],
            desktops: vec!["x-cinnamon".into()],
        };
        let record = home.join("profile/linux-portal-backup.tsv");
        let launcher = home.join("bin/zxraw");
        let xprofile = home.join(".xprofile");

        // Case 1: existing ~/.xprofile keeps its user lines verbatim after disable.
        let original = "export GTK_IM_MODULE=ibus\nexport QT_IM_MODULE=ibus\n";
        write_file(&xprofile, original);

        enable_file_chooser_portal_files(&dirs, &launcher, &record).unwrap();
        // Calling enable twice must not duplicate the block.
        enable_file_chooser_portal_files(&dirs, &launcher, &record).unwrap();
        let enabled = fs::read_to_string(&xprofile).unwrap();
        assert_eq!(enabled.matches(XPROFILE_BEGIN).count(), 1);
        assert!(enabled.contains("export GTK_USE_PORTAL=1"));
        assert!(enabled.contains("export GTK_IM_MODULE=ibus"));

        disable_file_chooser_portal_files(&dirs, &record).unwrap();
        assert_eq!(fs::read_to_string(&xprofile).unwrap(), original);

        // Case 2: missing ~/.xprofile is created on enable and deleted on disable.
        fs::remove_file(&xprofile).unwrap();
        enable_file_chooser_portal_files(&dirs, &launcher, &record).unwrap();
        assert!(xprofile.is_file());
        assert!(fs::read_to_string(&xprofile).unwrap().contains("export GTK_USE_PORTAL=1"));

        disable_file_chooser_portal_files(&dirs, &record).unwrap();
        assert!(!xprofile.exists());
    }
}
