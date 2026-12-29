//! Connecting to network shares. Windows asks for the user name and password in its own
//! dialog: this module never sees, asks for or stores a credential.

use std::path::{Path, PathBuf};

use crate::Result;
#[cfg(not(target_os = "linux"))]
use crate::WinError;

/// What happened to a connection request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connect {
    /// The share is connected (or already was) and can be opened now.
    Connected,
    /// The user closed Windows' sign-in dialog.
    Cancelled,
}

/// Supported remote / device URI schemes for GVFS mounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteScheme {
    Smb,
    Sftp,
    Ftp,
    Dav,
    Davs,
    Nfs,
    Mtp,
}

impl RemoteScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smb => "smb",
            Self::Sftp => "sftp",
            Self::Ftp => "ftp",
            Self::Dav => "dav",
            Self::Davs => "davs",
            Self::Nfs => "nfs",
            Self::Mtp => "mtp",
        }
    }
}

/// A validated remote or device URI (`smb://`, `sftp://`, `ssh://`, `ftp://`, `mtp://`,
/// or UNC `\\host\share`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUri {
    pub scheme: RemoteScheme,
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// Required share name for `smb://` URIs.
    pub share: Option<String>,
    /// Optional subpath (normalized with `/`, no leading/trailing `/`, no `..`).
    pub subpath: String,
}

impl RemoteUri {
    /// Canonical URI string suitable for passing to `gio mount`.
    pub fn to_gio_uri(&self) -> String {
        let mut out = format!("{}://", self.scheme.as_str());
        if let Some(user) = &self.user {
            out.push_str(&percent_encode_component(user));
            out.push('@');
        }
        if self.scheme == RemoteScheme::Mtp
            || (self.host.starts_with('[')
                && self.host.ends_with(']')
                && self.host.contains(':'))
        {
            out.push_str(&self.host);
        } else {
            out.push_str(&percent_encode_component(&self.host));
        }
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        match self.scheme {
            RemoteScheme::Smb => {
                if let Some(share) = &self.share {
                    out.push('/');
                    out.push_str(&percent_encode_component(share));
                }
                if !self.subpath.is_empty() {
                    for seg in self.subpath.split('/') {
                        out.push('/');
                        out.push_str(&percent_encode_component(seg));
                    }
                }
            }
            RemoteScheme::Sftp
            | RemoteScheme::Ftp
            | RemoteScheme::Dav
            | RemoteScheme::Davs
            | RemoteScheme::Nfs
            | RemoteScheme::Mtp => {
                if self.subpath.is_empty() {
                    out.push('/');
                } else {
                    for seg in self.subpath.split('/') {
                        out.push('/');
                        out.push_str(&percent_encode_component(seg));
                    }
                }
            }
        }
        out
    }

    /// Short human-readable label for toasts and sidebar entries.
    pub fn display_label(&self) -> String {
        match self.scheme {
            RemoteScheme::Smb => match &self.share {
                Some(share) => format!("{share} on {}", self.host),
                None => self.host.clone(),
            },
            RemoteScheme::Sftp => match &self.user {
                Some(u) => format!("{u}@{} (SFTP)", self.host),
                None => format!("{} (SFTP)", self.host),
            },
            RemoteScheme::Ftp => match &self.user {
                Some(u) => format!("{u}@{} (FTP)", self.host),
                None => format!("{} (FTP)", self.host),
            },
            RemoteScheme::Dav | RemoteScheme::Davs => format!("{} (WebDAV)", self.host),
            RemoteScheme::Nfs => format!("{} (NFS)", self.host),
            RemoteScheme::Mtp => self.host.replace('_', " "),
        }
    }
}

/// Credentials supplied interactively by the user for a GVFS mount.
/// Password memory is wiped on drop and never logged or passed as CLI arguments.
pub struct MountCredentials {
    pub username: String,
    pub domain: Option<String>,
    pub password: String,
    pub remember: bool,
}

impl Drop for MountCredentials {
    fn drop(&mut self) {
        // SAFETY: zeroize the String's underlying byte buffer in-place before freeing.
        unsafe {
            let bytes = self.password.as_bytes_mut();
            for b in bytes.iter_mut() {
                std::ptr::write_volatile(b, 0);
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        self.password.clear();
    }
}

/// Outcome of [`mount_uri`] or [`mount_uri_with_credentials`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountOutcome {
    /// Mounted (or already mounted); `local_path` is the local GVFS FUSE folder when resolved.
    Mounted {
        uri: String,
        local_path: Option<PathBuf>,
    },
    /// The server requires credentials before mounting can proceed.
    NeedsCredentials {
        uri: String,
        needs_domain: bool,
        message: String,
    },
}

/// Legacy alias kept for compatibility with callers inspecting a resolved mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountResult {
    /// Canonical GVFS URI that was mounted.
    pub uri: String,
    /// Local FUSE path under `$XDG_RUNTIME_DIR/gvfs/...` where ZXraw can browse the mount.
    pub local_path: Option<PathBuf>,
}

fn percent_encode_component(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn percent_decode_str(s: &str) -> std::result::Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let Some(v) = b
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            else {
                return Err(format!("invalid percent-escape in \"{s}\""));
            };
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| format!("invalid UTF-8 escape in \"{s}\""))
}

fn validate_decoded_segment(seg: &str) -> std::result::Result<(), String> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err("The path cannot contain '.' or '..' segments.".into());
    }
    if seg.contains('/') || seg.contains('\\') || seg.chars().any(char::is_control) {
        return Err(format!("Invalid path segment \"{seg}\"."));
    }
    Ok(())
}

fn strip_scheme_ci<'a>(input: &'a str, scheme: &str) -> Option<&'a str> {
    if input.len() >= scheme.len()
        && input.is_char_boundary(scheme.len())
        && input[..scheme.len()].eq_ignore_ascii_case(scheme)
    {
        Some(&input[scheme.len()..])
    } else {
        None
    }
}

/// Parses and validates a remote/device URI: `smb://`, `sftp://`, `ssh://` (normalized to
/// `sftp://`), `ftp://`, `mtp://`, or UNC (`\\host\share`, `//host/share`).
pub fn parse_remote_uri(input: &str) -> std::result::Result<RemoteUri, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a server address such as smb://nas/photos or sftp://user@host".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("The address contains control characters.".into());
    }

    let (scheme, rest, is_unc) = if let Some(r) = strip_scheme_ci(trimmed, "smb://") {
        (RemoteScheme::Smb, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "sftp://") {
        (RemoteScheme::Sftp, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "ssh://") {
        (RemoteScheme::Sftp, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "ftp://") {
        (RemoteScheme::Ftp, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "davs://") {
        (RemoteScheme::Davs, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "dav://") {
        (RemoteScheme::Dav, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "nfs://") {
        (RemoteScheme::Nfs, r, false)
    } else if let Some(r) = strip_scheme_ci(trimmed, "mtp://") {
        (RemoteScheme::Mtp, r, false)
    } else if let Some(r) = trimmed.strip_prefix("//").or_else(|| trimmed.strip_prefix(r"\\")) {
        (RemoteScheme::Smb, r, true)
    } else {
        return Err(
            "Unsupported protocol. Use smb://, sftp://, ssh://, ftp://, dav://, davs://, nfs://, mtp://, or \\\\host\\share."
                .into(),
        );
    };

    let normalized_rest = if is_unc {
        rest.replace('\\', "/")
    } else {
        rest.to_string()
    };

    let (authority, raw_path) = match normalized_rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => (normalized_rest.as_str(), ""),
    };

    if authority.is_empty() {
        return Err("Enter a server host name after the protocol.".into());
    }
    if authority.chars().any(|c| c.is_whitespace() || matches!(c, '?' | '#')) {
        return Err(format!("Invalid host in \"{trimmed}\"."));
    }

    let (user, host_port) = match authority.rsplit_once('@') {
        Some((u, hp)) => {
            if scheme == RemoteScheme::Mtp {
                return Err("MTP addresses do not take a user name.".into());
            }
            if u.is_empty() || u.contains('@') || u.contains(':') {
                return Err(format!("Invalid user name in \"{trimmed}\"."));
            }
            let decoded_u = percent_decode_str(u)?;
            if decoded_u.is_empty()
                || decoded_u.contains('/')
                || decoded_u.contains('\\')
                || decoded_u.chars().any(char::is_control)
            {
                return Err(format!("Invalid user name in \"{trimmed}\"."));
            }
            (Some(decoded_u), hp)
        }
        None => (None, authority),
    };

    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err("Unclosed '[' in IPv6 address.".into());
        };
        let (addr, zone) = match ipv6.split_once('%') {
            Some((a, rest)) => {
                let Some(z) = rest.strip_prefix("25") else {
                    return Err(format!(
                        "Invalid zone escape in IPv6 address \"[{ipv6}]\" (use %25<zone>)."
                    ));
                };
                if z.is_empty()
                    || !z
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'))
                {
                    return Err(format!("Invalid zone ID in IPv6 address \"[{ipv6}]\"."));
                }
                (a, Some(z))
            }
            None => (ipv6, None),
        };
        if addr.is_empty()
            || !addr.contains(':')
            || !addr
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
        {
            return Err(format!("Invalid IPv6 address \"[{ipv6}]\"."));
        }
        let _ = zone;
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            let parsed: u16 = p
                .parse()
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| format!("Invalid port \"{p}\"."))?;
            Some(parsed)
        } else {
            return Err(format!("Invalid host \"{host_port}\"."));
        };
        (format!("[{ipv6}]"), port)
    } else if scheme == RemoteScheme::Mtp {
        // MTP device identifiers may contain brackets/colons like `[usb:001,004]`.
        let decoded_host = percent_decode_str(host_port)?;
        if decoded_host.is_empty() || decoded_host.chars().any(char::is_control) {
            return Err(format!("Invalid MTP host \"{host_port}\"."));
        }
        (decoded_host, None)
    } else {
        let (raw_host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
            if h.contains(':') {
                return Err(format!(
                    "Invalid host \"{host_port}\" (wrap IPv6 addresses in brackets)."
                ));
            }
            let parsed: u16 = p
                .parse()
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| format!("Invalid port \"{p}\"."))?;
            (h, Some(parsed))
        } else {
            (host_port, None)
        };
        let decoded_host = percent_decode_str(raw_host)?;
        if decoded_host.is_empty()
            || decoded_host.starts_with('-')
            || decoded_host.chars().any(|c| {
                c.is_control()
                    || c.is_whitespace()
                    || matches!(c, '/' | '\\' | ':' | '?' | '#' | '%' | '[' | ']' | '@')
            })
        {
            return Err(format!("Invalid host \"{raw_host}\"."));
        }
        (decoded_host, port)
    };

    if host.is_empty() || host.starts_with('-') || host.contains('\\') {
        return Err(format!("Invalid host \"{host}\"."));
    }

    let mut segments: Vec<String> = Vec::new();
    for raw_seg in raw_path.split('/').filter(|s| !s.is_empty()) {
        let decoded = percent_decode_str(raw_seg)?;
        validate_decoded_segment(&decoded)?;
        segments.push(decoded);
    }

    let (share, subpath) = match scheme {
        RemoteScheme::Smb => {
            let Some((first, tail)) = segments.split_first() else {
                return Err("Add the share name after the server, for example smb://nas/photos.".into());
            };
            (Some(first.clone()), tail.join("/"))
        }
        RemoteScheme::Sftp
        | RemoteScheme::Ftp
        | RemoteScheme::Dav
        | RemoteScheme::Davs
        | RemoteScheme::Nfs
        | RemoteScheme::Mtp => (None, segments.join("/")),
    };

    Ok(RemoteUri {
        scheme,
        user,
        host,
        port,
        share,
        subpath,
    })
}

/// Mounts a remote or device URI (`smb://`, `sftp://`, `ssh://`, `ftp://`, `dav://`,
/// `davs://`, `nfs://`, `mtp://`) via GVFS on Linux and resolves its local FUSE mount path.
/// Returns [`MountOutcome::NeedsCredentials`] if the server requires a login.
#[cfg(target_os = "linux")]
pub fn mount_uri(input: &str) -> Result<MountOutcome> {
    linux::mount_uri(input, None)
}

#[cfg(not(target_os = "linux"))]
pub fn mount_uri(_input: &str) -> Result<MountOutcome> {
    Err(WinError::Unsupported)
}

/// Mounts a remote URI via GVFS on Linux supplying interactive credentials over a private PTY
/// (never via command-line arguments or logs).
#[cfg(target_os = "linux")]
pub fn mount_uri_with_credentials(
    input: &str,
    creds: &MountCredentials,
) -> Result<MountOutcome> {
    linux::mount_uri(input, Some(creds))
}

#[cfg(not(target_os = "linux"))]
pub fn mount_uri_with_credentials(
    _input: &str,
    _creds: &MountCredentials,
) -> Result<MountOutcome> {
    Err(WinError::Unsupported)
}

/// Resolves the local GVFS FUSE mount path of an already-mounted URI on Linux, if mounted.
#[cfg(target_os = "linux")]
pub fn resolve_gvfs_local_path(input: &str) -> Option<PathBuf> {
    let parsed = parse_remote_uri(input).ok()?;
    let gvfs_root = crate::drives::linux::gvfs_root_dir();
    linux::find_gvfs_mount_path(&gvfs_root, &parsed)
        .or_else(|| linux::gio_info_local_path(&parsed.to_gio_uri()))
}

#[cfg(not(target_os = "linux"))]
pub fn resolve_gvfs_local_path(_input: &str) -> Option<PathBuf> {
    None
}

/// ERROR_CANCELLED: the user dismissed the credential dialog.
#[cfg_attr(not(windows), allow(dead_code))]
const ERROR_CANCELLED: u32 = 1223;
/// ERROR_SESSION_CREDENTIAL_CONFLICT: a connection to this server under another user exists.
#[cfg_attr(not(windows), allow(dead_code))]
const ERROR_SESSION_CREDENTIAL_CONFLICT: u32 = 1219;

/// Connects to the share `remote` (`\\server\share`, deviceless, no drive letter), letting
/// Windows prompt for credentials with `owner` (an HWND, 0 for none) as the dialog's owner.
///
/// Blocks until the user answers and the server responds, which can take tens of seconds on
/// a slow network: call it from a worker thread.
#[cfg(windows)]
pub fn connect_share(owner: isize, remote: &Path) -> Result<Connect> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::NetworkManagement::WNet::{
        CONNECT_INTERACTIVE, CONNECT_PROMPT, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection3W,
    };
    use windows::core::{PCWSTR, PWSTR};

    let mut name: Vec<u16> = remote
        .to_string_lossy()
        .trim_end_matches('\\')
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: PWSTR(name.as_mut_ptr()),
        ..Default::default()
    };
    let owner = (owner != 0).then_some(HWND(owner as *mut c_void));
    // SAFETY: `resource` points at `name`, which is NUL-terminated and outlives the call.
    // Null user name and password let Windows use saved credentials or prompt.
    let status = unsafe {
        WNetAddConnection3W(
            owner,
            &resource,
            PCWSTR::null(),
            PCWSTR::null(),
            CONNECT_INTERACTIVE | CONNECT_PROMPT,
        )
    };
    match status.0 {
        0 => Ok(Connect::Connected),
        ERROR_CANCELLED => Ok(Connect::Cancelled),
        code => Err(WinError::Api {
            op: "WNetAddConnection3W",
            code,
            message: connect_message(code),
        }),
    }
}

/// On Linux the share is mounted with `gio mount` (GVfs), with no owner window and no prompt:
/// `remote` may be `smb://host/share`, `//host/share` or `\\host\share`. The server must accept
/// the session without a password, since nothing here can ask for one; otherwise the error says
/// so. The share then appears under `$XDG_RUNTIME_DIR/gvfs/`, but this function does not return
/// that path.
#[cfg(target_os = "linux")]
pub fn connect_share(_owner: isize, remote: &Path) -> Result<Connect> {
    linux::connect(remote)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn connect_share(_owner: isize, _remote: &Path) -> Result<Connect> {
    Err(WinError::Unsupported)
}

/// A user-facing reason for a failed connection.
#[cfg_attr(not(windows), allow(dead_code))]
fn connect_message(code: u32) -> String {
    match code {
        ERROR_SESSION_CREDENTIAL_CONFLICT => "Windows is already connected to this server as \
            another user. Disconnect the other connection (for example in File Explorer) and \
            try again."
            .into(),
        53 | 67 | 1231 | 1232 => "The server or share could not be reached.".into(),
        1326 | 86 => "The user name or password was not accepted.".into(),
        _ => std::io::Error::from_raw_os_error(code as i32).to_string(),
    }
}

/// The share a mapped drive letter points at (`Z` → `\\nas\photos`), from Windows' own table
/// of connections. Does not contact the server; `None` when `letter` is not a network drive.
#[cfg(windows)]
pub fn mapped_share(letter: char) -> Option<PathBuf> {
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::core::{PCWSTR, PWSTR};

    let local: Vec<u16> = format!("{letter}:").encode_utf16().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: both buffers are valid for the given lengths; `local` is NUL-terminated.
    let status = unsafe {
        WNetGetConnectionW(PCWSTR(local.as_ptr()), Some(PWSTR(buf.as_mut_ptr())), &mut len)
    };
    // ERROR_CONNECTION_UNAVAIL (1201): a remembered drive that is not connected right now;
    // the name is still filled in.
    if status.0 != 0 && status.0 != 1201 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    (end > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

#[cfg(not(windows))]
pub fn mapped_share(_letter: char) -> Option<PathBuf> {
    None
}

/// Linux: shares are mounted with `gio mount` (GVfs). There are no drive letters, so
/// [`mapped_share`] is always `None` here.
#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::{
        Connect, MountCredentials, MountOutcome, RemoteScheme, RemoteUri, parse_remote_uri,
    };
    use crate::drives::linux::{gvfs_root_dir, parse_gvfs_dir_name, run_cmd_timeout};
    use crate::{Result, WinError};

    /// How long `gio mount` may take before it is killed.
    const MOUNT_TIMEOUT: Duration = Duration::from_secs(60);
    /// How long `gio info` may take when resolving a mounted URI's local path.
    const INFO_TIMEOUT: Duration = Duration::from_secs(3);
    const NEEDS_LOGIN: &str = "The server needs a user name, password, or SSH key that ZXraw \
        cannot prompt for directly. Connect once from your desktop file manager (or add your SSH \
        key to ssh-agent) and try again.";

    /// A share on a server: `smb://host/name`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Share {
        pub(crate) host: String,
        pub(crate) name: String,
    }

    /// The server and share of `text`, which is `smb://host/share[/…]`, `//host/share[/…]` or
    /// `\\host\share[\…]`. Anything after the share is ignored. A user name, a port or an empty
    /// part is rejected.
    pub(crate) fn parse_share(text: &str) -> std::result::Result<Share, String> {
        let rest = if let Some(rest) = text
            .get(..6)
            .filter(|scheme| scheme.eq_ignore_ascii_case("smb://"))
            .map(|_| &text[6..])
        {
            rest
        } else if let Some(rest) = text.strip_prefix("//").or_else(|| text.strip_prefix(r"\\")) {
            rest
        } else {
            return Err(format!(
                "not a network share: {text} (use smb://host/share or \\\\host\\share)"
            ));
        };
        let mut parts = rest.split(['/', '\\']);
        let host = parts.next().unwrap_or_default();
        let name = parts.next().unwrap_or_default();
        if host.is_empty() || name.is_empty() {
            return Err(format!("no server and share in {text}"));
        }
        if host
            .chars()
            .any(|c| matches!(c, '@' | ':') || c.is_whitespace())
        {
            return Err(format!(
                "{host} has a user name or port, which is not supported here"
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(format!("the share name in {text} has control characters"));
        }
        Ok(Share {
            host: host.to_string(),
            name: name.to_string(),
        })
    }

    /// Where GVfs shows a mounted share: `$XDG_RUNTIME_DIR/gvfs/smb-share:server=HOST,share=NAME`.
    #[cfg(test)]
    pub(crate) fn gvfs_share_path(runtime_dir: &Path, share: &Share) -> PathBuf {
        runtime_dir.join("gvfs").join(format!(
            "smb-share:server={},share={}",
            share.host, share.name
        ))
    }

    /// Mounts the share or remote URI `remote` with `gio mount`, waiting at most [`MOUNT_TIMEOUT`].
    pub(crate) fn connect(remote: &Path) -> Result<Connect> {
        let text = remote.to_string_lossy();
        let url = if let Ok(parsed) = parse_remote_uri(&text) {
            parsed.to_gio_uri()
        } else {
            let share = parse_share(&text).map_err(WinError::Invalid)?;
            let name = crate::shell::linux::percent_encode(share.name.as_bytes(), false);
            format!("smb://{}/{name}", share.host)
        };
        gio_mount_raw(&url, remote)
    }

    /// Mounts `smb://`, `sftp://`, `ssh://`, `ftp://`, `dav://`, `davs://`, `nfs://`, or
    /// `mtp://` via `gio mount` and resolves its local GVFS FUSE path.
    pub(crate) fn mount_uri(
        input: &str,
        creds: Option<&MountCredentials>,
    ) -> Result<MountOutcome> {
        let parsed = parse_remote_uri(input).map_err(WinError::Invalid)?;
        let url = parsed.to_gio_uri();
        let res = match creds {
            Some(c) => gio_mount_with_pty(&url, c),
            None => gio_mount_raw(&url, Path::new(&url)),
        };
        match res {
            Ok(Connect::Connected) => {
                let gvfs_root = gvfs_root_dir();
                let local_path = find_gvfs_mount_path(&gvfs_root, &parsed)
                    .or_else(|| gio_info_local_path(&url));
                Ok(MountOutcome::Mounted {
                    uri: url,
                    local_path,
                })
            }
            Ok(Connect::Cancelled) => Ok(MountOutcome::NeedsCredentials {
                uri: url,
                needs_domain: parsed.scheme == RemoteScheme::Smb,
                message: "Authentication required.".into(),
            }),
            Err(WinError::Api { message, .. }) if message == NEEDS_LOGIN => {
                Ok(MountOutcome::NeedsCredentials {
                    uri: url,
                    needs_domain: parsed.scheme == RemoteScheme::Smb,
                    message: "Enter credentials for this server.".into(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Prompt recognised on the final line of `gio mount`'s PTY output.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PtyPrompt {
        UnsupportedInteractive,
        SavePassword,
        Password,
        Domain,
        User,
    }

    /// Rejects CR/LF or other control characters in credentials before writing to a PTY.
    pub(crate) fn validate_credentials(creds: &MountCredentials) -> std::result::Result<(), String> {
        let bad = |s: &str| s.chars().any(char::is_control);
        if bad(&creds.username)
            || creds.domain.as_deref().is_some_and(bad)
            || bad(&creds.password)
        {
            return Err("Credentials cannot contain newlines or control characters.".into());
        }
        Ok(())
    }

    /// Classifies only the final incomplete line of PTY output in strict precedence order:
    /// unhandled SSH host-key/passphrase prompts first, then save-password, then password,
    /// then domain, then user.
    pub(crate) fn classify_pty_prompt(pending: &str) -> Option<PtyPrompt> {
        let last = pending
            .rsplit(['\n', '\r'])
            .next()
            .unwrap_or("")
            .trim();
        if last.is_empty() {
            return None;
        }
        let lower = last.to_ascii_lowercase();
        if lower.contains("continue connecting")
            || lower.contains("authenticity of host")
            || lower.contains("are you sure you want to continue")
            || lower.contains("enter passphrase")
        {
            return Some(PtyPrompt::UnsupportedInteractive);
        }
        // `gio mount` prints an informational header line like
        // `Enter password for share “data” on “server”:` or
        // `Enter user and password for share “data” on “server”:` right before
        // `User […]: ` / `Domain […]: ` / `Password: `. Never answer the header itself
        // if a PTY read splits before the actual prompt line arrives.
        if lower.starts_with("enter ")
            && (lower.contains("password for ") || lower.contains("user and password for "))
            && lower.ends_with(':')
        {
            return None;
        }
        if (lower.contains("save password") || lower.contains("remember"))
            && (lower.ends_with('?') || lower.ends_with(':') || lower.ends_with(']'))
        {
            return Some(PtyPrompt::SavePassword);
        }
        if lower.contains("password") && lower.ends_with(':') {
            return Some(PtyPrompt::Password);
        }
        if lower.contains("domain") && lower.ends_with(':') {
            return Some(PtyPrompt::Domain);
        }
        if (lower.starts_with("user") || lower.contains("username")) && lower.ends_with(':') {
            return Some(PtyPrompt::User);
        }
        None
    }

    /// Removes literal password occurrences and interactive prompt lines from PTY output while
    /// preserving error diagnostics (such as wrong-password or authentication-failed messages).
    pub(crate) fn scrub_pty_output(output: &str, password: &str) -> String {
        let redacted = if !password.is_empty() {
            output.replace(password, "[redacted]")
        } else {
            output.to_string()
        };
        redacted
            .split(['\n', '\r'])
            .filter(|line| !line.trim().is_empty() && classify_pty_prompt(line).is_none())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn zeroize_string(s: &mut String) {
        // SAFETY: overwrites UTF-8 backing buffer with zeroes before clearing.
        unsafe {
            for b in s.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        s.clear();
    }

    fn zeroize_bytes(buf: &mut [u8]) {
        for b in buf.iter_mut() {
            // SAFETY: valid mutable reference.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }

    /// Runs `gio mount -- <url>` attached to a private PTY so interactive username / domain /
    /// password prompts can be answered without passing secrets in arguments or logs.
    fn gio_mount_with_pty(url: &str, creds: &MountCredentials) -> Result<Connect> {
        use std::ffi::CStr;
        use std::io::Write as _;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        validate_credentials(creds).map_err(WinError::Invalid)?;

        // SAFETY: POSIX PTY setup using standard libc calls.
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master_fd < 0 {
            return Err(WinError::Io {
                op: "posix_openpt",
                path: PathBuf::from(url),
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: fresh fd we own.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        if unsafe { libc::grantpt(master.as_raw_fd()) } != 0
            || unsafe { libc::unlockpt(master.as_raw_fd()) } != 0
        {
            return Err(WinError::Io {
                op: "unlockpt",
                path: PathBuf::from(url),
                source: std::io::Error::last_os_error(),
            });
        }
        let mut name_buf = [0 as libc::c_char; 256];
        if unsafe { libc::ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) } != 0 {
            return Err(WinError::Io {
                op: "ptsname_r",
                path: PathBuf::from(url),
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: ptsname_r NUL-terminates name_buf on success.
        let slave_name = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
        let slave_fd = unsafe { libc::open(slave_name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if slave_fd < 0 {
            return Err(WinError::Io {
                op: "open pty slave",
                path: PathBuf::from(url),
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: fresh fd we own.
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        // Disable ECHO on the PTY so password bytes are never echoed into the output log.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(slave.as_raw_fd(), &mut tio) == 0 {
                tio.c_lflag &= !libc::ECHO;
                let _ = libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &tio);
            }
        }
        let stdin_fd = slave.try_clone().map_err(|source| WinError::Io {
            op: "dup pty",
            path: PathBuf::from(url),
            source,
        })?;
        let stdout_fd = slave.try_clone().map_err(|source| WinError::Io {
            op: "dup pty",
            path: PathBuf::from(url),
            source,
        })?;
        let mut child = Command::new("gio")
            .args(["mount", "--", url])
            .stdin(Stdio::from(stdin_fd))
            .stdout(Stdio::from(stdout_fd))
            .stderr(Stdio::from(slave))
            .spawn()
            .map_err(|source| WinError::Io {
                op: "gio mount",
                path: PathBuf::from(url),
                source,
            })?;

        let mut master_file = std::fs::File::from(master);
        let started = Instant::now();
        let mut output = String::new();
        let mut pending = String::new();
        let mut sent_user = false;
        let mut sent_domain = false;
        let mut sent_pass = 0u8;
        let mut pty_open = true;
        let mut buf = [0u8; 512];
        let mut early_err: Option<WinError> = None;

        let status = loop {
            if pty_open {
                let mut pfd = libc::pollfd {
                    fd: master_file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: valid pollfd pointer for 1 entry.
                let ready = unsafe { libc::poll(&mut pfd, 1, 50) };
                if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
                    let n = unsafe {
                        libc::read(
                            master_file.as_raw_fd(),
                            buf.as_mut_ptr().cast(),
                            buf.len(),
                        )
                    };
                    if n > 0 {
                        let chunk = String::from_utf8_lossy(&buf[..n as usize]);
                        output.push_str(&chunk);
                        pending.push_str(&chunk);
                        if let Some(prompt) = classify_pty_prompt(&pending) {
                            match prompt {
                                PtyPrompt::UnsupportedInteractive => {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    early_err = Some(WinError::Api {
                                        op: "gio mount",
                                        code: 0,
                                        message: "This server requires verifying an SSH host key \
                                            or unlocking an SSH key passphrase. Connect once in a \
                                            terminal (or add the key to ssh-agent) and try again."
                                            .into(),
                                    });
                                    break None;
                                }
                                PtyPrompt::SavePassword => {
                                    let _ = writeln!(
                                        master_file,
                                        "{}",
                                        if creds.remember { "y" } else { "n" }
                                    );
                                    let _ = master_file.flush();
                                    zeroize_string(&mut pending);
                                }
                                PtyPrompt::Password => {
                                    if sent_pass >= 1 {
                                        let _ = child.kill();
                                        let _ = child.wait();
                                        early_err = Some(WinError::Api {
                                            op: "gio mount",
                                            code: 0,
                                            message: "The user name or password was not accepted."
                                                .into(),
                                        });
                                        break None;
                                    }
                                    let _ = writeln!(master_file, "{}", creds.password);
                                    let _ = master_file.flush();
                                    sent_pass += 1;
                                    zeroize_string(&mut pending);
                                }
                                PtyPrompt::Domain if !sent_domain && sent_pass == 0 => {
                                    let _ = writeln!(
                                        master_file,
                                        "{}",
                                        creds.domain.as_deref().unwrap_or("")
                                    );
                                    let _ = master_file.flush();
                                    sent_domain = true;
                                    zeroize_string(&mut pending);
                                }
                                PtyPrompt::User if !sent_user && sent_pass == 0 => {
                                    let _ = writeln!(master_file, "{}", creds.username);
                                    let _ = master_file.flush();
                                    sent_user = true;
                                    zeroize_string(&mut pending);
                                }
                                PtyPrompt::User | PtyPrompt::Domain => {
                                    // Repeated credential prompt (e.g. after a rejected login);
                                    // fail fast instead of waiting 60 s for MOUNT_TIMEOUT.
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    early_err = Some(WinError::Api {
                                        op: "gio mount",
                                        code: 0,
                                        message: "The user name or password was not accepted."
                                            .into(),
                                    });
                                    break None;
                                }
                            }
                        }
                    } else if n == 0 {
                        pty_open = false;
                    } else {
                        let kind = std::io::Error::last_os_error().kind();
                        if !matches!(
                            kind,
                            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                        ) {
                            pty_open = false;
                        }
                    }
                } else if ready > 0
                    && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                {
                    pty_open = false;
                }
            } else {
                std::thread::sleep(Duration::from_millis(25));
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    // Drain any remaining readable bytes left in the PTY buffer after exit.
                    if pty_open {
                        for _ in 0..16 {
                            let mut pfd = libc::pollfd {
                                fd: master_file.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            // SAFETY: valid pollfd pointer for 1 entry.
                            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
                            if ready <= 0 || (pfd.revents & libc::POLLIN) == 0 {
                                break;
                            }
                            let n = unsafe {
                                libc::read(
                                    master_file.as_raw_fd(),
                                    buf.as_mut_ptr().cast(),
                                    buf.len(),
                                )
                            };
                            if n > 0 {
                                output.push_str(&String::from_utf8_lossy(&buf[..n as usize]));
                            } else if n == 0 {
                                break;
                            } else {
                                let kind = std::io::Error::last_os_error().kind();
                                if matches!(
                                    kind,
                                    std::io::ErrorKind::Interrupted
                                        | std::io::ErrorKind::WouldBlock
                                ) {
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                    break Some(status);
                }
                Ok(None) if started.elapsed() < MOUNT_TIMEOUT => continue,
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    early_err = Some(WinError::Api {
                        op: "gio mount",
                        code: 0,
                        message: format!(
                            "the server did not answer within {} s",
                            MOUNT_TIMEOUT.as_secs()
                        ),
                    });
                    break None;
                }
                Err(source) => {
                    early_err = Some(WinError::Io {
                        op: "gio mount",
                        path: PathBuf::from(url),
                        source,
                    });
                    break None;
                }
            }
        };

        let result = if let Some(err) = early_err {
            Err(err)
        } else {
            let status = status.expect("loop exited with status or early_err");
            let clean = scrub_pty_output(&output, &creds.password);
            classify(status.success(), &clean)
        };
        zeroize_string(&mut output);
        zeroize_string(&mut pending);
        zeroize_bytes(&mut buf);
        result
    }

    fn gio_mount_raw(url: &str, display_path: &Path) -> Result<Connect> {
        let mut child = Command::new("gio")
            .args(["mount", "--", url])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    WinError::Api {
                        op: "gio mount",
                        code: 0,
                        message: "gio (gvfs) is not installed on this system.".into(),
                    }
                } else {
                    WinError::Io {
                        op: "gio mount",
                        path: display_path.to_path_buf(),
                        source,
                    }
                }
            })?;

        // Read stdout and stderr on their own threads: a full pipe would block gio, and
        // `gio mount` writes "Authentication Required / Enter password…" prompts to stdout
        // (leaving stderr empty) when stdin is closed.
        let (out_tx, out_rx) = mpsc::channel();
        if let Some(mut stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = stdout.read_to_string(&mut text);
                let _ = out_tx.send(text);
            });
        }
        let (err_tx, err_rx) = mpsc::channel();
        if let Some(mut stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                let _ = err_tx.send(text);
            });
        }

        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < MOUNT_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(WinError::Api {
                        op: "gio mount",
                        code: 0,
                        message: format!(
                            "the server did not answer within {} s",
                            MOUNT_TIMEOUT.as_secs()
                        ),
                    });
                }
                Err(source) => {
                    return Err(WinError::Io {
                        op: "gio mount",
                        path: display_path.to_path_buf(),
                        source,
                    });
                }
            }
        };
        // A grandchild may keep the pipe open, so do not wait for it for long.
        let stderr = err_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        let stdout = out_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        let combined = match (stderr.trim().is_empty(), stdout.trim().is_empty()) {
            (false, false) => format!("{stderr}\n{stdout}"),
            (false, true) => stderr,
            (true, false) => stdout,
            (true, true) => String::new(),
        };
        classify(status.success(), &combined)
    }

    /// Scans `gvfs_root` (e.g. `/run/user/1000/gvfs`) for an entry matching `uri` and appends
    /// any subpath from `uri`.
    pub(crate) fn find_gvfs_mount_path(gvfs_root: &Path, uri: &RemoteUri) -> Option<PathBuf> {
        let entries = std::fs::read_dir(gvfs_root).ok()?;
        let want_host = uri.host.trim_matches(['[', ']']).to_ascii_lowercase();
        let want_port = uri.port.map(|p| p.to_string());
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            let Some(parsed) = parse_gvfs_dir_name(&name) else {
                continue;
            };
            if parsed.scheme != uri.scheme.as_str() {
                continue;
            }
            let dir_host = parsed
                .params
                .get("server")
                .or_else(|| parsed.params.get("host"))
                .map(|s| s.trim_matches(['[', ']']).to_ascii_lowercase())
                .unwrap_or_default();
            if dir_host != want_host {
                continue;
            }
            if let Some(want_share) = &uri.share {
                let dir_share = parsed.params.get("share").map(String::as_str).unwrap_or("");
                if !dir_share.eq_ignore_ascii_case(want_share) {
                    continue;
                }
            }
            if let Some(want_user) = &uri.user
                && let Some(dir_user) = parsed.params.get("user")
                && !dir_user.eq_ignore_ascii_case(want_user)
            {
                continue;
            }
            if want_port.as_deref() != parsed.params.get("port").map(String::as_str)
                && want_port.is_some()
                && parsed.params.contains_key("port")
            {
                continue;
            }
            let mut path = entry.path();
            if !uri.subpath.is_empty() {
                for seg in uri.subpath.split('/') {
                    path.push(seg);
                }
            }
            return Some(path);
        }
        // Fallback for SMB without reading dir if exact expected dir exists.
        if uri.scheme == RemoteScheme::Smb
            && let Some(share) = &uri.share
        {
            let mut candidate = gvfs_root.join(format!(
                "smb-share:server={},share={}",
                uri.host, share
            ));
            if !uri.subpath.is_empty() {
                for seg in uri.subpath.split('/') {
                    candidate.push(seg);
                }
            }
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    /// Parses the `local path: /run/user/...` line from `gio info <uri>` output.
    pub(crate) fn parse_gio_info_local_path(stdout: &str) -> Option<PathBuf> {
        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("local path:") {
                let p = rest.trim();
                if !p.is_empty() && p.starts_with('/') {
                    return Some(PathBuf::from(p));
                }
            }
        }
        None
    }

    /// Runs `gio info -- <uri>` with a short timeout to resolve its local GVFS FUSE path.
    pub(crate) fn gio_info_local_path(uri: &str) -> Option<PathBuf> {
        let (ok, stdout, _) = run_cmd_timeout("gio", &["info", "--", uri], INFO_TIMEOUT).ok()?;
        if !ok {
            return None;
        }
        parse_gio_info_local_path(&stdout)
    }

    /// The outcome of a finished `gio mount`. A share that is already mounted counts as
    /// connected. Something that looks like a missing login (gio cannot prompt, since stdin is
    /// closed) becomes an error asking the user to connect from the file manager.
    pub(crate) fn classify(success: bool, stderr: &str) -> Result<Connect> {
        if success {
            return Ok(Connect::Connected);
        }
        let lower = stderr.to_lowercase();
        if lower.contains("already mounted") {
            return Ok(Connect::Connected);
        }
        const LOGIN_MARKERS: &[&str] = &[
            "anonymous",
            "password",
            "permission denied",
            "access denied",
            "logon failure",
            "authentication",
            "not authorized",
            "cancelled",
        ];
        let message = if LOGIN_MARKERS.iter().any(|marker| lower.contains(marker)) {
            NEEDS_LOGIN.to_string()
        } else {
            stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("gio could not mount the share")
                .to_string()
        };
        Err(WinError::Api {
            op: "gio mount",
            code: 0,
            message,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn share_urls_and_unc_paths_are_parsed() {
            let share = |host: &str, name: &str| Share {
                host: host.into(),
                name: name.into(),
            };
            assert_eq!(parse_share("smb://nas/photos"), Ok(share("nas", "photos")));
            assert_eq!(
                parse_share("SMB://nas/photos/2024/x"),
                Ok(share("nas", "photos"))
            );
            assert_eq!(parse_share("//nas/photos"), Ok(share("nas", "photos")));
            assert_eq!(parse_share(r"\\nas\photos\sub"), Ok(share("nas", "photos")));
            assert_eq!(
                parse_share("smb://nas/My Share/"),
                Ok(share("nas", "My Share"))
            );
            assert_eq!(
                parse_share("smb://192.168.1.5/C$"),
                Ok(share("192.168.1.5", "C$"))
            );
        }

        #[test]
        fn incomplete_or_foreign_paths_are_rejected() {
            for bad in [
                "smb://nas",
                "smb://",
                "//nas/",
                "smb:///photos",
                "http://nas/photos",
                "C:\\Users",
                "smb://user@nas/photos",
                "smb://nas:445/photos",
                "",
            ] {
                assert!(parse_share(bad).is_err(), "{bad} should be rejected");
            }
        }

        #[test]
        fn gvfs_path_names_server_and_share() {
            let share = Share {
                host: "nas".into(),
                name: "photos".into(),
            };
            assert_eq!(
                gvfs_share_path(Path::new("/run/user/1000"), &share),
                PathBuf::from("/run/user/1000/gvfs/smb-share:server=nas,share=photos")
            );
        }

        /// Runs `gio mount` against a name that cannot resolve. Needs gio on the machine.
        #[test]
        #[ignore = "needs gio and a desktop session"]
        fn connect_to_an_unknown_server_is_an_error() {
            let remote = Path::new("smb://zx-test-host.invalid/none");
            assert!(connect(remote).is_err());
        }

        #[test]
        fn mount_outcomes_are_classified() {
            assert!(matches!(classify(true, ""), Ok(Connect::Connected)));
            assert!(matches!(
                classify(false, "Error: Location is already mounted"),
                Ok(Connect::Connected)
            ));
            for login in [
                "Error mounting: Anonymous access denied",
                "Failed to mount: Operation was cancelled",
                "Logon failure: unknown user name or bad password",
            ] {
                match classify(false, login) {
                    Err(WinError::Api { message, .. }) => assert_eq!(message, NEEDS_LOGIN),
                    other => panic!("{login}: {other:?}"),
                }
            }
            match classify(false, "\n  Failed to resolve host nas\n") {
                Err(WinError::Api { message, .. }) => {
                    assert_eq!(message, "Failed to resolve host nas")
                }
                other => panic!("{other:?}"),
            }
        }

        #[test]
        fn find_gvfs_mount_path_resolves_smb_sftp_ftp_and_mtp() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("smb-share:server=nas.local,share=photos"))
                .unwrap();
            std::fs::create_dir(dir.path().join("sftp:host=box.example.com,user=dev")).unwrap();
            std::fs::create_dir(dir.path().join("ftp:host=files.example.org,port=2121")).unwrap();
            std::fs::create_dir(dir.path().join("mtp:host=Google_Pixel_7_1234")).unwrap();

            let smb = parse_remote_uri("smb://nas.local/photos/2026/raw").unwrap();
            assert_eq!(
                find_gvfs_mount_path(dir.path(), &smb),
                Some(
                    dir.path()
                        .join("smb-share:server=nas.local,share=photos")
                        .join("2026")
                        .join("raw")
                )
            );

            let sftp = parse_remote_uri("ssh://dev@box.example.com/srv/media").unwrap();
            assert_eq!(
                find_gvfs_mount_path(dir.path(), &sftp),
                Some(
                    dir.path()
                        .join("sftp:host=box.example.com,user=dev")
                        .join("srv")
                        .join("media")
                )
            );

            let ftp = parse_remote_uri("ftp://files.example.org:2121/pub").unwrap();
            assert_eq!(
                find_gvfs_mount_path(dir.path(), &ftp),
                Some(
                    dir.path()
                        .join("ftp:host=files.example.org,port=2121")
                        .join("pub")
                )
            );

            let mtp = parse_remote_uri("mtp://Google_Pixel_7_1234/").unwrap();
            assert_eq!(
                find_gvfs_mount_path(dir.path(), &mtp),
                Some(dir.path().join("mtp:host=Google_Pixel_7_1234"))
            );
        }

        #[test]
        fn gio_info_local_path_is_parsed() {
            let out = "display name: photos\nedit name: photos\nlocal path: /run/user/1000/gvfs/sftp:host=box/srv\ntype: directory\n";
            assert_eq!(
                parse_gio_info_local_path(out),
                Some(PathBuf::from("/run/user/1000/gvfs/sftp:host=box/srv"))
            );
            assert_eq!(parse_gio_info_local_path("type: directory\n"), None);
        }

        #[test]
        fn pty_prompt_classifier_and_credential_validation_follow_strict_order() {
            // Save password must match before Password even though both contain "password".
            assert_eq!(
                classify_pty_prompt("Password:\nSave password in keyring? [y/N]: "),
                Some(PtyPrompt::SavePassword)
            );
            // Password prompt containing "user" in text must match Password, not User.
            assert_eq!(
                classify_pty_prompt("Password for user alice on nas: "),
                Some(PtyPrompt::Password)
            );
            // Only the final line is matched.
            assert_eq!(
                classify_pty_prompt("User [alice]: \nPassword: "),
                Some(PtyPrompt::Password)
            );
            assert_eq!(
                classify_pty_prompt("Domain [WORKGROUP]: "),
                Some(PtyPrompt::Domain)
            );
            assert_eq!(
                classify_pty_prompt("User [zuhu]: "),
                Some(PtyPrompt::User)
            );
            // Informational `gio mount` headers before the actual prompt must not be answered.
            assert_eq!(
                classify_pty_prompt(
                    "Authentication Required\r\nEnter password for share “data” on “nas”:"
                ),
                None
            );
            assert_eq!(
                classify_pty_prompt(
                    "Authentication Required\r\nEnter user and password for share “data” on “nas”:"
                ),
                None
            );
            // Once the actual prompt follows the header, it classifies normally.
            assert_eq!(
                classify_pty_prompt(
                    "Authentication Required\r\nEnter password for share “data” on “nas”:\r\nDomain [WORKGROUP]: "
                ),
                Some(PtyPrompt::Domain)
            );
            // Unhandled SSH host-key & passphrase prompts fail fast.
            assert_eq!(
                classify_pty_prompt(
                    "The authenticity of host 'box' can't be established.\nAre you sure you want to continue connecting (yes/no)? "
                ),
                Some(PtyPrompt::UnsupportedInteractive)
            );
            assert_eq!(
                classify_pty_prompt("Enter passphrase for key '/home/u/.ssh/id_ed25519': "),
                Some(PtyPrompt::UnsupportedInteractive)
            );

            // Scrubbing strips the secret and prompt lines (including \r-separated ones) while
            // keeping password-error lines.
            let scrubbed = scrub_pty_output(
                "User [alice]: \rPassword: \r\nError: bad password s3cr3t!",
                "s3cr3t!",
            );
            assert!(!scrubbed.contains("s3cr3t!"));
            assert!(!scrubbed.contains("User [alice]"));
            assert!(scrubbed.contains("bad password"));

            // Credentials with newlines/controls are rejected.
            let bad = MountCredentials {
                username: "alice\nbob".into(),
                domain: None,
                password: "ok".into(),
                remember: false,
            };
            assert!(validate_credentials(&bad).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_uri_validation_accepts_supported_protocols_and_rejects_bad_ones() {
        let smb = parse_remote_uri("smb://alice@nas.local:445/My Share/2026").unwrap();
        assert_eq!(smb.scheme, RemoteScheme::Smb);
        assert_eq!(smb.user.as_deref(), Some("alice"));
        assert_eq!(smb.host, "nas.local");
        assert_eq!(smb.port, Some(445));
        assert_eq!(smb.share.as_deref(), Some("My Share"));
        assert_eq!(smb.subpath, "2026");
        assert_eq!(smb.to_gio_uri(), "smb://alice@nas.local:445/My%20Share/2026");

        // Already percent-encoded URI does NOT double-encode (`%20` stays `%20`, not `%2520`).
        let encoded = parse_remote_uri("smb://nas.local/My%20Share/Raw%202026").unwrap();
        assert_eq!(encoded.share.as_deref(), Some("My Share"));
        assert_eq!(encoded.subpath, "Raw 2026");
        assert_eq!(encoded.to_gio_uri(), "smb://nas.local/My%20Share/Raw%202026");

        let ssh = parse_remote_uri("ssh://dev@box.example.com:2222/srv/photos").unwrap();
        assert_eq!(ssh.scheme, RemoteScheme::Sftp);
        assert_eq!(ssh.to_gio_uri(), "sftp://dev@box.example.com:2222/srv/photos");

        let unc = parse_remote_uri(r"\\nas\photos\raw").unwrap();
        assert_eq!(unc.scheme, RemoteScheme::Smb);
        assert_eq!(unc.to_gio_uri(), "smb://nas/photos/raw");

        let ftp = parse_remote_uri("ftp://ftp.example.org/pub").unwrap();
        assert_eq!(ftp.to_gio_uri(), "ftp://ftp.example.org/pub");

        let mtp = parse_remote_uri("mtp://Google_Pixel_7/").unwrap();
        assert_eq!(mtp.scheme, RemoteScheme::Mtp);
        assert_eq!(mtp.to_gio_uri(), "mtp://Google_Pixel_7/");

        let davs = parse_remote_uri("davs://alice@cloud.example.com/remote.php/dav").unwrap();
        assert_eq!(davs.scheme, RemoteScheme::Davs);
        assert_eq!(
            davs.to_gio_uri(),
            "davs://alice@cloud.example.com/remote.php/dav"
        );

        let nfs = parse_remote_uri("nfs://nas.local/export/media").unwrap();
        assert_eq!(nfs.scheme, RemoteScheme::Nfs);
        assert_eq!(nfs.to_gio_uri(), "nfs://nas.local/export/media");

        let ipv6 = parse_remote_uri("sftp://user@[fe80::1]:22/data").unwrap();
        assert_eq!(ipv6.host, "[fe80::1]");
        assert_eq!(ipv6.port, Some(22));

        let ipv6_zone = parse_remote_uri("sftp://user@[fe80::1%25eth0]:22/data").unwrap();
        assert_eq!(ipv6_zone.host, "[fe80::1%25eth0]");

        for bad in [
            "",
            "   ",
            "http://example.com",
            "file:///etc/passwd",
            "smb://nas",
            "smb://nas/",
            "sftp://",
            "sftp://-evil-flag/path",
            "sftp://host:0/path",
            "sftp://host:99999/path",
            "sftp://fe80::1/path",
            "sftp://host:1:2/path",
            "sftp://bad%20host/path",
            "sftp://bad%ZZhost/path",
            "sftp://[fe80::1%eth0]/path",
            "sftp://[%25eth0]/path",
            "sftp://[not-ipv6]/path",
            "sftp://[fe80::1%25]/path",
            "sftp://%5B127.0.0.1%250A%5D/path",
            "sftp://%5B127.0.0.1%252Fetc%5D/path",
            "sftp://%5Buser%40host%5D/path",
            "sftp://host/a/../b",
            "sftp://host/%2e%2e/etc",
            "smb://nas/share/a\nb",
            "smb://nas/share/a%0Ab",
            "mtp://user@phone/",
        ] {
            assert!(parse_remote_uri(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn local_drive_letters_are_not_mapped_shares() {
        // A drive letter that cannot be mapped (no network drive is ever 0:).
        assert_eq!(mapped_share('0'), None);
    }

    #[test]
    fn failure_messages_are_plain() {
        assert!(connect_message(1219).contains("another user"));
        assert!(connect_message(1326).contains("not accepted"));
        assert!(!connect_message(5).is_empty());
    }
}
