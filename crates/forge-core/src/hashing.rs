//! File hashing and checksum manifests.
//!
//! * **BLAKE3** — full-content hash used for copy verification, duplicate confirmation and
//!   manifests. Fast (multi-GB/s, SIMD) and cryptographically strong.
//! * **xxh3 partial hash** — size + first/last 64 KiB; a cheap prefilter for duplicate
//!   staging. Never used as proof of equality on its own.
//!
//! SHA-256/MD5 are deliberately not provided: BLAKE3 covers integrity needs and the manifest
//! format is `b3sum`-compatible, so users can verify with an off-the-shelf tool.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use forge_jobs::{CancelToken, Progress};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::Xxh3;

use crate::cloud;
use crate::error::{CoreError, Result};
use crate::ops::{WalkItem, walk_tree};
use crate::paths;

/// Read chunk size for hashing (1 MiB: large enough for sequential throughput, small enough
/// for responsive cancellation).
pub const HASH_CHUNK: usize = 1024 * 1024;
/// Bytes read from each end of the file for [`partial_hash`].
pub const PARTIAL_BYTES: u64 = 64 * 1024;

/// A 32-byte BLAKE3 digest.
pub type Digest = [u8; 32];

/// A path that could not be processed, with the error message.
pub type PathError = (PathBuf, String);

/// Stream a reader through BLAKE3, checking `cancel` (pause/cancel) per chunk and adding
/// bytes to `progress` if given. `path` is only used for error messages.
pub fn hash_reader<R: Read>(
    mut r: R,
    path: &Path,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> Result<Digest> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    loop {
        cancel.check()?;
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CoreError::io(path, e)),
        };
        hasher.update(&buf[..n]);
        if let Some(p) = progress {
            p.add_bytes(n as u64);
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Full BLAKE3 hash of a file (streaming, cancellable).
pub fn hash_file(path: &Path, cancel: &CancelToken, progress: Option<&Progress>) -> Result<Digest> {
    let f = File::open(path).map_err(|e| CoreError::io(path, e))?;
    hash_reader(f, path, cancel, progress)
}

/// Cheap staging hash: xxh3-64 over (size, first 64 KiB, last 64 KiB). Files up to 128 KiB
/// are hashed completely.
pub fn partial_hash(path: &Path) -> Result<u64> {
    let mut f = File::open(path).map_err(|e| CoreError::io(path, e))?;
    let size = f.metadata().map_err(|e| CoreError::io(path, e))?.len();
    let mut h = Xxh3::new();
    h.update(&size.to_le_bytes());
    let io = |e| CoreError::io(path, e);
    if size == 0 {
        return Ok(h.digest());
    }
    if size <= PARTIAL_BYTES * 2 {
        let mut buf = vec![0u8; size as usize];
        let n = read_up_to(&mut f, &mut buf).map_err(io)?;
        h.update(&buf[..n]);
    } else {
        let mut buf = vec![0u8; PARTIAL_BYTES as usize];
        f.read_exact(&mut buf).map_err(io)?;
        h.update(&buf);
        f.seek(SeekFrom::End(-(PARTIAL_BYTES as i64))).map_err(io)?;
        f.read_exact(&mut buf).map_err(io)?;
        h.update(&buf);
    }
    Ok(h.digest())
}

/// Like [`partial_hash`], reusing a caller-provided scratch buffer (ideally `2 * PARTIAL_BYTES`
/// = 128 KiB) to avoid per-file heap allocations and extra `read()` EOF syscalls during bulk
/// duplicate scans.
pub fn partial_hash_with_buf(path: &Path, buf: &mut [u8]) -> Result<u64> {
    let mut f = File::open(path).map_err(|e| CoreError::io(path, e))?;
    let size = f.metadata().map_err(|e| CoreError::io(path, e))?.len();
    let mut h = Xxh3::new();
    h.update(&size.to_le_bytes());
    let io = |e| CoreError::io(path, e);
    if size == 0 {
        return Ok(h.digest());
    }
    if size <= PARTIAL_BYTES * 2 {
        let target = size as usize;
        if buf.len() >= target {
            let n = read_up_to(&mut f, &mut buf[..target]).map_err(io)?;
            h.update(&buf[..n]);
        } else {
            let mut remaining = target;
            while remaining > 0 {
                let want = remaining.min(buf.len());
                let n = read_up_to(&mut f, &mut buf[..want]).map_err(io)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                remaining -= n;
            }
        }
    } else {
        let chunk = PARTIAL_BYTES as usize;
        if buf.len() >= chunk {
            let slice = &mut buf[..chunk];
            f.read_exact(slice).map_err(io)?;
            h.update(slice);
            f.seek(SeekFrom::End(-(PARTIAL_BYTES as i64))).map_err(io)?;
            f.read_exact(slice).map_err(io)?;
            h.update(slice);
        } else {
            let mut tmp = vec![0u8; chunk];
            f.read_exact(&mut tmp).map_err(io)?;
            h.update(&tmp);
            f.seek(SeekFrom::End(-(PARTIAL_BYTES as i64))).map_err(io)?;
            f.read_exact(&mut tmp).map_err(io)?;
            h.update(&tmp);
        }
    }
    Ok(h.digest())
}

/// Fast path of [`partial_hash_with_buf`] when the caller already knows the file's size from
/// a preceding directory scan. Avoids the `fstat` syscall for small files (`<= 128 KiB`); if
/// the observed length differs from `expected_size` (concurrent edit), falls back cleanly to
/// [`partial_hash_with_buf`].
pub fn partial_hash_known_size(path: &Path, expected_size: u64, buf: &mut [u8]) -> Result<u64> {
    if expected_size > PARTIAL_BYTES * 2 || expected_size == 0 || buf.len() <= expected_size as usize
    {
        return partial_hash_with_buf(path, buf);
    }
    let mut f = File::open(path).map_err(|e| CoreError::io(path, e))?;
    let io = |e| CoreError::io(path, e);
    let want = expected_size as usize;
    // Read up to `want + 1` bytes to EOF so any concurrent growth or shrink (including on
    // SMB/NFS/FUSE or page boundaries) is detected and falls back to `partial_hash_with_buf`.
    let n = read_up_to(&mut f, &mut buf[..want + 1]).map_err(io)?;
    if n != want {
        return partial_hash_with_buf(path, buf);
    }
    let mut h = Xxh3::new();
    h.update(&expected_size.to_le_bytes());
    h.update(&buf[..want]);
    Ok(h.digest())
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Lowercase hex encoding.
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

/// Parse a 64-char hex BLAKE3 digest (case-insensitive).
pub fn parse_hex_digest(s: &str) -> Option<Digest> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (nib(s[2 * i])? << 4) | nib(s[2 * i + 1])?;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Manifests (b3sum format)
// ---------------------------------------------------------------------------

/// One manifest line: digest + path relative to the manifest root, `/`-separated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub hash: Digest,
    pub rel_path: String,
}

/// Format entries as `b3sum` output: `<hex>  <path>\n`. Paths containing `\` or newlines
/// are escaped the way `b3sum` does (line prefixed with `\`).
pub fn format_manifest(entries: &[ManifestEntry]) -> String {
    let mut out = String::new();
    for e in entries {
        let needs_escape = e.rel_path.contains(['\\', '\n']);
        if needs_escape {
            out.push('\\');
        }
        out.push_str(&to_hex(&e.hash));
        out.push_str("  ");
        if needs_escape {
            out.push_str(&e.rel_path.replace('\\', "\\\\").replace('\n', "\\n"));
        } else {
            out.push_str(&e.rel_path);
        }
        out.push('\n');
    }
    out
}

/// Parse `b3sum`-format text. Blank lines are ignored; malformed lines are errors.
pub fn parse_manifest(text: &str) -> Result<Vec<ManifestEntry>> {
    let mut out = Vec::new();
    for (no, raw) in text.lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let bad = || CoreError::Invalid(format!("manifest line {}: malformed", no + 1));
        let (escaped, line) = match line.strip_prefix('\\') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (hex, path) = line.split_once("  ").ok_or_else(bad)?;
        let hash = parse_hex_digest(hex).ok_or_else(bad)?;
        let rel_path = if escaped {
            unescape(path).ok_or_else(bad)?
        } else {
            path.to_string()
        };
        if rel_path.is_empty() {
            return Err(bad());
        }
        out.push(ManifestEntry { hash, rel_path });
    }
    Ok(out)
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next()? {
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// What to do with files whose data is not on this PC (cloud placeholders). Hashing reads
/// the data, which downloads an online-only file, so the caller chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineOnlyPolicy {
    /// Hash them anyway, downloading each one.
    Download,
    /// Leave them out and report them as skipped.
    Skip,
}

/// Is `path` an existing file whose data is not on this PC? Missing files are not
/// online-only, so they still show up as missing. Unknown attributes count as online-only.
/// Find data only: the file is never opened (opening a placeholder can download it).
pub fn is_online_only_file(path: &Path) -> bool {
    matches!(cloud::read_check(path), cloud::ReadCheck::OnlineOnly { .. })
}

/// A file opened for hashing under a policy, or `None` when Skip leaves it out.
///
/// Under Skip the file goes through [`cloud::open_for_background_read`]: it is checked, opened
/// and checked again on the handle, and the sync client cannot dehydrate it while the handle
/// is open, so hashing it never downloads anything.
fn open_for_hashing(path: &Path, policy: OnlineOnlyPolicy) -> Result<Option<File>> {
    match policy {
        OnlineOnlyPolicy::Download => File::open(path)
            .map(Some)
            .map_err(|e| CoreError::io(path, e)),
        OnlineOnlyPolicy::Skip => match cloud::open_for_background_read(path) {
            Ok(file) => Ok(Some(file)),
            Err(cloud::BackgroundOpenError::OnlineOnly) => Ok(None),
            Err(cloud::BackgroundOpenError::Missing) => Err(CoreError::NotFound(path.into())),
            Err(cloud::BackgroundOpenError::Io(e)) => Err(CoreError::io(path, e)),
        },
    }
}

/// Hash one file under a policy: `None` when Skip leaves it out because it is online-only.
pub fn hash_file_with(
    path: &Path,
    cancel: &CancelToken,
    progress: Option<&Progress>,
    policy: OnlineOnlyPolicy,
) -> Result<Option<Digest>> {
    open_for_hashing(path, policy)?
        .map(|file| hash_reader(file, path, cancel, progress))
        .transpose()
}

/// Reads a manifest. Under Skip an online-only manifest is not read (that would download it).
fn read_manifest(manifest: &Path, policy: OnlineOnlyPolicy) -> Result<String> {
    let mut file = match open_for_hashing(manifest, policy)? {
        Some(file) => file,
        None => return Err(online_only_manifest(manifest)),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| CoreError::io(manifest, e))?;
    Ok(text)
}

fn online_only_manifest(manifest: &Path) -> CoreError {
    CoreError::Invalid(format!(
        "{} is online-only; it was not read, so nothing was verified",
        manifest.display()
    ))
}

/// Online-only files a checksum job would read, and their logical size (what reading them
/// downloads).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OnlineOnlyTotals {
    pub count: usize,
    pub bytes: u64,
    /// The manifest to verify is itself online-only, so it was not read and its files were
    /// not counted: `count` is 1 (the manifest) and `bytes` its size.
    pub manifest_online_only: bool,
}

impl OnlineOnlyTotals {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.bytes += bytes;
    }

    /// Adds `path` if it is an existing online-only file. Never opens it.
    pub fn add_file(&mut self, path: &Path) {
        if let cloud::ReadCheck::OnlineOnly { size } = cloud::read_check(path) {
            self.add(size);
        }
    }
}

/// Count the regular files under `root` that [`build_manifest`] would hash and that are
/// online-only. Uses the same walk as `build_manifest` and reads no file data.
pub fn count_online_only_tree(root: &Path, cancel: &CancelToken) -> Result<OnlineOnlyTotals> {
    let mut totals = OnlineOnlyTotals::default();
    walk_tree(root, cancel, |item| {
        if let WalkItem::Entry(e) = item
            && e.is_file()
            && !cloud::background_read_allowed(&e.path)
        {
            totals.add(e.size);
        }
    })?;
    Ok(totals)
}

/// Count the entries of a manifest whose file is online-only (paths resolved as in
/// [`verify_manifest`]). Unless `manifest_allowed` (the user agreed to download it), an
/// online-only manifest is not read: the totals say so instead.
pub fn count_online_only_manifest(
    manifest: &Path,
    cancel: &CancelToken,
    manifest_allowed: bool,
) -> Result<OnlineOnlyTotals> {
    let policy = if manifest_allowed {
        OnlineOnlyPolicy::Download
    } else {
        OnlineOnlyPolicy::Skip
    };
    let text = match open_for_hashing(manifest, policy)? {
        Some(mut file) => {
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|e| CoreError::io(manifest, e))?;
            text
        }
        None => {
            let size = match cloud::read_check(manifest) {
                cloud::ReadCheck::OnlineOnly { size } => size,
                _ => 0,
            };
            return Ok(OnlineOnlyTotals {
                count: 1,
                bytes: size,
                manifest_online_only: true,
            });
        }
    };
    let entries = parse_manifest(&text)?;
    let root = manifest.parent().unwrap_or(Path::new("."));
    let mut totals = OnlineOnlyTotals::default();
    for e in &entries {
        cancel.check()?;
        if let Ok(path) = paths::safe_join(root, &e.rel_path) {
            totals.add_file(&path);
        }
    }
    Ok(totals)
}

/// Result of [`build_manifest_with`].
#[derive(Debug, Default)]
pub struct ManifestBuild {
    pub entries: Vec<ManifestEntry>,
    pub errors: Vec<PathError>,
    /// Relative paths left out under [`OnlineOnlyPolicy::Skip`]. Never in `entries`.
    pub skipped_online_only: Vec<String>,
}

/// Hash every regular file under `root` (links are skipped, never followed) and return
/// manifest entries sorted by path. `exclude` paths (e.g. the manifest file itself) are
/// skipped.
pub fn build_manifest(
    root: &Path,
    exclude: &[PathBuf],
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> Result<(Vec<ManifestEntry>, Vec<PathError>)> {
    let build = build_manifest_with(root, exclude, cancel, progress, OnlineOnlyPolicy::Download)?;
    Ok((build.entries, build.errors))
}

/// [`build_manifest`] with an online-only policy.
pub fn build_manifest_with(
    root: &Path,
    exclude: &[PathBuf],
    cancel: &CancelToken,
    progress: Option<&Progress>,
    policy: OnlineOnlyPolicy,
) -> Result<ManifestBuild> {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    walk_tree(root, cancel, |item| match item {
        WalkItem::Entry(e) if e.is_file() => {
            if !exclude.iter().any(|x| paths::paths_equal(x, &e.path)) {
                files.push((e.path.clone(), e.rel.clone()));
            }
        }
        WalkItem::Entry(_) => {}
        WalkItem::Error { path, error } => errors.push((path.clone(), error.to_string())),
    })?;
    let mut out = Vec::with_capacity(files.len());
    let mut skipped = Vec::new();
    for (path, rel) in files {
        cancel.check()?;
        if let Some(p) = progress {
            p.set_current(path.display().to_string());
        }
        let hashed = hash_file_with(&path, cancel, progress, policy);
        match hashed {
            Ok(Some(hash)) => out.push(ManifestEntry {
                hash,
                rel_path: paths::to_slash(&rel),
            }),
            Ok(None) => skipped.push(paths::to_slash(&rel)),
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => errors.push((path, e.to_string())),
        }
        if let Some(p) = progress {
            p.add_items(1);
        }
    }
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    skipped.sort();
    Ok(ManifestBuild {
        entries: out,
        errors,
        skipped_online_only: skipped,
    })
}

/// Write a manifest atomically (temp file + rename).
pub fn write_manifest(path: &Path, entries: &[ManifestEntry]) -> Result<()> {
    write_atomic(path, format_manifest(entries).as_bytes())
}

/// Write bytes to `path` via a temp file in the same directory, then rename into place.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(crate::ops::partial_name());
    let res = (|| -> io::Result<()> {
        let mut f = File::create_new(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(CoreError::io(path, e));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyReport {
    pub ok: Vec<String>,
    /// Content differs from the recorded digest (corruption or modification).
    pub mismatched: Vec<String>,
    pub missing: Vec<String>,
    /// Exists but could not be read, or the manifest path itself was unsafe.
    pub unreadable: Vec<(String, String)>,
    /// Online-only files not read under [`OnlineOnlyPolicy::Skip`]. Neither ok nor a failure.
    #[serde(default)]
    pub skipped_online_only: Vec<String>,
}

impl VerifyReport {
    pub fn all_ok(&self) -> bool {
        self.mismatched.is_empty() && self.missing.is_empty() && self.unreadable.is_empty()
    }
}

/// Verify entries against files under `root`. Manifest paths are untrusted and resolved
/// with [`paths::safe_join`], so a manifest cannot make us read outside `root`.
pub fn verify_entries(
    root: &Path,
    entries: &[ManifestEntry],
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> Result<VerifyReport> {
    verify_entries_with(root, entries, cancel, progress, OnlineOnlyPolicy::Download)
}

/// [`verify_entries`] with an online-only policy.
pub fn verify_entries_with(
    root: &Path,
    entries: &[ManifestEntry],
    cancel: &CancelToken,
    progress: Option<&Progress>,
    policy: OnlineOnlyPolicy,
) -> Result<VerifyReport> {
    let mut r = VerifyReport::default();
    for e in entries {
        cancel.check()?;
        let path = match paths::safe_join(root, &e.rel_path) {
            Ok(p) => p,
            Err(err) => {
                r.unreadable.push((e.rel_path.clone(), err.to_string()));
                continue;
            }
        };
        let hashed = hash_file_with(&path, cancel, progress, policy);
        match hashed {
            Ok(Some(h)) if h == e.hash => r.ok.push(e.rel_path.clone()),
            Ok(Some(_)) => r.mismatched.push(e.rel_path.clone()),
            Ok(None) => r.skipped_online_only.push(e.rel_path.clone()),
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(CoreError::NotFound(_)) => r.missing.push(e.rel_path.clone()),
            Err(err) => r.unreadable.push((e.rel_path.clone(), err.to_string())),
        }
        if let Some(p) = progress {
            p.add_items(1);
        }
    }
    Ok(r)
}

/// Read a manifest file and verify it against files relative to the manifest's directory.
pub fn verify_manifest(
    manifest: &Path,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> Result<VerifyReport> {
    verify_manifest_with(manifest, cancel, progress, OnlineOnlyPolicy::Download)
}

/// [`verify_manifest`] with an online-only policy.
pub fn verify_manifest_with(
    manifest: &Path,
    cancel: &CancelToken,
    progress: Option<&Progress>,
    policy: OnlineOnlyPolicy,
) -> Result<VerifyReport> {
    let text = read_manifest(manifest, policy)?;
    let entries = parse_manifest(&text)?;
    let root = manifest.parent().unwrap_or(Path::new("."));
    verify_entries_with(root, &entries, cancel, progress, policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_matches_reference() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.bin");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&p, &data).unwrap();
        let prog = Progress::default();
        let h = hash_file(&p, &CancelToken::new(), Some(&prog)).unwrap();
        assert_eq!(h, *blake3::hash(&data).as_bytes());
        assert_eq!(prog.snapshot().bytes_done, data.len() as u64);
        assert_eq!(to_hex(&h), blake3::hash(&data).to_hex().as_str());
        assert_eq!(parse_hex_digest(&to_hex(&h)), Some(h));
    }

    #[test]
    fn hash_cancel() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        fs::write(&p, b"abc").unwrap();
        let c = CancelToken::new();
        c.cancel();
        assert!(matches!(hash_file(&p, &c, None), Err(CoreError::Cancelled)));
    }

    #[test]
    fn partial_hash_distinguishes_size_and_ends() {
        let d = tempfile::tempdir().unwrap();
        let big = vec![7u8; 300_000];
        let mut big2 = big.clone();
        big2[150_000] = 8; // middle differs: partial hash cannot see it (by design)
        let mut big3 = big.clone();
        big3[299_999] = 8; // tail differs
        let w = |n: &str, b: &[u8]| {
            let p = d.path().join(n);
            fs::write(&p, b).unwrap();
            p
        };
        let (a, b, c) = (w("a", &big), w("b", &big2), w("c", &big3));
        let e = w("e", &big[..299_999]);
        assert_eq!(partial_hash(&a).unwrap(), partial_hash(&b).unwrap());
        assert_ne!(partial_hash(&a).unwrap(), partial_hash(&c).unwrap());
        assert_ne!(partial_hash(&a).unwrap(), partial_hash(&e).unwrap());
    }

    #[test]
    fn manifest_roundtrip_and_corruption() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("sub/日本")).unwrap();
        fs::write(d.path().join("a.txt"), b"hello").unwrap();
        fs::write(d.path().join("sub/日本/b.raw"), b"world").unwrap();
        fs::write(d.path().join("sub/c d.txt"), b"x").unwrap();
        let mpath = d.path().join("checksums.b3");
        let (entries, errs) = build_manifest(
            d.path(),
            std::slice::from_ref(&mpath),
            &CancelToken::new(),
            None,
        )
        .unwrap();
        assert!(errs.is_empty());
        assert_eq!(entries.len(), 3);
        write_manifest(&mpath, &entries).unwrap();
        let text = fs::read_to_string(&mpath).unwrap();
        assert!(text.contains(&format!("{}  a.txt\n", blake3::hash(b"hello").to_hex())));
        assert!(text.contains("  sub/日本/b.raw\n"));
        assert_eq!(parse_manifest(&text).unwrap(), entries);

        let ok = verify_manifest(&mpath, &CancelToken::new(), None).unwrap();
        assert!(ok.all_ok());
        assert_eq!(ok.ok.len(), 3);

        fs::write(d.path().join("sub/日本/b.raw"), b"w0rld").unwrap();
        fs::remove_file(d.path().join("a.txt")).unwrap();
        let bad = verify_manifest(&mpath, &CancelToken::new(), None).unwrap();
        assert!(!bad.all_ok());
        assert_eq!(bad.mismatched, vec!["sub/日本/b.raw".to_string()]);
        assert_eq!(bad.missing, vec!["a.txt".to_string()]);
    }

    #[test]
    fn manifest_escaping_and_hostile_paths() {
        let e = vec![ManifestEntry {
            hash: [1; 32],
            rel_path: "we\\ird\nname".into(),
        }];
        let text = format_manifest(&e);
        assert!(text.starts_with('\\'));
        assert_eq!(parse_manifest(&text).unwrap(), e);
        assert!(parse_manifest("zz  x\n").is_err());

        let d = tempfile::tempdir().unwrap();
        let hostile = vec![ManifestEntry {
            hash: [0; 32],
            rel_path: "../outside.txt".into(),
        }];
        let r = verify_entries(d.path(), &hostile, &CancelToken::new(), None).unwrap();
        assert_eq!(r.unreadable.len(), 1);
    }

    #[test]
    fn online_only_files_are_skipped_or_downloaded() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("local.txt"), b"local").unwrap();
        let online = d.path().join("cloud.txt");
        fs::write(&online, b"cloud").unwrap();
        cloud::simulate_online_only(&online);
        let mpath = d.path().join("checksums.b3");
        let cancel = CancelToken::new();
        let totals = count_online_only_tree(d.path(), &cancel).unwrap();
        assert_eq!((totals.count, totals.bytes), (1, 5));

        let skip = build_manifest_with(
            d.path(),
            std::slice::from_ref(&mpath),
            &cancel,
            None,
            OnlineOnlyPolicy::Skip,
        )
        .unwrap();
        assert!(skip.errors.is_empty());
        assert_eq!(skip.skipped_online_only, vec!["cloud.txt".to_string()]);
        assert_eq!(skip.entries.len(), 1);
        assert_eq!(skip.entries[0].rel_path, "local.txt");

        let full = build_manifest_with(
            d.path(),
            std::slice::from_ref(&mpath),
            &cancel,
            None,
            OnlineOnlyPolicy::Download,
        )
        .unwrap();
        assert!(full.skipped_online_only.is_empty());
        assert_eq!(full.entries.len(), 2);
        let cloud_hash = *blake3::hash(b"cloud").as_bytes();
        assert!(
            full.entries
                .iter()
                .any(|e| e.rel_path == "cloud.txt" && e.hash == cloud_hash)
        );

        write_manifest(&mpath, &full.entries).unwrap();
        let totals = count_online_only_manifest(&mpath, &cancel, false).unwrap();
        assert_eq!((totals.count, totals.bytes), (1, 5));
        let skipped = verify_manifest_with(&mpath, &cancel, None, OnlineOnlyPolicy::Skip).unwrap();
        assert_eq!(skipped.ok, vec!["local.txt".to_string()]);
        assert_eq!(skipped.skipped_online_only, vec!["cloud.txt".to_string()]);
        assert!(skipped.mismatched.is_empty());
        assert!(skipped.missing.is_empty());
        assert!(skipped.unreadable.is_empty());
        assert!(skipped.all_ok());
        let downloaded = verify_manifest(&mpath, &cancel, None).unwrap();
        assert_eq!(downloaded.ok.len(), 2);
        assert!(downloaded.skipped_online_only.is_empty());

        // A deleted file is still reported as missing under Skip.
        fs::remove_file(d.path().join("local.txt")).unwrap();
        let missing =
            verify_manifest_with(&mpath, &cancel, None, OnlineOnlyPolicy::Skip).unwrap();
        assert_eq!(missing.missing, vec!["local.txt".to_string()]);
        assert_eq!(missing.skipped_online_only, vec!["cloud.txt".to_string()]);
        cloud::clear_simulated_online_only(&online);
    }

    #[test]
    fn an_online_only_manifest_is_not_read_without_consent() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.txt"), b"a").unwrap();
        let mpath = d.path().join("checksums.b3");
        let cancel = CancelToken::new();
        let (entries, _) = build_manifest(d.path(), std::slice::from_ref(&mpath), &cancel, None)
            .unwrap();
        write_manifest(&mpath, &entries).unwrap();
        let manifest_len = fs::metadata(&mpath).unwrap().len();
        cloud::simulate_online_only(&mpath);

        // The count does not read it: the prompt names the manifest and its size.
        let totals = count_online_only_manifest(&mpath, &cancel, false).unwrap();
        assert_eq!(
            totals,
            OnlineOnlyTotals {
                count: 1,
                bytes: manifest_len,
                manifest_online_only: true,
            }
        );
        // Skip stops the verification without reading the manifest.
        let skipped = verify_manifest_with(&mpath, &cancel, None, OnlineOnlyPolicy::Skip);
        assert!(
            matches!(&skipped, Err(CoreError::Invalid(m)) if m.contains("online-only")),
            "{skipped:?}"
        );
        // With consent it is read, and its files are counted.
        let allowed = count_online_only_manifest(&mpath, &cancel, true).unwrap();
        assert_eq!(allowed, OnlineOnlyTotals::default());
        let report =
            verify_manifest_with(&mpath, &cancel, None, OnlineOnlyPolicy::Download).unwrap();
        assert_eq!(report.ok, vec!["a.txt".to_string()]);
        cloud::clear_simulated_online_only(&mpath);
    }

    #[test]
    fn partial_hash_with_buf_matches_partial_hash() {
        let d = tempfile::tempdir().unwrap();
        let sizes = [
            0usize,
            1,
            512,
            PARTIAL_BYTES as usize,
            (PARTIAL_BYTES * 2) as usize,
            (PARTIAL_BYTES * 2) as usize + 1,
            300_000,
        ];
        let mut big_buf = vec![0u8; (PARTIAL_BYTES * 2) as usize];
        let mut small_buf = vec![0u8; 4096];
        for size in sizes {
            let p = d.path().join(format!("f_{size}.bin"));
            let data: Vec<u8> = (0..size).map(|i| ((i * 37 + 13) % 251) as u8).collect();
            fs::write(&p, &data).unwrap();
            let expected = partial_hash(&p).unwrap();
            assert_eq!(partial_hash_with_buf(&p, &mut big_buf).unwrap(), expected);
            assert_eq!(partial_hash_with_buf(&p, &mut small_buf).unwrap(), expected);
        }
    }

    #[test]
    fn partial_hash_known_size_detects_growth_and_shrink() {
        let d = tempfile::tempdir().unwrap();
        let mut buf = vec![0u8; (PARTIAL_BYTES * 2) as usize + 1];

        // File grew past a 4 KiB page boundary while still <= PARTIAL_BYTES * 2.
        let p_page = d.path().join("grew_page.bin");
        let data_page: Vec<u8> = (0..8192usize).map(|i| ((i * 19 + 7) % 251) as u8).collect();
        fs::write(&p_page, &data_page).unwrap();
        let expected_page = partial_hash(&p_page).unwrap();
        assert_eq!(
            partial_hash_known_size(&p_page, 4096, &mut buf).unwrap(),
            expected_page
        );

        // File grew from small (<= PARTIAL_BYTES * 2) to large (> PARTIAL_BYTES * 2).
        let p_large = d.path().join("grew_large.bin");
        let data_large: Vec<u8> = (0..300_000usize).map(|i| ((i * 23 + 3) % 251) as u8).collect();
        fs::write(&p_large, &data_large).unwrap();
        let expected_large = partial_hash(&p_large).unwrap();
        assert_eq!(
            partial_hash_known_size(&p_large, 4096, &mut buf).unwrap(),
            expected_large
        );
        assert_eq!(
            partial_hash_known_size(&p_large, PARTIAL_BYTES * 2, &mut buf).unwrap(),
            expected_large
        );

        // File shrank below expected_size.
        let p_small = d.path().join("shrank.bin");
        fs::write(&p_small, b"shorter").unwrap();
        let expected_small = partial_hash(&p_small).unwrap();
        assert_eq!(
            partial_hash_known_size(&p_small, 4096, &mut buf).unwrap(),
            expected_small
        );
    }
}
