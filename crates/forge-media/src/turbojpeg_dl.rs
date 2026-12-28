//! Optional runtime-loaded `libturbojpeg.so.0` acceleration on Linux.
//!
//! Loaded via `dlopen` at runtime with zero compile-time C/native dependencies so builds
//! succeed identically on minimal Linux CI runners and Windows. When `libturbojpeg.so.0` is
//! unavailable (or disabled with `ZXRAW_DISABLE_TURBOJPEG=1`), every entry point returns
//! `None` and callers fall back transparently to the pure-Rust JPEG pipeline.

use image::RgbaImage;

use crate::error::Result;
use crate::thumbs::DecodeLimits;

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::RefCell;
    use std::ffi::{CStr, c_int, c_ulong, c_void};
    use std::sync::OnceLock;

    use image::RgbaImage;

    use crate::error::{MediaError, Result};
    use crate::thumbs::DecodeLimits;

    const TJSAMP_420: c_int = 2;
    const TJPF_RGBA: c_int = 7;
    const TJFLAG_FASTUPSAMPLE: c_int = 256;
    const TJFLAG_FASTDCT: c_int = 2048;

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct TjScalingFactor {
        num: c_int,
        denom: c_int,
    }

    type FnInit = unsafe extern "C" fn() -> *mut c_void;
    type FnDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnDecompressHeader3 = unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        c_ulong,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
    ) -> c_int;
    type FnDecompress2 = unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        c_ulong,
        *mut u8,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
    ) -> c_int;
    type FnCompress2 = unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        c_int,
        c_int,
        c_int,
        c_int,
        *mut *mut u8,
        *mut c_ulong,
        c_int,
        c_int,
        c_int,
    ) -> c_int;
    type FnFree = unsafe extern "C" fn(*mut u8);
    type FnGetScalingFactors = unsafe extern "C" fn(*mut c_int) -> *const TjScalingFactor;

    struct TurboJpegApi {
        _lib: *mut c_void,
        tj_init_decompress: FnInit,
        tj_init_compress: FnInit,
        tj_destroy: FnDestroy,
        tj_decompress_header3: FnDecompressHeader3,
        tj_decompress2: FnDecompress2,
        tj_compress2: FnCompress2,
        tj_free: FnFree,
        scaling_factors: Vec<TjScalingFactor>,
    }

    // Function pointers and dlopen handle are safe to share across threads; each thread
    // creates its own `tjhandle` via thread_local storage.
    unsafe impl Send for TurboJpegApi {}
    unsafe impl Sync for TurboJpegApi {}

    unsafe fn sym<T: Copy>(lib: *mut c_void, name: &'static CStr) -> Option<T> {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }

    fn load_api() -> Option<TurboJpegApi> {
        let lib = unsafe { libc::dlopen(c"libturbojpeg.so.0".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return None;
        }
        let loaded = unsafe {
            (|| -> Option<TurboJpegApi> {
                let tj_init_decompress: FnInit = sym(lib, c"tjInitDecompress")?;
                let tj_init_compress: FnInit = sym(lib, c"tjInitCompress")?;
                let tj_destroy: FnDestroy = sym(lib, c"tjDestroy")?;
                let tj_decompress_header3: FnDecompressHeader3 = sym(lib, c"tjDecompressHeader3")?;
                let tj_decompress2: FnDecompress2 = sym(lib, c"tjDecompress2")?;
                let tj_compress2: FnCompress2 = sym(lib, c"tjCompress2")?;
                let tj_free: FnFree = sym(lib, c"tjFree")?;
                let tj_get_scaling_factors: FnGetScalingFactors = sym(lib, c"tjGetScalingFactors")?;

                let mut count: c_int = 0;
                let ptr = tj_get_scaling_factors(&mut count);
                let mut factors = Vec::new();
                if !ptr.is_null() && count > 0 {
                    let slice = std::slice::from_raw_parts(ptr, count as usize);
                    factors.extend(
                        slice
                            .iter()
                            .copied()
                            .filter(|f| f.num > 0 && f.denom > 0 && f.num <= f.denom),
                    );
                }
                if factors.is_empty() {
                    factors.push(TjScalingFactor { num: 1, denom: 1 });
                }
                factors.sort_by(|a, b| {
                    (a.num as u64 * b.denom as u64).cmp(&(b.num as u64 * a.denom as u64))
                });
                Some(TurboJpegApi {
                    _lib: lib,
                    tj_init_decompress,
                    tj_init_compress,
                    tj_destroy,
                    tj_decompress_header3,
                    tj_decompress2,
                    tj_compress2,
                    tj_free,
                    scaling_factors: factors,
                })
            })()
        };
        if loaded.is_none() {
            unsafe {
                libc::dlclose(lib);
            }
        }
        loaded
    }

    fn api() -> Option<&'static TurboJpegApi> {
        if std::env::var_os("ZXRAW_DISABLE_TURBOJPEG").is_some_and(|v| v == "1") {
            return None;
        }
        static API: OnceLock<Option<TurboJpegApi>> = OnceLock::new();
        API.get_or_init(load_api).as_ref()
    }

    struct TjHandle {
        raw: *mut c_void,
        destroy: FnDestroy,
    }

    impl Drop for TjHandle {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    (self.destroy)(self.raw);
                }
            }
        }
    }

    thread_local! {
        static DECOMPRESSOR: RefCell<Option<TjHandle>> = const { RefCell::new(None) };
        static COMPRESSOR: RefCell<Option<TjHandle>> = const { RefCell::new(None) };
    }

    fn with_decompressor<R>(api: &TurboJpegApi, f: impl FnOnce(*mut c_void) -> Option<R>) -> Option<R> {
        DECOMPRESSOR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                let raw = unsafe { (api.tj_init_decompress)() };
                if raw.is_null() {
                    return None;
                }
                *slot = Some(TjHandle {
                    raw,
                    destroy: api.tj_destroy,
                });
            }
            let handle = slot.as_ref()?.raw;
            f(handle)
        })
    }

    fn with_compressor<R>(api: &TurboJpegApi, f: impl FnOnce(*mut c_void) -> Option<R>) -> Option<R> {
        COMPRESSOR.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                let raw = unsafe { (api.tj_init_compress)() };
                if raw.is_null() {
                    return None;
                }
                *slot = Some(TjHandle {
                    raw,
                    destroy: api.tj_destroy,
                });
            }
            let handle = slot.as_ref()?.raw;
            f(handle)
        })
    }

    #[inline]
    fn tj_scaled(dim: u32, sf: TjScalingFactor) -> u32 {
        let num = sf.num as u64;
        let denom = sf.denom as u64;
        ((dim as u64 * num + denom - 1) / denom).max(1) as u32
    }

    fn pick_scaled_dims(
        factors: &[TjScalingFactor],
        w: u32,
        h: u32,
        target_long_edge: Option<u32>,
    ) -> (u32, u32) {
        let Some(target) = target_long_edge else {
            return (w, h);
        };
        if w.max(h) <= target {
            return (w, h);
        }
        for &sf in factors {
            let sw = tj_scaled(w, sf);
            let sh = tj_scaled(h, sf);
            if sw.max(sh) >= target {
                return (sw, sh);
            }
        }
        (w, h)
    }

    #[allow(dead_code)]
    pub(crate) fn available() -> bool {
        api().is_some()
    }

    pub(crate) fn decode_scaled_rgba(
        jpeg: &[u8],
        target_long_edge: Option<u32>,
        is_baseline: bool,
        limits: &DecodeLimits,
    ) -> Option<Result<(RgbaImage, u32, u32)>> {
        if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
            return None;
        }
        let api = api()?;
        let jpeg_len = c_ulong::try_from(jpeg.len()).ok()?;
        with_decompressor(api, |handle| {
            let mut w: c_int = 0;
            let mut h: c_int = 0;
            let mut subsamp: c_int = 0;
            let mut colorspace: c_int = 0;
            let rc = unsafe {
                (api.tj_decompress_header3)(
                    handle,
                    jpeg.as_ptr(),
                    jpeg_len,
                    &mut w,
                    &mut h,
                    &mut subsamp,
                    &mut colorspace,
                )
            };
            if rc != 0 || w <= 0 || h <= 0 {
                return None;
            }
            let (orig_w, orig_h) = (w as u32, h as u32);
            if orig_w as u64 * orig_h as u64 > limits.max_input_pixels {
                return Some(Err(MediaError::TooLarge {
                    width: orig_w,
                    height: orig_h,
                    limit: limits.max_input_pixels,
                }));
            }
            // Progressive/multi-scan JPEGs allocate full-resolution DCT coefficient buffers
            // (~6 bytes/pixel across 3 components of i16) inside libjpeg before scaling.
            if !is_baseline
                && (orig_w as u64)
                    .saturating_mul(orig_h as u64)
                    .saturating_mul(6)
                    > limits.max_alloc_bytes
            {
                return Some(Err(MediaError::TooLarge {
                    width: orig_w,
                    height: orig_h,
                    limit: limits.max_input_pixels,
                }));
            }
            let (sw, sh) = pick_scaled_dims(&api.scaling_factors, orig_w, orig_h, target_long_edge);
            let sw_i = c_int::try_from(sw).ok()?;
            let sh_i = c_int::try_from(sh).ok()?;
            let out_bytes = (sw as u64).checked_mul(sh as u64)?.checked_mul(4)?;
            if out_bytes > limits.max_alloc_bytes || out_bytes > usize::MAX as u64 {
                return Some(Err(MediaError::TooLarge {
                    width: orig_w,
                    height: orig_h,
                    limit: limits.max_input_pixels,
                }));
            }
            let mut buf = vec![0u8; out_bytes as usize];
            let rc = unsafe {
                (api.tj_decompress2)(
                    handle,
                    jpeg.as_ptr(),
                    jpeg_len,
                    buf.as_mut_ptr(),
                    sw_i,
                    0,
                    sh_i,
                    TJPF_RGBA,
                    TJFLAG_FASTDCT | TJFLAG_FASTUPSAMPLE,
                )
            };
            if rc != 0 {
                return None;
            }
            let img = RgbaImage::from_raw(sw, sh, buf)?;
            Some(Ok((img, orig_w, orig_h)))
        })
    }

    pub(crate) fn decode_rgba(jpeg: &[u8]) -> Option<RgbaImage> {
        let limits = DecodeLimits {
            max_input_pixels: 32_000_000,
            max_alloc_bytes: 256 * 1024 * 1024,
        };
        decode_scaled_rgba(jpeg, None, true, &limits)?
            .ok()
            .map(|(img, _, _)| img)
    }

    pub(crate) fn encode_rgba(rgba: &[u8], width: u32, height: u32, quality: u8) -> Option<Vec<u8>> {
        let api = api()?;
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if rgba.len() < expected || width == 0 || height == 0 {
            return None;
        }
        let w = c_int::try_from(width).ok()?;
        let h = c_int::try_from(height).ok()?;
        let q = quality.clamp(1, 100) as c_int;
        with_compressor(api, |handle| {
            let mut out_ptr: *mut u8 = std::ptr::null_mut();
            let mut out_size: c_ulong = 0;
            let rc = unsafe {
                (api.tj_compress2)(
                    handle,
                    rgba.as_ptr(),
                    w,
                    0,
                    h,
                    TJPF_RGBA,
                    &mut out_ptr,
                    &mut out_size,
                    TJSAMP_420,
                    q,
                    TJFLAG_FASTDCT,
                )
            };
            if rc != 0 || out_ptr.is_null() {
                if !out_ptr.is_null() {
                    unsafe {
                        (api.tj_free)(out_ptr);
                    }
                }
                return None;
            }
            let bytes = unsafe { std::slice::from_raw_parts(out_ptr, out_size as usize).to_vec() };
            unsafe {
                (api.tj_free)(out_ptr);
            }
            Some(bytes)
        })
    }
}

#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) fn available() -> bool {
    linux::available()
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub(crate) fn available() -> bool {
    false
}

#[cfg(target_os = "linux")]
pub(crate) fn decode_scaled_rgba(
    jpeg: &[u8],
    target_long_edge: Option<u32>,
    is_baseline: bool,
    limits: &DecodeLimits,
) -> Option<Result<(RgbaImage, u32, u32)>> {
    linux::decode_scaled_rgba(jpeg, target_long_edge, is_baseline, limits)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn decode_scaled_rgba(
    _jpeg: &[u8],
    _target_long_edge: Option<u32>,
    _is_baseline: bool,
    _limits: &DecodeLimits,
) -> Option<Result<(RgbaImage, u32, u32)>> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn decode_rgba(jpeg: &[u8]) -> Option<RgbaImage> {
    linux::decode_rgba(jpeg)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn decode_rgba(_jpeg: &[u8]) -> Option<RgbaImage> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn encode_rgba(rgba: &[u8], width: u32, height: u32, quality: u8) -> Option<Vec<u8>> {
    linux::encode_rgba(rgba, width, height, quality)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn encode_rgba(_rgba: &[u8], _width: u32, _height: u32, _quality: u8) -> Option<Vec<u8>> {
    None
}
