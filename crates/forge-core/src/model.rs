use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
    /// Symlink / junction / other reparse point. Never followed implicitly by recursive
    /// operations.
    Link,
}

/// Coarse media classification by extension (cheap, no file reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    Raw,
    Video,
    Audio,
    Sidecar,
    Document,
    Archive,
    Project,
    Other,
}

/// One directory entry. Kept small: tens of thousands are held in memory per tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub hidden: bool,
    pub readonly: bool,
    pub system: bool,
    /// Cloud placeholder whose data is not on this PC (OneDrive/Dropbox files on demand).
    /// Background readers must skip it; see [`crate::cloud`].
    pub online_only: bool,
    /// Lowercased extension without the dot ("" if none).
    pub ext: String,
}

impl FileEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }
    pub fn media_kind(&self) -> MediaKind {
        if self.is_dir() {
            MediaKind::Other
        } else {
            media_kind_for_ext(&self.ext)
        }
    }
    /// True when the thumbnail pipeline can generate a visual preview for this entry
    /// (still images, RAWs, videos, PDFs, HTML, SVG, Office documents, EPUB, APK, ICO, PSD).
    pub fn has_thumbnail_preview(&self) -> bool {
        self.kind == EntryKind::File && has_thumbnail_preview_ext(&self.ext)
    }
    /// True for visual documents/packages that get rendered thumbnails outside the standard
    /// camera/video `MediaKind` categories (PDF, HTML, SVG, Office, EPUB, APK).
    pub fn is_visual_document(&self) -> bool {
        self.kind == EntryKind::File
            && is_visual_preview_ext(&self.ext)
            && !matches!(
                self.media_kind(),
                MediaKind::Image | MediaKind::Raw | MediaKind::Video
            )
    }
}

pub const RAW_EXTS: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "raf", "orf", "rw2", "dng", "pef",
    "srw", "x3f", "3fr", "iiq", "erf", "kdc", "mef", "mos", "mrw", "rwl",
];
pub const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "tif", "tiff", "webp", "gif", "bmp", "heic", "heif", "avif",
    "jxl", "psd", "ico", "jfif",
];
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "mxf", "avi", "webm", "mts", "m2ts", "ts", "wmv", "flv", "mpg",
    "mpeg", "3gp", "braw", "r3d", "insv", "lrv",
];
pub const AUDIO_EXTS: &[&str] = &[
    "wav", "mp3", "flac", "aac", "m4a", "ogg", "opus", "aif", "aiff", "wma", "bwf",
];
pub const SIDECAR_EXTS: &[&str] = &["xmp", "thm", "pp3", "dop", "cos", "on1", "aae"];
pub const ARCHIVE_EXTS: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "tgz", "taz", "bz2", "tbz", "tbz2", "tb2", "xz", "txz", "zst",
    "tzst", "lz4", "tlz4", "br",
];
pub const PROJECT_EXTS: &[&str] = &[
    "drp",
    "prproj",
    "aep",
    "veg",
    "blend",
    "aup3",
    "fcpxml",
    "lrcat",
    "cocatalog",
    "psb",
    "afphoto",
    "kdenlive",
    "otio",
    "edl",
    "xml",
];
pub const DOCUMENT_EXTS: &[&str] = &[
    "pdf", "txt", "md", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "rtf", "odt", "json",
];
/// Non-photo visual files that have dedicated thumbnail renderers (documents, web pages,
/// vector graphics, icon/PSD containers, e-books, Android packages, and CAD drawings).
pub const VISUAL_PREVIEW_EXTS: &[&str] = &[
    "pdf", "html", "htm", "svg", "ico", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub",
    "apk", "psd", "dwg",
];

/// True when `ext` (lowercased, without leading dot) is handled by the dedicated visual
/// document/vector/package thumbnail renderers in `forge-media`.
pub fn is_visual_preview_ext(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "html"
            | "htm"
            | "svg"
            | "ico"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "epub"
            | "apk"
            | "psd"
            | "dwg"
    )
}

/// True when the thumbnail pipeline can produce a visual preview for `ext` (lowercased,
/// without leading dot).
pub fn has_thumbnail_preview_ext(ext: &str) -> bool {
    matches!(
        media_kind_for_ext(ext),
        MediaKind::Image | MediaKind::Raw | MediaKind::Video
    ) || is_visual_preview_ext(ext)
}

pub fn media_kind_for_ext(ext: &str) -> MediaKind {
    match ext {
        "cr2" | "cr3" | "crw" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "raf" | "orf" | "rw2"
        | "dng" | "pef" | "srw" | "x3f" | "3fr" | "iiq" | "erf" | "kdc" | "mef" | "mos" | "mrw"
        | "rwl" => MediaKind::Raw,
        "jpg" | "jpeg" | "jpe" | "png" | "tif" | "tiff" | "webp" | "gif" | "bmp" | "heic"
        | "heif" | "avif" | "jxl" | "psd" | "ico" | "jfif" => MediaKind::Image,
        "mp4" | "m4v" | "mov" | "mkv" | "mxf" | "avi" | "webm" | "mts" | "m2ts" | "ts" | "wmv"
        | "flv" | "mpg" | "mpeg" | "3gp" | "braw" | "r3d" | "insv" | "lrv" => MediaKind::Video,
        "wav" | "mp3" | "flac" | "aac" | "m4a" | "ogg" | "opus" | "aif" | "aiff" | "wma"
        | "bwf" => MediaKind::Audio,
        "xmp" | "thm" | "pp3" | "dop" | "cos" | "on1" | "aae" => MediaKind::Sidecar,
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "taz" | "bz2" | "tbz" | "tbz2" | "tb2"
        | "xz" | "txz" | "zst" | "tzst" | "lz4" | "tlz4" | "br" => MediaKind::Archive,
        "drp" | "prproj" | "aep" | "veg" | "blend" | "aup3" | "fcpxml" | "lrcat" | "cocatalog"
        | "psb" | "afphoto" | "kdenlive" | "otio" | "edl" | "xml" => MediaKind::Project,
        "pdf" | "txt" | "md" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "csv" | "rtf"
        | "odt" | "json" => MediaKind::Document,
        _ => MediaKind::Other,
    }
}

/// Extract the lowercased extension (without dot) directly from a file name, matching
/// [`ext_of`] semantics without re-parsing a full [`Path`].
#[inline]
pub fn ext_of_name(name: &str) -> String {
    if name == "." || name == ".." {
        return String::new();
    }
    let Some(dot) = name.rfind('.') else {
        return String::new();
    };
    if dot == 0 {
        return String::new();
    }
    let ext = &name[dot + 1..];
    if ext.is_empty() {
        return String::new();
    }
    if ext.bytes().any(|b| b.is_ascii_uppercase()) {
        ext.to_ascii_lowercase()
    } else {
        ext.to_owned()
    }
}

pub fn ext_of(path: &Path) -> String {
    match path.extension() {
        None => String::new(),
        Some(e) => match e.to_str() {
            Some(s) if !s.bytes().any(|b| b.is_ascii_uppercase()) => s.to_owned(),
            Some(s) => s.to_ascii_lowercase(),
            None => e.to_string_lossy().to_ascii_lowercase(),
        },
    }
}

/// Human-readable byte size (binary units, as Explorer does).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_extensions() {
        assert_eq!(media_kind_for_ext("cr3"), MediaKind::Raw);
        assert_eq!(media_kind_for_ext("jpg"), MediaKind::Image);
        assert_eq!(media_kind_for_ext("mxf"), MediaKind::Video);
        assert_eq!(media_kind_for_ext("xmp"), MediaKind::Sidecar);
        assert_eq!(media_kind_for_ext("weird"), MediaKind::Other);
        for &e in RAW_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Raw, "{e}");
        }
        for &e in IMAGE_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Image, "{e}");
        }
        for &e in VIDEO_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Video, "{e}");
        }
        for &e in AUDIO_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Audio, "{e}");
        }
        for &e in SIDECAR_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Sidecar, "{e}");
        }
        for &e in ARCHIVE_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Archive, "{e}");
        }
        for &e in PROJECT_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Project, "{e}");
        }
        for &e in DOCUMENT_EXTS {
            assert_eq!(media_kind_for_ext(e), MediaKind::Document, "{e}");
        }
        for &e in VISUAL_PREVIEW_EXTS {
            assert!(is_visual_preview_ext(e), "{e}");
            assert!(has_thumbnail_preview_ext(e), "{e}");
        }
        assert!(has_thumbnail_preview_ext("jpg"));
        assert!(has_thumbnail_preview_ext("cr3"));
        assert!(has_thumbnail_preview_ext("mp4"));
        assert!(!has_thumbnail_preview_ext("txt"));
        assert!(!has_thumbnail_preview_ext("zip"));
        assert!(!has_thumbnail_preview_ext("rs"));
    }

    #[test]
    fn ext_of_name_matches_ext_of() {
        for name in [
            "",
            ".",
            "..",
            ".gitignore",
            "..hidden",
            "a.",
            "a..",
            "noext",
            "photo.jpg",
            "IMG_001.CR3",
            "archive.tar.GZ",
            "файл.TXT",
        ] {
            assert_eq!(
                ext_of_name(name),
                ext_of(Path::new(name)),
                "mismatch for {name:?}"
            );
        }
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536 * 1024), "1.50 MB");
    }
}
