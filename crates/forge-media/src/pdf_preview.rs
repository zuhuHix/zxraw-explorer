//! Visual thumbnail renderer for PDF files.
//!
//! Three-tier pipeline with zero compile-time C dependencies:
//! 1. **Linux fast path**: runtime `dlopen("libpoppler-glib.so.8")` + `libcairo.so.2`
//!    renders page 1 directly in-process into an ARGB32 image surface (~5–20 ms, zero
//!    subprocess overhead).
//! 2. **Subprocess fallback**: `pdftoppm -png -singlefile -f 1 -l 1 -scale-to <size>`
//!    writing PNG directly to stdout with a short timeout and [`CancelToken`] checks.
//! 3. **Pure-Rust fallback** (Windows & minimal Linux): validates `%PDF-`, scans bounded
//!    metadata (`/Title`, page count, embedded JPEG stream, or opening text lines), and
//!    renders either the embedded JPEG cover or a crisp miniature PDF document page.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use forge_jobs::CancelToken;
use image::RgbaImage;

use crate::bin_util::parse_jpeg_header;
use crate::doc_preview::{Rgba, render_document_page};
use crate::error::{MediaError, Result};
use crate::thumbs::{DecodeLimits, decode_jpeg_scaled, fit};

#[cfg(target_os = "linux")]
const MAX_PDF_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FALLBACK_SCAN_BYTES: u64 = 4 * 1024 * 1024;
const PDFTOPPM_TIMEOUT: Duration = Duration::from_secs(8);
const PDFTOPPM_STDOUT_CAP: usize = 16 * 1024 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Renders page 1 of a PDF file to an RGBA thumbnail fitting `size`.
pub fn render_pdf_thumbnail(
    path: &Path,
    size: u32,
    limits: &DecodeLimits,
    cancel: Option<&CancelToken>,
) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    let size = size.clamp(16, 4096);

    // Quick header validation before invoking native libraries or subprocesses.
    let mut f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut head = Vec::with_capacity(1024);
    (&mut f)
        .take(1024)
        .read_to_end(&mut head)
        .map_err(|e| MediaError::io(path, e))?;
    if !has_pdf_header(&head) {
        return Err(MediaError::corrupt("not a valid PDF file"));
    }

    // Tier 1: Linux in-process runtime dlopen(libpoppler-glib + libcairo).
    #[cfg(target_os = "linux")]
    if let Some(img) = poppler_dl::render_page1(path, size, cancel)? {
        return Ok(img);
    }

    if let Some(c) = cancel {
        c.check()?;
    }

    // Tier 2: External `pdftoppm` fallback when installed on PATH.
    if let Some(img) = render_via_pdftoppm(path, size, limits, cancel)? {
        return Ok(img);
    }

    if let Some(c) = cancel {
        c.check()?;
    }

    // Tier 3: Pure-Rust zero-dependency fallback (Windows & minimal Linux).
    render_pdf_pure_rust(path, size, limits)
}

fn has_pdf_header(bytes: &[u8]) -> bool {
    bytes.windows(5).any(|w| w == b"%PDF-")
}

// ---------------------------------------------------------------------------
// Tier 1: Linux runtime dlopen(libpoppler-glib.so.8 + libcairo.so.2)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod poppler_dl {
    use std::ffi::{CStr, c_char, c_double, c_int, c_void};
    use std::fs::File;
    use std::io::Read;
    use std::path::Path;
    use std::sync::OnceLock;

    use forge_jobs::CancelToken;
    use image::RgbaImage;
    use parking_lot::Mutex;

    use super::MAX_PDF_BYTES;
    use crate::doc_preview::cairo_argb32_to_rgba;
    use crate::error::{MediaError, Result};

    const CAIRO_FORMAT_ARGB32: c_int = 0;

    type FnGBytesNew = unsafe extern "C" fn(*const u8, usize) -> *mut c_void;
    type FnGBytesUnref = unsafe extern "C" fn(*mut c_void);
    type FnGErrorFree = unsafe extern "C" fn(*mut c_void);
    type FnGObjectUnref = unsafe extern "C" fn(*mut c_void);

    type FnPopplerDocNewFromBytes =
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> *mut c_void;
    type FnPopplerDocGetNPages = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnPopplerDocGetPage = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;
    type FnPopplerPageGetSize = unsafe extern "C" fn(*mut c_void, *mut c_double, *mut c_double);
    type FnPopplerPageRender = unsafe extern "C" fn(*mut c_void, *mut c_void);

    type FnCairoSurfaceCreate = unsafe extern "C" fn(c_int, c_int, c_int) -> *mut c_void;
    type FnCairoCreate = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnCairoDestroy = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceDestroy = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceFlush = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceStatus = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnCairoSurfaceData = unsafe extern "C" fn(*mut c_void) -> *const u8;
    type FnCairoSurfaceStride = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnCairoSetSourceRgb = unsafe extern "C" fn(*mut c_void, c_double, c_double, c_double);
    type FnCairoPaint = unsafe extern "C" fn(*mut c_void);
    type FnCairoScale = unsafe extern "C" fn(*mut c_void, c_double, c_double);

    struct PopplerApi {
        _poppler: *mut c_void,
        _cairo: *mut c_void,
        _gobject: *mut c_void,
        _glib: *mut c_void,
        g_bytes_new: FnGBytesNew,
        g_bytes_unref: FnGBytesUnref,
        g_error_free: FnGErrorFree,
        g_object_unref: FnGObjectUnref,
        doc_new_from_bytes: FnPopplerDocNewFromBytes,
        doc_get_n_pages: FnPopplerDocGetNPages,
        doc_get_page: FnPopplerDocGetPage,
        page_get_size: FnPopplerPageGetSize,
        page_render: FnPopplerPageRender,
        surface_create: FnCairoSurfaceCreate,
        cairo_create: FnCairoCreate,
        cairo_destroy: FnCairoDestroy,
        surface_destroy: FnCairoSurfaceDestroy,
        surface_flush: FnCairoSurfaceFlush,
        surface_status: FnCairoSurfaceStatus,
        surface_data: FnCairoSurfaceData,
        surface_stride: FnCairoSurfaceStride,
        set_source_rgb: FnCairoSetSourceRgb,
        paint: FnCairoPaint,
        scale: FnCairoScale,
        // Poppler/Fontconfig/Cairo rendering is serialized across worker threads to avoid
        // occasional GLib/Poppler global-state races under high parallelism (~5-15 ms/page).
        lock: Mutex<()>,
    }

    unsafe impl Send for PopplerApi {}
    unsafe impl Sync for PopplerApi {}

    unsafe fn sym<T: Copy>(lib: *mut c_void, name: &'static CStr) -> Option<T> {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }

    fn load_api() -> Option<PopplerApi> {
        let flags = libc::RTLD_LAZY | libc::RTLD_LOCAL;
        let poppler = unsafe { libc::dlopen(c"libpoppler-glib.so.8".as_ptr(), flags) };
        if poppler.is_null() {
            return None;
        }
        let cairo = unsafe { libc::dlopen(c"libcairo.so.2".as_ptr(), flags) };
        let gobject = unsafe { libc::dlopen(c"libgobject-2.0.so.0".as_ptr(), flags) };
        let glib = unsafe { libc::dlopen(c"libglib-2.0.so.0".as_ptr(), flags) };
        if cairo.is_null() || gobject.is_null() || glib.is_null() {
            unsafe {
                if !glib.is_null() {
                    libc::dlclose(glib);
                }
                if !gobject.is_null() {
                    libc::dlclose(gobject);
                }
                if !cairo.is_null() {
                    libc::dlclose(cairo);
                }
                libc::dlclose(poppler);
            }
            return None;
        }
        let loaded = unsafe {
            (|| -> Option<PopplerApi> {
                Some(PopplerApi {
                    _poppler: poppler,
                    _cairo: cairo,
                    _gobject: gobject,
                    _glib: glib,
                    g_bytes_new: sym(glib, c"g_bytes_new")?,
                    g_bytes_unref: sym(glib, c"g_bytes_unref")?,
                    g_error_free: sym(glib, c"g_error_free")?,
                    g_object_unref: sym(gobject, c"g_object_unref")?,
                    doc_new_from_bytes: sym(poppler, c"poppler_document_new_from_bytes")?,
                    doc_get_n_pages: sym(poppler, c"poppler_document_get_n_pages")?,
                    doc_get_page: sym(poppler, c"poppler_document_get_page")?,
                    page_get_size: sym(poppler, c"poppler_page_get_size")?,
                    page_render: sym(poppler, c"poppler_page_render")?,
                    surface_create: sym(cairo, c"cairo_image_surface_create")?,
                    cairo_create: sym(cairo, c"cairo_create")?,
                    cairo_destroy: sym(cairo, c"cairo_destroy")?,
                    surface_destroy: sym(cairo, c"cairo_surface_destroy")?,
                    surface_flush: sym(cairo, c"cairo_surface_flush")?,
                    surface_status: sym(cairo, c"cairo_surface_status")?,
                    surface_data: sym(cairo, c"cairo_image_surface_get_data")?,
                    surface_stride: sym(cairo, c"cairo_image_surface_get_stride")?,
                    set_source_rgb: sym(cairo, c"cairo_set_source_rgb")?,
                    paint: sym(cairo, c"cairo_paint")?,
                    scale: sym(cairo, c"cairo_scale")?,
                    lock: Mutex::new(()),
                })
            })()
        };
        if loaded.is_none() {
            unsafe {
                libc::dlclose(glib);
                libc::dlclose(gobject);
                libc::dlclose(cairo);
                libc::dlclose(poppler);
            }
        }
        loaded
    }

    fn api() -> Option<&'static PopplerApi> {
        if std::env::var_os("ZXRAW_DISABLE_POPPLER").is_some_and(|v| v == "1") {
            return None;
        }
        static API: OnceLock<Option<PopplerApi>> = OnceLock::new();
        API.get_or_init(load_api).as_ref()
    }

    pub(crate) fn render_page1(
        path: &Path,
        size: u32,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<RgbaImage>> {
        let Some(api) = api() else {
            return Ok(None);
        };
        let f = File::open(path).map_err(|e| MediaError::io(path, e))?;
        let md_len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if md_len > MAX_PDF_BYTES {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity((md_len as usize).min(2 * 1024 * 1024));
        f.take(MAX_PDF_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| MediaError::io(path, e))?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_PDF_BYTES {
            return Ok(None);
        }
        if let Some(c) = cancel {
            c.check()?;
        }

        let _guard = api.lock.lock();
        if let Some(c) = cancel {
            c.check()?;
        }

        unsafe {
            let gbytes = (api.g_bytes_new)(bytes.as_ptr(), bytes.len());
            if gbytes.is_null() {
                return Ok(None);
            }
            struct BytesGuard(*mut c_void, FnGBytesUnref);
            impl Drop for BytesGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _bguard = BytesGuard(gbytes, api.g_bytes_unref);

            let mut gerr: *mut c_void = std::ptr::null_mut();
            let doc = (api.doc_new_from_bytes)(gbytes, std::ptr::null(), &mut gerr);
            if !gerr.is_null() {
                (api.g_error_free)(gerr);
            }
            if doc.is_null() {
                return Ok(None);
            }
            struct ObjGuard(*mut c_void, FnGObjectUnref);
            impl Drop for ObjGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _dguard = ObjGuard(doc, api.g_object_unref);

            if (api.doc_get_n_pages)(doc) < 1 {
                return Ok(None);
            }
            let page = (api.doc_get_page)(doc, 0);
            if page.is_null() {
                return Ok(None);
            }
            let _pguard = ObjGuard(page, api.g_object_unref);

            let mut pw: c_double = 0.0;
            let mut ph: c_double = 0.0;
            (api.page_get_size)(page, &mut pw, &mut ph);
            if !pw.is_finite() || !ph.is_finite() || pw <= 1.0 || ph <= 1.0 {
                return Ok(None);
            }

            let long = pw.max(ph);
            let scale = size as f64 / long;
            let tw = ((pw * scale).round() as u32).clamp(1, size);
            let th = ((ph * scale).round() as u32).clamp(1, size);

            let surface = (api.surface_create)(CAIRO_FORMAT_ARGB32, tw as c_int, th as c_int);
            if surface.is_null() || (api.surface_status)(surface) != 0 {
                if !surface.is_null() {
                    (api.surface_destroy)(surface);
                }
                return Ok(None);
            }
            struct SurfGuard(*mut c_void, FnCairoSurfaceDestroy);
            impl Drop for SurfGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _sguard = SurfGuard(surface, api.surface_destroy);

            let cr = (api.cairo_create)(surface);
            if cr.is_null() {
                return Ok(None);
            }
            struct CrGuard(*mut c_void, FnCairoDestroy);
            impl Drop for CrGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _cguard = CrGuard(cr, api.cairo_destroy);

            // Clean white paper background before rendering page 1.
            (api.set_source_rgb)(cr, 1.0, 1.0, 1.0);
            (api.paint)(cr);
            (api.scale)(cr, tw as f64 / pw, th as f64 / ph);
            (api.page_render)(page, cr);
            (api.surface_flush)(surface);

            let stride = (api.surface_stride)(surface);
            let data = (api.surface_data)(surface);
            if data.is_null() || stride <= 0 {
                return Ok(None);
            }
            let stride = stride as usize;
            let Some(total) = stride.checked_mul(th as usize) else {
                return Ok(None);
            };
            let buf = std::slice::from_raw_parts(data, total);
            Ok(cairo_argb32_to_rgba(buf, stride, tw, th))
        }
    }
}

// ---------------------------------------------------------------------------
// Tier 2: External `pdftoppm` fallback (stdout PNG, short timeout, CancelToken)
// ---------------------------------------------------------------------------

fn find_pdftoppm() -> Option<&'static Path> {
    if std::env::var_os("ZXRAW_DISABLE_PDFTOPPM").is_some_and(|v| v == "1") {
        return None;
    }
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let name = if cfg!(windows) { "pdftoppm.exe" } else { "pdftoppm" };
        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
    .as_deref()
}

fn render_via_pdftoppm(
    path: &Path,
    size: u32,
    limits: &DecodeLimits,
    cancel: Option<&CancelToken>,
) -> Result<Option<RgbaImage>> {
    let Some(exe) = find_pdftoppm() else {
        return Ok(None);
    };
    let args: Vec<OsString> = vec![
        "-png".into(),
        "-singlefile".into(),
        "-f".into(),
        "1".into(),
        "-l".into(),
        "1".into(),
        "-scale-to".into(),
        size.to_string().into(),
        path.as_os_str().to_owned(),
    ];

    let mut cmd = Command::new(exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else {
        return Ok(None);
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout)
            .take((PDFTOPPM_STDOUT_CAP + 1) as u64)
            .read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        if let Some(c) = cancel
            && c.is_cancelled()
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(MediaError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= PDFTOPPM_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let out = reader.join().unwrap_or_default();
    let Some(st) = status else {
        return Ok(None);
    };
    if !st.success() || out.is_empty() || out.len() > PDFTOPPM_STDOUT_CAP {
        return Ok(None);
    }

    let mut r = image::ImageReader::new(std::io::Cursor::new(&out));
    r.set_format(image::ImageFormat::Png);
    let mut lim = image::Limits::default();
    lim.max_alloc = Some(limits.max_alloc_bytes);
    r.limits(lim);
    match r.decode() {
        Ok(img) => Ok(Some(fit(img, size))),
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Tier 3: Pure-Rust zero-dependency PDF fallback
// ---------------------------------------------------------------------------

fn render_pdf_pure_rust(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    let f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut data = Vec::new();
    f.take(MAX_FALLBACK_SCAN_BYTES)
        .read_to_end(&mut data)
        .map_err(|e| MediaError::io(path, e))?;
    if !has_pdf_header(&data) {
        return Err(MediaError::corrupt("not a valid PDF file"));
    }

    let title = extract_pdf_title(&data).unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF Document")
            .to_string()
    });
    let page_count = estimate_pdf_page_count(&data);
    let embedded = extract_first_pdf_jpeg(&data, size, limits);
    let text_lines = extract_pdf_preview_text(&data, 10);

    // If the PDF has a large embedded cover JPEG and no extracted text, return the JPEG directly.
    if text_lines.is_empty()
        && let Some(ref img) = embedded
        && img.width().max(img.height()) >= (size / 2).max(64)
    {
        return Ok(img.clone());
    }

    let pages_label = page_count.map(|n| {
        if n == 1 {
            "1 page".to_string()
        } else {
            format!("{n} pages")
        }
    });
    Ok(render_document_page(
        size,
        Rgba::rgb(196, 52, 46),
        "PDF",
        &title,
        &text_lines,
        pages_label.as_deref(),
        embedded.as_ref(),
    ))
}

fn extract_pdf_title(data: &[u8]) -> Option<String> {
    let needle = b"/Title";
    let mut i = 0;
    while i + needle.len() < data.len() {
        let Some(rel) = find_bytes(&data[i..], needle) else {
            break;
        };
        let mut p = i + rel + needle.len();
        while p < data.len() && data[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < data.len() && data[p] == b'(' {
            let (s, _) = read_pdf_literal_string(&data[p..]);
            let clean = s.trim();
            if !clean.is_empty() {
                return Some(clean.chars().take(120).collect());
            }
        } else if p < data.len() && data[p] == b'<' && data.get(p + 1) != Some(&b'<')
            && let Some(s) = read_pdf_hex_string(&data[p..])
        {
            let clean = s.trim();
            if !clean.is_empty() {
                return Some(clean.chars().take(120).collect());
            }
        }
        i = p.max(i + 1);
    }
    None
}

fn estimate_pdf_page_count(data: &[u8]) -> Option<u32> {
    // Look for `/Count N` in the Pages dictionary first.
    let mut max_count: Option<u32> = None;
    let mut i = 0;
    while i + 7 < data.len() {
        let Some(rel) = find_bytes(&data[i..], b"/Count") else {
            break;
        };
        let mut p = i + rel + 6;
        while p < data.len() && data[p].is_ascii_whitespace() {
            p += 1;
        }
        let start = p;
        while p < data.len() && data[p].is_ascii_digit() {
            p += 1;
        }
        if p > start
            && let Ok(n) = std::str::from_utf8(&data[start..p]).unwrap_or("").parse::<u32>()
            && (1..=100_000).contains(&n)
        {
            max_count = Some(max_count.map_or(n, |cur| cur.max(n)));
        }
        i = p.max(i + 1);
    }
    if max_count.is_some() {
        return max_count;
    }
    // Fallback: count `/Type /Page` (excluding `/Pages`).
    let mut pages = 0u32;
    let mut p = 0;
    while p + 11 < data.len() {
        let Some(rel) = find_bytes(&data[p..], b"/Type") else {
            break;
        };
        let mut q = p + rel + 5;
        while q < data.len() && data[q].is_ascii_whitespace() {
            q += 1;
        }
        if data[q..].starts_with(b"/Page") && !data[q..].starts_with(b"/Pages") {
            pages += 1;
        }
        p = q.max(p + 1);
    }
    (pages > 0).then_some(pages)
}

fn extract_first_pdf_jpeg(data: &[u8], size: u32, limits: &DecodeLimits) -> Option<RgbaImage> {
    let mut pos = 0usize;
    let mut attempts = 0usize;
    while pos + 16 < data.len() && attempts < 16 {
        let Some(rel) = find_bytes(&data[pos..], &[0xFF, 0xD8, 0xFF]) else {
            break;
        };
        let start = pos + rel;
        attempts += 1;
        // Scan up to 2 MiB for the matching EOI marker.
        let search_end = (start + 2 * 1024 * 1024).min(data.len());
        if let Some(hdr) = parse_jpeg_header(&data[start..search_end])
            && hdr.width >= 48
            && hdr.height >= 48
            && let Some(eoi_rel) = find_bytes(&data[start + hdr.sos_offset..search_end], &[0xFF, 0xD9])
        {
            let end = start + hdr.sos_offset + eoi_rel + 2;
            if let Ok((img, _, _)) = decode_jpeg_scaled(&data[start..end], Some(size), limits) {
                return Some(img);
            }
        }
        pos = start + 3;
    }
    None
}

fn extract_pdf_preview_text(data: &[u8], max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() && lines.len() < max_lines {
        let Some(bt_rel) = find_bytes(&data[pos..], b"BT") else {
            break;
        };
        let bt = pos + bt_rel + 2;
        let end_bound = (bt + 16 * 1024).min(data.len());
        let et = find_bytes(&data[bt..end_bound], b"ET")
            .map(|r| bt + r)
            .unwrap_or(end_bound);
        let block = &data[bt..et];
        let mut cur = String::new();
        let mut i = 0;
        while i < block.len() {
            if block[i] == b'(' {
                let (s, adv) = read_pdf_literal_string(&block[i..]);
                let cleaned: String = s
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                if !cleaned.trim().is_empty() {
                    if !cur.is_empty() {
                        cur.push(' ');
                    }
                    cur.push_str(cleaned.trim());
                }
                i += adv.max(1);
            } else {
                i += 1;
            }
        }
        let trimmed = cur.trim();
        if trimmed.len() >= 2 {
            lines.push(trimmed.chars().take(120).collect());
        }
        pos = et + 2;
    }
    lines
}

fn read_pdf_literal_string(slice: &[u8]) -> (String, usize) {
    if slice.first() != Some(&b'(') {
        return (String::new(), 0);
    }
    let mut out = Vec::new();
    let mut depth = 1usize;
    let mut i = 1usize;
    while i < slice.len() && out.len() < 256 {
        let b = slice[i];
        if b == b'\\' && i + 1 < slice.len() {
            i += 1;
            match slice[i] {
                b'n' => out.push(b' '),
                b'r' | b't' => out.push(b' '),
                other => out.push(other),
            }
        } else if b == b'(' {
            depth += 1;
            out.push(b);
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                i += 1;
                break;
            }
            out.push(b);
        } else {
            out.push(b);
        }
        i += 1;
    }
    (String::from_utf8_lossy(&out).into_owned(), i)
}

fn read_pdf_hex_string(slice: &[u8]) -> Option<String> {
    if slice.first() != Some(&b'<') {
        return None;
    }
    let end = slice[1..slice.len().min(512)].iter().position(|&b| b == b'>')?;
    let hex: Vec<u8> = slice[1..1 + end]
        .iter()
        .copied()
        .filter(|b| b.is_ascii_hexdigit())
        .collect();
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.chunks_exact(2) {
        let s = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(s, 16).ok()?);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_rust_pdf_fallback_extracts_title_pages_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fallback.pdf");
        let pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
            2 0 obj << /Type /Pages /Count 3 >> endobj\n\
            3 0 obj << /Title (Quarterly Solar Report) >> endobj\n\
            4 0 obj << /Length 42 >> stream\nBT (Summary of installation layout) Tj ET\nendstream endobj\n%%EOF\n";
        std::fs::write(&path, pdf).unwrap();

        let img = render_pdf_pure_rust(&path, 256, &DecodeLimits::default()).unwrap();
        assert_eq!(img.height(), 256);
        assert!(img.width() < img.height());
        let first = img.get_pixel(0, 0).0;
        assert!(img.pixels().any(|p| p.0 != first));
        assert_eq!(extract_pdf_title(pdf).as_deref(), Some("Quarterly Solar Report"));
        assert_eq!(estimate_pdf_page_count(pdf), Some(3));
    }
}
